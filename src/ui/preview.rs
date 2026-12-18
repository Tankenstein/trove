use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::{App, PreviewKey, RenderedPreview, agent_style, dim};
use crate::agents::{Agent, Role};
use crate::display::{ago, datetime, printable, started, tilde};
use crate::index::row_message;
use crate::search::{Excerpt, Session};
use crate::text::{self, Chars};

const MESSAGE_LINES: usize = 4;
const EXPANDED_MESSAGE_LINES: usize = 80;
const EXPANDED_MAX_MESSAGES: usize = 120;

impl App {
    fn preview_header(&self, s: &Session, width: usize, beside: bool) -> Vec<Line<'static>> {
        let folded = self.query.folded();
        let gone = !s.cwd.is_empty() && self.gone.get(&s.cwd).copied().unwrap_or(false);
        let folder_style = if gone {
            Style::new().fg(Color::Red)
        } else {
            dim()
        };
        let path_chars = if s.cwd.is_empty() {
            Vec::new()
        } else {
            text::marked(&printable(&tilde(&s.cwd, &self.home)), folded)
        };
        let path_w = text::width(&path_chars);

        let agent_chars = text::marked(s.agent.name(), folded);
        let model_chars = self.model_label(s).map(|m| text::marked(&m, folded));
        let msgs = (s.messages > 0).then(|| {
            let plural = if s.messages == 1 { "" } else { "s" };
            format!("{} message{plural}", s.messages)
        });

        let (meta_spans, meta_w) = fit_preview_meta(
            s.agent,
            &agent_chars,
            model_chars.as_ref(),
            msgs.as_deref(),
            s.archived,
            gone,
            width,
        );

        let push_path_and_meta = |lines: &mut Vec<Line<'static>>, meta: Vec<Span<'static>>| {
            if path_chars.is_empty() {
                lines.push(Line::from(meta));
            } else if path_w + 3 + meta_w <= width {
                let mut about = text::spans(&path_chars, folder_style);
                about.push(Span::styled(" · ", dim()));
                about.extend(meta);
                lines.push(Line::from(about));
            } else if meta_w + 3 + 10 <= width {
                let cut_path = text::cut_left(&path_chars, width - meta_w - 3);
                let mut about = text::spans(&cut_path, folder_style);
                about.push(Span::styled(" · ", dim()));
                about.extend(meta);
                lines.push(Line::from(about));
            } else {
                lines.push(Line::from(text::spans(
                    &text::cut_left(&path_chars, width),
                    folder_style,
                )));
                lines.push(Line::from(meta));
            }
        };

