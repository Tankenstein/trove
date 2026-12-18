use std::collections::HashMap;
use std::io::{self, IsTerminal, Stdout, Write as _};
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
use crate::resume;
use crate::search::{self, BasePath, Excerpt, Hit, Query, Session};
use crate::shell::Quoting;
use crate::text;

mod preview;

const HEIGHT_PERCENT: u32 = 70;
const MIN_HEIGHT: u16 = 16;
const SIDE_BY_SIDE: u16 = 130;
const SHOW_PROGRESS_AFTER: Duration = Duration::from_millis(300);
const PROGRESS_REDRAW: Duration = Duration::from_millis(100);
const INDEX_POLL: Duration = Duration::from_millis(2);
const SHUTDOWN_WAIT: Duration = Duration::from_millis(25);
const COPIED_FOR: Duration = Duration::from_millis(1500);
const PREVIEW_CACHE: usize = 64;
const TRANSCRIPT_CACHE: usize = 16;
const MAX_MODEL_LIST_WIDTH: usize = 22;
const MIN_MODEL_LIST_WIDTH: usize = 10;
const PREVIEW_SCROLL_STEP: isize = 3;
const PREVIEW_PAGE_STEP: isize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
struct PreviewKey {
    id: i64,
    width: usize,
    height: usize,
    beside: bool,
    expanded: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviewMode {
    Summary,
    /// Just entered expanded transcript view via a downward scroll delta; `prepare` anchors to
    /// the best search match (if any) or starts scrolled by `delta`.
    Entering(isize),
    /// Active expanded transcript view at the given line offset.
    Expanded(usize),
}

struct RenderedPreview {
    key: PreviewKey,
    header: Vec<Line<'static>>,
    body: Vec<Line<'static>>,
    first_match_line: Option<usize>,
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
    beside: bool,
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
        let inner_width = if body.width > 1 {
            body.width - 1
        } else {
            body.width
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
                    width: body.width.saturating_sub(list + 3).max(1),
                    ..body
                }),
                beside: true,
            }
        } else if body.height >= 14 {
            let preview = (body.height / 2).clamp(6, 16);
            let list = body.height - preview - 1;
            Layout {
                query,
                rule,
                list: Rect {
                    height: list,
                    width: inner_width,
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
                    width: inner_width,
                    ..body
                }),
                beside: false,
            }
        } else {
            Layout {
                query,
                rule,
                list: Rect {
                    width: inner_width,
                    ..body
                },
                divider: None,
                preview: None,
                beside: false,
            }
        }
    }

    fn per_page(&self) -> usize {
        ((self.list.height as usize + 1) / 3).max(1)
    }

    fn beside(&self) -> bool {
        self.beside
    }
}

