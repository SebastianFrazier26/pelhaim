use crate::tag::{TagParse, parse_tag};

const TITLE_MAX: usize = 40;
const UNTITLED: &str = "(untitled)";

/// Unicode general category Cf (format characters, Unicode 15.1): bidi overrides and
/// isolates, zero-width characters, BOM, tags. They draw nothing, so a shaper would reorder
/// or hide text around them unseen (Trojan Source), and they break fixed-advance clipping.
pub fn is_format_char(c: char) -> bool {
    matches!(
        u32::from(c),
        0xAD | 0x600..=0x605
            | 0x61C
            | 0x6DD
            | 0x70F
            | 0x890..=0x891
            | 0x8E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

/// A format character shown, not applied: `<U+202E>`. ASCII, so both fonts have it.
pub fn format_marker(c: char) -> String {
    format!("<U+{:04X}>", u32::from(c))
}

/// Control chars and whole `ESC [ … final` sequences each become one space, format chars
/// (`is_format_char`) a visible `<U+XXXX>`, whitespace runs collapse to one space, and the
/// ends are trimmed.
pub fn sanitize_line(s: &str) -> String {
    let mut spaced = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            // ECMA-48 CSI: parameter/intermediate bytes 0x20–0x3F, then one final byte 0x40–0x7E.
            while chars.next_if(|p| ('\x20'..='\x3f').contains(p)).is_some() {}
            chars.next_if(|p| ('\x40'..='\x7e').contains(p));
            spaced.push(' ');
        } else if c.is_control() {
            spaced.push(' ');
        } else if is_format_char(c) {
            spaced.push_str(&format_marker(c));
        } else {
            spaced.push(c);
        }
    }
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// At most `max` chars; when it cuts, the last of them is `…`.
pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// GitHub notifies `@name` (and `@org/team`) wherever it starts a word. Each such `@`
/// becomes the fullwidth `＠` (U+FF20), which GitHub does not parse and the owner can still
/// read; an address like `a@b.org` is left alone. One after a backtick is neutralised too
/// (re-review 2026-12-21): a stray backtick opens no code span, and GitHub would notify.
pub fn neutralize_mentions(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev: Option<char> = None;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        let starts_word = prev.is_none_or(|p| !(p.is_alphanumeric() || p == '_'));
        let names = chars
            .peek()
            .is_some_and(|n| n.is_ascii_alphanumeric() || *n == '-' || *n == '_');
        if c == '@' && starts_word && names {
            out.push('\u{FF20}');
        } else {
            out.push(c);
        }
        prev = Some(c);
    }
    out
}

pub fn title_from_prompt(text: &str) -> String {
    let mut lines = text.lines();
    if let TagParse::Tagged(_) = parse_tag(text) {
        lines.next();
    }
    lines
        .map(sanitize_line)
        .find(|l| !l.is_empty())
        .map_or_else(|| UNTITLED.to_string(), |l| truncate_chars(&l, TITLE_MAX))
}

#[cfg(test)]
mod tests {

    /// Review fix 2026-12-23: bidi overrides, isolates and zero-width characters show.
    #[test]
    fn format_chars_become_visible_markers() {
        assert_eq!(
            sanitize_line("abc\u{202E}fed\u{2066}x\u{2069}"),
            "abc<U+202E>fed<U+2066>x<U+2069>"
        );
        assert_eq!(sanitize_line("a\u{200B}b\u{FEFF}"), "a<U+200B>b<U+FEFF>");
        for c in [
            '\u{200E}',
            '\u{200F}',
            '\u{061C}',
            '\u{200D}',
            '\u{2060}',
            '\u{202A}',
            '\u{E0041}',
        ] {
            assert!(is_format_char(c), "{:04X}", u32::from(c));
            assert!(!sanitize_line(&format!("x{c}y")).contains(c));
        }
        for c in ['a', ' ', 'é', '\u{2212}', '\u{4E2D}', '\u{1F600}'] {
            assert!(!is_format_char(c), "{:04X}", u32::from(c));
        }
    }

    use super::*;

    #[test]
    fn title_skips_tag_line() {
        assert_eq!(
            title_from_prompt("pelhaim-project: cabn\nFix the sprite atlas"),
            "Fix the sprite atlas"
        );
    }

    #[test]
    fn title_keeps_malformed_tag_line() {
        assert_eq!(
            title_from_prompt("pelhaim-project: Cabn\nFix it"),
            "pelhaim-project: Cabn"
        );
    }

    #[test]
    fn title_skips_blank_lines_after_tag() {
        assert_eq!(
            title_from_prompt("pelhaim-project: cabn\r\n\r\n  \x07\n  Do it  "),
            "Do it"
        );
    }

    #[test]
    fn tag_only_prompt_titles_untitled() {
        assert_eq!(title_from_prompt("pelhaim-project: cabn"), "(untitled)");
    }

    #[test]
    fn title_truncates_by_chars_not_bytes() {
        let t = title_from_prompt(&"é🚂漢".repeat(30));
        assert_eq!(t.chars().count(), 40);
        assert!(t.ends_with('…'));
    }

    #[test]
    fn title_strips_ansi_and_controls() {
        assert_eq!(
            title_from_prompt("\x1b[31mred\x1b[0m\tthing\u{7}"),
            "red thing"
        );
    }

    #[test]
    fn empty_prompt_titles_untitled() {
        assert_eq!(title_from_prompt("   \n\n"), "(untitled)");
        assert_eq!(title_from_prompt(""), "(untitled)");
    }

    #[test]
    fn sanitize_collapses_and_trims() {
        assert_eq!(sanitize_line("  a \t\r\n b\u{85}c  "), "a b c");
        assert_eq!(sanitize_line("\x1b[1;32mok\x1b[0m"), "ok");
        assert_eq!(sanitize_line("a\x1bb"), "a b");
        assert_eq!(sanitize_line("a\x1b[3~b"), "a b");
        assert_eq!(sanitize_line("cut\x1b[12"), "cut");
        assert_eq!(sanitize_line("“smart” 🚂"), "“smart” 🚂");
    }

    #[test]
    fn truncate_chars_bounds() {
        assert_eq!(truncate_chars("abc", 3), "abc");
        assert_eq!(truncate_chars("abcd", 3), "ab…");
        assert_eq!(truncate_chars("漢字漢字", 2), "漢…");
        assert_eq!(truncate_chars("abc", 1), "…");
        assert_eq!(truncate_chars("abc", 0), "");
        assert_eq!(truncate_chars("", 0), "");
    }

    #[test]
    fn mentions_are_neutralised_but_addresses_are_not() {
        assert_eq!(
            neutralize_mentions("@a hi (@b-c), x@y.z, `@code`, @ alone, @@d"),
            "\u{FF20}a hi (\u{FF20}b-c), x@y.z, `\u{FF20}code`, @ alone, @\u{FF20}d"
        );
    }
}