        let active = format!("active {}", ago(self.now.saturating_sub(s.updated)));
        if beside {
            let when = match datetime(s.started, &self.tz) {
                w if w.is_empty() => active,
                w => format!("started {w} · {active}"),
            };
            let title = text::cut_clean(&text::marked(&s.title, folded), width);
            let mut lines = vec![Line::from(text::spans(
                &title,
                Style::new().add_modifier(Modifier::BOLD),
            ))];
            push_path_and_meta(&mut lines, meta_spans);
            lines.push(Line::styled(text::cut_str(&when, width), dim()));
            lines.push(Line::raw(""));
            lines
        } else {
            let when = match started(s.started, self.now, &self.tz) {
                w if w.is_empty() => active,
                w => format!("started {w} · {active}"),
            };
            let when_w = when.width();
            let mut lines = Vec::new();
            if path_chars.is_empty() && meta_w + 3 + when_w <= width {
                let mut about = meta_spans;
                about.push(Span::styled(format!(" · {when}"), dim()));
                lines.push(Line::from(about));
            } else if !path_chars.is_empty() && path_w + 3 + meta_w + 3 + when_w <= width {
                let mut about = text::spans(&path_chars, folder_style);
                about.push(Span::styled(" · ", dim()));
                about.extend(meta_spans);
                about.push(Span::styled(format!(" · {when}"), dim()));
                lines.push(Line::from(about));
            } else if !path_chars.is_empty() && meta_w + 3 + when_w + 3 + 16 <= width {
                let cut_path = text::cut_left(&path_chars, width - meta_w - when_w - 6);
                let mut about = text::spans(&cut_path, folder_style);
                about.push(Span::styled(" · ", dim()));
                about.extend(meta_spans);
                about.push(Span::styled(format!(" · {when}"), dim()));
                lines.push(Line::from(about));
            } else {
                push_path_and_meta(&mut lines, meta_spans);
                lines.push(Line::styled(text::cut_str(&when, width), dim()));
            }
            lines.push(Line::raw(""));
            lines
        }
    }

    pub(super) fn render_preview_summary(
        &self,
        s: &Session,
        excerpts: &[Excerpt],
        matches: &[i64],
        key: PreviewKey,
    ) -> RenderedPreview {
        let header = self.preview_header(s, key.width, key.beside);
        let budget = key.height.saturating_sub(header.len());
        let body = self.preview_summary_body(s, excerpts, matches, key.width, budget);
        RenderedPreview {
            key,
            header,
            body,
            first_match_line: None,
        }
    }

    pub(super) fn render_preview_expanded(
        &self,
        s: &Session,
        transcript: &[Excerpt],
        matches: &[i64],
        key: PreviewKey,
    ) -> RenderedPreview {
        let header = self.preview_header(s, key.width, key.beside);
        let (body, first_match_line) =
            self.preview_expanded_body(s, transcript, matches, key.width);
        RenderedPreview {
            key,
            header,
            body,
            first_match_line,
        }
    }

    fn preview_summary_body(
        &self,
        s: &Session,
        excerpts: &[Excerpt],
        matches: &[i64],
        width: usize,
        budget: usize,
    ) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        // Derive gutter width from the agent's name so no agent ever collides with message text.
        let label_width = s.agent.name().width().max("you".width()) + 2;
        let text_width = width.saturating_sub(label_width).max(8);
        if excerpts.is_empty() && !s.last_prompt.is_empty() {
            let take_cap = budget.min(MESSAGE_LINES);
            if take_cap == 0 {
                return lines;
            }
            let body = text::markdown(
                &s.last_prompt,
                self.query.folded(),
                text_width,
                take_cap + 1,
            );
            push_message_lines(
                &mut lines,
                "you",
                dim(),
                Style::new(),
                &body,
                take_cap,
                label_width,
                text_width,
            );
            return lines;
        }
        let bodies: Vec<Vec<Chars>> = excerpts
            .iter()
            .map(|e| text::markdown(&e.text, self.query.folded(), text_width, MESSAGE_LINES + 1))
            .collect();
        let heights: Vec<usize> = bodies.iter().map(|b| b.len().max(1)).collect();
        let (required, optional) = priorities(excerpts, matches);
        let (shown, cap) = fit(&heights, &required, &optional, budget);

        let mut previous = None;
        for (i, e) in excerpts.iter().enumerate().filter(|&(i, _)| shown[i]) {
            if let Some(p) = previous {
                let adjacent = row_message(e.row) == row_message(p) + 1;
                lines.push(if adjacent {
                    Line::raw("")
                } else {
                    Line::styled("  ⋯", dim())
                });
            }
            previous = Some(e.row);
            let label_style = if matches.contains(&e.row) {
                text::match_style(dim())
            } else {
                dim()
            };
            let body_style = match e.role {
                Role::User => Style::new(),
                Role::Assistant => dim(),
            };
            push_message_lines(
                &mut lines,
                speaker(e.role, s.agent),
                label_style,
                body_style,
                &bodies[i],
                cap,
                label_width,
                text_width,
            );
        }
        lines
    }

    fn preview_expanded_body(
        &self,
        s: &Session,
        transcript: &[Excerpt],
        matches: &[i64],
        width: usize,
    ) -> (Vec<Line<'static>>, Option<usize>) {
        let mut lines = Vec::new();
        let label_width = s.agent.name().width().max("you".width()) + 2;
        let text_width = width.saturating_sub(label_width).max(8);
        if transcript.is_empty() {
            if !s.last_prompt.is_empty() {
                let body = text::markdown(
                    &s.last_prompt,
                    self.query.folded(),
                    text_width,
                    EXPANDED_MESSAGE_LINES + 1,
                );
                push_message_lines(
                    &mut lines,
                    "you",
                    dim(),
                    Style::new(),
                    &body,
                    EXPANDED_MESSAGE_LINES,
                    label_width,
                    text_width,
                );
            }
            return (lines, None);
        }

        let (selected, clipped_start, clipped_end, top_match_row) =
            expanded_window(transcript, matches);
        if clipped_start {
            lines.push(Line::styled("  ⋯", dim()));
        }
        let mut top_match_line = None;
        let mut any_match_line = None;
        let mut previous: Option<i64> = None;
        for e in selected {
            if let Some(p) = previous {
                let adjacent = row_message(e.row) == row_message(p) + 1;
                lines.push(if adjacent {
                    Line::raw("")
                } else {
                    Line::styled("  ⋯", dim())
                });
            }
            previous = Some(e.row);
            let is_match = matches.contains(&e.row);
            if top_match_row == Some(e.row) && top_match_line.is_none() {
                top_match_line = Some(lines.len());
            }
            if is_match && any_match_line.is_none() {
                any_match_line = Some(lines.len());
            }
            let label_style = if is_match {
                text::match_style(dim())
            } else {
                dim()
            };
            let body_style = match e.role {
                Role::User => Style::new(),
                Role::Assistant => dim(),
            };
            let body = text::markdown(
                &e.text,
                self.query.folded(),
                text_width,
                EXPANDED_MESSAGE_LINES + 1,
            );
            push_message_lines(
                &mut lines,
                speaker(e.role, s.agent),
                label_style,
                body_style,
                &body,
                EXPANDED_MESSAGE_LINES,
                label_width,
                text_width,
            );
        }
        if clipped_end {
            lines.push(Line::styled("  ⋯", dim()));
        }
        (lines, top_match_line.or(any_match_line))
    }
}

