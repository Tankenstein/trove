use std::collections::HashMap;
use std::io::{self, IsTerminal, Stdout};
use std::ops::{Deref, DerefMut};
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use jiff::tz::TimeZone;
use ratatui::backend::{Backend, ClearType, CrosstermBackend};
use ratatui::crossterm::cursor::{SetCursorStyle, Show};
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use ratatui::crossterm::{execute, terminal};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::{Frame, Terminal, TerminalOptions, Viewport};
use rusqlite::Connection;
use unicode_width::UnicodeWidthStr;

use crate::agents::{AGENTS, Agent};
use crate::display::{age, day, is_unsafe_char, now, one_line, printable, thousands};
use crate::env::Env;
use crate::index::{self, Progress};
use crate::search::{self, Excerpt, Hit, Query, Session};
use crate::text;

mod preview;

const HEIGHT_PERCENT: u32 = 70;
const MIN_HEIGHT: u16 = 16;
const SIDE_BY_SIDE: u16 = 130;
const SHOW_PROGRESS_AFTER: Duration = Duration::from_millis(300);
const PROGRESS_REDRAW: Duration = Duration::from_millis(100);
const INDEX_POLL: Duration = Duration::from_millis(2);
const SHUTDOWN_WAIT: Duration = Duration::from_millis(25);
const PREVIEW_CACHE: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
struct PreviewKey {
    id: i64,
    width: usize,
    height: usize,
    beside: bool,
}

pub enum Outcome {
    Picked(Session),
    Quit,
    Interrupted,
}

enum Update {
    Committed,
    Done(Option<String>),
}

pub fn pick(env: &Env, db: &Path, query: &str) -> Result<Outcome> {
    let _drawing = DrawOnTerminal::start().context("can't draw the picker on the terminal")?;
    let (cols, rows) = terminal::size()?;
    let height = ((rows as u32 * HEIGHT_PERCENT / 100) as u16)
        .max(MIN_HEIGHT)
        .min(rows.saturating_sub(1))
        .max(3);
    let initial_layout = Layout::new(Rect::new(0, 0, cols, height));
    let progress = Arc::new(Progress::default());

    // Open the index, load sessions, resolve timezone, and prepare Frame 1 in parallel with
    // raw-mode setup and ratatui's inline cursor-position (`\x1b[6n`) terminal round-trip.
    let loader = {
        let (env, db, query, progress) = (
            env.clone(),
            db.to_owned(),
            query.to_owned(),
            progress.clone(),
        );
        thread::spawn(move || -> Result<App> {
            let tz_handle = thread::spawn(TimeZone::system);
            let conn = match index::open_read(&db)? {
                Some(conn) => conn,
                None => index::open(&db)?,
            };
            let sessions = search::load(&conn)?;
            let tz = tz_handle.join().unwrap_or_else(|_| TimeZone::system());
            let mut app = App::new(conn, sessions, &env, &query, progress, tz)?;
            app.prepare(&initial_layout)?;
            Ok(app)
        })
    };

    let raw = RawMode::enable()?;
    let mut term = InlineTerminal(Terminal::with_options(
        CrosstermBackend::new(io::stdout()),
        TerminalOptions {
            viewport: Viewport::Inline(height),
        },
    )?);

    let mut app = match loader.join() {
        Ok(res) => res?,
        Err(payload) => panic::resume_unwind(payload),
    };

    // Draw Frame 1 before spawning the refresh thread so opening never contends on SQLite WAL
    // setup or worker CPU before the picker appears on screen.
    app.started = Instant::now();
    term.autoresize()?;
    let area = term.get_frame().area();
    let layout = Layout::new(area);
    app.prepare(&layout)?;
    term.draw(|f| app.draw(f, &layout))?;

    let (tx, rx) = mpsc::channel();
    let refresher = {
        let (env, db, progress) = (env.clone(), db.to_owned(), progress.clone());
        thread::spawn(move || {
            if progress.is_cancelled() {
                let _ = tx.send(Update::Done(None));
                return;
            }
            let result = index::open(&db).and_then(|conn| {
                index::refresh_interactive(&conn, &db, &env, &progress, &mut || {
                    let _ = tx.send(Update::Committed);
                })
            });
            let _ = tx.send(Update::Done(result.err().map(|e| format!("{e:#}"))));
        })
    };

    let outcome = app.run(&mut term, &rx);
    // Cancel refresh before clearing the viewport so it winds down in parallel with teardown.
    progress.cancel();
    drop(term);
    drop(raw);
    let mut error = app.error.take();
    let still_indexing = app.indexing;
    // Close the UI's read connection before waiting so SQLite can checkpoint `-wal`/`-shm`
    // cleanly when the refresh thread drops its connection.
    drop(app);
    if still_indexing {
        let deadline = Instant::now() + SHUTDOWN_WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match rx.recv_timeout(left) {
                Ok(Update::Done(err)) => {
                    if error.is_none() {
                        error = err;
                    }
                    let _ = refresher.join();
                    break;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = refresher.join();
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Ok(Update::Committed) => {}
            }
        }
    } else {
        let _ = refresher.join();
    }
    if let Some(err) = error {
        eprintln!("trove: couldn't update the index: {err}");
    }
    outcome
}

