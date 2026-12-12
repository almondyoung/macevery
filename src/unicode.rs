#[path = "unicode_tables.rs"]
mod tables;

use std::borrow::Cow;
use std::cmp::Ordering;
use std::path::Path;
use tables::{
    CANONICAL_COMP, CANONICAL_DECOMP, CCC_RANGES, NFC_QC_NO_RANGES, ZERO_CCC_COMP_SECOND,
};

const HANGUL_S_BASE: u32 = 0xAC00;
const HANGUL_L_BASE: u32 = 0x1100;
const HANGUL_V_BASE: u32 = 0x1161;
const HANGUL_T_BASE: u32 = 0x11A7;
const HANGUL_L_COUNT: u32 = 19;
const HANGUL_V_COUNT: u32 = 21;
const HANGUL_T_COUNT: u32 = 28;
const HANGUL_N_COUNT: u32 = HANGUL_V_COUNT * HANGUL_T_COUNT;
const HANGUL_S_COUNT: u32 = HANGUL_L_COUNT * HANGUL_N_COUNT;

/// Normalize a UTF-8 string to Unicode Normalization Form C (NFC).
///
/// ASCII strings and strings already guaranteed to be in NFC return
/// `Cow::Borrowed` with zero allocation.
pub fn normalize_nfc(input: &str) -> Cow<'_, str> {
    if input.is_ascii() || is_guaranteed_nfc(input) {
        return Cow::Borrowed(input);
    }

    let mut decomposed = Vec::with_capacity(input.len());
    for ch in input.chars() {
        decompose_push(ch as u32, &mut decomposed);
    }
    canonical_order(&mut decomposed);

    let mut composed = Vec::with_capacity(decomposed.len());
    let mut starter_idx: Option<usize> = None;
    let mut last_ccc = 0u8;

    for cp in decomposed {
        let c = ccc(cp);
        let replacement = starter_idx
            .filter(|_| last_ccc == 0 || last_ccc < c)
            .and_then(|idx| compose_pair(composed[idx], cp));
        if let Some(merged) = replacement {
            composed[idx_or_zero(starter_idx)] = merged;
        } else {
            composed.push(cp);
            if c == 0 {
                starter_idx = Some(composed.len() - 1);
                last_ccc = 0;
            } else {
                last_ccc = c;
            }
        }
    }

    let mut out = String::with_capacity(input.len());
    for cp in composed {
        if let Some(ch) = char::from_u32(cp) {
            out.push(ch);
        }
    }
    if out == input {
        Cow::Borrowed(input)
    } else {
        Cow::Owned(out)
    }
}

/// Normalize to NFC and lowercase for case- and normalization-insensitive search.
///
/// Pure lowercase ASCII strings return `Cow::Borrowed` with zero allocation.
/// Uppercase-only ASCII strings hit `to_ascii_lowercase` without Unicode table lookups.
pub fn fold_for_search(input: &str) -> Cow<'_, str> {
    if input.is_ascii() {
        if !input.bytes().any(|byte| byte.is_ascii_uppercase()) {
            return Cow::Borrowed(input);
        }
        return Cow::Owned(input.to_ascii_lowercase());
    }

    let nfc = normalize_nfc(input);
    let lower = nfc.to_lowercase();
    if lower == input {
        return Cow::Borrowed(input);
    }
    match normalize_nfc(&lower) {
        Cow::Borrowed(_) => Cow::Owned(lower),
        Cow::Owned(re_nfc) => Cow::Owned(re_nfc),
    }
}

/// Only these ASCII bytes have canonical non-ASCII aliases in the bundled
/// tables. Keep direct binary index lookups for all other ASCII paths.
pub(crate) fn may_have_nfc_alias(path: &str) -> bool {
    path.bytes()
        .any(|b| !b.is_ascii() || matches!(b, b'K' | b';' | b'`'))
}

/// Check exact path equality modulo Unicode NFC/NFD normalization (case-sensitive).
pub fn paths_nfc_eq(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    if left.is_ascii() && right.is_ascii() {
        return false;
    }
    normalize_nfc(left) == normalize_nfc(right)
}

/// Component-aware `Path::starts_with` modulo Unicode NFC/NFD normalization.
pub fn path_starts_with_nfc(path: &Path, prefix: &Path) -> bool {
    if path.starts_with(prefix) {
        return true;
    }
    let path_str = path.to_string_lossy();
    let prefix_str = prefix.to_string_lossy();
    if path_str.is_ascii() && prefix_str.is_ascii() {
        return false;
    }
    let norm_path = normalize_nfc(&path_str);
    let norm_prefix = normalize_nfc(&prefix_str);
    Path::new(norm_path.as_ref()).starts_with(Path::new(norm_prefix.as_ref()))
}

#[inline]
fn idx_or_zero(idx: Option<usize>) -> usize {
    idx.unwrap_or(0)
}