struct App {
    conn: Connection,
    home: String,
    here: PathBuf,
    here_scope: BasePath,
    here_name: String,
    here_only: bool,
    quoting: Quoting,
    now: i64,
    tz: TimeZone,
    sessions: Vec<Session>,
    hits: Vec<Hit>,
    text: String,
    cursor: usize,
    query: Query,
    stale: bool,
    selected: usize,
    offset: usize,
    snippets: HashMap<i64, Option<Excerpt>>,
    previews: HashMap<i64, Vec<Excerpt>>,
    transcripts: HashMap<i64, Vec<Excerpt>>,
    rendered_preview: Option<RenderedPreview>,
    preview_mode: PreviewMode,
    pending_preview_delta: isize,
    copied_until: Option<Instant>,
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
        let home = env.home_str().to_owned();
        let here = std::env::current_dir().unwrap_or_default();
        let here_scope = BasePath::new(&here);
        let here_name = printable(&folder_name(&here.to_string_lossy(), &home));
        let text = one_line(text);
        let cursor = text.len();
        let mut app = App {
            conn,
            home,
            here,
            here_scope,
            here_name,
            here_only: false,
            quoting: Quoting::of(env),
            now: now(),
            tz,
            sessions,
            hits: Vec::new(),
            text,
            cursor,
            query: Query::default(),
            stale: false,
            selected: 0,
            offset: 0,
            snippets: HashMap::new(),
            previews: HashMap::new(),
            transcripts: HashMap::new(),
            rendered_preview: None,
            preview_mode: PreviewMode::Summary,
            pending_preview_delta: 0,
            copied_until: None,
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
            let (mut timeout, progress_tick) = if self.indexing {
                let tick = self.started.elapsed() > SHOW_PROGRESS_AFTER
                    && self
                        .last_progress
                        .is_none_or(|t| t.elapsed() >= PROGRESS_REDRAW);
                (INDEX_POLL, tick)
            } else {
                (Duration::from_secs(60), false)
            };
            let mut copied_expired = false;
            if let Some(until) = self.copied_until {
                let now = Instant::now();
                if now >= until {
                    self.copied_until = None;
                    copied_expired = true;
                    timeout = Duration::ZERO;
                } else {
                    timeout = timeout.min((until - now).max(Duration::from_millis(1)));
                }
            }
            dirty = progress_tick || copied_expired;
            if event::poll(timeout)? {
                loop {
                    match event::read()? {
                        Event::Key(key) if key.kind != KeyEventKind::Release => {
                            let layout = Layout::new(term.get_frame().area());
                            if let Some(outcome) =
                                self.key(key, layout.per_page(), layout.preview.is_some())?
                            {
                                return Ok(outcome);
                            }
                            dirty = true;
                        }
                        Event::Paste(text) => {
                            let clean = one_line(&text);
                            self.edit(|q, c| {
                                q.insert_str(*c, &clean);
                                *c += clean.len();
                            });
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
            if let Some(until) = self.copied_until
                && Instant::now() >= until
            {
                self.copied_until = None;
                dirty = true;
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

    fn key(&mut self, key: KeyEvent, page: usize, has_preview: bool) -> Result<Option<Outcome>> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let navigates = matches!(
            key.code,
            KeyCode::Enter | KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown
        ) || ctrl && matches!(key.code, KeyCode::Char('p' | 'n' | 'j' | 'k' | 'y'));
        // Enter, navigation, or actions right after typing act on what was typed.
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
            KeyCode::Tab if !ctrl && !alt => {
                if !self.here.as_os_str().is_empty() {
                    self.here_only = !self.here_only;
                    self.search()?;
                }
            }
            KeyCode::Char('y') if ctrl => self.copy_selected()?,
            // Preview scrolling (Shift or Alt + Up/Down/PageUp/PageDown).
            KeyCode::Up if alt || shift => self.scroll_preview(-PREVIEW_SCROLL_STEP, has_preview),
            KeyCode::Down if alt || shift => self.scroll_preview(PREVIEW_SCROLL_STEP, has_preview),
            KeyCode::PageUp if alt || shift => {
                self.scroll_preview(-PREVIEW_PAGE_STEP, has_preview);
            }
            KeyCode::PageDown if alt || shift => {
                self.scroll_preview(PREVIEW_PAGE_STEP, has_preview);
            }
            // List navigation.
            KeyCode::Up => self.step(-1),
            KeyCode::Down => self.step(1),
            KeyCode::Char('p' | 'k') if ctrl => self.step(-1),
            KeyCode::Char('n' | 'j') if ctrl => self.step(1),
            KeyCode::PageUp => self.step(-page),
            KeyCode::PageDown => self.step(page),
            // Cursor movement.
            KeyCode::Left if alt || ctrl => self.cursor = prev_word(&self.text, self.cursor),
            KeyCode::Right if alt || ctrl => self.cursor = next_word(&self.text, self.cursor),
            KeyCode::Char('b') if alt => self.cursor = prev_word(&self.text, self.cursor),
            KeyCode::Char('f') if alt => self.cursor = next_word(&self.text, self.cursor),
            KeyCode::Left => self.cursor = prev_char(&self.text, self.cursor),
            KeyCode::Right => self.cursor = next_char(&self.text, self.cursor),
            KeyCode::Char('b') if ctrl => self.cursor = prev_char(&self.text, self.cursor),
            KeyCode::Char('f') if ctrl => self.cursor = next_char(&self.text, self.cursor),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.text.len(),
            // Text editing.
            KeyCode::Backspace if alt => self.edit(drop_word_before),
            KeyCode::Backspace => self.edit(delete_before),
            KeyCode::Char('h') if ctrl => self.edit(delete_before),
            KeyCode::Delete => self.edit(delete_at),
            KeyCode::Char('d') if ctrl => self.edit(delete_at),
            KeyCode::Char('u') if ctrl => self.edit(delete_to_start),
            KeyCode::Char('w') if ctrl => self.edit(drop_word_before),
            KeyCode::Char(c) if !ctrl && !alt && !is_unsafe_char(c) => self.edit(|q, cur| {
                q.insert(*cur, c);
                *cur += c.len_utf8();
            }),
            _ => {}
        }
        Ok(None)
    }

    fn step(&mut self, by: isize) {
        let last = self.hits.len().saturating_sub(1) as isize;
        let next = (self.selected as isize + by).clamp(0, last) as usize;
        if next != self.selected {
            self.selected = next;
            self.preview_mode = PreviewMode::Summary;
            self.pending_preview_delta = 0;
        }
    }

    fn scroll_preview(&mut self, delta: isize, has_preview: bool) {
        if !has_preview || self.hits.is_empty() {
            return;
        }
        match self.preview_mode {
            PreviewMode::Summary => {
                if delta > 0 {
                    self.preview_mode = PreviewMode::Entering(delta);
                    self.pending_preview_delta = 0;
                }
            }
            PreviewMode::Entering(queued) => {
                let next = queued.saturating_add(delta);
                if next <= 0 {
                    self.preview_mode = PreviewMode::Summary;
                } else {
                    self.preview_mode = PreviewMode::Entering(next);
                }
            }
            PreviewMode::Expanded(0) if delta < 0 && self.pending_preview_delta <= 0 => {
                // Scrolling up past the top returns to the compact summary view.
                self.preview_mode = PreviewMode::Summary;
                self.pending_preview_delta = 0;
            }
            PreviewMode::Expanded(_) => {
                self.pending_preview_delta = self.pending_preview_delta.saturating_add(delta);
            }
        }
    }

    fn copy_selected(&mut self) -> Result<()> {
        let Some(hit) = self.hits.get(self.selected) else {
            return Ok(());
        };
        let cmd = printable(&resume::command(&self.sessions[hit.idx], self.quoting));
        let osc52 = format!("\x1b]52;c;{}\x1b\\", base64_encode(cmd.as_bytes()));
        let mut out = io::stdout().lock();
        out.write_all(osc52.as_bytes())?;
        out.flush()?;
        self.copied_until = Some(Instant::now() + COPIED_FOR);
        Ok(())
    }

    fn edit(&mut self, f: impl FnOnce(&mut String, &mut usize)) {
        let before = self.text.clone();
        f(&mut self.text, &mut self.cursor);
        self.cursor = self.cursor.min(self.text.len());
        self.stale |= self.text != before;
    }

    fn search(&mut self) -> Result<()> {
        self.stale = false;
        self.copied_until = None;
        self.query = search::query(&self.conn, &self.text)?;
        self.hits = search::search(
            &self.conn,
            &self.sessions,
            &self.query,
            &self.here,
            self.now,
        )?;
        if self.here_only {
            self.hits
                .retain(|h| self.here_scope.contains(&self.sessions[h.idx].cwd));
        }
        self.snippets.clear();
        self.previews.clear();
        self.rendered_preview = None;
        self.preview_mode = PreviewMode::Summary;
        self.pending_preview_delta = 0;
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
        let mode = self.preview_mode;
        let pending_delta = self.pending_preview_delta;
        let copied_until = self.copied_until;
        self.sessions = search::load(&self.conn)?;
        self.transcripts.clear();
        self.search()?;
        self.copied_until = copied_until;
        if let Some(id) = keep
            && let Some(pos) = self.hits.iter().position(|h| self.sessions[h.idx].id == id)
        {
            self.selected = pos;
            self.offset = pos.saturating_sub(rel);
            self.preview_mode = mode;
            self.pending_preview_delta = pending_delta;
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
            if !s.cwd.is_empty() && !self.gone.contains_key(&s.cwd) {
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
            let expanded = !matches!(self.preview_mode, PreviewMode::Summary);
            let key = PreviewKey {
                id,
                width: area.width as usize,
                height: if expanded { 0 } else { area.height as usize },
                beside: layout.beside(),
                expanded,
            };
            let need_render = self.rendered_preview.as_ref().is_none_or(|p| p.key != key);
            if need_render {
                if expanded {
                    if !self.transcripts.contains_key(&id) {
                        if self.transcripts.len() >= TRANSCRIPT_CACHE {
                            self.transcripts.clear();
                        }
                        let transcript = search::transcript(&self.conn, id)?;
                        self.transcripts.insert(id, transcript);
                    }
                    let transcript = &self.transcripts[&id];
                    let rendered = self.render_preview_expanded(s, transcript, &hit.rows, key);
                    self.rendered_preview = Some(rendered);
                } else {
                    if !self.previews.contains_key(&id) {
                        if self.previews.len() >= PREVIEW_CACHE {
                            self.previews.clear();
                        }
                        let excerpts = search::preview(&self.conn, &self.query, id, &hit.rows)?;
                        self.previews.insert(id, excerpts);
                    }
                    let excerpts = &self.previews[&id];
                    let rendered = self.render_preview_summary(s, excerpts, &hit.rows, key);
                    self.rendered_preview = Some(rendered);
                }
            }
            if let Some(rendered) = &self.rendered_preview {
                let body_height = (area.height as usize).saturating_sub(rendered.header.len());
                let max_scroll = rendered.body.len().saturating_sub(body_height);
                match self.preview_mode {
                    PreviewMode::Summary => {}
                    PreviewMode::Entering(delta) => {
                        let initial = match rendered.first_match_line {
                            Some(line) => line.saturating_sub(2).min(max_scroll),
                            None => delta.clamp(0, max_scroll as isize) as usize,
                        };
                        self.preview_mode = PreviewMode::Expanded(initial);
                        self.pending_preview_delta = 0;
                    }
                    PreviewMode::Expanded(scroll) => {
                        let next = if self.pending_preview_delta != 0 {
                            let v = (scroll as isize + self.pending_preview_delta)
                                .clamp(0, max_scroll as isize)
                                as usize;
                            self.pending_preview_delta = 0;
                            v
                        } else {
                            scroll.min(max_scroll)
                        };
                        self.preview_mode = PreviewMode::Expanded(next);
                    }
                }
            }
        } else {
            self.rendered_preview = None;
            self.preview_mode = PreviewMode::Summary;
            self.pending_preview_delta = 0;
        }
        Ok(())
    }

    fn draw(&self, f: &mut Frame, layout: &Layout) {
        let width = layout.query.width as usize;
        let status = self.status(width);
        let max_input = width.saturating_sub(2 + status.width() + 2);
        let (text, style, cursor_offset) = if self.text.is_empty() {
            (text::cut_str("Search chats", max_input), dim(), 0)
        } else {
            let (shown, offset) = window_fit(&self.text, self.cursor, max_input);
            (shown, Style::new(), offset)
        };
        let pad = width.saturating_sub(2 + text.width() + status.width() + 1);
        let query = Line::from(vec![
            Span::raw("  "),
            Span::styled(text, style),
            Span::raw(" ".repeat(pad)),
            Span::styled(status, dim()),
        ]);
        f.render_widget(Paragraph::new(query), layout.query);
        let rule = format!(" {}", "─".repeat(width.saturating_sub(2)));
        f.render_widget(Paragraph::new(Line::styled(rule, dim())), layout.rule);

        let list = layout.list;
        let has_preview = layout.preview.is_some();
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
            lines.extend(self.row(hit, i == self.selected, list.width as usize, has_preview));
        }
        f.render_widget(Paragraph::new(lines), list);

        if let Some(divider) = layout.divider {
            f.render_widget(
                Paragraph::new(divider_lines(divider, layout.beside())),
                divider,
            );
        }
        if let Some(area) = layout.preview
            && let Some(rendered) = &self.rendered_preview
        {
            let body_height = (area.height as usize).saturating_sub(rendered.header.len());
            let scroll = match self.preview_mode {
                PreviewMode::Expanded(s) => s,
                PreviewMode::Summary | PreviewMode::Entering(_) => 0,
            };
            let mut preview_lines = Vec::with_capacity(area.height as usize);
            preview_lines.extend(rendered.header.iter().cloned());
            if body_height > 0 {
                let start = scroll.min(rendered.body.len());
                let end = (start + body_height).min(rendered.body.len());
                preview_lines.extend(rendered.body[start..end].iter().cloned());
            }
            f.render_widget(Paragraph::new(preview_lines), area);
        }

        if layout.query.height > 0 && layout.query.width > 0 {
            let x = (2 + cursor_offset).min(width.saturating_sub(1)) as u16;
            f.set_cursor_position(Position::new(layout.query.x + x, layout.query.y));
        }
    }

    fn model_label(&self, s: &Session) -> Option<String> {
        let label = printable(&s.agent.model_label(&s.model));
        (!label.is_empty()).then_some(label)
    }

    fn row(
        &self,
        hit: &Hit,
        selected: bool,
        width: usize,
        has_preview: bool,
    ) -> [Line<'static>; 2] {
        let s = &self.sessions[hit.idx];
        let bar = || {
            if selected {
                Span::styled("▌ ", accent())
            } else {
                Span::raw("  ")
            }
        };

        let agent = s.agent.name();
        let model_full = self.model_label(s);
        let msgs = (s.messages > 0).then(|| {
            format!(
                "{} msg{}",
                s.messages,
                if s.messages == 1 { "" } else { "s" }
            )
        });
        let started_day = day(s.started, self.now, &self.tz);
        let started_day = (!started_day.is_empty()).then_some(started_day);
        let show_archived = !has_preview && s.archived;
        let updated_age = age(self.now.saturating_sub(s.updated));

        let min_title = (width * 3 / 10).clamp(8, 28);
        let right_budget = width.saturating_sub(2 + min_title + 2);
        let fit = fit_row_meta(
            agent.width(),
            model_full.as_deref().map(UnicodeWidthStr::width),
            msgs.as_deref().map(UnicodeWidthStr::width),
            started_day.as_deref().map(UnicodeWidthStr::width),
            show_archived,
            updated_age.width(),
            right_budget,
        );

        let model_chars = fit.model_width.and_then(|cap| {
            model_full
                .as_deref()
                .map(|m| text::cut_clean(&text::marked(m, self.query.folded()), cap))
        });

        let mut tail_parts: Vec<&str> = Vec::with_capacity(4);
        if fit.show_msgs
            && let Some(m) = msgs.as_deref()
        {
            tail_parts.push(m);
        }
        if fit.show_day
            && let Some(d) = started_day.as_deref()
        {
            tail_parts.push(d);
        }
        if fit.show_archived {
            tail_parts.push("archived");
        }
        tail_parts.push(&updated_age);
        let tail = format!(" · {}", tail_parts.join(" · "));

        let agent_chars = text::marked(agent, self.query.folded());
        let right = text::width(&agent_chars)
            + model_chars.as_ref().map_or(0, |m| 3 + text::width(m))
            + tail.width();

        let gap = if width >= 2 + 8 + 2 + right { 2 } else { 1 };
        let title_width = width.saturating_sub(2 + gap + right);
        let mut title_style = Style::new();
        if selected {
            title_style = title_style.add_modifier(Modifier::BOLD);
        }
        if s.archived {
            title_style = title_style.add_modifier(Modifier::DIM);
        }
        let mut first = vec![bar()];
        if title_width > 0 {
            let title = text::cut_clean(&text::marked(&s.title, self.query.folded()), title_width);
            let pad = width.saturating_sub(2 + text::width(&title) + right);
            first.extend(text::spans(&title, title_style));
            first.push(Span::raw(" ".repeat(pad)));
            first.extend(text::spans(&agent_chars, agent_style(s.agent)));
            if let Some(m) = &model_chars {
                first.push(Span::styled(" · ", dim()));
                first.extend(text::spans(m, dim()));
            }
            first.push(Span::styled(tail, dim()));
        } else {
            let title = text::cut_clean(
                &text::marked(&s.title, self.query.folded()),
                width.saturating_sub(2),
            );
            first.extend(text::spans(&title, title_style));
        }

        let gone = !s.cwd.is_empty() && self.gone.get(&s.cwd).copied().unwrap_or(false);
        let folder_raw = printable(&folder_name(&s.cwd, &self.home));
        let folder_cap = (width / 4).max(12).min(width.saturating_sub(2));
        let folder = text::cut_clean(&text::marked(&folder_raw, self.query.folded()), folder_cap);
        let folder_style = if gone {
            Style::new().fg(Color::Red).add_modifier(Modifier::DIM)
        } else if self.here_scope.contains(&s.cwd) {
            Style::new()
        } else {
            dim()
        };
        let snippet = hit
            .rows
            .first()
            .and_then(|row| self.snippets.get(row))
            .and_then(Option::as_ref)
            .map(|e| e.text.as_str());
        let excerpt = match snippet {
            Some(text) => Some(text),
            None if !s.last_prompt.is_empty() && one_line(&s.title) != one_line(&s.last_prompt) => {
                Some(s.last_prompt.as_str())
            }
            None => None,
        };
        let mut second = vec![bar()];
        second.extend(text::spans(&folder, folder_style));
        if let Some(excerpt) = excerpt {
            let budget = width.saturating_sub(2 + text::width(&folder) + 2);
            if budget > 0 {
                second.push(Span::raw("  "));
                let excerpt = text::cut(&text::marked(excerpt, self.query.folded()), budget);
                second.extend(text::spans(&excerpt, dim()));
            }
        }
        [Line::from(first), Line::from(second)]
    }

    fn status(&self, bar_width: usize) -> String {
        if self.error.is_some() {
            return "index error".into();
        }
        if self
            .copied_until
            .is_some_and(|until| Instant::now() < until)
        {
            return "copied".into();
        }
        if self.indexing && self.started.elapsed() > SHOW_PROGRESS_AFTER {
            let done = self.progress.done.load(Ordering::Relaxed);
            let total = self.progress.total.load(Ordering::Relaxed);
            return (done * 100)
                .checked_div(total)
                .map_or("indexing".into(), |pct| format!("indexing {pct}%"));
        }
        let total = if self.here_only {
            self.sessions
                .iter()
                .filter(|s| self.here_scope.contains(&s.cwd))
                .count()
        } else {
            self.sessions.len()
        };
        let count = if self.text.trim().is_empty() {
            if self.selected > 0 && !self.hits.is_empty() {
                format!(
                    "{} / {}",
                    thousands(self.selected + 1),
                    thousands(self.hits.len())
                )
            } else {
                format!(
                    "{} chat{}",
                    thousands(total),
                    if total == 1 { "" } else { "s" }
                )
            }
        } else if self.selected > 0 && !self.hits.is_empty() {
            format!(
                "{} / {} of {}",
                thousands(self.selected + 1),
                thousands(self.hits.len()),
                thousands(total)
            )
        } else {
            format!("{} of {}", thousands(self.hits.len()), thousands(total))
        };
        if self.here_only && !self.here_name.is_empty() {
            let max_name = bar_width.saturating_sub(count.width() + 24).min(24);
            if max_name >= 4 {
                format!("in {} · {count}", text::cut_str(&self.here_name, max_name))
            } else {
                count
            }
        } else {
            count
        }
    }

    fn empty_message(&self) -> String {
        match (self.sessions.is_empty(), self.indexing) {
            (true, true) => "Looking for chats…".into(),
            (true, false) => {
                let names: Vec<&str> = AGENTS.iter().map(|a| a.name()).collect();
                format!("No chats found ({}).", names.join(", "))
            }
            (false, _) if self.here_only && !self.here_name.is_empty() => {
                if self.text.trim().is_empty() {
                    format!("No chats in {}.", self.here_name)
                } else {
                    format!("No matches in {}.", self.here_name)
                }
            }
            (false, _) => "No matches.".into(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RowMetaFit {
    model_width: Option<usize>,
    show_msgs: bool,
    show_day: bool,
    show_archived: bool,
}

fn fit_row_meta(
    agent_w: usize,
    model_w: Option<usize>,
    msgs_w: Option<usize>,
    day_w: Option<usize>,
    archived: bool,
    age_w: usize,
    budget: usize,
) -> RowMetaFit {
    let base = agent_w + 3 + age_w;
    let m_cap = model_w.map(|w| w.min(MAX_MODEL_LIST_WIDTH));
    let total = |mw: Option<usize>, msgs: bool, day: bool, arch: bool| -> usize {
        base + mw.map_or(0, |w| 3 + w)
            + if msgs { msgs_w.map_or(0, |w| 3 + w) } else { 0 }
            + if day { day_w.map_or(0, |w| 3 + w) } else { 0 }
            + if arch { 3 + "archived".len() } else { 0 }
    };

    // Keep everything when it fits, then degrade lowest-priority fields first.
    let candidates = [
        (m_cap, msgs_w.is_some(), day_w.is_some(), archived),
        (m_cap, msgs_w.is_some(), false, archived),
        (m_cap, false, false, archived),
    ];
    for (mw, show_msgs, show_day, show_archived) in candidates {
        if total(mw, show_msgs, show_day, show_archived) <= budget {
            return RowMetaFit {
                model_width: mw,
                show_msgs,
                show_day,
                show_archived,
            };
        }
    }
    if let Some(mw) = m_cap {
        let min_model = MIN_MODEL_LIST_WIDTH.min(mw);
        let arch_w = if archived { 3 + "archived".len() } else { 0 };
        let avail = budget.saturating_sub(base + arch_w + 3);
        if avail >= min_model {
            return RowMetaFit {
                model_width: Some(mw.min(avail)),
                show_msgs: false,
                show_day: false,
                show_archived: archived,
            };
        }
        let avail_no_arch = budget.saturating_sub(base + 3);
        if avail_no_arch >= min_model {
            return RowMetaFit {
                model_width: Some(mw.min(avail_no_arch)),
                show_msgs: false,
                show_day: false,
                show_archived: false,
            };
        }
    }
    let show_archived = archived && total(None, false, false, true) <= budget;
    RowMetaFit {
        model_width: None,
        show_msgs: false,
        show_day: false,
        show_archived,
    }
}

fn prev_char(s: &str, cursor: usize) -> usize {
    s[..cursor].char_indices().next_back().map_or(0, |(i, _)| i)
}

fn next_char(s: &str, cursor: usize) -> usize {
    s[cursor..]
        .chars()
        .next()
        .map_or(s.len(), |c| cursor + c.len_utf8())
}

fn prev_word(s: &str, cursor: usize) -> usize {
    let before = s[..cursor].trim_end();
    before
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8())
}

fn next_word(s: &str, cursor: usize) -> usize {
    let mut i = cursor;
    for (rel, c) in s[cursor..].char_indices() {
        if !c.is_whitespace() {
            i = cursor + rel;
            break;
        }
        i = cursor + rel + c.len_utf8();
    }
    for (rel, c) in s[i..].char_indices() {
        if c.is_whitespace() {
            return i + rel;
        }
    }
    s.len()
}

fn delete_before(s: &mut String, cursor: &mut usize) {
    if *cursor == 0 {
        return;
    }
    let start = prev_char(s, *cursor);
    s.drain(start..*cursor);
    *cursor = start;
}

fn delete_at(s: &mut String, cursor: &mut usize) {
    if *cursor >= s.len() {
        return;
    }
    let end = next_char(s, *cursor);
    s.drain(*cursor..end);
}

fn delete_to_start(s: &mut String, cursor: &mut usize) {
    if *cursor > 0 {
        s.drain(..*cursor);
        *cursor = 0;
    }
}

fn drop_word_before(s: &mut String, cursor: &mut usize) {
    if *cursor == 0 {
        return;
    }
    let start = prev_word(s, *cursor);
    s.drain(start..*cursor);
    *cursor = start;
}

/// Shows a window of `s` around byte offset `cursor` within `width` columns, adding `…` on either
/// clipped edge, and returns the visible text along with the cursor's display column offset.
fn window_fit(s: &str, cursor: usize, width: usize) -> (String, usize) {
    if width == 0 {
        return (String::new(), 0);
    }
    let cursor = cursor.min(s.len());
    if s.width() <= width {
        return (s.to_owned(), s[..cursor].width());
    }
    if width == 1 {
        return ("…".into(), usize::from(cursor > 0));
    }
    // Group combining marks and variation selectors onto their preceding base character so
    // ellipses never split clusters, then measure each cluster via `UnicodeWidthStr::width`.
    let mut clusters: Vec<(usize, usize)> = Vec::new();
    for (i, c) in s.char_indices() {
        let end = i + c.len_utf8();
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if cw == 0
            && let Some(last) = clusters.last_mut()
        {
            last.1 = end;
        } else {
            clusters.push((i, end));
        }
    }
    let n = clusters.len();
    let mut prefix = Vec::with_capacity(n + 1);
    prefix.push(0usize);
    for &(start, end) in &clusters {
        prefix.push(prefix[prefix.len() - 1] + s[start..end].width());
    }
    let cursor_idx = clusters
        .iter()
        .position(|&(start, _)| start >= cursor)
        .unwrap_or(n);

    let fits = |lo: usize, hi: usize| -> bool {
        let left = usize::from(lo > 0);
        let right = usize::from(hi < n);
        left + (prefix[hi] - prefix[lo]) + right <= width
    };

    let mut lo = cursor_idx;
    let mut hi = cursor_idx;
    let lookahead = (width / 4).min(6);
    while hi < n && prefix[hi + 1] - prefix[cursor_idx] <= lookahead && fits(lo, hi + 1) {
        hi += 1;
    }
    while lo > 0 && fits(lo - 1, hi) {
        lo -= 1;
    }
    while hi < n && fits(lo, hi + 1) {
        hi += 1;
    }
    while lo > 0 && fits(lo - 1, hi) {
        lo -= 1;
    }

    let mut out = String::new();
    if lo > 0 {
        out.push('…');
    }
    if lo < hi {
        out.push_str(&s[clusters[lo].0..clusters[hi - 1].1]);
    }
    if hi < n {
        out.push('…');
    }
    let offset = usize::from(lo > 0) + (prefix[cursor_idx] - prefix[lo]);
    (out, offset.min(width))
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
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
    fn ctrl_w_and_cursor_editing_handle_unicode() {
        let mut s = "hello\u{00a0}world".to_owned();
        let mut cur = s.len();
        drop_word_before(&mut s, &mut cur);
        assert_eq!((s.as_str(), cur), ("hello\u{00a0}", "hello\u{00a0}".len()));
        drop_word_before(&mut s, &mut cur);
        assert_eq!((s.as_str(), cur), ("", 0));

        let mut cjk = "alpha\u{3000}beta".to_owned();
        let mut cur = cjk.len();
        drop_word_before(&mut cjk, &mut cur);
        assert_eq!(cjk, "alpha\u{3000}");

        // Mid-line editing, word jumps, forward delete, Ctrl-U.
        let mut line = "fix auth bug".to_owned();
        let mut cur = line.len();
        cur = prev_word(&line, cur);
        assert_eq!(&line[cur..], "bug");
        delete_at(&mut line, &mut cur);
        assert_eq!(line, "fix auth ug");
        line.insert(cur, 'b');
        cur = next_word(&line, 0);
        assert_eq!(&line[..cur], "fix");
        cur = next_word(&line, cur);
        assert_eq!(&line[..cur], "fix auth");
        delete_to_start(&mut line, &mut cur);
        assert_eq!((line.as_str(), cur), (" bug", 0));
    }

    #[test]
    fn window_fit_follows_cursor_and_handles_wide_chars() {
        assert_eq!(window_fit("short", 3, 10), ("short".into(), 3));
        assert_eq!(window_fit("abcdefghij", 10, 6), ("…fghij".into(), 6));
        assert_eq!(window_fit("abcdefghij", 0, 6), ("abcde…".into(), 0));
        let (mid, off) = window_fit("abcdefghij", 5, 6);
        assert!(mid.starts_with('…') && mid.ends_with('…') && mid.contains('f'));
        assert!(off <= 6);
        assert_eq!(window_fit("日本語テスト", 18, 7), ("…テスト".into(), 7));
        assert_eq!(window_fit("abce\u{0301}fg", 8, 3), ("…fg".into(), 3));
        assert_eq!(
            window_fit("abce\u{0301}fg", 8, 4),
            ("…e\u{0301}fg".into(), 4)
        );
        // Width 1 never emits two ellipses, and variation-selector emoji width stays within bounds.
        let (narrow, off) = window_fit("abcdef", 3, 1);
        assert!(narrow.width() <= 1 && off <= 1, "{narrow:?} {off}");
        let emoji = "ab❤️cd";
        let (fitted, off) = window_fit(emoji, emoji.len(), 5);
        assert!(fitted.width() <= 5 && off <= 5, "{fitted:?} {off}");
    }

    #[test]
    fn row_meta_fit_degrades_gracefully() {
        // Wide enough for everything: agy · gemini 4 neon · 18 msgs · Dec 17 · 1d = 43
        assert_eq!(
            fit_row_meta(3, Some(13), Some(7), Some(6), false, 2, 45),
            RowMetaFit {
                model_width: Some(13),
                show_msgs: true,
                show_day: true,
                show_archived: false,
            }
        );
        // Slightly tighter (38): drops day, keeps full model + msgs + age (34)
        assert_eq!(
            fit_row_meta(3, Some(13), Some(7), Some(6), false, 2, 38),
            RowMetaFit {
                model_width: Some(13),
                show_msgs: true,
                show_day: false,
                show_archived: false,
            }
        );
        // Narrower (26): drops day and msgs, keeps full model + age (24)
        assert_eq!(
            fit_row_meta(3, Some(13), Some(7), Some(6), false, 2, 26),
            RowMetaFit {
                model_width: Some(13),
                show_msgs: false,
                show_day: false,
                show_archived: false,
            }
        );
        // Very tight (22): trims model cleanly to 11 cols
        assert_eq!(
            fit_row_meta(3, Some(18), Some(7), Some(6), false, 2, 22),
            RowMetaFit {
                model_width: Some(11),
                show_msgs: false,
                show_day: false,
                show_archived: false,
            }
        );
        // Ultra tight (15): drops model, keeps agent + age
        assert_eq!(
            fit_row_meta(3, Some(18), Some(7), Some(6), false, 2, 15),
            RowMetaFit {
                model_width: None,
                show_msgs: false,
                show_day: false,
                show_archived: false,
            }
        );
        // Short model (width 6) fits in 20 cols without being dropped by MIN_MODEL_LIST_WIDTH
        // (base = 6 + 3 + 2 = 11, + " · " + 6 = 20).
        assert_eq!(
            fit_row_meta(6, Some(6), None, None, true, 2, 20),
            RowMetaFit {
                model_width: Some(6),
                show_msgs: false,
                show_day: false,
                show_archived: false,
            }
        );
    }

    #[test]
    fn base64_encodes_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn wide_terminal_layout_does_not_overflow() {
        let layout = Layout::new(Rect::new(0, 0, 2000, 40));
        assert!(layout.beside());
        assert!(layout.list.width > 1000);
        assert!(layout.preview.unwrap().width > 800);

        // 1-col stacked terminal must not be misclassified as side-by-side, and 0-col must not overflow.
        let one_col = Layout::new(Rect::new(0, 0, 1, 20));
        assert!(!one_col.beside());
        assert_eq!(one_col.list.width, 1);
        let zero_col = Layout::new(Rect::new(0, 0, 0, 20));
        assert!(!zero_col.beside());
        assert_eq!(zero_col.list.width, 0);
    }
}