/// Fits the preview header's metadata line (`agent · model · N messages · archived · folder gone`)
/// strictly within `width` columns, preserving `agent` and `folder gone` first and trimming or
/// dropping lower-priority pieces when narrow.
fn fit_preview_meta(
    agent: &dyn Agent,
    agent_chars: &Chars,
    model_chars: Option<&Chars>,
    msgs: Option<&str>,
    archived: bool,
    gone: bool,
    width: usize,
) -> (Vec<Span<'static>>, usize) {
    let agent_w = text::width(agent_chars);
    let model_w = model_chars.map(|m| text::width(m));
    let msgs_w = msgs.map(UnicodeWidthStr::width);
    let arch_w = usize::from(archived) * " · archived".width();
    let gone_w = usize::from(gone) * " · folder gone".width();

    let build = |m_cap: Option<usize>,
                 show_msgs: bool,
                 show_arch: bool,
                 show_gone: bool|
     -> (Vec<Span<'static>>, usize) {
        let a_chars = if agent_w <= width {
            agent_chars.clone()
        } else {
            text::cut_clean(agent_chars, width)
        };
        let mut w = text::width(&a_chars);
        let mut spans = text::spans(&a_chars, agent_style(agent));
        if let Some(cap) = m_cap
            && let Some(m) = model_chars
        {
            let cut = text::cut_clean(m, cap);
            spans.push(Span::styled(" · ", dim()));
            spans.extend(text::spans(&cut, dim()));
            w += 3 + text::width(&cut);
        }
        if show_msgs && let Some(m) = msgs {
            let part = format!(" · {m}");
            w += part.width();
            spans.push(Span::styled(part, dim()));
        }
        if show_arch {
            w += " · archived".width();
            spans.push(Span::styled(" · archived", dim()));
        }
        if show_gone {
            w += " · folder gone".width();
            spans.push(Span::styled(" · folder gone", Style::new().fg(Color::Red)));
        }
        (spans, w)
    };

    let need = |mw: Option<usize>, show_msgs: bool, show_arch: bool, show_gone: bool| -> usize {
        agent_w
            + mw.map_or(0, |w| 3 + w)
            + if show_msgs {
                msgs_w.map_or(0, |w| 3 + w)
            } else {
                0
            }
            + if show_arch { arch_w } else { 0 }
            + if show_gone { gone_w } else { 0 }
    };

    // Try full metadata, then gracefully trim model or drop lower-priority tags.
    let stages = [
        (msgs.is_some(), archived, gone),
        (false, archived, gone),
        (false, false, gone),
        (false, false, false),
    ];
    for (show_msgs, show_arch, show_gone) in stages {
        if need(model_w, show_msgs, show_arch, show_gone) <= width {
            return build(model_w, show_msgs, show_arch, show_gone);
        }
        if let Some(mw) = model_w {
            let fixed = need(None, show_msgs, show_arch, show_gone);
            let avail = width.saturating_sub(fixed + 3);
            if avail >= 8.min(mw) {
                return build(Some(mw.min(avail)), show_msgs, show_arch, show_gone);
            }
        }
    }
    for (show_arch, show_gone) in [(archived, gone), (false, gone), (false, false)] {
        if need(None, false, show_arch, show_gone) <= width {
            return build(None, false, show_arch, show_gone);
        }
    }
    build(None, false, false, false)
}

#[allow(clippy::too_many_arguments)]
fn push_message_lines(
    lines: &mut Vec<Line<'static>>,
    label: &str,
    label_style: Style,
    body_style: Style,
    body: &[Chars],
    cap: usize,
    label_width: usize,
    text_width: usize,
) {
    let take = body.len().min(cap);
    if body.is_empty() {
        lines.push(Line::styled(label.to_owned(), label_style));
        return;
    }
    for (n, line) in body.iter().take(take).enumerate() {
        let line = if n + 1 == take && take < body.len() {
            text::continued(line, text_width)
        } else {
            line.clone()
        };
        let label = if n == 0 { label } else { "" };
        let mut parts = vec![Span::styled(format!("{label:<label_width$}"), label_style)];
        parts.extend(text::spans(&line, body_style));
        lines.push(Line::from(parts));
    }
}

