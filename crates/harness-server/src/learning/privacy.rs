//! Capture privacy boundary.
//!
//! This is a capture boundary, not an HTML sanitizer. It must run before
//! persistence, indexing, or AI processing in every consumer so that
//! `<private>...</private>` spans are removed before capture persistence,
//! indexing, or AI processing (the module is server-side, so this is not a
//! claim that content is never transmitted).
//!
//! Ported from Daniel Miessler's LifeOS `CaptureEnvelope.ts`
//! (https://github.com/danielmiessler/LifeOS), MIT license
//! Copyright 2025-2026 Daniel Miessler. Reimplemented idiomatically in Rust.
//!
//! Rules:
//! - Public text is preserved exactly; private spans and their boundary tags
//!   are removed.
//! - Nested spans are handled with a depth counter, never a single regex.
//! - An unmatched opener suppresses the remainder (fail closed).
//! - A malformed or obfuscated opening boundary that normalizes (NFKC, with
//!   control/format/whitespace removed) to `private` also suppresses the
//!   remainder.
//! - A fullwidth `＜private＞` opener is suspicious and fails closed.
//! - Never panics on arbitrary UTF-8; parsing is linear in the input length.

use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use regex::Regex;
use unicode_normalization::UnicodeNormalization;

/// A well-formed boundary tag: optional leading/trailing whitespace, a
/// `private` name (ASCII case-insensitive) with a name boundary, optional
/// attributes, and a closing `>`.
fn tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)<\s*(/?)\s*private\b(?:\s+[^<>]*?)?\s*>").expect("static boundary regex")
    })
}