/// Clears the inline viewport and restores cursor visibility on normal exit, early `?`, or unwind.
struct InlineTerminal(Terminal<CrosstermBackend<Stdout>>);

impl Deref for InlineTerminal {
    type Target = Terminal<CrosstermBackend<Stdout>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for InlineTerminal {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for InlineTerminal {
    fn drop(&mut self) {
        let start = self.0.get_frame().area().as_position();
        let _ = self.0.set_cursor_position(start);
        let _ = self.0.backend_mut().clear_region(ClearType::AfterCursor);
        let _ = self.0.show_cursor();
    }
}

/// While the picker draws, points stdout at the terminal if it's captured, as in
/// `$(trove --pick)`, and afterwards points it back so the pick is printed into the capture.
/// Drawing on /dev/tty alone isn't enough: crossterm sends its cursor position query to stdout.
struct DrawOnTerminal {
    #[cfg(unix)]
    captured: std::os::fd::OwnedFd,
}

impl DrawOnTerminal {
    fn start() -> io::Result<Option<DrawOnTerminal>> {
        if io::stdout().is_terminal() {
            return Ok(None);
        }
        DrawOnTerminal::redirect().map(Some)
    }

    #[cfg(unix)]
    fn redirect() -> io::Result<DrawOnTerminal> {
        use std::os::fd::AsFd;
        let tty = std::fs::OpenOptions::new().write(true).open("/dev/tty")?;
        let captured = io::stdout().as_fd().try_clone_to_owned()?;
        rustix::stdio::dup2_stdout(&tty)?;
        Ok(DrawOnTerminal { captured })
    }

    #[cfg(not(unix))]
    fn redirect() -> io::Result<DrawOnTerminal> {
        Err(io::Error::other(
            "capturing the picker's output only works on Unix",
        ))
    }
}

impl Drop for DrawOnTerminal {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::io::Write;
            let _ = io::stdout().flush();
            let _ = rustix::stdio::dup2_stdout(&self.captured);
        }
    }
}

struct RawMode;

impl RawMode {
    fn enable() -> io::Result<RawMode> {
        let default_hook = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            RawMode::restore();
            default_hook(info);
        }));
        terminal::enable_raw_mode()?;
        let raw = RawMode;
        // Bracketed paste, so a pasted newline arrives as text, not as Enter.
        execute!(
            io::stdout(),
            EnableBracketedPaste,
            SetCursorStyle::SteadyBar
        )?;
        Ok(raw)
    }

    fn restore() {
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            SetCursorStyle::DefaultUserShape,
            Show
        );
        let _ = terminal::disable_raw_mode();
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        RawMode::restore();
    }
}

