use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, ToSql, params, params_from_iter,
};

use crate::agents::{Agent, Database, Format, Lines, Role, Summary, open_db};
use crate::discover::{self, Found, file_mtime_ino};
use crate::display::strip_home;
use crate::env::Env;
use crate::parse::{self, Block, Parsed, State};

/// Bump when parsing changes, so existing indexes are rebuilt.
const VERSION: &str = "17";
/// Lines longer than this are skipped: compacted history and tool output, not chat text.
const BLOCK: usize = 8 << 20;
/// How much of the end of what was read must be unchanged for a file to count as grown.
const TAIL: u64 = 4096;
const BUSY_TIMEOUT: Duration = Duration::from_secs(10);
/// Commit the first batch quickly so the newest chats appear right away, then use larger batches.
const FIRST_COMMIT: Duration = Duration::from_millis(20);
const COMMIT_EVERY: Duration = Duration::from_millis(750);
/// Brand-new files larger than this trigger a fast head+tail metadata pass in interactive refresh.
const QUICK_MIN_SIZE: u64 = 256 << 10;
const QUICK_HEAD: usize = 64 << 10;
const QUICK_TAIL: usize = 64 << 10;

const SCHEMA: &str = "
CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE sessions(
    id INTEGER PRIMARY KEY,
    file TEXT NOT NULL,
    chat TEXT NOT NULL DEFAULT '',
    agent TEXT NOT NULL,
    archived INTEGER NOT NULL DEFAULT 0,
    sid TEXT NOT NULL DEFAULT '',
    cwd TEXT NOT NULL DEFAULT '',
    title TEXT NOT NULL DEFAULT '',
    auto_title TEXT NOT NULL DEFAULT '',
    first_prompt TEXT NOT NULL DEFAULT '',
    last_prompt TEXT NOT NULL DEFAULT '',
    model TEXT NOT NULL DEFAULT '',
    started INTEGER NOT NULL DEFAULT 0,
    n_user INTEGER NOT NULL DEFAULT 0,
    n_messages INTEGER NOT NULL DEFAULT 0,
    hidden INTEGER NOT NULL DEFAULT 0,
    updated INTEGER NOT NULL DEFAULT 0,
    ino INTEGER NOT NULL DEFAULT 0,
    size INTEGER NOT NULL DEFAULT 0,
    mtime_ns INTEGER NOT NULL DEFAULT 0,
    offset INTEGER NOT NULL DEFAULT 0,
    version INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL DEFAULT '',
    UNIQUE(file, chat)
);
CREATE INDEX sessions_sid ON sessions(agent, sid);
CREATE VIRTUAL TABLE fts USING fts5(text, tokenize = 'unicode61 remove_diacritics 2', prefix = '1 2');
";

/// Maximum number of messages per session that fit in the packed FTS rowid layout.
pub const MAX_MESSAGES: u32 = (1 << 22) - 1;

pub fn row_session(rowid: i64) -> i64 {
    rowid >> 24
}

pub fn row_role(rowid: i64) -> Option<Role> {
    match rowid & 3 {
        1 => Some(Role::User),
        2 => Some(Role::Assistant),
        _ => None,
    }
}

// Row ids are `session << 24 | message << 2 | kind` (0 metadata, 1 prompt, 2 reply): a
// session's rows are one range, and a row's role is known without loading its text.
fn meta_row(session: i64) -> i64 {
    session << 24
}

pub fn session_rows(session: i64) -> (i64, i64) {
    (meta_row(session), meta_row(session) | 0xFF_FFFF)
}

pub fn row_message(rowid: i64) -> i64 {
    (rowid >> 2) & 0x3F_FFFF
}

/// Inclusive rowid range of messages within `radius` message indices of `row`, clamped to the
/// session's message rows (excluding the metadata row).
pub fn neighbor_rows(row: i64, radius: i64) -> (i64, i64) {
    let (meta, last) = session_rows(row_session(row));
    let base = row & !3;
    let span = radius.saturating_mul(4);
    let from = base.saturating_sub(span).max(meta + 1);
    let to = base.saturating_add(span).saturating_add(3).min(last);
    (from, to)
}

fn message_row(session: i64, n: u32, role: Role) -> i64 {
    let kind = match role {
        Role::User => 1,
        Role::Assistant => 2,
    };
    (session << 24) | ((n as i64) << 2) | kind
}

pub fn default_path() -> Result<PathBuf> {
    Ok(dirs::cache_dir()
        .context("can't find a cache directory")?
        .join("trove")
        .join("index.db"))
}

pub fn open(path: &Path) -> Result<Connection> {
    open_with(path, BUSY_TIMEOUT)
}

/// Fast read-only open of an existing, up-to-date index without taking WAL-mode write checks or
/// permission-repair syscalls. Returns `Ok(None)` when the index doesn't exist yet, is outdated,
/// or needs recovery, so the caller can fall back to `open`.
pub fn open_read(path: &Path) -> Result<Option<Connection>> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = Connection::open_with_flags(path, flags) else {
        return Ok(None);
    };
    conn.busy_timeout(BUSY_TIMEOUT)?;
    match conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -32000;",
    ) {
        Ok(()) => {}
        Err(e) if is_corrupt_sqlite(&e) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    match version(&conn) {
        Ok(Some(v)) if v == VERSION => Ok(Some(conn)),
        Ok(_) => Ok(None),
        Err(e) if is_corrupt(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

fn open_with(path: &Path, busy: Duration) -> Result<Connection> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        create_private_dir(dir).with_context(|| format!("can't create {}", dir.display()))?;
    }
    match open_checked(path, busy, None) {
        Err(e) if is_corrupt(&e) => {
            let held = lock(path)?;
            // Re-check under the lock: a peer process may have already recovered the database.
            match open_checked(path, busy, Some(&held)) {
                Err(e2) if is_corrupt(&e2) => {
                    for suffix in ["", "-wal", "-shm"] {
                        let _ = fs::remove_file(with_suffix(path, suffix));
                    }
                    open_checked(path, busy, Some(&held))
                }
                result => result,
            }
        }
        result => result,
    }
}

fn is_corrupt_sqlite(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
    )
}

fn is_corrupt(e: &anyhow::Error) -> bool {
    e.downcast_ref::<rusqlite::Error>()
        .is_some_and(is_corrupt_sqlite)
}

fn is_no_such_table(e: &anyhow::Error) -> bool {
    match e.downcast_ref::<rusqlite::Error>() {
        Some(rusqlite::Error::SqlInputError { error, msg, .. }) => {
            error.code == ErrorCode::Unknown && msg.starts_with("no such table")
        }
        Some(rusqlite::Error::SqliteFailure(error, Some(msg))) => {
            error.code == ErrorCode::Unknown && msg.starts_with("no such table")
        }
        _ => false,
    }
}

fn lock(db: &Path) -> Result<File> {
    let lock_path = with_suffix(db, ".lock");
    let lock = open_private(&lock_path)?;
    lock.lock()?;
    Ok(lock)
}

