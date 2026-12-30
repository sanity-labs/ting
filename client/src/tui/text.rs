//! Display-width, wrapping, truncation and untrusted-text sanitization helpers.
//! Widths are display columns (`unicode-width`); breaking and truncation happen
//! on grapheme boundaries.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub fn width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Word-wrap to `max` columns. Explicit newlines are kept; words longer than a
/// line are broken by grapheme.
#[allow(dead_code)]
pub fn wrap(text: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    let mut out = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        let mut w = 0;
        for word in para.split(' ') {
            let ww = width(word);
            if w > 0 && w + 1 + ww <= max {
                line.push(' ');
                line.push_str(word);
                w += 1 + ww;
                continue;
            }
            if w > 0 {
                out.push(std::mem::take(&mut line));
                w = 0;
            }
            if ww <= max {
                line.push_str(word);
                w = ww;
            } else {
                for g in word.graphemes(true) {
                    let gw = width(g);
                    if w + gw > max {
                        out.push(std::mem::take(&mut line));
                        w = 0;
                    }
                    line.push_str(g);
                    w += gw;
                }
            }
        }
        out.push(line);
    }
    out
}

/// Clip to `max` columns, ending in an ellipsis when something was cut.
pub fn truncate(s: &str, max: usize) -> String {
    if width(s) <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0;
    for g in s.graphemes(true) {
        let gw = width(g);
        if w + gw > max - 1 {
            break;
        }
        out.push_str(g);
        w += gw;
    }
    out.push('…');
    out
}

/// Strip terminal escape sequences (CSI, OSC, DCS/APC/PM/SOS and 2-byte ESC),
/// control characters and Unicode bidi/line-separator controls from untrusted
/// single-line text (names, paths, TLDRs, errors). Newlines and tabs become
/// single spaces.
pub fn sanitize_inline(s: &str) -> String {
    sanitize(s, false)
}

/// Strip terminal escape sequences, control characters and Unicode bidi
/// overrides from untrusted multi-line text (message bodies, file contents),
/// preserving `\n` and `\t` (and normalising `\r\n`/`\r` to `\n`).
pub fn sanitize_multiline(s: &str) -> String {
    sanitize(s, true)
}

fn is_bidi_or_separator(c: char) -> bool {
    matches!(
        c,
        '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{061C}' | '\u{200E}' | '\u{200F}'
    )
}

fn sanitize(s: &str, multiline: bool) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            skip_escape(&mut chars);
            continue;
        }
        // C1 CSI (U+009B) and OSC (U+009D)
        if c == '\u{009B}' {
            skip_csi(&mut chars);
            continue;
        }
        if c == '\u{009D}' {
            skip_osc(&mut chars);
            continue;
        }
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            if multiline {
                out.push('\n');
            } else {
                out.push(' ');
            }
            continue;
        }
        if c == '\n' {
            if multiline {
                out.push('\n');
            } else {
                out.push(' ');
            }
            continue;
        }
        if c == '\t' {
            if multiline {
                out.push('\t');
            } else {
                out.push(' ');
            }
            continue;
        }
        if c.is_control() || is_bidi_or_separator(c) {
            continue;
        }
        out.push(c);
    }
    out
}

fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek().copied() {
        Some('[') => {
            chars.next();
            skip_csi(chars);
        }
        Some(']') => {
            chars.next();
            skip_osc(chars);
        }
        // DCS (P), SOS (X), PM (^), APC (_) terminated by ST (ESC \) or BEL
        Some('P' | 'X' | '^' | '_') => {
            chars.next();
            skip_osc(chars);
        }
        // Charset designations like ESC ( B
        Some('(' | ')' | '*' | '+') => {
            chars.next();
            chars.next();
        }
        Some(_) => {
            chars.next();
        }
        None => {}
    }
}

fn skip_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    for c in chars.by_ref() {
        // Final byte of CSI is 0x40..=0x7E
        if ('@'..='~').contains(&c) {
            break;
        }
    }
}

fn skip_osc(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(c) = chars.next() {
        if c == '\x07' || c == '\u{009C}' {
            break;
        }
        if c == '\x1b' && chars.peek() == Some(&'\\') {
            chars.next();
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_words_and_breaks_long_ones() {
        assert_eq!(wrap("aa bb cc", 5), ["aa bb", "cc"]);
        assert_eq!(wrap("abcdefgh", 3), ["abc", "def", "gh"]);
        assert_eq!(wrap("a\n\nb", 10), ["a", "", "b"]);
    }

    #[test]
    fn truncates_by_display_width() {
        assert_eq!(truncate("hello world", 6), "hello…");
        assert_eq!(truncate("日本語テキスト", 5), "日本…");
        assert_eq!(truncate("short", 9), "short");
    }

    #[test]
    fn strips_escape_sequences_controls_and_bidi() {
        // CSI color
        assert_eq!(sanitize_inline("\x1b[31mred\x1b[0m"), "red");
        // OSC 8 hyperlink with BEL and ST
        assert_eq!(
            sanitize_inline("\x1b]8;;https://evil.test\x07click\x1b]8;;\x1b\\"),
            "click"
        );
        // C0 controls, NUL, DEL, bidi RLO
        assert_eq!(
            sanitize_inline("ok\x00\x07\x7f\u{202E}txt\nline2\tcol"),
            "oktxt line2 col"
        );
        // Multiline preserves newlines & tabs, normalises CRLF
        assert_eq!(
            sanitize_multiline("a\r\n\x1b[1mb\x1b[0m\n\tc\x07"),
            "a\nb\n\tc"
        );
    }
}