struct Layout {
    query: Rect,
    rule: Rect,
    list: Rect,
    divider: Option<Rect>,
    preview: Option<Rect>,
}

impl Layout {
    fn new(area: Rect) -> Layout {
        let query = Rect {
            y: area.y + 1.min(area.height),
            height: u16::from(area.height > 1),
            ..area
        };
        let rule = Rect {
            y: area.y + 2.min(area.height),
            height: u16::from(area.height > 2),
            ..area
        };
        let body = Rect {
            y: area.y + 3.min(area.height),
            height: area.height.saturating_sub(3),
            ..area
        };
        if area.width >= SIDE_BY_SIDE {
            let list = (u32::from(body.width) * 55 / 100) as u16;
            Layout {
                query,
                rule,
                list: Rect {
                    width: list - 1,
                    ..body
                },
                divider: Some(Rect {
                    x: body.x + list,
                    width: 1,
                    ..body
                }),
                preview: Some(Rect {
                    x: body.x + list + 2,
                    width: body.width - list - 2,
                    ..body
                }),
            }
        } else if body.height >= 14 {
            let preview = (body.height / 2).clamp(6, 16);
            let list = body.height - preview - 1;
            Layout {
                query,
                rule,
                list: Rect {
                    height: list,
                    ..body
                },
                divider: Some(Rect {
                    y: body.y + list,
                    height: 1,
                    ..body
                }),
                preview: Some(Rect {
                    y: body.y + list + 1,
                    height: preview,
                    ..body
                }),
            }
        } else {
            Layout {
                query,
                rule,
                list: body,
                divider: None,
                preview: None,
            }
        }
    }

    fn per_page(&self) -> usize {
        ((self.list.height as usize + 1) / 3).max(1)
    }

    fn beside(&self) -> bool {
        self.divider.is_some_and(|d| d.width == 1)
    }
}

struct App {
    conn: Connection,
    home: String,
    here: PathBuf,
    now: i64,
    tz: TimeZone,
    sessions: Vec<Session>,
    hits: Vec<Hit>,
    text: String,
    query: Query,
    stale: bool,
    selected: usize,
    offset: usize,
    snippets: HashMap<i64, Option<Excerpt>>,
    previews: HashMap<i64, Vec<Excerpt>>,
    rendered_preview: Option<(PreviewKey, Vec<Line<'static>>)>,
    gone: HashMap<String, bool>,
    indexing: bool,
    started: Instant,
    progress_shown: bool,
    last_progress: Option<Instant>,
    progress: Arc<Progress>,
    error: Option<String>,
}

impl App {
    fn new(
        conn: Connection,
        sessions: Vec<Session>,
        env: &Env,
        text: &str,
        progress: Arc<Progress>,
        tz: TimeZone,
    ) -> Result<Self> {
        let mut app = App {
            conn,
            home: env.home_str().to_owned(),
            here: std::env::current_dir().unwrap_or_default(),
            now: now(),
            tz,
            sessions,
            hits: Vec::new(),
            text: one_line(text),
            query: Query::default(),
            stale: false,
            selected: 0,
            offset: 0,
            snippets: HashMap::new(),
            previews: HashMap::new(),
            rendered_preview: None,
            gone: HashMap::new(),
            indexing: true,
            started: Instant::now(),
            progress_shown: false,
            last_progress: None,
            progress,
            error: None,
        };
        app.search()?;
        Ok(app)
    }