fn open_checked(path: &Path, busy: Duration, held_lock: Option<&File>) -> Result<Connection> {
    let _ = open_private(path);
    let conn = Connection::open(path)?;
    conn.busy_timeout(busy)?;
    let mode: Option<String> = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .optional()?;
    if !mode
        .as_deref()
        .is_some_and(|m| m.eq_ignore_ascii_case("wal"))
    {
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;
    }
    for suffix in ["-wal", "-shm"] {
        restrict(&with_suffix(path, suffix), 0o600);
    }
    conn.execute_batch(
        "PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -32000;
         PRAGMA wal_autocheckpoint = 4000;",
    )?;
    if version(&conn)?.as_deref() != Some(VERSION) {
        let _lock = if held_lock.is_some() {
            None
        } else {
            Some(lock(path)?)
        };
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let stale = version(&conn)?.as_deref() != Some(VERSION);
        if stale {
            conn.execute_batch(
                "DROP TABLE IF EXISTS fts; DROP TABLE IF EXISTS sessions; DROP TABLE IF EXISTS meta;",
            )?;
            conn.execute_batch(SCHEMA)?;
            conn.execute("INSERT INTO meta(k, v) VALUES ('version', ?1)", [VERSION])?;
        }
        conn.execute_batch("COMMIT")?;
        if stale {
            let _ = conn.execute_batch("VACUUM");
        }
    }
    Ok(conn)
}

fn version(conn: &Connection) -> Result<Option<String>> {
    match get_meta(conn, "version") {
        Ok(v) => Ok(v),
        Err(e) if is_no_such_table(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

fn get_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .prepare_cached("SELECT v FROM meta WHERE k = ?1")?
        .query_row([key], |r| r.get(0))
        .optional()?)
}

fn get_summary_meta(conn: &Connection) -> Result<HashMap<String, String>> {
    let mut stmt =
        conn.prepare_cached("SELECT k, v FROM meta WHERE k >= 'summary:' AND k < 'summary;'")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)?;
    restrict(dir, 0o700);
    Ok(())
}

fn open_private(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    restrict(path, 0o600);
    Ok(file)
}

fn restrict(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
}

#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    cancelled: AtomicBool,
}