fn expanded_window<'a>(
    transcript: &'a [Excerpt],
    matches: &[i64],
) -> (Vec<&'a Excerpt>, bool, bool, Option<i64>) {
    let n = transcript.len();
    // Anchor around the highest-ranked matching message row (matches are already ranked best-first).
    let best = matches.iter().find_map(|&m| {
        transcript
            .iter()
            .position(|e| e.row == m)
            .map(|pos| (pos, m))
    });
    if n <= EXPANDED_MAX_MESSAGES {
        return (
            transcript.iter().collect(),
            false,
            false,
            best.map(|(_, row)| row),
        );
    }
    if let Some((pos, row)) = best {
        let start = pos.saturating_sub(EXPANDED_MAX_MESSAGES / 3);
        let end = (start + EXPANDED_MAX_MESSAGES).min(n);
        let start = end.saturating_sub(EXPANDED_MAX_MESSAGES);
        return (
            transcript[start..end].iter().collect(),
            start > 0,
            end < n,
            Some(row),
        );
    }
    // Without search matches, show the opening turn plus the most recent messages.
    let head = 2;
    let tail_start = n - (EXPANDED_MAX_MESSAGES - head);
    let mut out = Vec::with_capacity(EXPANDED_MAX_MESSAGES);
    out.extend(transcript[..head].iter());
    out.extend(transcript[tail_start..].iter());
    (out, false, false, None)
}

fn speaker(role: Role, agent: &dyn Agent) -> &'static str {
    match role {
        Role::User => "you",
        Role::Assistant => agent.name(),
    }
}

fn priorities(excerpts: &[Excerpt], matches: &[i64]) -> (Vec<usize>, Vec<usize>) {
    let n = excerpts.len();
    let ends = [0, 1, n.saturating_sub(2), n.saturating_sub(1)];
    let near = |i: usize| {
        let at = row_message(excerpts[i].row);
        matches.iter().any(|&m| (at - row_message(m)).abs() <= 1)
    };
    let mut required: Vec<usize> = if matches.is_empty() {
        ends.into_iter().filter(|&i| i < n).collect()
    } else {
        (0..n).filter(|&i| near(i)).collect()
    };
    required.sort_unstable();
    required.dedup();
    let optional = [0, 1]
        .into_iter()
        .chain((0..n).rev())
        .filter(|&i| i < n && !required.contains(&i))
        .collect();
    (required, optional)
}

fn fit(
    heights: &[usize],
    required: &[usize],
    optional: &[usize],
    budget: usize,
) -> (Vec<bool>, usize) {
    let total = |shown: &[bool], cap: usize| {
        let chosen = heights.iter().zip(shown).filter(|&(_, &s)| s);
        let (lines, count) =
            chosen.fold((0usize, 0usize), |(l, c), (&h, _)| (l + h.min(cap), c + 1));
        lines + count.saturating_sub(1)
    };
    for cap in (1..=MESSAGE_LINES).rev() {
        let mut shown = vec![false; heights.len()];
        required.iter().for_each(|&i| shown[i] = true);
        if cap > 1 && total(&shown, cap) > budget {
            continue;
        }
        for &i in optional {
            shown[i] = true;
            if total(&shown, cap) > budget {
                shown[i] = false;
            }
        }
        return (shown, cap);
    }
    unreachable!("a cap of one line always returns")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fitting_messages() {
        assert_eq!(
            fit(&[2, 6, 1], &[0, 2], &[1], 20),
            (vec![true, true, true], 4)
        );
        assert_eq!(
            fit(&[4, 4, 4, 1], &[0, 3], &[1, 2], 11),
            (vec![true, true, false, true], 4)
        );
        assert_eq!(fit(&[6, 6], &[0, 1], &[], 7), (vec![true, true], 3));
    }

    #[test]
    fn preview_meta_never_overflows_width() {
        let agent = crate::agents::by_name("opencode").unwrap();
        let none = crate::text::Folded::default();
        let a = text::marked(agent.name(), &none);
        let m = text::marked("gemini 4 neon xhigh", &none);
        for width in [6, 15, 25, 40, 56, 80] {
            let (spans, w) =
                fit_preview_meta(agent, &a, Some(&m), Some("128 messages"), true, true, width);
            let actual: usize = spans.iter().map(|s| s.content.width()).sum();
            assert_eq!(actual, w, "width={width}");
            assert!(actual <= width, "width={width} got={actual}");
        }
    }
}