    fn run(
        &mut self,
        term: &mut Terminal<CrosstermBackend<Stdout>>,
        rx: &Receiver<Update>,
    ) -> Result<Outcome> {
        let mut dirty = false;
        loop {
            if dirty {
                term.autoresize()?;
                let area = term.get_frame().area();
                let layout = Layout::new(area);
                self.prepare(&layout)?;
                if self.indexing && self.started.elapsed() > SHOW_PROGRESS_AFTER {
                    self.progress_shown = true;
                    self.last_progress = Some(Instant::now());
                }
                term.draw(|f| self.draw(f, &layout))?;
            }
            let (timeout, progress_tick) = if self.indexing {
                let tick = self.started.elapsed() > SHOW_PROGRESS_AFTER
                    && self
                        .last_progress
                        .is_none_or(|t| t.elapsed() >= PROGRESS_REDRAW);
                (INDEX_POLL, tick)
            } else {
                (Duration::from_secs(60), false)
            };
            dirty = progress_tick;
            if event::poll(timeout)? {
                loop {
                    match event::read()? {
                        Event::Key(key) if key.kind != KeyEventKind::Release => {
                            let page = Layout::new(term.get_frame().area()).per_page();
                            if let Some(outcome) = self.key(key, page)? {
                                return Ok(outcome);
                            }
                            dirty = true;
                        }
                        Event::Paste(text) => {
                            self.edit(|q| q.push_str(&one_line(&text)));
                            dirty = true;
                        }
                        Event::Resize(_, _) => dirty = true,
                        _ => {}
                    }
                    if !event::poll(Duration::ZERO)? {
                        break;
                    }
                }
            }
            if self.stale {
                self.search()?;
            }
            let mut reload = false;
            loop {
                match rx.try_recv() {
                    Ok(Update::Committed) => reload = true,
                    Ok(Update::Done(err)) => {
                        self.indexing = false;
                        self.error = err;
                        if self.progress_shown || self.sessions.is_empty() || self.error.is_some() {
                            dirty = true;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        if self.indexing {
                            self.indexing = false;
                            if self.progress_shown || self.sessions.is_empty() {
                                dirty = true;
                            }
                        }
                        break;
                    }
                }
            }
            if reload {
                self.reload()?;
                dirty = true;
            }
        }
    }

    fn key(&mut self, key: KeyEvent, page: usize) -> Result<Option<Outcome>> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let navigates = matches!(
            key.code,
            KeyCode::Enter | KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown
        ) || ctrl && matches!(key.code, KeyCode::Char('p' | 'n'));
        // Enter or arrows right after typing act on what was typed.
        if navigates && self.stale {
            self.search()?;
        }
        let page = page as isize;
        match key.code {
            KeyCode::Esc => return Ok(Some(Outcome::Quit)),
            KeyCode::Char('c') if ctrl => return Ok(Some(Outcome::Interrupted)),
            KeyCode::Enter => {
                if let Some(hit) = self.hits.get(self.selected) {
                    return Ok(Some(Outcome::Picked(self.sessions[hit.idx].clone())));
                }
            }
            KeyCode::Up => self.step(-1),
            KeyCode::Down => self.step(1),
            KeyCode::Char('p') if ctrl => self.step(-1),
            KeyCode::Char('n') if ctrl => self.step(1),
            KeyCode::PageUp => self.step(-page),
            KeyCode::PageDown => self.step(page),
            KeyCode::Backspace => self.edit(|q| {
                q.pop();
            }),
            KeyCode::Char('h') if ctrl => self.edit(|q| {
                q.pop();
            }),
            KeyCode::Char('u') if ctrl => self.edit(String::clear),
            KeyCode::Char('w') if ctrl => self.edit(drop_last_word),
            KeyCode::Char(c)
                if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) && !is_unsafe_char(c) =>
            {
                self.edit(|q| q.push(c))
            }
            _ => {}
        }
        Ok(None)
    }

    fn step(&mut self, by: isize) {
        let last = self.hits.len().saturating_sub(1) as isize;
        self.selected = (self.selected as isize + by).clamp(0, last) as usize;
    }

    fn edit(&mut self, f: impl FnOnce(&mut String)) {
        let before = self.text.clone();
        f(&mut self.text);
        self.stale |= self.text != before;
    }

