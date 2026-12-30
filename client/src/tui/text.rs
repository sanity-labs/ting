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
        let leading_spaces = para.bytes().take_while(|&b| b == b' ').count();
        let rest = &para[leading_spaces..];
        if leading_spaces > 0 {
            let keep = leading_spaces.min(max);
            for _ in 0..keep {
                line.push(' ');
            }
            w = keep;
        }
        for (wi, word) in rest.split(' ').enumerate() {
            let ww = width(word);
            let need_space = w > 0 && (wi > 0 || leading_spaces == 0);
            let sep = usize::from(need_space);
            if w > 0 && w + sep + ww <= max {
                if need_space {
                    line.push(' ');
                }
                line.push_str(word);
                w += sep + ww;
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

/// Expand `\t` to spaces aligned to `tab_width`-column tab stops.
pub fn expand_tabs(s: &str, tab_width: usize) -> String {
    let tw = tab_width.max(1);
    let mut out = String::with_capacity(s.len());
    let mut col = 0;
    for g in s.graphemes(true) {
        if g == "\n" {
            out.push('\n');
            col = 0;
        } else if g == "\t" {
            let spaces = tw - (col % tw);
            for _ in 0..spaces {
                out.push(' ');
            }
            col += spaces;
        } else {
            out.push_str(g);
            col += width(g);
        }
    }
    out
}

/// Wrap literal text (code, YAML, plain files) to `max` display columns while
/// preserving every space and expanding tabs to 4-column tab stops.
/// Long lines break on grapheme boundaries without dropping characters.
/// Indented non-blank lines repeat their leading indentation on continuation
/// lines, capped at `max / 3` so narrow panes stay readable.
pub fn wrap_literal(text: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    let mut out = Vec::new();
    for raw in text.split('\n') {
        let expanded = expand_tabs(raw, 4);
        if expanded.is_empty() || width(&expanded) <= max {
            out.push(expanded);
            continue;
        }
        let indent_cols = expanded.bytes().take_while(|&b| b == b' ').count();
        let is_all_spaces = indent_cols == expanded.len();
        let cont_indent = if is_all_spaces || indent_cols == 0 {
            0
        } else {
            indent_cols.min(max / 3)
        };
        let mut line = String::new();
        let mut w = 0;
        // Byte index in `line` right after the last breakable space (a space
        // that follows non-space content on this segment).
        let mut last_break: Option<usize> = None;
        let mut seen_non_space = false;
        for g in expanded.graphemes(true) {
            let gw = width(g);
            if w > 0 && w + gw > max {
                if let Some(bp) = last_break {
                    let tail = line[bp..].to_owned();
                    line.truncate(bp);
                    out.push(std::mem::take(&mut line));
                    if cont_indent > 0 {
                        for _ in 0..cont_indent {
                            line.push(' ');
                        }
                    }
                    line.push_str(&tail);
                    w = width(&line);
                    last_break = None;
                    seen_non_space = tail.bytes().any(|b| b != b' ');
                    // If the carried word + new grapheme still overflows, fall
                    // through to grapheme-break below.
                    if w > 0 && w + gw > max {
                        out.push(std::mem::take(&mut line));
                        if cont_indent > 0 {
                            for _ in 0..cont_indent {
                                line.push(' ');
                            }
                            w = cont_indent;
                        } else {
                            w = 0;
                        }
                        seen_non_space = false;
                    }
                } else {
                    out.push(std::mem::take(&mut line));
                    if cont_indent > 0 {
                        for _ in 0..cont_indent {
                            line.push(' ');
                        }
                        w = cont_indent;
                    } else {
                        w = 0;
                    }
                    last_break = None;
                    seen_non_space = false;
                }
            }
            line.push_str(g);
            w += gw;
            if g == " " {
                if seen_non_space {
                    last_break = Some(line.len());
                }
            } else {
                seen_non_space = true;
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

    #[test]
    fn expand_tabs_aligns_to_stops() {
        assert_eq!(expand_tabs("\tx", 4), "    x");
        assert_eq!(expand_tabs("a\tx", 4), "a   x");
        assert_eq!(expand_tabs("ab\tx", 4), "ab  x");
        assert_eq!(expand_tabs("abcd\tx", 4), "abcd    x");
        assert_eq!(expand_tabs("a\tb\n\tc", 4), "a   b\n    c");
    }

    #[test]
    fn wrap_literal_preserves_spaces_tabs_and_indents() {
        // YAML / Python indentation preserved exactly
        assert_eq!(
            wrap_literal("stages:\n  - name: canary\n    weight: 10", 40),
            vec!["stages:", "  - name: canary", "    weight: 10"]
        );
        // Tabs aligned to 4-column stops
        assert_eq!(
            wrap_literal("if x:\n\treturn 1", 40),
            vec!["if x:", "    return 1"]
        );
        // Repeated inner spaces and trailing spaces preserved
        assert_eq!(wrap_literal("  a   b  ", 40), vec!["  a   b  "]);
        // Line made only of spaces breaks cleanly without losing spaces
        let spaces = wrap_literal("          ", 4);
        assert_eq!(spaces, vec!["    ", "    ", "  "]);
        // Indent wider than pane never loops and loses no characters
        let deep = wrap_literal("          xy", 6);
        assert_eq!(deep, vec!["      ", "      ", "  xy"]);
        // Long indented line repeats capped continuation indent
        let wrapped = wrap_literal("    abcdefghij", 10);
        assert_eq!(wrapped, vec!["    abcdef", "   ghij"]);
        // Breaks at word boundaries when a space is available, keeping every space
        let words = wrap_literal("  hello world again", 12);
        assert_eq!(words, vec!["  hello ", "  world ", "  again"]);
    }
}
