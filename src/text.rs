use std::borrow::Cow;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use unicode_width::UnicodeWidthChar;

use crate::display::{is_unsafe_char, one_line};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Look {
    pub matched: bool,
    pub bold: bool,
    pub code: bool,
}

pub type Chars = Vec<(char, Look)>;

/// Pre-folded, guaranteed non-empty search tokens for highlighting and excerpting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Folded(Vec<Vec<char>>);

impl Folded {
    pub fn new(tokens: &[String]) -> Self {
        Folded(
            tokens
                .iter()
                .map(|t| {
                    t.chars()
                        .filter(|&c| !is_combining(c))
                        .map(fold_char)
                        .collect::<Vec<_>>()
                })
                .filter(|t| !t.is_empty())
                .collect(),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

const ELLIPSIS: (char, Look) = (
    '…',
    Look {
        matched: false,
        bold: false,
        code: false,
    },
);

pub fn marked(text: &str, tokens: &Folded) -> Chars {
    let mut chars = one_line(text)
        .chars()
        .map(|c| (c, Look::default()))
        .collect();
    mark_folded(&mut chars, tokens);
    chars
}

/// Lowercases and folds common Latin diacritics so highlighting and excerpts match FTS5's
/// `unicode61 remove_diacritics 2`.
#[inline]
fn fold_char(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    let c = c.to_lowercase().next().unwrap_or(c);
    match c {
        'à'..='å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'ď' | 'đ' => 'd',
        'è'..='ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
        'ĥ' | 'ħ' => 'h',
        'ì'..='ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => 'i',
        'ĵ' => 'j',
        'ķ' => 'k',
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'ò'..='ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
        'ŕ' | 'ŗ' | 'ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' => 's',
        'ţ' | 'ť' | 'ŧ' => 't',
        'ù'..='ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ŵ' => 'w',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        _ => c,
    }
}

#[inline]
pub fn is_combining(c: char) -> bool {
    !c.is_ascii() && ('\u{0300}'..='\u{036f}').contains(&c)
}

/// Byte offset in `text` of the first word-prefix match for any folded token.
pub fn first_match_byte(text: &str, tokens: &Folded) -> Option<usize> {
    if tokens.is_empty() {
        return None;
    }
    let mut prev_alnum = false;
    for (byte_idx, c) in text.char_indices() {
        if is_combining(c) {
            continue;
        }
        let fc = fold_char(c);
        if !prev_alnum && tokens.0.iter().any(|t| matches_at(text, byte_idx, fc, t)) {
            return Some(byte_idx);
        }
        prev_alnum = fc.is_alphanumeric();
    }
    None
}

fn matches_at(text: &str, start: usize, first: char, token: &[char]) -> bool {
    if token.first() != Some(&first) {
        return false;
    }
    if token.len() == 1 {
        return true;
    }
    let c_len = text[start..].chars().next().map_or(0, char::len_utf8);
    let mut rest = text[start + c_len..]
        .chars()
        .filter(|&c| !is_combining(c))
        .map(fold_char);
    token[1..].iter().all(|&want| rest.next() == Some(want))
}

fn mark_folded(chars: &mut Chars, tokens: &Folded) {
    if tokens.is_empty() {
        return;
    }
    let mut prev_alnum = false;
    for i in 0..chars.len() {
        let c = chars[i].0;
        if is_combining(c) {
            continue;
        }
        let fc = fold_char(c);
        if !prev_alnum {
            let mut max_end = 0;
            for t in &tokens.0 {
                if t.first() != Some(&fc) {
                    continue;
                }
                if let Some(end) = match_chars_end(chars, i, t) {
                    max_end = max_end.max(end);
                }
            }
            if max_end > i {
                for (_, look) in &mut chars[i..max_end] {
                    look.matched = true;
                }
            }
        }
        prev_alnum = fc.is_alphanumeric();
    }
}

fn match_chars_end(chars: &[(char, Look)], start: usize, token: &[char]) -> Option<usize> {
    let mut idx = start + 1;
    for &want in &token[1..] {
        while idx < chars.len() && is_combining(chars[idx].0) {
            idx += 1;
        }
        if idx >= chars.len() || fold_char(chars[idx].0) != want {
            return None;
        }
        idx += 1;
    }
    while idx < chars.len() && is_combining(chars[idx].0) {
        idx += 1;
    }
    Some(idx)
}

pub fn markdown(text: &str, tokens: &Folded, width: usize, max_lines: usize) -> Vec<Chars> {
    let mut out = Vec::new();
    if max_lines == 0 {
        return out;
    }
    let mut in_code = false;
    for raw in text.lines() {
        let line = sanitize_line(raw);
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        let (prefix, mut chars) = if in_code {
            let look = Look {
                code: true,
                ..Look::default()
            };
            (
                String::new(),
                line.trim_end().chars().map(|c| (c, look)).collect(),
            )
        } else {
            let nesting = " ".repeat(((line.len() - trimmed.len()) / 2).min(3) * 2);
            let (marker, body, bold) = block(trimmed);
            let mut chars = inline(body);
            if bold {
                chars.iter_mut().for_each(|(_, look)| look.bold = true);
            }
            (format!("{nesting}{marker}"), chars)
        };
        mark_folded(&mut chars, tokens);
        let indent = prefix.chars().count();
        let remaining = max_lines - out.len();
        for (i, part) in wrap_limit(&chars, width.saturating_sub(indent).max(8), remaining)
            .into_iter()
            .enumerate()
        {
            let lead = if i == 0 {
                prefix.clone()
            } else {
                " ".repeat(indent)
            };
            let mut line: Chars = lead.chars().map(|c| (c, Look::default())).collect();
            line.extend(part);
            out.push(line);
            if out.len() >= max_lines {
                return out;
            }
        }
    }
    out
}

fn sanitize_line(raw: &str) -> Cow<'_, str> {
    if !raw.bytes().any(|b| b < 0x20 || b == 0x7f)
        && (raw.is_ascii() || !raw.chars().any(is_unsafe_char))
    {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '\t' => out.push_str("    "),
            c if is_unsafe_char(c) => out.push('?'),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

fn block(line: &str) -> (String, &str, bool) {
    let heading = line.trim_start_matches('#');
    if heading.len() < line.len() && heading.starts_with(' ') && line.len() - heading.len() <= 6 {
        return (String::new(), heading.trim_start(), true);
    }
    for bullet in ["- ", "* ", "+ ", "• "] {
        if let Some(rest) = line.strip_prefix(bullet) {
            return ("• ".into(), rest, false);
        }
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=3).contains(&digits)
        && let Some(rest) = line[digits..].strip_prefix(". ")
    {
        return (format!("{}. ", &line[..digits]), rest, false);
    }
    if let Some(rest) = line.strip_prefix("> ") {
        return (String::new(), rest, false);
    }
    (String::new(), line, false)
}

fn inline(text: &str) -> Chars {
    let mut out = Chars::new();
    let mut look = Look::default();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if c == '`' {
            look.code = !look.code;
            rest = &rest[1..];
        } else if !look.code
            && let Some(after) = rest.strip_prefix("**")
        {
            look.bold = !look.bold;
            rest = after;
        } else if !look.code
            && c == '['
            && let Some(close) = rest.find("](")
            && !rest[1..close].contains(['[', ']'])
            && let Some(end) = rest[close..].find(')')
        {
            out.extend(rest[1..close].chars().map(|c| (c, look)));
            rest = &rest[close + end + 1..];
        } else {
            out.push((c, look));
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

pub fn width(chars: &[(char, Look)]) -> usize {
    chars.iter().map(|(c, _)| c.width().unwrap_or(0)).sum()
}

pub fn cut(chars: &[(char, Look)], width: usize) -> Chars {
    if self::width(chars) <= width {
        return chars.to_vec();
    }
    truncate_with_ellipsis(chars, width)
}

/// Like `cut`, but trims trailing separators (` `, `-`, `.`, `/`, `_`) before `…` so compact
/// labels never end in `…` right after punctuation (e.g. `gemini-3-pro-…` → `gemini-3-pro…`).
pub fn cut_clean(chars: &[(char, Look)], width: usize) -> Chars {
    if self::width(chars) <= width {
        return chars.to_vec();
    }
    if width == 0 {
        return Chars::new();
    }
    let mut out = Chars::new();
    let mut w = 0;
    for &(c, look) in chars {
        let cw = c.width().unwrap_or(0);
        if w + cw + 1 > width {
            break;
        }
        out.push((c, look));
        w += cw;
    }
    let sep = |c: char| matches!(c, ' ' | '-' | '.' | '/' | '_');
    if out.iter().any(|&(c, _)| !sep(c)) {
        while out.last().is_some_and(|&(c, _)| sep(c)) {
            out.pop();
        }
    }
    out.push(ELLIPSIS);
    out
}

/// Keeps the end of `chars` within `width` columns, prefixed with `…` when it overflows.
pub fn cut_left(chars: &[(char, Look)], width: usize) -> Chars {
    if self::width(chars) <= width {
        return chars.to_vec();
    }
    if width == 0 {
        return Chars::new();
    }
    let mut used = 1; // leading ellipsis
    let mut start = chars.len();
    for (i, &(c, _)) in chars.iter().enumerate().rev() {
        let cw = c.width().unwrap_or(0);
        // Wait for a base character so combining marks don't get orphaned onto the leading `…`.
        if cw == 0 {
            continue;
        }
        if used + cw > width {
            break;
        }
        used += cw;
        start = i;
    }
    let mut out = Vec::with_capacity(chars.len() - start + 1);
    out.push(ELLIPSIS);
    out.extend_from_slice(&chars[start..]);
    out
}

pub fn continued(line: &[(char, Look)], width: usize) -> Chars {
    if width == 0 {
        return Chars::new();
    }
    if line.last().is_some_and(|(c, _)| *c == '…') && self::width(line) <= width {
        return line.to_vec();
    }
    truncate_with_ellipsis(line, width)
}

fn truncate_with_ellipsis(chars: &[(char, Look)], width: usize) -> Chars {
    if width == 0 {
        return Chars::new();
    }
    let mut out = Chars::new();
    let mut w = 0;
    for &(c, look) in chars {
        let cw = c.width().unwrap_or(0);
        if w + cw + 1 > width {
            break;
        }
        out.push((c, look));
        w += cw;
    }
    out.push(ELLIPSIS);
    out
}

pub fn cut_str(s: &str, width: usize) -> String {
    let chars: Chars = s.chars().map(|c| (c, Look::default())).collect();
    cut(&chars, width).into_iter().map(|(c, _)| c).collect()
}

fn wrap_limit(chars: &[(char, Look)], width: usize, max_lines: usize) -> Vec<Chars> {
    let mut lines = Vec::new();
    if max_lines == 0 {
        return lines;
    }
    let mut line = Chars::new();
    let mut line_width = 0;
    for word in chars.split(|&(c, _)| c == ' ') {
        let word_width = self::width(word);
        if line_width > 0 && line_width + 1 + word_width > width {
            lines.push(std::mem::take(&mut line));
            if lines.len() >= max_lines {
                return lines;
            }
            line_width = 0;
        }
        if line_width > 0 {
            line.push((' ', Look::default()));
            line_width += 1;
        }
        for &(c, look) in word {
            let cw = c.width().unwrap_or(0);
            if line_width > 0 && line_width + cw > width {
                lines.push(std::mem::take(&mut line));
                if lines.len() >= max_lines {
                    return lines;
                }
                line_width = 0;
            }
            line.push((c, look));
            line_width += cw;
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

pub fn match_style(base: Style) -> Style {
    base.fg(Color::Indexed(179))
        .add_modifier(Modifier::BOLD)
        .remove_modifier(Modifier::DIM)
}

pub fn spans(chars: &[(char, Look)], base: Style) -> Vec<Span<'static>> {
    let style = |look: Look| {
        let mut style = base;
        if look.bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        if look.code {
            style = style.fg(Color::Indexed(180));
        }
        if look.matched {
            style = match_style(style);
        }
        style
    };
    let mut out = Vec::new();
    let mut run = String::new();
    let mut run_look = Look::default();
    for &(c, look) in chars {
        if look != run_look && !run.is_empty() {
            out.push(Span::styled(std::mem::take(&mut run), style(run_look)));
        }
        run_look = look;
        run.push(c);
    }
    if !run.is_empty() {
        out.push(Span::styled(run, style(run_look)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(chars: &[(char, Look)]) -> String {
        chars.iter().map(|(c, _)| c).collect()
    }

    fn lines(text: &str, width: usize) -> Vec<String> {
        markdown(text, &Folded::default(), width, usize::MAX)
            .iter()
            .map(|l| plain(l))
            .collect()
    }

    #[test]
    fn marks_word_prefixes() {
        let m = marked(
            "Fix Stripe webhook",
            &Folded::new(&["stri".into(), "hook".into()]),
        );
        let hit: String = m
            .iter()
            .filter(|(_, l)| l.matched)
            .map(|(c, _)| c)
            .collect();
        assert_eq!(hit, "Stri");
        assert_eq!(
            plain(&marked("  two\n lines ", &Folded::default())),
            "two lines"
        );

        let accented = marked(
            "Visit café and cafe\u{0301}",
            &Folded::new(&["cafe".into()]),
        );
        let hit: String = accented
            .iter()
            .filter(|(_, l)| l.matched)
            .map(|(c, _)| c)
            .collect();
        assert_eq!(hit, "cafécafe\u{0301}");
    }

    #[test]
    fn cutting() {
        let none = Folded::default();
        assert_eq!(cut_str("hello", 10), "hello");
        assert_eq!(cut_str("hello world", 6), "hello…");
        assert_eq!(cut_str("日本語テキスト", 7), "日本語…");
        assert_eq!(plain(&continued(&marked("done", &none), 10)), "done…");
        assert_eq!(
            plain(&continued(&marked("already…", &none), 10)),
            "already…"
        );
        assert_eq!(
            plain(&continued(&marked("0123456789", &none), 10)),
            "012345678…"
        );
        assert_eq!(
            plain(&cut_clean(&marked("gemini-3-pro-high", &none), 14)),
            "gemini-3-pro…"
        );
        assert_eq!(
            plain(&cut_clean(&marked("gemini 4 neon high", &none), 15)),
            "gemini 4 neon…"
        );
        assert_eq!(
            plain(&cut_clean(&marked("gpt-5.3 codex", &none), 13)),
            "gpt-5.3 codex"
        );
        assert_eq!(
            plain(&cut_left(&marked("~/a/b/projects/checkout", &none), 15)),
            "…jects/checkout"
        );
        assert_eq!(plain(&cut_left(&marked("abce\u{0301}fg", &none), 3)), "…fg");
        assert_eq!(
            plain(&cut_left(&marked("abce\u{0301}fg", &none), 4)),
            "…e\u{0301}fg"
        );
    }

    #[test]
    fn wrapping() {
        let none = Folded::default();
        let text = marked("the quick brown fox jumps over the lazy dog", &none);
        let lines: Vec<String> = wrap_limit(&text, 10, usize::MAX)
            .iter()
            .map(|l| plain(l))
            .collect();
        assert_eq!(
            lines,
            ["the quick", "brown fox", "jumps over", "the lazy", "dog"]
        );
        let long: Vec<String> = wrap_limit(&marked("abcdefghijkl", &none), 5, usize::MAX)
            .iter()
            .map(|l| plain(l))
            .collect();
        assert_eq!(long, ["abcde", "fghij", "kl"]);
        // Wide CJK chars in a narrow width don't emit a spurious leading empty line.
        let wide: Vec<String> = wrap_limit(&marked("日本", &none), 1, 1)
            .iter()
            .map(|l| plain(l))
            .collect();
        assert_eq!(wide, ["日"]);
    }

    #[test]
    fn markdown_keeps_structure() {
        let text = "## Findings\n\nThe handler isn't idempotent:\n\n- no dedup on event id\n- the charge is written before the ack, which is the part that breaks\n  - nested\n1. first\n\n```rust\nlet x = 1;\n```";
        assert_eq!(
            lines(text, 30),
            [
                "Findings",
                "The handler isn't idempotent:",
                "• no dedup on event id",
                "• the charge is written before",
                "  the ack, which is the part",
                "  that breaks",
                "  • nested",
                "1. first",
                "let x = 1;",
            ]
        );
    }

    #[test]
    fn inline_markdown_is_rendered() {
        let chars = inline("**Done.** Run `cargo test`, see [the docs](https://example.com/x).");
        assert_eq!(plain(&chars), "Done. Run cargo test, see the docs.");
        let bold: String = chars
            .iter()
            .filter(|(_, l)| l.bold)
            .map(|(c, _)| c)
            .collect();
        let code: String = chars
            .iter()
            .filter(|(_, l)| l.code)
            .map(|(c, _)| c)
            .collect();
        assert_eq!((bold.as_str(), code.as_str()), ("Done.", "cargo test"));
        assert_eq!(plain(&inline("a [b] c * d")), "a [b] c * d");
        assert_eq!(
            plain(&inline("arr[0] = f(); see [link](https://example.com)")),
            "arr[0] = f(); see link"
        );
        let in_code = inline("run `a ** b ** c` and `[x](y)`");
        assert!(in_code.iter().all(|(_, l)| !l.bold));
        assert_eq!(plain(&in_code), "run a ** b ** c and [x](y)");
    }

    #[test]
    fn markdown_sanitizes_control_chars_and_stops_at_max_lines() {
        let lines: Vec<String> = markdown("a\x1b[31mred\x07\nb\nc\nd", &Folded::default(), 30, 2)
            .iter()
            .map(|l| plain(l))
            .collect();
        assert_eq!(lines, ["a?[31mred?", "b"]);
    }
}