    fn search(&mut self) -> Result<()> {
        self.stale = false;
        self.query = search::query(&self.conn, &self.text)?;
        self.hits = search::search(
            &self.conn,
            &self.sessions,
            &self.query,
            &self.here,
            self.now,
        )?;
        self.snippets.clear();
        self.previews.clear();
        self.rendered_preview = None;
        self.selected = 0;
        self.offset = 0;
        Ok(())
    }

    fn reload(&mut self) -> Result<()> {
        let keep = self
            .hits
            .get(self.selected)
            .map(|h| self.sessions[h.idx].id);
        let rel = self.selected.saturating_sub(self.offset);
        self.sessions = search::load(&self.conn)?;
        self.search()?;
        if let Some(id) = keep
            && let Some(pos) = self.hits.iter().position(|h| self.sessions[h.idx].id == id)
        {
            self.selected = pos;
            self.offset = pos.saturating_sub(rel);
        }
        Ok(())
    }

    fn prepare(&mut self, layout: &Layout) -> Result<()> {
        let page = layout.per_page();
        if self.selected < self.offset {
            self.offset = self.selected;
        }
        if self.selected >= self.offset + page {
            self.offset = self.selected + 1 - page;
        }
        for i in self.offset..(self.offset + page).min(self.hits.len()) {
            let hit = &self.hits[i];
            let s = &self.sessions[hit.idx];
            if !self.gone.contains_key(&s.cwd) {
                self.gone.insert(s.cwd.clone(), !Path::new(&s.cwd).is_dir());
            }
            if let Some(&row) = hit.rows.first()
                && !self.snippets.contains_key(&row)
            {
                let snippet = search::snippet(&self.conn, &self.query, row)?;
                self.snippets.insert(row, snippet);
            }
        }
        if let Some(area) = layout.preview
            && let Some(hit) = self.hits.get(self.selected)
        {
            let s = &self.sessions[hit.idx];
            let id = s.id;
            let key = PreviewKey {
                id,
                width: area.width as usize,
                height: area.height as usize,
                beside: layout.beside(),
            };
            if self
                .rendered_preview
                .as_ref()
                .is_none_or(|(k, _)| *k != key)
            {
                if !self.previews.contains_key(&id) {
                    if self.previews.len() >= PREVIEW_CACHE {
                        self.previews.clear();
                    }
                    let excerpts = search::preview(&self.conn, &self.query, id, &hit.rows)?;
                    self.previews.insert(id, excerpts);
                }
                let excerpts = &self.previews[&id];
                let lines =
                    self.preview_lines(s, excerpts, &hit.rows, key.width, key.height, key.beside);
                self.rendered_preview = Some((key, lines));
            }
        } else {
            self.rendered_preview = None;
        }
        Ok(())
    }

    fn draw(&self, f: &mut Frame, layout: &Layout) {
        let status = self.status();
        let width = layout.query.width as usize;
        let max_input = width.saturating_sub(2 + status.width() + 2);
        let (text, style, cursor_offset) = if self.text.is_empty() {
            (text::cut_str("Search chats", max_input), dim(), 0)
        } else {
            let shown = tail_fit(&self.text, max_input);
            let w = shown.width();
            (shown, Style::new(), w)
        };
        let pad = width.saturating_sub(2 + text.width() + status.width() + 1);
        let query = Line::from(vec![
            Span::raw("  "),
            Span::styled(text, style),
            Span::raw(" ".repeat(pad)),
            Span::styled(status, dim()),
        ]);
        f.render_widget(Paragraph::new(query), layout.query);
        let rule = format!(" {}", "─".repeat(width.saturating_sub(1)));
        f.render_widget(Paragraph::new(Line::styled(rule, dim())), layout.rule);

        let list = layout.list;
        let mut lines = Vec::new();
        if self.hits.is_empty() {
            lines.push(Line::styled(format!("  {}", self.empty_message()), dim()));
        }
        let shown = self
            .hits
            .iter()
            .enumerate()
            .skip(self.offset)
            .take(layout.per_page());
        for (n, (i, hit)) in shown.enumerate() {
            if n > 0 {
                lines.push(Line::raw(""));
            }
            lines.extend(self.row(hit, i == self.selected, list.width as usize));
        }
        f.render_widget(Paragraph::new(lines), list);

        if let Some(divider) = layout.divider {
            f.render_widget(
                Paragraph::new(divider_lines(divider, layout.beside())),
                divider,
            );
        }
        if let Some(area) = layout.preview
            && let Some((_, lines)) = &self.rendered_preview
        {
            f.render_widget(Paragraph::new(lines.clone()), area);
        }

        if layout.query.height > 0 && layout.query.width > 0 {
            let x = (2 + cursor_offset).min(width.saturating_sub(1)) as u16;
            f.set_cursor_position(Position::new(layout.query.x + x, layout.query.y));
        }
    }