fn is_guaranteed_nfc(input: &str) -> bool {
    for ch in input.chars() {
        let cp = ch as u32;
        if cp > 0x7F && maybe_non_nfc(cp) {
            return false;
        }
    }
    true
}

#[inline]
fn maybe_non_nfc(cp: u32) -> bool {
    ccc(cp) != 0
        || (0x1161..=0x1175).contains(&cp)
        || (0x11A8..=0x11C2).contains(&cp)
        || in_ranges(NFC_QC_NO_RANGES, cp)
        || ZERO_CCC_COMP_SECOND.binary_search(&cp).is_ok()
}

fn in_ranges(ranges: &[(u32, u32)], cp: u32) -> bool {
    ranges
        .binary_search_by(|&(start, end)| {
            if cp < start {
                Ordering::Greater
            } else if cp > end {
                Ordering::Less
            } else {
                Ordering::Equal
            }
        })
        .is_ok()
}

fn ccc(cp: u32) -> u8 {
    if cp < 0x0300 {
        return 0;
    }
    match CCC_RANGES.binary_search_by(|&(start, end, _)| {
        if cp < start {
            Ordering::Greater
        } else if cp > end {
            Ordering::Less
        } else {
            Ordering::Equal
        }
    }) {
        Ok(idx) => CCC_RANGES[idx].2,
        Err(_) => 0,
    }
}

fn decompose_push(cp: u32, out: &mut Vec<u32>) {
    if (HANGUL_S_BASE..HANGUL_S_BASE + HANGUL_S_COUNT).contains(&cp) {
        let s_index = cp - HANGUL_S_BASE;
        let l = HANGUL_L_BASE + s_index / HANGUL_N_COUNT;
        let v = HANGUL_V_BASE + (s_index % HANGUL_N_COUNT) / HANGUL_T_COUNT;
        let t = s_index % HANGUL_T_COUNT;
        out.push(l);
        out.push(v);
        if t > 0 {
            out.push(HANGUL_T_BASE + t);
        }
        return;
    }
    if let Ok(idx) = CANONICAL_DECOMP.binary_search_by_key(&cp, |entry| entry.0) {
        let (_, d1, d2) = CANONICAL_DECOMP[idx];
        decompose_push(d1, out);
        if d2 != 0 {
            decompose_push(d2, out);
        }
        return;
    }
    out.push(cp);
}