impl Progress {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

struct Known {
    id: i64,
    archived: bool,
    hidden: bool,
    ino: u64,
    size: u64,
    mtime_ns: i64,
    offset: u64,
    version: i64,
}

type SummaryMap = HashMap<&'static str, HashMap<String, Summary>>;
type FoundDb = (&'static dyn Database, Found);

struct Output {
    parsed: Parsed,
    hidden: bool,
    state_json: String,
    stamp: Stamp,
    /// `true` when an existing file was read incrementally from its saved offset.
    appended: bool,
}

/// A chat to read. `file` and `chat` are its key: the chat's file and an empty `chat`, or the
/// database and the chat's id in it.
struct Job {
    id: Option<i64>,
    agent: &'static dyn Agent,
    file: String,
    chat: String,
    source: Source,
}

enum Source {
    /// Read from where the last run stopped (or from 0 if rewritten/replaced).
    File {
        lines: &'static dyn Lines,
        found: Found,
        prev: Option<(u64, State)>,
        pre_hidden: bool,
    },
    /// Read whole.
    Database {
        db: &'static dyn Database,
        version: i64,
    },
}

impl Job {
    fn bytes(&self) -> u64 {
        match &self.source {
            Source::File {
                found,
                prev,
                pre_hidden,
                ..
            } => {
                if *pre_hidden || prev.as_ref().is_some_and(|(_, s)| s.hidden) {
                    0
                } else {
                    let offset = prev.as_ref().map_or(0, |(o, _)| *o);
                    found.size.saturating_sub(offset)
                }
            }
            Source::Database { .. } => 1 << 16,
        }
    }
}

/// What's recorded about a chat's source, to tell next time whether it changed.
#[derive(Default)]
struct Stamp {
    archived: bool,
    updated: i64,
    ino: u64,
    size: u64,
    mtime_ns: i64,
    offset: u64,
    version: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefreshMode {
    Full,
    Interactive,
}

pub fn refresh(
    conn: &Connection,
    db_path: &Path,
    env: &Env,
    progress: &Progress,
    on_commit: &mut dyn FnMut(),
) -> Result<()> {
    refresh_mode(conn, db_path, env, progress, RefreshMode::Full, on_commit)
}

/// Interactive refresh for the TUI: when large brand-new files are present, runs a quick head+tail
/// metadata pass first so new chats appear right away while full bodies finish indexing.
pub fn refresh_interactive(
    conn: &Connection,
    db_path: &Path,
    env: &Env,
    progress: &Progress,
    on_commit: &mut dyn FnMut(),
) -> Result<()> {
    refresh_mode(
        conn,
        db_path,
        env,
        progress,
        RefreshMode::Interactive,
        on_commit,
    )
}

fn refresh_mode(
    conn: &Connection,
    db_path: &Path,
    env: &Env,
    progress: &Progress,
    mode: RefreshMode,
    on_commit: &mut dyn FnMut(),
) -> Result<()> {
    let _lock = lock(db_path)?;
    if progress.is_cancelled() {
        return Ok(());
    }
    let mut disc = discover::discover(env);
    if progress.is_cancelled() {
        return Ok(());
    }
    disc.files.sort_by_key(|f| std::cmp::Reverse(f.mtime_ns));
    let mut known = known(conn)?;
    let (mut jobs, databases) = plan_files(conn, disc.files, &mut known)?;
    let mut prints = plan_databases(conn, databases, &mut known, &mut jobs)?;

    let mut summaries = SummaryLoader::prepare(conn, disc.summary_files, &jobs, progress)?;
    summaries.mark_pre_hidden(&mut jobs);
    if progress.is_cancelled() {
        return Ok(());
    }

    progress
        .total
        .store(jobs.iter().map(Job::bytes).sum(), Ordering::Relaxed);
    progress.done.store(0, Ordering::Relaxed);

    let mut w = Writer::new(conn, env.home_str());
    for k in known.values() {
        w.delete(k.id)?;
    }
    summaries.flush_invalidations(&mut w)?;

    let quick_committed = if mode == RefreshMode::Interactive {
        quick_pass(&mut jobs, &summaries, progress, &mut w, on_commit)?
    } else {
        false
    };

    let phase2_wrote = if !progress.is_cancelled() {
        run_jobs(
            &jobs,
            &mut summaries,
            progress,
            quick_committed,
            &mut w,
            &mut prints,
            on_commit,
        )?
    } else {
        false
    };

    if progress.is_cancelled() {
        // Save completed Phase 2 sessions already written to this transaction, without advancing
        // database/summary fingerprints so unfinished work is retried next run. If cancelled during
        // Phase 1, let `Writer::drop` roll back uncommitted placeholders.
        if phase2_wrote {
            let _ = w.commit()?;
        }
        return Ok(());
    }

    summaries.finish(&mut w)?;
    for (file, print) in prints {
        w.set_meta(&format!("db:{file}"), &print)?;
    }
    if w.commit()? {
        on_commit();
    }
    Ok(())
}

fn plan_files(
    conn: &Connection,
    files: Vec<Found>,
    known: &mut HashMap<(String, String), Known>,
) -> Result<(Vec<Job>, Vec<FoundDb>)> {
    let mut jobs = Vec::new();
    let mut databases = Vec::new();
    for found in files {
        let lines = match found.agent.format() {
            Format::Lines(lines) => lines,
            Format::Database(db) => {
                databases.push((db, found));
                continue;
            }
        };
        let Some(file) = found.path.to_str().map(str::to_owned) else {
            continue;
        };
        let (id, prev) = match known.remove(&(file.clone(), String::new())) {
            None => (None, None),
            Some(k) => {
                // Phase 1 placeholders carry `mtime_ns < 0`, guaranteeing they never match a real
                // file (even on Windows where `ino == 0`) and skip reading empty `state`.
                // A chat in an active store may still be marked `archived` via summary files.
                let same_file =
                    k.mtime_ns >= 0 && k.ino == found.ino && (!found.archived || k.archived);
                if same_file && k.size == found.size && k.mtime_ns == found.mtime_ns {
                    continue;
                }
                let prev = if same_file {
                    let state: Option<String> = conn
                        .prepare_cached("SELECT state FROM sessions WHERE id = ?1")?
                        .query_row([k.id], |r| r.get(0))
                        .optional()?;
                    state
                        .and_then(|s| serde_json::from_str::<State>(&s).ok())
                        .map(|mut s| {
                            s.hidden |= k.hidden;
                            (k.offset, s)
                        })
                } else {
                    None
                };
                (Some(k.id), prev)
            }
        };
        jobs.push(Job {
            id,
            agent: found.agent,
            file,
            chat: String::new(),
            source: Source::File {
                lines,
                found,
                prev,
                pre_hidden: false,
            },
        });
    }
    Ok((jobs, databases))
}

fn plan_databases(
    conn: &Connection,
    databases: Vec<FoundDb>,
    known: &mut HashMap<(String, String), Known>,
    jobs: &mut Vec<Job>,
) -> Result<Vec<(String, String)>> {
    // A database is listed again only when it or its write-ahead log changed.
    let mut prints = Vec::new();
    for (db, found) in databases {
        let Some(file) = found.path.to_str().map(str::to_owned) else {
            continue;
        };
        let print = fingerprint(&[found.path.clone(), with_suffix(&found.path, "-wal")]);
        let stored = get_meta(conn, &format!("db:{file}"))?;
        let listed = if stored.as_deref() == Some(&print) {
            None
        } else {
            open_db(&found.path).and_then(|c| db.versions(&c))
        };
        let Some(listed) = listed else {
            known.retain(|(f, _), _| *f != file);
            continue;
        };
        for (chat, version) in listed {
            let k = known.remove(&(file.clone(), chat.clone()));
            if k.as_ref().is_some_and(|k| k.version == version) {
                continue;
            }
            jobs.push(Job {
                id: k.as_ref().map(|k| k.id),
                agent: found.agent,
                file: file.clone(),
                chat,
                source: Source::Database { db, version },
            });
        }
        prints.push((file, print));
    }
    Ok(prints)
}

struct PendingSummaryFile {
    idx: usize,
    path: PathBuf,
    key: String,
    sid_hint: Option<String>,
}

struct PendingAgentSummaries {
    agent: &'static dyn Agent,
    /// Unread summary files, deferred until a chat resets in place.
    unread: Vec<PendingSummaryFile>,
    /// Already-read summary files kept only while `unread` is non-empty so late merges preserve
    /// strict discovery-order precedence.
    read: Vec<(usize, Vec<(String, Summary)>)>,
    /// Removed-file fallback summaries (lowest precedence) for this agent.
    removed: Vec<(String, Summary)>,
}

/// Tracks per-file summary fingerprints: only changed summary files are read and applied on
/// incremental updates (O(changed) instead of O(all summary files)), while unchanged files load
/// lazily only when a chat is freshly indexed or rewritten in place.
struct SummaryLoader {
    /// Merged summaries available for fresh/reset `Writer::apply` calls.
    loaded: SummaryMap,
    /// Summaries for sessions touched by changed or removed summary files, applied via
    /// `apply_summaries` in strict discovery order.
    changed: SummaryMap,
    /// Unchanged summary files deferred until a chat actually resets in place.
    pending: HashMap<&'static str, PendingAgentSummaries>,
    /// Meta keys of existing files that failed to read transiently (cleared immediately so they
    /// retry even if this refresh is cancelled mid-way).
    invalidations: Vec<String>,
    /// Meta keys of deleted summary files, cleared atomically inside `finish()` alongside their
    /// `removed_summaries` updates.
    remove_meta: Vec<String>,
    save_meta: Vec<(String, String)>,
}

impl SummaryLoader {
    fn prepare(
        conn: &Connection,
        files: Vec<(&'static dyn Agent, PathBuf)>,
        jobs: &[Job],
        progress: &Progress,
    ) -> Result<Self> {
        let mut groups: Vec<(&'static dyn Agent, Vec<PathBuf>)> = Vec::new();
        for (agent, file) in files {
            if let Some((_, list)) = groups.iter_mut().find(|(a, _)| a.name() == agent.name()) {
                list.push(file);
            } else {
                groups.push((agent, vec![file]));
            }
        }
        let stored = get_summary_meta(conn)?;
        let mut active_keys: HashSet<String> = HashSet::new();

        struct SummaryFileState {
            idx: usize,
            path: PathBuf,
            key: String,
            fp: String,
            is_changed: bool,
            sid_hint: Option<String>,
        }

        // Collect all active keys up front so we know which stored summary files were deleted.
        let mut group_meta: Vec<(&'static dyn Agent, Vec<SummaryFileState>)> =
            Vec::with_capacity(groups.len());
        for (agent, files) in groups {
            let name = agent.name();
            let mut items = Vec::with_capacity(files.len());
            for (idx, path) in files.into_iter().enumerate() {
                if progress.is_cancelled() {
                    return Ok(SummaryLoader::empty());
                }
                let key = summary_meta_key(name, &path);
                let fp = fingerprint(&fingerprint_paths(&path));
                active_keys.insert(key.clone());
                let is_changed = stored.get(&key).map(String::as_str) != Some(fp.as_str());
                let sid_hint = agent.summary_session_id(&path);
                items.push(SummaryFileState {
                    idx,
                    path,
                    key,
                    fp,
                    is_changed,
                    sid_hint,
                });
            }
            group_meta.push((agent, items));
        }

        // Gather removed summary files and ask each agent for any reset updates (e.g. unarchiving).
        let mut remove_meta = Vec::new();
        let mut removed_by_agent: HashMap<&'static str, Vec<(String, Summary)>> = HashMap::new();
        for key in stored.keys() {
            if active_keys.contains(key) {
                continue;
            }
            if let Some((agent_name, path)) = parse_summary_meta_key(key)
                && let Some(agent) = crate::agents::by_name(agent_name)
            {
                let resets = agent.removed_summaries(Path::new(path));
                if !resets.is_empty() {
                    removed_by_agent
                        .entry(agent.name())
                        .or_default()
                        .extend(resets);
                }
            }
            remove_meta.push(key.clone());
        }

        // Track which fresh/reset sessions exist per agent so per-session sidecars are only read
        // for those sessions (instead of all N sidecars when 1 new chat appears).
        let mut fresh_sids: HashMap<&'static str, HashSet<String>> = HashMap::new();
        let mut has_unknown_fresh: HashSet<&'static str> = HashSet::new();
        for job in jobs {
            let is_new_or_reset = job.id.is_none()
                || matches!(
                    &job.source,
                    Source::File { prev: None, .. } | Source::Database { .. }
                );
            if !is_new_or_reset {
                continue;
            }
            let name = job.agent.name();
            match &job.source {
                Source::File { lines, found, .. } => {
                    if let Some(sid) = lines.session_id(&found.path) {
                        fresh_sids.entry(name).or_default().insert(sid);
                    } else {
                        has_unknown_fresh.insert(name);
                    }
                }
                Source::Database { .. } => {
                    fresh_sids.entry(name).or_default().insert(job.chat.clone());
                }
            }
        }

        let mut loaded: SummaryMap = HashMap::new();
        let mut changed: SummaryMap = HashMap::new();
        let mut pending = HashMap::new();
        let mut invalidations = Vec::new();
        let mut save_meta = Vec::new();

        for (agent, files_with_hints) in group_meta {
            if progress.is_cancelled() {
                return Ok(SummaryLoader::empty());
            }
            let name = agent.name();
            let removed = removed_by_agent.remove(name).unwrap_or_default();
            let agent_fresh = fresh_sids.get(name);
            let unknown_fresh = has_unknown_fresh.contains(name);
            let any_fresh = unknown_fresh || agent_fresh.is_some_and(|s| !s.is_empty());

            let any_multi_changed = files_with_hints
                .iter()
                .any(|f| f.is_changed && f.sid_hint.is_none());
            let max_per_session_changed = files_with_hints
                .iter()
                .filter(|f| f.is_changed && f.sid_hint.is_some())
                .map(|f| f.idx)
                .max();
            let mut changed_hint_sids: HashSet<String> = files_with_hints
                .iter()
                .filter(|f| f.is_changed)
                .filter_map(|f| f.sid_hint.clone())
                .collect();
            for (sid, _) in &removed {
                changed_hint_sids.insert(sid.clone());
            }

            let mut read_files: Vec<(usize, Vec<(String, Summary)>)> = Vec::new();
            let mut unread_files: Vec<PendingSummaryFile> = Vec::new();
            let mut touched_sids: HashSet<String> =
                removed.iter().map(|(sid, _)| sid.clone()).collect();

            for f in files_with_hints {
                if progress.is_cancelled() {
                    return Ok(SummaryLoader::empty());
                }
                let need_now = f.is_changed
                    || match &f.sid_hint {
                        None => {
                            any_multi_changed
                                || any_fresh
                                || max_per_session_changed.is_some_and(|m| f.idx > m)
                        }
                        Some(sid) => {
                            unknown_fresh
                                || changed_hint_sids.contains(sid)
                                || agent_fresh.is_some_and(|s| s.contains(sid))
                        }
                    };
                if !need_now {
                    unread_files.push(PendingSummaryFile {
                        idx: f.idx,
                        path: f.path,
                        key: f.key,
                        sid_hint: f.sid_hint,
                    });
                    continue;
                }
                match agent.summaries(&f.path) {
                    Some(list) => {
                        if f.is_changed {
                            for (sid, _) in &list {
                                touched_sids.insert(sid.clone());
                            }
                            save_meta.push((f.key, f.fp));
                        }
                        read_files.push((f.idx, list));
                    }
                    None => {
                        if stored.contains_key(&f.key) {
                            invalidations.push(f.key);
                        }
                    }
                }
            }

            // Merge in strict ascending discovery order (removed defaults first, then active files).
            let full_map = merge_in_order(&removed, &read_files);
            if !touched_sids.is_empty() {
                let mut changed_map = HashMap::with_capacity(touched_sids.len());
                for sid in touched_sids {
                    if let Some(s) = full_map.get(&sid) {
                        changed_map.insert(sid, s.clone());
                    }
                }
                if !changed_map.is_empty() {
                    changed.insert(name, changed_map);
                }
            }
            if !full_map.is_empty() {
                loaded.insert(name, full_map);
            }
            if !unread_files.is_empty() {
                pending.insert(
                    name,
                    PendingAgentSummaries {
                        agent,
                        unread: unread_files,
                        read: read_files,
                        removed,
                    },
                );
            }
        }

        // Apply removed-file resets for agents that no longer have any active summary files.
        for (name, removed) in removed_by_agent {
            let map = merge_in_order(&removed, &[]);
            if !map.is_empty() {
                changed.insert(name, map);
            }
        }

        Ok(SummaryLoader {
            loaded,
            changed,
            pending,
            invalidations,
            remove_meta,
            save_meta,
        })
    }

    fn empty() -> Self {
        SummaryLoader {
            loaded: HashMap::new(),
            changed: HashMap::new(),
            pending: HashMap::new(),
            invalidations: Vec::new(),
            remove_meta: Vec::new(),
            save_meta: Vec::new(),
        }
    }

    fn mark_pre_hidden(&self, jobs: &mut [Job]) {
        if self.loaded.is_empty() {
            return;
        }
        for job in jobs {
            if let Source::File {
                lines,
                found,
                pre_hidden,
                ..
            } = &mut job.source
                && let Some(sid) = lines.session_id(&found.path)
                && self
                    .loaded
                    .get(job.agent.name())
                    .and_then(|m| m.get(&sid))
                    .is_some_and(|s| s.hidden)
            {
                *pre_hidden = true;
            }
        }
    }

    fn flush_invalidations(&mut self, w: &mut Writer<'_>) -> Result<()> {
        for key in self.invalidations.drain(..) {
            w.delete_meta(&key)?;
        }
        Ok(())
    }

    fn ensure_loaded(
        &mut self,
        agent_name: &'static str,
        sid: Option<&str>,
        w: &mut Writer<'_>,
    ) -> Result<()> {
        let Some(p) = self.pending.get_mut(agent_name) else {
            return Ok(());
        };
        let mut to_load = Vec::new();
        let mut keep = Vec::new();
        for f in p.unread.drain(..) {
            let relevant = match (&f.sid_hint, sid) {
                (None, _) | (_, None) => true,
                (Some(hint), Some(target)) => hint == target,
            };
            if relevant {
                to_load.push(f);
            } else {
                keep.push(f);
            }
        }
        p.unread = keep;
        if to_load.is_empty() {
            return Ok(());
        }
        for f in to_load {
            match p.agent.summaries(&f.path) {
                Some(list) => p.read.push((f.idx, list)),
                None => w.delete_meta(&f.key)?,
            }
        }
        p.read.sort_by_key(|(idx, _)| *idx);
        let merged = merge_in_order(&p.removed, &p.read);
        if merged.is_empty() {
            self.loaded.remove(agent_name);
        } else {
            self.loaded.insert(agent_name, merged);
        }
        if p.unread.is_empty() {
            self.pending.remove(agent_name);
        }
        Ok(())
    }

    fn get(&self, agent_name: &str) -> Option<&HashMap<String, Summary>> {
        self.loaded.get(agent_name)
    }

    fn finish(&mut self, w: &mut Writer<'_>) -> Result<()> {
        for (&name, by_sid) in &self.changed {
            if !by_sid.is_empty() {
                w.apply_summaries(name, by_sid)?;
            }
        }
        for key in self.remove_meta.drain(..) {
            w.delete_meta(&key)?;
        }
        for (key, fp) in self.save_meta.drain(..) {
            w.set_meta(&key, &fp)?;
        }
        Ok(())
    }
}

fn summary_meta_key(agent: &str, file: &Path) -> String {
    format!("summary:{agent}:{}", file.display())
}

fn parse_summary_meta_key(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix("summary:")?.split_once(':')
}

fn merge_in_order(
    removed: &[(String, Summary)],
    read_files: &[(usize, Vec<(String, Summary)>)],
) -> HashMap<String, Summary> {
    let mut out: HashMap<String, Summary> = HashMap::new();
    for (sid, s) in removed {
        out.entry(sid.clone()).or_default().merge(s.clone());
    }
    for (_, list) in read_files {
        for (sid, s) in list {
            out.entry(sid.clone()).or_default().merge(s.clone());
        }
    }
    out
}

/// Fast head+tail metadata pass over brand-new chat files when at least one large new file is
/// present. Inserts placeholder rows (`mtime_ns = -1, size = 0, offset = 0, n_messages = 0`) and
/// links their row ids onto `jobs` so Phase 2 replaces them in place with full message bodies —
/// and if cancelled early, the next run automatically finishes them.
fn quick_pass(
    jobs: &mut [Job],
    summaries: &SummaryLoader,
    progress: &Progress,
    w: &mut Writer<'_>,
    on_commit: &mut dyn FnMut(),
) -> Result<bool> {
    let has_large_new = jobs.iter().any(|j| {
        j.id.is_none()
            && matches!(
                &j.source,
                Source::File {
                    found,
                    pre_hidden: false,
                    ..
                } if found.size > QUICK_MIN_SIZE
            )
    });
    if !has_large_new {
        return Ok(false);
    }
    let indices: Vec<usize> = jobs
        .iter()
        .enumerate()
        .filter_map(|(idx, j)| {
            (j.id.is_none()
                && matches!(
                    &j.source,
                    Source::File {
                        pre_hidden: false,
                        ..
                    }
                ))
            .then_some(idx)
        })
        .collect();
    if indices.is_empty() {
        return Ok(false);
    }
    let next = AtomicUsize::new(0);
    let cores = thread::available_parallelism().map_or(4, std::num::NonZero::get);
    let workers = cores.min(indices.len()).max(1);
    let mut committed = false;
    let mut applied = 0usize;
    let mut assigned: Vec<(usize, i64)> = Vec::new();
    thread::scope(|scope| -> Result<()> {
        let jobs_ref: &[Job] = jobs;
        let (tx, rx) = mpsc::sync_channel(64);
        for _ in 0..workers {
            let (tx, next, indices) = (tx.clone(), &next, &indices);
            scope.spawn(move || {
                let mut buf = Vec::new();
                while !progress.is_cancelled() {
                    let Some(&job_idx) = indices.get(next.fetch_add(1, Ordering::Relaxed)) else {
                        break;
                    };
                    let Source::File { lines, found, .. } = &jobs_ref[job_idx].source else {
                        continue;
                    };
                    if let Ok(Some(out)) = read_quick(*lines, found, &mut buf)
                        && tx.send((job_idx, out)).is_err()
                    {
                        break;
                    }
                }
            });
        }
        drop(tx);
        for (job_idx, out) in rx {
            if progress.is_cancelled() {
                break;
            }
            let job = &jobs_ref[job_idx];
            let id = w.apply(job, out, summaries.get(job.agent.name()))?;
            assigned.push((job_idx, id));
            applied += 1;
            let every = if committed {
                COMMIT_EVERY
            } else {
                FIRST_COMMIT
            };
            if w.since.elapsed() > every && w.commit()? {
                committed = true;
                on_commit();
            }
        }
        Ok(())
    })?;
    for (job_idx, id) in assigned {
        jobs[job_idx].id = Some(id);
    }
    if applied > 0 && !progress.is_cancelled() && w.commit()? {
        committed = true;
        on_commit();
    }
    Ok(committed)
}

fn read_quick(lines: &dyn Lines, found: &Found, buf: &mut Vec<u8>) -> io::Result<Option<Output>> {
    let mut file = File::open(&found.path)?;
    let meta = file.metadata()?;
    let len = meta.len();
    let (mtime_ns, _) = file_mtime_ino(&meta);
    let mut state = State::default();
    let mut parsed = Parsed::default();

    let head_len = usize::try_from(len).unwrap_or(usize::MAX).min(QUICK_HEAD);
    if buf.len() < head_len {
        buf.resize(head_len, 0);
    }
    let head_n = fill(&mut file, &mut buf[..head_len])?;
    let whole = (head_n as u64) >= len || head_n < head_len;
    let head_used = parse::parse(
        lines,
        &found.path,
        Block {
            data: &buf[..head_n],
            at_start: true,
            eof: whole,
            parallel: false,
        },
        &mut state,
        &mut parsed,
    ) as u64;
    // If the first line exceeded `QUICK_HEAD`, `start_header()` didn't run (so hidden subagent
    // headers weren't checked). Defer to Phase 2 rather than emitting a potentially wrong row.
    if state.hidden || (!whole && head_used == 0) {
        return Ok(None);
    }
    if !whole && len > head_used {
        let tail_start = len.saturating_sub(QUICK_TAIL as u64).max(head_used);
        let tail_len = usize::try_from(len - tail_start).unwrap_or(QUICK_TAIL);
        if buf.len() < tail_len {
            buf.resize(tail_len, 0);
        }
        file.seek(SeekFrom::Start(tail_start))?;
        let tail_n = fill(&mut file, &mut buf[..tail_len])?;
        let slice = if tail_start > head_used {
            // Disjoint tail: clear dedup window so repeated closing prompts aren't suppressed.
            state.recent.clear();
            match memchr::memchr(b'\n', &buf[..tail_n]) {
                Some(i) => &buf[i + 1..tail_n],
                None => &[],
            }
        } else {
            &buf[..tail_n]
        };
        if !slice.is_empty() {
            parse::parse(
                lines,
                &found.path,
                Block {
                    data: slice,
                    at_start: false,
                    eof: true,
                    parallel: false,
                },
                &mut state,
                &mut parsed,
            );
        }
    }
    if state.hidden || parsed.n_user == 0 || parsed.sid.as_deref().is_none_or(str::is_empty) {
        return Ok(None);
    }
    // Keep only metadata for the placeholder; Phase 2 will populate full messages and exact counts.
    parsed.messages.clear();
    parsed.n_user = 1;
    let stamp = Stamp {
        archived: found.archived,
        updated: mtime_ns / 1_000_000_000,
        ino: 0,
        size: 0,
        mtime_ns: -1,
        offset: 0,
        version: 0,
    };
    Ok(Some(Output {
        parsed,
        hidden: false,
        state_json: String::new(),
        stamp,
        appended: false,
    }))
}

fn run_jobs(
    jobs: &[Job],
    summaries: &mut SummaryLoader,
    progress: &Progress,
    already_committed: bool,
    w: &mut Writer<'_>,
    prints: &mut Vec<(String, String)>,
    on_commit: &mut dyn FnMut(),
) -> Result<bool> {
    if jobs.is_empty() {
        return Ok(false);
    }
    let next = AtomicUsize::new(0);
    let busy = AtomicUsize::new(0);
    let cores = thread::available_parallelism().map_or(4, std::num::NonZero::get);
    let workers = cores.min(jobs.len()).max(1);
    let mut committed = already_committed;
    let mut wrote = false;
    thread::scope(|scope| -> Result<()> {
        let (tx, rx) = mpsc::sync_channel(64);
        for _ in 0..workers {
            let (tx, next, busy) = (tx.clone(), &next, &busy);
            scope.spawn(move || {
                let mut dbs: HashMap<&str, Connection> = HashMap::new();
                let mut buf = Vec::new();
                while !progress.is_cancelled() {
                    let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) else {
                        break;
                    };
                    busy.fetch_add(1, Ordering::Relaxed);
                    // Only fan a single block out across rayon when cores are otherwise idle.
                    let parallel = || {
                        next.load(Ordering::Relaxed) >= jobs.len()
                            && busy.load(Ordering::Relaxed) * 2 <= cores
                    };
                    let result = run(job, &mut dbs, &mut buf, &parallel, &progress.cancelled);
                    busy.fetch_sub(1, Ordering::Relaxed);
                    if progress.is_cancelled() {
                        break;
                    }
                    progress.done.fetch_add(job.bytes(), Ordering::Relaxed);
                    if tx.send((job, result)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        for (job, result) in rx {
            if progress.is_cancelled() {
                break;
            }
            let Ok(out) = result else {
                // Retried next run. A database with an unreadable chat is listed again then.
                if let Source::Database { .. } = job.source {
                    prints.retain(|(file, _)| *file != job.file);
                }
                continue;
            };
            let fresh = job.id.is_none() || !out.appended;
            if fresh {
                summaries.ensure_loaded(
                    job.agent.name(),
                    out.parsed.sid.as_deref().filter(|s| !s.is_empty()),
                    w,
                )?;
            }
            w.apply(job, out, summaries.get(job.agent.name()))?;
            wrote = true;
            let every = if committed {
                COMMIT_EVERY
            } else {
                FIRST_COMMIT
            };
            if w.since.elapsed() > every && w.commit()? {
                committed = true;
                on_commit();
            }
        }
        Ok(())
    })?;
    Ok(wrote)
}

fn known(conn: &Connection) -> Result<HashMap<(String, String), Known>> {
    let mut stmt = conn.prepare(
        "SELECT file, chat, id, archived, hidden, ino, size, mtime_ns, offset, version
         FROM sessions",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            (r.get(0)?, r.get(1)?),
            Known {
                id: r.get(2)?,
                archived: r.get(3)?,
                hidden: r.get(4)?,
                ino: r.get::<_, i64>(5)? as u64,
                size: r.get::<_, i64>(6)? as u64,
                mtime_ns: r.get(7)?,
                offset: r.get::<_, i64>(8)? as u64,
                version: r.get(9)?,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn run<'a>(
    job: &'a Job,
    dbs: &mut HashMap<&'a str, Connection>,
    buf: &mut Vec<u8>,
    parallel: &dyn Fn() -> bool,
    cancelled: &AtomicBool,
) -> io::Result<Output> {
    let (parsed, state, stamp, appended) = match &job.source {
        Source::File {
            lines,
            found,
            prev,
            pre_hidden,
        } => read_file(
            *lines,
            found,
            prev.as_ref(),
            *pre_hidden,
            buf,
            parallel,
            cancelled,
        )?,
        Source::Database { db, version } => {
            if !dbs.contains_key(job.file.as_str()) {
                let conn = open_db(Path::new(&job.file))
                    .ok_or_else(|| io::Error::other("the database couldn't be opened"))?;
                dbs.insert(job.file.as_str(), conn);
            }
            let conn = &dbs[job.file.as_str()];
            let chat = db
                .read(conn, &job.chat)
                .ok_or_else(|| io::Error::other("the chat couldn't be read"))?;
            let stamp = Stamp {
                archived: chat.archived,
                updated: chat.updated,
                version: *version,
                ..Stamp::default()
            };
            let (parsed, state) = parse::whole(&job.chat, chat);
            (parsed, state, stamp, false)
        }
    };
    let state_json = serde_json::to_string(&state).map_err(io::Error::other)?;
    Ok(Output {
        parsed,
        hidden: state.hidden,
        state_json,
        stamp,
        appended,
    })
}

fn read_file(
    lines: &dyn Lines,
    found: &Found,
    prev: Option<&(u64, State)>,
    pre_hidden: bool,
    buf: &mut Vec<u8>,
    parallel: &dyn Fn() -> bool,
    cancelled: &AtomicBool,
) -> io::Result<(Parsed, State, Stamp, bool)> {
    let mut file = File::open(&found.path)?;
    let meta = file.metadata()?;
    let len = meta.len();
    let (mtime_ns, ino) = file_mtime_ino(&meta);

    // Check on the open handle whether what was already read is still intact (some agents rewrite
    // a chat's file in place when a chat is rewound).
    let (offset, mut state, appended) = match prev {
        Some((off, st))
            if ino == found.ino
                && *off <= len
                && tail(&mut file, *off).is_ok_and(|t| t == st.tail) =>
        {
            let mut st = st.clone();
            st.hidden |= pre_hidden;
            (*off, st, true)
        }
        _ => (
            0,
            State {
                hidden: pre_hidden,
                ..State::default()
            },
            false,
        ),
    };
    let mut parsed = Parsed::default();
    let (end, tail_hash) = if state.hidden {
        if offset == 0 {
            parsed.sid = lines.session_id(&found.path);
        }
        (len, None)
    } else {
        if offset > 0 || prev.is_some() {
            file.seek(SeekFrom::Start(offset))?;
        }
        let remaining = len - offset;
        let block = BLOCK
            .min(
                usize::try_from(remaining)
                    .unwrap_or(BLOCK)
                    .saturating_add(1),
            )
            .max(1);
        let BlockRead { read, tail_hash } = read_blocks(
            (&mut file).take(remaining),
            buf,
            block,
            offset == 0,
            cancelled,
            |pos, data, eof| {
                let block = Block {
                    data,
                    at_start: offset == 0 && pos == 0,
                    eof,
                    parallel: parallel(),
                };
                let used = parse::parse(lines, &found.path, block, &mut state, &mut parsed);
                (!state.hidden).then_some(used)
            },
        )?;
        match read {
            Some(n) => (offset + n, tail_hash),
            None => (len, None),
        }
    };
    state.tail = match tail_hash {
        Some(hash) => hash,
        None => tail(&mut file, end)?,
    };
    let stamp = Stamp {
        archived: found.archived,
        updated: mtime_ns / 1_000_000_000,
        ino,
        size: len,
        mtime_ns,
        offset: end,
        version: 0,
    };
    Ok((parsed, state, stamp, appended))
}

/// A hash of the `TAIL` bytes before `end`.
fn tail(file: &mut File, end: u64) -> io::Result<u64> {
    let start = end.saturating_sub(TAIL);
    let len = usize::try_from(end - start).unwrap_or(TAIL as usize);
    let mut buf = [0u8; TAIL as usize];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut buf[..len])?;
    Ok(parse::fnv(&buf[..len]))
}

struct BlockRead {
    /// Bytes consumed, or `None` when the parser marked the chat hidden and stopped early.
    read: Option<u64>,
    /// In-memory FNV hash of the final `TAIL` consumed bytes when already available in `buf`.
    tail_hash: Option<u64>,
}

fn read_blocks(
    mut reader: impl Read,
    buf: &mut Vec<u8>,
    block: usize,
    from_start: bool,
    cancelled: &AtomicBool,
    mut parse: impl FnMut(u64, &[u8], bool) -> Option<usize>,
) -> io::Result<BlockRead> {
    if buf.len() < block {
        buf.resize(block, 0);
    }
    let buf = &mut buf[..block];
    // A line too long for the block is skipped, but only counts as read once its end is seen.
    let (mut filled, mut total, mut skipped) = (0, 0u64, None);
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        filled += fill(&mut reader, &mut buf[filled..])?;
        let eof = filled < block;
        let mut start = 0;
        if let Some(len) = skipped {
            match memchr::memchr(b'\n', &buf[..filled]) {
                Some(i) => {
                    total += len;
                    start = i + 1;
                    skipped = None;
                }
                None if eof => {
                    return Ok(BlockRead {
                        read: Some(total),
                        tail_hash: None,
                    });
                }
                None => {
                    skipped = Some(len + filled as u64);
                    filled = 0;
                    continue;
                }
            }
        }
        let Some(parsed) = parse(total + start as u64, &buf[start..filled], eof) else {
            return Ok(BlockRead {
                read: None,
                tail_hash: None,
            });
        };
        let used = start + parsed;
        total += used as u64;
        if eof {
            // `total == parsed` when `from_start` guarantees no prior blocks or skipped lines
            // occurred, so `buf[..used]` covers the entire `[0..end]` slice.
            let tail_hash = if parsed >= TAIL as usize || (from_start && total == parsed as u64) {
                let slice = &buf[used.saturating_sub(TAIL as usize)..used];
                Some(parse::fnv(slice))
            } else {
                None
            };
            return Ok(BlockRead {
                read: Some(total),
                tail_hash,
            });
        }
        if used == 0 {
            skipped = Some(filled as u64);
            filled = 0;
            continue;
        }
        buf.copy_within(used..filled, 0);
        filled -= used;
    }
}

fn fill(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match reader.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    s.into()
}

/// A file, plus its write-ahead log when it's a SQLite database.
fn fingerprint_paths(path: &Path) -> Vec<PathBuf> {
    let mut out = vec![path.to_owned()];
    if matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("db" | "sqlite" | "sqlite3")
    ) {
        out.push(with_suffix(path, "-wal"));
    }
    out
}

fn fingerprint(files: &[PathBuf]) -> String {
    let mut out = String::new();
    for f in files {
        if let Ok(m) = fs::metadata(f) {
            let (mtime, ino) = file_mtime_ino(&m);
            let _ = write!(out, "{}:{ino}:{}:{mtime};", f.display(), m.len());
        }
    }
    out
}

struct Writer<'c> {
    conn: &'c Connection,
    home: String,
    touched: Vec<i64>,
    since: Instant,
    in_tx: bool,
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        if self.in_tx {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

impl<'c> Writer<'c> {
    fn new(conn: &'c Connection, home: &str) -> Self {
        Writer {
            conn,
            home: home.to_owned(),
            touched: Vec::new(),
            since: Instant::now(),
            in_tx: false,
        }
    }

    fn ensure_tx(&mut self) -> Result<()> {
        if !self.in_tx {
            self.conn.execute_batch("BEGIN IMMEDIATE")?;
            self.since = Instant::now();
            self.in_tx = true;
        }
        Ok(())
    }

    /// Commits pending changes; returns whether anything was written.
    fn commit(&mut self) -> Result<bool> {
        if !self.in_tx {
            return Ok(false);
        }
        self.touched.sort_unstable();
        self.touched.dedup();
        for id in std::mem::take(&mut self.touched) {
            self.write_meta(id)?;
        }
        self.conn.execute_batch("COMMIT")?;
        self.in_tx = false;
        Ok(true)
    }

    fn set_meta(&mut self, key: &str, value: &str) -> Result<()> {
        self.ensure_tx()?;
        self.conn
            .prepare_cached("INSERT OR REPLACE INTO meta(k, v) VALUES (?1, ?2)")?
            .execute(params![key, value])?;
        Ok(())
    }

    fn delete_meta(&mut self, key: &str) -> Result<()> {
        self.ensure_tx()?;
        self.conn
            .prepare_cached("DELETE FROM meta WHERE k = ?1")?
            .execute([key])?;
        Ok(())
    }

    fn clear_rows(&self, id: i64) -> Result<()> {
        let (first, last) = session_rows(id);
        self.conn
            .prepare_cached("DELETE FROM fts WHERE rowid BETWEEN ?1 AND ?2")?
            .execute([first, last])?;
        Ok(())
    }

    fn delete(&mut self, id: i64) -> Result<()> {
        self.ensure_tx()?;
        self.clear_rows(id)?;
        self.conn
            .prepare_cached("DELETE FROM sessions WHERE id = ?1")?
            .execute([id])?;
        Ok(())
    }

    fn apply(
        &mut self,
        job: &Job,
        out: Output,
        summaries: Option<&HashMap<String, Summary>>,
    ) -> Result<i64> {
        self.ensure_tx()?;
        let Output {
            parsed: p,
            mut hidden,
            state_json,
            stamp,
            appended,
        } = out;
        let agent = job.agent.name();
        let sid = p.sid.unwrap_or_default();
        let mut cwd = p.cwd.unwrap_or_default();
        let mut title = p.title.unwrap_or_default();
        let mut auto_title = p.auto_title.unwrap_or_default();
        let first_prompt = p.first_prompt.unwrap_or_default();
        let last_prompt = p.last_prompt.unwrap_or_default();
        let model = p.model.unwrap_or_default();
        let started = p.started.unwrap_or(0);
        let n_messages = p.messages.len() as i64;

        let fresh = job.id.is_none() || !appended;
        let mut archived = stamp.archived;
        if fresh && let Some(s) = summaries.and_then(|m| m.get(&sid)) {
            if let Some(t) = &s.title {
                title = t.clone();
            }
            if let Some(t) = &s.auto_title {
                auto_title = t.clone();
            }
            if let Some(c) = &s.cwd {
                cwd = c.clone();
            }
            hidden |= s.hidden;
            if let Some(a) = s.archived {
                archived = a;
            }
        }

        let ino = stamp.ino as i64;
        let size = stamp.size as i64;
        let offset = stamp.offset as i64;
        let fields: [&dyn ToSql; 19] = [
            &archived,
            &sid,
            &cwd,
            &title,
            &auto_title,
            &first_prompt,
            &last_prompt,
            &model,
            &started,
            &p.n_user,
            &n_messages,
            &hidden,
            &stamp.updated,
            &ino,
            &size,
            &stamp.mtime_ns,
            &offset,
            &stamp.version,
            &state_json,
        ];

        // All three statements bind the same 19 session fields in identical order.
        let id = match job.id {
            None => self
                .conn
                .prepare_cached(
                    "INSERT INTO sessions(
                        file, chat, agent,
                        archived, sid, cwd, title, auto_title, first_prompt, last_prompt, model,
                        started, n_user, n_messages, hidden, updated, ino, size, mtime_ns,
                        offset, version, state
                     ) VALUES (
                        ?1, ?2, ?3,
                        ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                        ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19,
                        ?20, ?21, ?22
                     ) RETURNING id",
                )?
                .query_row(
                    params_from_iter(
                        [&job.file as &dyn ToSql, &job.chat, &agent]
                            .into_iter()
                            .chain(fields),
                    ),
                    |r| r.get(0),
                )?,
            Some(id) => {
                let sql = if !appended {
                    self.clear_rows(id)?;
                    "UPDATE sessions SET
                        archived = ?2, sid = ?3, cwd = ?4, title = ?5, auto_title = ?6,
                        first_prompt = ?7, last_prompt = ?8, model = ?9, started = ?10,
                        n_user = ?11, n_messages = ?12, hidden = ?13, updated = ?14,
                        ino = ?15, size = ?16, mtime_ns = ?17, offset = ?18,
                        version = ?19, state = ?20
                     WHERE id = ?1"
                } else {
                    "UPDATE sessions SET
                        archived = archived OR ?2,
                        sid = CASE WHEN ?3 <> '' THEN ?3 ELSE sid END,
                        cwd = CASE WHEN ?4 <> '' THEN ?4 ELSE cwd END,
                        title = CASE WHEN ?5 <> '' THEN ?5 ELSE title END,
                        auto_title = CASE WHEN ?6 <> '' THEN ?6 ELSE auto_title END,
                        first_prompt = CASE WHEN first_prompt = '' THEN ?7 ELSE first_prompt END,
                        last_prompt = CASE WHEN ?8 <> '' THEN ?8 ELSE last_prompt END,
                        model = CASE WHEN ?9 <> '' THEN ?9 ELSE model END,
                        started = CASE WHEN started = 0 THEN ?10 ELSE started END,
                        n_user = n_user + ?11,
                        n_messages = n_messages + ?12,
                        hidden = hidden OR ?13,
                        updated = ?14, ino = ?15, size = ?16, mtime_ns = ?17,
                        offset = ?18, version = ?19, state = ?20
                     WHERE id = ?1"
                };
                self.conn.prepare_cached(sql)?.execute(params_from_iter(
                    [&id as &dyn ToSql].into_iter().chain(fields),
                ))?;
                id
            }
        };
        if !hidden {
            // Write the meta row before the messages on fresh sessions so FTS5 inserts stay in
            // ascending rowid order (avoiding out-of-order segment flushes and extra commit work).
            let write_inline_meta = fresh && p.n_user > 0;
            if write_inline_meta || !p.messages.is_empty() {
                let mut insert = self
                    .conn
                    .prepare_cached("INSERT INTO fts(rowid, text) VALUES (?1, ?2)")?;
                if write_inline_meta {
                    let mut meta = self.meta_text(agent, &title, &auto_title, &cwd, &model);
                    // Phase 1 placeholders carry no message rows yet; include prompts in the
                    // temporary meta row so untitled chats remain searchable by their displayed
                    // title/excerpt until Phase 2 replaces it with full message rows.
                    if p.messages.is_empty() {
                        let _ = write!(meta, "\n{first_prompt}\n{last_prompt}");
                    }
                    insert.execute(params![meta_row(id), meta])?;
                }
                for (n, role, text) in &p.messages {
                    insert.execute(params![message_row(id, *n, *role), text])?;
                }
            }
        }
        if !fresh {
            self.touched.push(id);
        }
        Ok(id)
    }

    fn meta_text(
        &self,
        agent: &str,
        title: &str,
        auto_title: &str,
        cwd: &str,
        model: &str,
    ) -> String {
        let folder = strip_home(cwd, &self.home).unwrap_or(cwd);
        format!("{title}\n{auto_title}\n{folder}\n{agent} {model}")
    }

    fn write_meta(&self, id: i64) -> Result<()> {
        let row: Option<(String, String, String, String, String, bool, i64)> = self
            .conn
            .prepare_cached(
                "SELECT agent, title, auto_title, cwd, model, hidden, n_user
                 FROM sessions WHERE id = ?1",
            )?
            .query_row([id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })
            .optional()?;
        let Some((agent, title, auto_title, cwd, model, hidden, n_user)) = row else {
            return Ok(());
        };
        if hidden {
            return self.clear_rows(id);
        }
        let rowid = meta_row(id);
        if n_user == 0 {
            self.conn
                .prepare_cached("DELETE FROM fts WHERE rowid = ?1")?
                .execute([rowid])?;
            return Ok(());
        }
        let text = self.meta_text(&agent, &title, &auto_title, &cwd, &model);
        let old: Option<String> = self
            .conn
            .prepare_cached("SELECT text FROM fts WHERE rowid = ?1")?
            .query_row([rowid], |r| r.get(0))
            .optional()?;
        if old.as_deref() == Some(text.as_str()) {
            return Ok(());
        }
        self.conn
            .prepare_cached("DELETE FROM fts WHERE rowid = ?1")?
            .execute([rowid])?;
        self.conn
            .prepare_cached("INSERT INTO fts(rowid, text) VALUES (?1, ?2)")?
            .execute(params![rowid, text])?;
        Ok(())
    }

    fn apply_summaries(&mut self, agent: &str, by_sid: &HashMap<String, Summary>) -> Result<()> {
        if by_sid.is_empty() {
            return Ok(());
        }
        self.ensure_tx()?;
        let mut update = self.conn.prepare_cached(
            "UPDATE sessions
             SET title = COALESCE(?3, title),
                 auto_title = COALESCE(?4, auto_title),
                 cwd = COALESCE(?5, cwd),
                 hidden = hidden OR ?6,
                 archived = COALESCE(?7, archived)
             WHERE agent = ?1 AND sid = ?2
                AND (title, auto_title, cwd, hidden, archived)
                    <> (COALESCE(?3, title), COALESCE(?4, auto_title), COALESCE(?5, cwd), hidden OR ?6, COALESCE(?7, archived))
             RETURNING id",
        )?;
        for (sid, s) in by_sid {
            let ids = update.query_map(
                params![
                    agent,
                    sid,
                    s.title,
                    s.auto_title,
                    s.cwd,
                    s.hidden,
                    s.archived
                ],
                |r| r.get::<_, i64>(0),
            )?;
            for id in ids {
                self.touched.push(id?);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks(data: &[u8], block: usize) -> (Vec<String>, u64) {
        let mut seen = Vec::new();
        let mut buf = Vec::new();
        let never = AtomicBool::new(false);
        let BlockRead {
            read: total,
            tail_hash,
        } = read_blocks(data, &mut buf, block, true, &never, |_pos, buf, _eof| {
            let end = memchr::memrchr(b'\n', buf).map_or(0, |i| i + 1);
            seen.extend(
                crate::agents::lines(&buf[..end]).map(|l| String::from_utf8_lossy(l).into_owned()),
            );
            Some(end)
        })
        .unwrap();
        let total = total.unwrap();
        if let Some(hash) = tail_hash {
            let end = total as usize;
            let start = end.saturating_sub(TAIL as usize);
            assert_eq!(hash, parse::fnv(&data[start..end]));
        }
        (seen, total)
    }

    #[test]
    fn in_memory_tail_matches_file_bytes() {
        let big = format!("{}\n{}\n", "a".repeat(5000), "b".repeat(5000));
        let mut buf = Vec::new();
        let never = AtomicBool::new(false);
        for (from_start, block) in [
            (true, 16384),
            (true, 6000),
            (false, 16384),
            (false, 6000),
            (false, 500),
        ] {
            let BlockRead {
                read: total,
                tail_hash: hash,
            } = read_blocks(
                big.as_bytes(),
                &mut buf,
                block,
                from_start,
                &never,
                |_, b, _| Some(memchr::memrchr(b'\n', b).map_or(0, |i| i + 1)),
            )
            .unwrap();
            let end = total.unwrap() as usize;
            if let Some(h) = hash {
                assert_eq!(
                    h,
                    parse::fnv(&big.as_bytes()[end.saturating_sub(TAIL as usize)..end])
                );
            }
        }
    }

    #[test]
    fn lines_split_across_blocks_arrive_whole() {
        let data = b"one\ntwo two\nthree three three\nfour\n";
        for block in [18, 19, 23, 29, 64] {
            let (seen, total) = blocks(data, block);
            assert_eq!(
                seen,
                ["one", "two two", "three three three", "four"],
                "block {block}"
            );
            assert_eq!(total, data.len() as u64);
        }
    }

    #[test]
    fn a_line_longer_than_a_block_is_skipped() {
        let data = format!("short\n{}\nafter\n", "x".repeat(50));
        let (seen, total) = blocks(data.as_bytes(), 16);
        assert_eq!(seen, ["short", "after"]);
        assert_eq!(total, data.len() as u64);
    }

    #[test]
    fn an_unfinished_last_line_is_left_for_later() {
        for block in [5, 9, 4096] {
            assert_eq!(blocks(b"done\nhalf", block), (vec!["done".into()], 5));
        }
        assert_eq!(blocks(b"half", 4), (Vec::new(), 0));
        let long = format!("done\n{}", "x".repeat(50));
        assert_eq!(blocks(long.as_bytes(), 16), (vec!["done".into()], 5));
    }

    #[test]
    fn reading_ends_cleanly_before_a_block_is_full() {
        let (seen, total) = blocks(b"a\nb\n", 1 << 20);
        assert_eq!((seen.len(), total), (2, 4));
    }

    #[test]
    fn a_busy_index_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let conn = open(&path).unwrap();
        conn.execute(
            "INSERT INTO sessions(file, agent) VALUES ('marker', 'claude')",
            [],
        )
        .unwrap();
        conn.execute("UPDATE meta SET v = 'old' WHERE k = 'version'", [])
            .unwrap();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();

        let err = open_with(&path, Duration::from_millis(50)).unwrap_err();
        assert!(!is_corrupt(&err), "{err:#}");
        conn.execute_batch("COMMIT").unwrap();
        let marker: i64 = conn
            .query_row(
                "SELECT count(*) FROM sessions WHERE file = 'marker'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(marker, 1, "the index was thrown away");
    }
}