    fn model(&self, s: &Session) -> Option<String> {
        (!s.model.is_empty()).then(|| text::cut_str(&printable(&s.agent.model_label(&s.model)), 14))
    }

    fn row(&self, hit: &Hit, selected: bool, width: usize) -> [Line<'static>; 2] {
        let s = &self.sessions[hit.idx];
        let bar = || {
            if selected {
                Span::styled("▌ ", accent())
            } else {
                Span::raw("  ")
            }
        };

        // The agent (the harness), then the model it ran.
        let agent = s.agent.name();
        let model = if width >= 60 { self.model(s) } else { None };
        let mut details: Vec<String> = model.into_iter().collect();
        if s.messages > 0 {
            details.push(format!(
                "{} msg{}",
                s.messages,
                if s.messages == 1 { "" } else { "s" }
            ));
        }
        details.extend([
            day(s.started, self.now, &self.tz),
            age(self.now.saturating_sub(s.updated)),
        ]);
        details.retain(|d| !d.is_empty());
        let details = format!(" · {}", details.join(" · "));
        let right = agent.width() + details.width();
        let title_width = width.saturating_sub(2 + 2 + right).max(8);
        let mut title_style = Style::new();
        if selected {
            title_style = title_style.add_modifier(Modifier::BOLD);
        }
        if s.archived {
            title_style = title_style.add_modifier(Modifier::DIM);
        }
        let title = text::cut(&text::marked(&s.title, self.query.folded()), title_width);
        let pad = width.saturating_sub(2 + text::width(&title) + right);
        let mut first = vec![bar()];
        first.extend(text::spans(&title, title_style));
        first.push(Span::raw(" ".repeat(pad)));
        first.push(Span::styled(agent, agent_style(s.agent)));
        first.push(Span::styled(details, dim()));

        let gone = self.gone.get(&s.cwd).copied().unwrap_or(false);
        let folder = text::cut_str(
            &printable(&folder_name(&s.cwd, &self.home)),
            (width / 4).max(12),
        );
        let folder_style = if gone {
            Style::new().fg(Color::Red).add_modifier(Modifier::DIM)
        } else {
            dim()
        };
        let excerpt = hit
            .rows
            .first()
            .and_then(|row| self.snippets.get(row))
            .and_then(Option::as_ref)
            .map_or(s.last_prompt.as_str(), |e| e.text.as_str());
        let budget = width.saturating_sub(2 + folder.width() + 2);
        let mut second = vec![bar(), Span::styled(folder, folder_style), Span::raw("  ")];
        let excerpt = text::cut(&text::marked(excerpt, self.query.folded()), budget);
        second.extend(text::spans(&excerpt, dim()));
        [Line::from(first), Line::from(second)]
    }

    fn status(&self) -> String {
        if self.error.is_some() {
            return "index error".into();
        }
        if self.indexing && self.started.elapsed() > SHOW_PROGRESS_AFTER {
            let done = self.progress.done.load(Ordering::Relaxed);
            let total = self.progress.total.load(Ordering::Relaxed);
            return (done * 100)
                .checked_div(total)
                .map_or("indexing".into(), |pct| format!("indexing {pct}%"));
        }
        let total = self.sessions.len();
        if self.text.trim().is_empty() {
            format!(
                "{} chat{}",
                thousands(total),
                if total == 1 { "" } else { "s" }
            )
        } else {
            format!("{} of {}", thousands(self.hits.len()), thousands(total))
        }
    }