/// Normalize a candidate tag body for the suspicious-opener check.
fn normalize_for_check(body: &str) -> String {
    body.nfkc()
        .filter(|c| !c.is_control() && !is_format(*c))
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Whether a character ends a tag name (whitespace, end, or punctuation that
/// terminates a name). Letters, digits, underscores, and hyphens continue it.
fn ends_tag_name(c: char) -> bool {
    c.is_whitespace()
        || c == '/'
        || c == '>'
        || c == '＞'
        || (!c.is_alphanumeric() && c != '_' && c != '-')
}

/// Classify a normalized candidate body as a `private` boundary.
///
/// Skips control/format characters and whitespace only while matching the
/// seven letters `p,r,i,v,a,t,e` (initial whitespace allowed). After all
/// seven are matched, the next character is inspected without skipping
/// whitespace: whitespace/end/closing delimiter/punctuation ends the name,
/// while a letter/digit/underscore/hyphen means an ordinary longer name.
fn candidate_is_private(normalized: &str) -> bool {
    const NAME: [char; 7] = ['p', 'r', 'i', 'v', 'a', 't', 'e'];
    let mut chars = normalized.chars().peekable();
    let mut matched = 0usize;
    while matched < NAME.len() {
        let Some(&c) = chars.peek() else {
            return matched == NAME.len();
        };
        if c.is_whitespace() || c.is_control() || is_format(c) {
            chars.next();
            continue;
        }
        let folded = c.to_ascii_lowercase();
        if folded != NAME[matched] {
            return false;
        }
        chars.next();
        matched += 1;
    }
    let mut rest = chars;
    while let Some(c) = rest.next() {
        if c.is_control() || is_format(c) {
            continue;
        }
        return ends_tag_name(c);
    }
    true
}

/// Unicode format characters (Cf) that `char::is_control` does not cover.
fn is_format(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

/// Find the byte offset at which a suspicious, malformed opener begins.
///
/// One forward scan over the input. Each candidate opener ends at the next
/// `<`/`＜` or at the closing `>`/`＞`/EOF, and scanning resumes after the
/// candidate without rescanning suffixes, so the work is O(n).
fn suspicious_opener_at(input: &str) -> Option<usize> {
    let tag = tag_regex();
    let mut pos = 0usize;
    while pos < input.len() {
        let rel = input[pos..].find(['<', '＜'])?;
        let start = pos + rel;
        let opener_len = input[start..].chars().next().map_or(1, char::len_utf8);
        let after = start + opener_len;
        let mut end = input.len();
        let mut closed = false;
        for (off, c) in input[after..].char_indices() {
            if c == '<' || c == '＜' {
                end = after + off;
                break;
            }
            if c == '>' || c == '＞' {
                end = after + off + c.len_utf8();
                closed = true;
                break;
            }
        }
        let body = &input[after..end];
        let normalized = normalize_for_check(body);
        let suspicious =
            candidate_is_private(&normalized) && (!closed || !tag.is_match(&input[start..end]));
        if suspicious {
            return Some(start);
        }
        pos = if end > start { end } else { after };
    }
    None
}

/// Strip `<private>...</private>` spans, failing closed on malformed openers.
pub fn strip_private_content(input: &str) -> String {
    let fail_closed_at = suspicious_opener_at(input).unwrap_or(input.len());
    let input = &input[..fail_closed_at];

    let tag = tag_regex();
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut depth = 0usize;

    for caps in tag.captures_iter(input) {
        let m = caps.get(0).expect("whole match");
        if depth == 0 {
            output.push_str(&input[cursor..m.start()]);
        }
        let closing = caps.get(1).is_some_and(|g| g.as_str() == "/");
        if closing {
            depth = depth.saturating_sub(1);
        } else {
            depth += 1;
        }
        cursor = m.end();
    }
    if depth == 0 {
        output.push_str(&input[cursor..]);
    }
    output
}

/// Whether the input contains a private boundary (well formed or suspicious).
pub fn has_private_boundary(input: &str) -> bool {
    if suspicious_opener_at(input).is_some() {
        return true;
    }
    tag_regex().is_match(input)
}

/// Strict RFC3339 boundary check. `from` is inclusive, `until` exclusive.
/// Missing bounds are open; invalid, empty, or inverted windows are false.
pub fn valid_at(valid_from: Option<&str>, valid_until: Option<&str>, at: DateTime<Utc>) -> bool {
    let parse = |value: Option<&str>| -> Result<Option<DateTime<Utc>>, ()> {
        match value {
            None => Ok(None),
            Some(raw) => {
                if raw.is_empty() {
                    return Err(());
                }
                DateTime::parse_from_rfc3339(raw)
                    .map(|dt| Some(dt.with_timezone(&Utc)))
                    .map_err(|_| ())
            }
        }
    };

    let from = match parse(valid_from) {
        Ok(v) => v,
        Err(()) => return false,
    };
    let until = match parse(valid_until) {
        Ok(v) => v,
        Err(()) => return false,
    };

    if let (Some(f), Some(u)) = (from, until) {
        if f > u {
            return false;
        }
    }

    from.map_or(true, |f| at >= f) && until.map_or(true, |u| at < u)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, 0).unwrap()
    }

    #[test]
    fn public_text_unchanged() {
        let s = "مرحبا بالعالم 🌍 hello";
        assert_eq!(strip_private_content(s), s);
        assert!(!has_private_boundary(s));
    }

    #[test]
    fn normal_span_removed() {
        assert_eq!(strip_private_content("a<private>secret</private>b"), "ab");
        assert!(has_private_boundary("a<private>secret</private>b"));
    }

    #[test]
    fn nested_spans_removed() {
        assert_eq!(
            strip_private_content("a<private>x<private>y</private>z</private>b"),
            "ab"
        );
    }

    #[test]
    fn case_and_attributes() {
        assert_eq!(
            strip_private_content("a<PRIVATE class=\"x\">s</Private>b"),
            "ab"
        );
        assert_eq!(strip_private_content("a< private >s</ private >b"), "ab");
    }

    #[test]
    fn quoted_attribute_slashes_do_not_leak() {
        assert_eq!(
            strip_private_content("a<private url='/x'>SECRET</private>b"),
            "ab"
        );
        assert_eq!(
            strip_private_content("a<private url=\"/x\">SECRET</private>b"),
            "ab"
        );
    }

    #[test]
    fn unmatched_open_suppresses_remainder() {
        assert_eq!(strip_private_content("a<private>s and b"), "a");
    }

    #[test]
    fn orphan_close_removed_public_kept() {
        assert_eq!(strip_private_content("a</private>b"), "ab");
    }

    #[test]
    fn malformed_opener_fails_closed() {
        assert_eq!(strip_private_content("a<private s and b"), "a");
        assert_eq!(strip_private_content("a<private>b"), "a");
        assert!(has_private_boundary("a<private s and b"));
    }

    #[test]
    fn obfuscated_opener_fails_closed() {
        assert_eq!(strip_private_content("a<pr\u{200B}ivate>s</private>b"), "a");
        assert_eq!(strip_private_content("a<pr\u{0}ivate>s</private>b"), "a");
        assert_eq!(strip_private_content("a<ｐｒｉｖａｔｅ>s</private>b"), "a");
        assert_eq!(strip_private_content("a＜private＞s"), "a");
    }

    #[test]
    fn fullwidth_well_formed_opener() {
        assert_eq!(strip_private_content("a＜private＞s</private>b"), "a");
    }

    #[test]
    fn sibling_spans() {
        assert_eq!(
            strip_private_content("a<private>1</private>b<private>2</private>c"),
            "abc"
        );
    }

    #[test]
    fn empty_input() {
        assert_eq!(strip_private_content(""), "");
        assert!(!has_private_boundary(""));
    }

    #[test]
    fn ordinary_prose_not_stripped() {
        let s = "this is <privately> shared and <private-ish> too";
        assert_eq!(strip_private_content(s), s);
        assert!(!has_private_boundary(s));
    }

    #[test]
    fn non_ascii_around_tags() {
        let s = "α<private>秘密</private>β";
        assert_eq!(strip_private_content(s), "αβ");
        assert_eq!(strip_private_content("α＜private＞秘密</private>β"), "α");
    }

    #[test]
    fn many_openers_linear() {
        let mut s = String::new();
        for _ in 0..10_000 {
            s.push('<');
        }
        s.push_str("tail");
        assert_eq!(strip_private_content(&s), s);
        assert!(!has_private_boundary(&s));
    }

    #[test]
    fn malformed_and_obfuscated_attributes_remain_private() {
        for input in [
            "a＜private class='x'＞SECRET</private>b",
            "a<pr\u{200b}ivate class='x'>SECRET</private>b",
            "a<private class='x' SECRET",
            "a<private <other>SECRET",
            "a< p r i v a t e class='x'>SECRET</private>b",
        ] {
            assert_eq!(
                strip_private_content(input),
                "a",
                "failed closed for {input:?}"
            );
            assert!(has_private_boundary(input));
        }
    }

    #[test]
    fn ordinary_prefix_tags_are_preserved_even_when_incomplete() {
        for input in [
            "a<privately",
            "a<private-ish",
            "a<private2>",
            "a<private_name>",
        ] {
            assert_eq!(strip_private_content(input), input);
            assert!(!has_private_boundary(input));
        }
    }

    #[test]
    fn attribute_values_do_not_turn_opens_into_closes() {
        assert_eq!(
            strip_private_content("مرحبا<private href='https://example.test/a'>SECRET</private>🌍"),
            "مرحبا🌍"
        );
    }

    #[test]
    fn validity_bounds() {
        let t = at(1_000);
        assert!(valid_at(None, None, t));
        assert!(valid_at(Some("1970-01-01T00:16:40Z"), None, t));
        assert!(valid_at(None, Some("1970-01-01T00:16:41Z"), t));
        assert!(!valid_at(None, Some("1970-01-01T00:16:40Z"), t));
        assert!(!valid_at(Some("1970-01-01T00:16:41Z"), None, t));
    }

    #[test]
    fn validity_bad_and_inverted() {
        let t = at(1_000);
        assert!(!valid_at(Some("not-a-date"), None, t));
        assert!(!valid_at(Some(""), None, t));
        assert!(!valid_at(
            Some("1970-01-01T00:16:41Z"),
            Some("1970-01-01T00:16:40Z"),
            t
        ));
    }
}