fn canonical_order(buf: &mut [u32]) {
    let mut i = 0;
    while i < buf.len() {
        if ccc(buf[i]) == 0 {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < buf.len() && ccc(buf[j]) > 0 {
            j += 1;
        }
        if j - i > 1 {
            buf[i..j].sort_by_key(|&cp| ccc(cp));
        }
        i = j;
    }
}

fn compose_pair(starter: u32, combining: u32) -> Option<u32> {
    if (HANGUL_L_BASE..HANGUL_L_BASE + HANGUL_L_COUNT).contains(&starter)
        && (HANGUL_V_BASE..HANGUL_V_BASE + HANGUL_V_COUNT).contains(&combining)
    {
        let l_index = starter - HANGUL_L_BASE;
        let v_index = combining - HANGUL_V_BASE;
        return Some(HANGUL_S_BASE + (l_index * HANGUL_V_COUNT + v_index) * HANGUL_T_COUNT);
    }
    if (HANGUL_S_BASE..HANGUL_S_BASE + HANGUL_S_COUNT).contains(&starter)
        && (starter - HANGUL_S_BASE).is_multiple_of(HANGUL_T_COUNT)
        && (HANGUL_T_BASE + 1..HANGUL_T_BASE + HANGUL_T_COUNT).contains(&combining)
    {
        return Some(starter + (combining - HANGUL_T_BASE));
    }
    let key = (u64::from(starter) << 21) | u64::from(combining);
    CANONICAL_COMP
        .binary_search_by_key(&key, |entry| entry.0)
        .ok()
        .map(|idx| CANONICAL_COMP[idx].1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_fast_path_borrows_without_allocation() {
        let lower = "/users/alice/documents/report-2026.pdf";
        assert!(matches!(normalize_nfc(lower), Cow::Borrowed(s) if s == lower));
        assert!(matches!(fold_for_search(lower), Cow::Borrowed(s) if s == lower));

        let mixed = "/Users/Alice/Report.PDF";
        assert!(matches!(normalize_nfc(mixed), Cow::Borrowed(s) if s == mixed));
        assert_eq!(fold_for_search(mixed).as_ref(), "/users/alice/report.pdf");
    }

    #[test]
    fn ascii_alias_fast_path_covers_the_bundled_decompositions() {
        assert!(!may_have_nfc_alias("/Users/alice/kit/filename.txt"));
        for &(cp, _, _) in CANONICAL_DECOMP {
            let source = char::from_u32(cp).unwrap().to_string();
            let normalized = normalize_nfc(&source);
            assert!(
                may_have_nfc_alias(&normalized),
                "{source:?} -> {normalized:?}"
            );
        }
    }

    #[test]
    fn nfc_and_fold_unify_macos_decomposed_and_composed_scripts() {
        // Accented Latin (French / Spanish / German)
        assert_eq!(normalize_nfc("Cafe\u{0301}"), "Café");
        assert_eq!(fold_for_search("Cafe\u{0301}"), "café");
        assert_eq!(fold_for_search("CAFÉ"), "café");
        assert_eq!(fold_for_search("CAFE\u{0301}"), "café");
        assert_eq!(fold_for_search("u\u{0308}ber"), "über");
        assert_eq!(fold_for_search("ÜBER"), "über");
        assert_eq!(fold_for_search("U\u{0308}BER"), "über");

        // Vietnamese stacked diacritics (different combining mark orders)
        // Both ccc(0302)=230 and ccc(0301)=230: acute-then-circumflex composes e+acute to é;
        // dot-below (ccc=220) + circumflex (ccc=230) reorder canonically and both compose to ệ.
        assert_eq!(normalize_nfc("Tie\u{0302}\u{0301}ng"), "Tiếng");
        assert_eq!(normalize_nfc("Tie\u{0301}\u{0302}ng"), "Tié\u{0302}ng");
        assert_eq!(normalize_nfc("Vie\u{0323}\u{0302}t"), "Việt");
        assert_eq!(normalize_nfc("Vie\u{0302}\u{0323}t"), "Việt");
        assert_eq!(fold_for_search("VIE\u{0302}\u{0323}T"), "việt");

        // Japanese dakuten and handakuten
        assert_eq!(normalize_nfc("か\u{3099}き\u{3099}"), "がぎ");
        assert_eq!(normalize_nfc("ハ\u{309a}ン"), "パン");
        assert_eq!(fold_for_search("か\u{3099}っこう"), "がっこう");

        // Korean Hangul Jamo vs precomposed Hangul Syllables (with and without trailing Jamo)
        assert_eq!(normalize_nfc("\u{1100}\u{1161}"), "가");
        assert_eq!(normalize_nfc("\u{1100}\u{1161}\u{11a8}"), "각");
        assert_eq!(
            normalize_nfc("\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}"),
            "한글"
        );
        assert_eq!(
            fold_for_search("\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}"),
            "한글"
        );

        // Turkish dotted I and Greek final sigma
        assert_eq!(fold_for_search("I\u{0307}stanbul"), "i\u{0307}stanbul");
        assert_eq!(fold_for_search("İstanbul"), "i\u{0307}stanbul");
        assert_eq!(fold_for_search("I\u{0323}\u{0307}"), "ị\u{0307}");
        assert_eq!(fold_for_search("İ\u{0323}"), "ị\u{0307}");
        assert_eq!(fold_for_search("ΟΣ"), "ος");
        assert_eq!(fold_for_search("Ο\u{0301}Σ"), "ός");
        assert_eq!(fold_for_search("ΌΣ"), "ός");

        // Singletons and exclusions
        assert_eq!(normalize_nfc("\u{212B}"), "Å");
        assert_eq!(fold_for_search("\u{212B}"), "å");
        assert_eq!(fold_for_search("A\u{030A}"), "å");
        assert_eq!(normalize_nfc("\u{F900}"), "\u{8C48}");

        // Blocked Hangul composition across intervening combining mark
        assert_eq!(
            normalize_nfc("\u{1100}\u{0301}\u{1161}"),
            "\u{1100}\u{0301}\u{1161}"
        );
        assert_eq!(
            normalize_nfc("\u{1100}\u{1161}\u{0301}\u{11A8}"),
            "가\u{0301}\u{11A8}"
        );

        // Embedded NUL preserved
        assert_eq!(fold_for_search("/A/Cafe\u{0301}\0B.TXT"), "/a/café\0b.txt");
    }

    #[test]
    fn already_nfc_non_ascii_borrows_without_allocation() {
        let cjk = "/Users/文档/报告-2026.pdf";
        assert!(matches!(normalize_nfc(cjk), Cow::Borrowed(s) if s == cjk));
        let precomposed = "/tmp/café-한글-が.txt";
        assert!(matches!(normalize_nfc(precomposed), Cow::Borrowed(s) if s == precomposed));
        assert!(matches!(fold_for_search(precomposed), Cow::Borrowed(s) if s == precomposed));
    }

    #[test]
    fn path_comparisons_handle_nfc_nfd_and_component_boundaries() {
        assert!(paths_nfc_eq("/tmp/Café/a.txt", "/tmp/Cafe\u{0301}/a.txt"));
        assert!(!paths_nfc_eq("/tmp/Café/a.txt", "/tmp/café/a.txt"));

        assert!(path_starts_with_nfc(
            Path::new("/tmp/Cafe\u{0301}/sub/file.txt"),
            Path::new("/tmp/Café")
        ));
        assert!(!path_starts_with_nfc(
            Path::new("/tmp/Cafe\u{0301}bar/file.txt"),
            Path::new("/tmp/Café")
        ));
    }
}