    fn empty_message(&self) -> String {
        match (self.sessions.is_empty(), self.indexing) {
            (true, true) => "Looking for chats…".into(),
            (true, false) => {
                let names: Vec<&str> = AGENTS.iter().map(|a| a.name()).collect();
                format!("No chats found ({}).", names.join(", "))
            }
            (false, _) => "No matches.".into(),
        }
    }
}

fn drop_last_word(q: &mut String) {
    q.truncate(q.trim_end().len());
    let keep = q
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8());
    q.truncate(keep);
}

/// Shows the end of `s` within `width` columns, prefixed with `…` when it overflows.
fn tail_fit(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if s.width() <= width {
        return s.to_owned();
    }
    let mut used = 1; // leading ellipsis
    let mut start = s.len();
    for (i, c) in s.char_indices().rev() {
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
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
    format!("…{}", &s[start..])
}

fn divider_lines(area: Rect, beside: bool) -> Vec<Line<'static>> {
    if beside {
        vec![Line::styled("│", dim()); area.height as usize]
    } else {
        vec![Line::styled("─".repeat(area.width as usize), dim())]
    }
}

fn folder_name(cwd: &str, home: &str) -> String {
    let trimmed = cwd.trim_end_matches(['/', '\\']);
    let trimmed_home = home.trim_end_matches(['/', '\\']);
    if !trimmed_home.is_empty() && trimmed == trimmed_home {
        return "~".into();
    }
    match cwd.rsplit(['/', '\\']).find(|p| !p.is_empty()) {
        Some(name) => name.to_owned(),
        None => cwd.to_owned(),
    }
}

fn accent() -> Style {
    Style::new().fg(Color::Indexed(173))
}

fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

fn agent_style(agent: &dyn Agent) -> Style {
    Style::new().fg(Color::Indexed(agent.color()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names() {
        assert_eq!(folder_name("/home/a/code/shop", "/home/a"), "shop");
        assert_eq!(folder_name("/home/a/code/shop/", "/home/a"), "shop");
        assert_eq!(folder_name("/home/a", "/home/a"), "~");
        assert_eq!(folder_name("/home/a/", "/home/a"), "~");
        assert_eq!(folder_name("/", "/home/a"), "/");
        assert_eq!(folder_name("", ""), "");
        assert_eq!(folder_name(r"C:\Users\a\shop", r"C:\Users\a"), "shop");
        assert_eq!(folder_name(r"C:\Users\a", r"C:\Users\a"), "~");
    }

    #[test]
    fn ctrl_w_handles_unicode_whitespace() {
        let mut s = "hello\u{00a0}world".to_owned();
        drop_last_word(&mut s);
        assert_eq!(s, "hello\u{00a0}");
        drop_last_word(&mut s);
        assert_eq!(s, "");
        let mut cjk = "alpha\u{3000}beta".to_owned();
        drop_last_word(&mut cjk);
        assert_eq!(cjk, "alpha\u{3000}");
    }

    #[test]
    fn tail_fit_scrolls_long_queries() {
        assert_eq!(tail_fit("short", 10), "short");
        assert_eq!(tail_fit("abcdefghij", 6), "…fghij");
        assert_eq!(tail_fit("日本語テスト", 7), "…テスト");
        assert_eq!(tail_fit("abce\u{0301}fg", 3), "…fg");
        assert_eq!(tail_fit("abce\u{0301}fg", 4), "…e\u{0301}fg");
    }

    #[test]
    fn wide_terminal_layout_does_not_overflow() {
        let layout = Layout::new(Rect::new(0, 0, 2000, 40));
        assert!(layout.list.width > 1000);
        assert!(layout.preview.unwrap().width > 800);
    }
}
