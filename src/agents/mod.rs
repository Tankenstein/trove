use std::borrow::Cow;
use std::fmt;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::env::Env;

pub mod agy;
pub mod claude;
pub mod codex;
pub mod copilot;
pub mod gemini;
pub mod opencode;
pub mod pi;

// To support another agent, implement `Agent` for it and list it here.
pub static AGENTS: &[&dyn Agent] = &[
    &claude::Claude,
    &codex::Codex,
    &opencode::OpenCode,
    &copilot::Copilot,
    &pi::Pi,
    &gemini::Gemini,
    &agy::Agy,
];

pub fn by_name(name: &str) -> Option<&'static dyn Agent> {
    AGENTS.iter().copied().find(|a| a.name() == name)
}

pub trait Agent: Sync {
    fn name(&self) -> &'static str;

    fn color(&self) -> u8;

    fn roots(&self, env: &Env) -> Vec<PathBuf>;

    /// Called for every candidate root: returns nothing for directories that aren't this agent's.
    fn stores(&self, root: &Path) -> Vec<Store>;

    /// Finds the chats' files in a store: a file per chat, or the databases.
    fn chats(&self, store: &Path, found: &mut dyn FnMut(PathBuf));

    fn format(&self) -> Format<'_>;

    /// Files that say more about chats than the chats' own files, like names given later. Only
    /// called for roots that have at least one store, and read with `summaries` whenever they
    /// change.
    fn summary_files(&self, _root: &Path) -> Vec<PathBuf> {
        Vec::new()
    }

    /// By chat id; later entries win. `None` if the file can't be read now.
    fn summaries(&self, _file: &Path) -> Option<Vec<(String, Summary)>> {
        Some(Vec::new())
    }

    /// Summary updates to apply when a previously-indexed summary file is deleted (e.g. clearing a
    /// sidecar `archived` flag).
    fn removed_summaries(&self, _file: &Path) -> Vec<(String, Summary)> {
        Vec::new()
    }

    /// When a summary file only describes one known chat id (like a per-chat sidecar), returning
    /// that id lets the indexer skip reading unrelated sidecars when a new chat appears.
    fn summary_session_id(&self, _file: &Path) -> Option<String> {
        None
    }

    fn model_label(&self, model: &str) -> String {
        short_model(model)
    }

    /// Runs in the chat's folder. `file` is the chat's file, or the database it's in.
    fn resume(&self, id: &str, file: &Path) -> Vec<String>;
}

impl fmt::Debug for dyn Agent {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A directory of chat files (or databases) belonging to an agent.
pub struct Store {
    pub path: PathBuf,
    pub archived: bool,
}

impl Store {
    pub fn active(path: PathBuf) -> Self {
        Store {
            path,
            archived: false,
        }
    }

    pub fn archived(path: PathBuf) -> Self {
        Store {
            path,
            archived: true,
        }
    }
}

pub enum Format<'a> {
    /// A file of JSON lines per chat, normally appended to (in-place rewrites are detected).
    Lines(&'a dyn Lines),
    /// All chats in one SQLite database.
    Database(&'a dyn Database),
}

pub trait Lines: Sync {
    /// The chat's id, if its file name has it.
    fn session_id(&self, file: &Path) -> Option<String>;

    /// Reads what the first line of a chat file says about the chat as a whole, like a header
    /// line. Called once, at the start of the file.
    fn start_header(&self, _file: &Path, _first_line: &[u8]) -> Header {
        Header::default()
    }

    /// Resolves the chat's folder when the first line doesn't settle it (e.g. Claude Code's
    /// launch folder). Called per block with the folder known so far.
    fn resolve_cwd(&self, _file: &Path, _data: &[u8], _cwd: &str) -> Option<String> {
        None
    }

    /// Lines are parsed in parallel, so this can't depend on other lines; see `start_header`.
    fn line(&self, line: &[u8]) -> Option<Event>;

    /// Whether each message is logged more than once, so repeats should be dropped.
    fn repeats_messages(&self) -> bool {
        false
    }
}

pub trait Database: Sync {
    /// Every chat in a database, with a version that changes whenever the chat does. `None` if
    /// the database can't be read now.
    fn versions(&self, conn: &Connection) -> Option<Vec<(String, i64)>>;

    fn read(&self, conn: &Connection, id: &str) -> Option<Chat>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

pub enum Event {
    Msg(Msg),
    Title(String),
    AutoTitle(String),
    Model(String),
}

pub struct Msg {
    pub role: Role,
    pub text: String,
    pub at: Option<i64>,
    pub model: Option<String>,
    /// The folder it was written in, if the chat's header doesn't say.
    pub folder: Option<String>,
}

impl Msg {
    pub fn new(role: Role, text: String) -> Msg {
        Msg {
            role,
            text,
            at: None,
            model: None,
            folder: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct Header {
    pub id: Option<String>,
    pub cwd: Option<String>,
    pub started: Option<i64>,
    pub model: Option<String>,
    pub title: Option<String>,
    pub auto_title: Option<String>,
    /// Chats run by other chats, like subagents' and reviews', aren't listed.
    pub hidden: bool,
}

/// A chat read whole, from a database.
#[derive(Debug, Default)]
pub struct Chat {
    pub cwd: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub started: Option<i64>,
    pub updated: i64,
    pub archived: bool,
    pub hidden: bool,
    pub messages: Vec<(Role, String)>,
}

/// What a summary file says about a chat. Only what's given replaces what the chat's file says.
#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub title: Option<String>,
    pub auto_title: Option<String>,
    pub cwd: Option<String>,
    pub hidden: bool,
    pub archived: Option<bool>,
}

impl Summary {
    /// Merges a later summary entry for the same chat: non-empty fields replace earlier ones,
    /// `hidden` is sticky, and later `archived` values win.
    pub fn merge(&mut self, other: Summary) {
        if let Some(t) = other.title.as_deref().and_then(clean) {
            self.title = Some(t);
        }
        if let Some(t) = other.auto_title.as_deref().and_then(clean) {
            self.auto_title = Some(t);
        }
        if let Some(c) = other.cwd.as_deref().and_then(clean_cwd) {
            self.cwd = Some(c);
        }
        self.hidden |= other.hidden;
        if let Some(a) = other.archived {
            self.archived = Some(a);
        }
    }
}

/// Read-only, since the agent may be writing to it.
pub fn open_db(db: &Path) -> Option<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db, flags).ok()?;
    conn.busy_timeout(Duration::from_secs(2)).ok()?;
    Some(conn)
}

/// Whether a SQLite error indicates a missing table or column (for schema-version fallbacks).
pub(super) fn is_schema_error(err: &rusqlite::Error) -> bool {
    match err {
        rusqlite::Error::SqlInputError { error, msg, .. } => {
            error.code == rusqlite::ErrorCode::Unknown && msg.starts_with("no such ")
        }
        rusqlite::Error::SqliteFailure(error, Some(msg)) => {
            error.code == rusqlite::ErrorCode::Unknown && msg.starts_with("no such ")
        }
        _ => false,
    }
}

/// The most text kept of a message.
pub const MAX_TEXT: usize = 16 * 1024;

/// Unescaped JSON string bytes: borrowed zero-copy when unescaped, owned on rare `\uXXXX` escapes.
pub type JsonStr<'a> = Cow<'a, [u8]>;

/// Result of a single-pass top-level JSON probe for either a marker key (`Flag`) or a string
/// discriminator (`Str`).
pub enum TopLevel<'a> {
    Flag,
    Str(JsonStr<'a>),
}

/// Result of walking a JSON object's top-level keys with [`walk_top_level`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Walk<R> {
    /// The visitor stopped early with `R`.
    Break(R),
    /// Reached the matching closing `}` with only trailing whitespace afterward.
    Done,
    /// Input was truncated or syntactically invalid before finishing.
    Invalid,
}

/// Visits each top-level `(key, value_start)` in a JSON object using SIMD string/value skipping.
/// The visitor returns `ControlFlow::Break(result)` to stop early, `ControlFlow::Continue(Some(end))`
/// when it already consumed the value, or `ControlFlow::Continue(None)` to let the walker skip it.
pub(super) fn walk_top_level<R>(
    line: &[u8],
    mut visit: impl FnMut(&[u8], usize) -> ControlFlow<R, Option<usize>>,
) -> Walk<R> {
    let mut i = skip_ws(line, 0);
    if line.get(i) != Some(&b'{') {
        return Walk::Invalid;
    }
    i = skip_ws(line, i + 1);
    if line.get(i) == Some(&b'}') {
        return if skip_ws(line, i + 1) == line.len() {
            Walk::Done
        } else {
            Walk::Invalid
        };
    }
    loop {
        if line.get(i) != Some(&b'"') {
            return Walk::Invalid;
        }
        let k_start = i;
        let Some((k_end, k_escaped)) = find_string_end(line, k_start + 1) else {
            return Walk::Invalid;
        };
        i = skip_ws(line, k_end + 1);
        if line.get(i) != Some(&b':') {
            return Walk::Invalid;
        }
        let v_start = skip_ws(line, i + 1);
        let Some(key) = unescape_json_str(&line[k_start..=k_end], k_escaped) else {
            return Walk::Invalid;
        };
        let v_end = match visit(&key, v_start) {
            ControlFlow::Break(res) => return Walk::Break(res),
            ControlFlow::Continue(Some(end)) => end,
            ControlFlow::Continue(None) => match skip_value(line, v_start) {
                Some(end) => end,
                None => return Walk::Invalid,
            },
        };
        i = skip_ws(line, v_end);
        match line.get(i) {
            Some(&b',') => i = skip_ws(line, i + 1),
            Some(&b'}') => {
                return if skip_ws(line, i + 1) == line.len() {
                    Walk::Done
                } else {
                    Walk::Invalid
                };
            }
            _ => return Walk::Invalid,
        }
    }
}

/// Returns the raw JSON value bytes for a top-level key in a JSON object, skipping nested values
/// with SIMD string scanning. Handles JSON whitespace around `:` and avoids false positives from
/// nested fields or strings.
pub fn top_level_field<'a>(line: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    match walk_top_level(line, |k, v_start| {
        if k == key {
            ControlFlow::Break(skip_value(line, v_start).map(|end| &line[v_start..end]))
        } else {
            ControlFlow::Continue(None)
        }
    }) {
        Walk::Break(v) => v,
        Walk::Done | Walk::Invalid => None,
    }
}

/// Returns the unquoted bytes of a top-level JSON string field (stopping as soon as the key is
/// found, without scanning the rest of the line).
pub fn top_level_str<'a>(line: &'a [u8], key: &[u8]) -> Option<JsonStr<'a>> {
    match walk_top_level(line, |k, v_start| {
        if k == key {
            ControlFlow::Break(read_json_str(line, v_start).map(|(val, _)| val))
        } else {
            ControlFlow::Continue(None)
        }
    }) {
        Walk::Break(v) => v,
        Walk::Done | Walk::Invalid => None,
    }
}

/// Single-pass lookup for a top-level string discriminator (`str_key`, e.g. `"type"`) and an
/// associated object/array field (`field_key`, e.g. `"message"` or `"payload"`). Stops immediately
/// when `str_key` doesn't satisfy `keep` (skipping any huge trailing payload unread), and captures
/// `field_key` in the same pass if it precedes `str_key`.
pub fn top_level_str_and_field<'a>(
    line: &'a [u8],
    str_key: &[u8],
    field_key: &[u8],
    keep: impl Fn(&[u8]) -> bool,
) -> Option<(JsonStr<'a>, Option<&'a [u8]>)> {
    let mut kind: Option<Cow<'a, [u8]>> = None;
    let mut field: Option<&'a [u8]> = None;
    match walk_top_level(line, |k, v_start| {
        if k == str_key {
            let Some((val, end)) = read_json_str(line, v_start) else {
                return ControlFlow::Break(None);
            };
            if !keep(&val) {
                return ControlFlow::Break(None);
            }
            if field.is_some() {
                return ControlFlow::Break(Some((val, field)));
            }
            kind = Some(val);
            ControlFlow::Continue(Some(end))
        } else if k == field_key {
            let Some(end) = skip_value(line, v_start) else {
                return ControlFlow::Break(None);
            };
            field = Some(&line[v_start..end]);
            if let Some(val) = kind.take() {
                return ControlFlow::Break(Some((val, field)));
            }
            ControlFlow::Continue(Some(end))
        } else {
            ControlFlow::Continue(None)
        }
    }) {
        Walk::Break(early) => early,
        Walk::Done => kind.map(|k| (k, field)),
        Walk::Invalid => None,
    }
}

/// Single-pass probe over a JSON object's top-level keys: stops immediately with `TopLevel::Flag`
/// when `flag_key` is found, or `TopLevel::Str` when string field `str_key` is found.
pub fn top_level_flag_or_str<'a>(
    line: &'a [u8],
    flag_key: &[u8],
    str_key: &[u8],
) -> Option<TopLevel<'a>> {
    match walk_top_level(line, |k, v_start| {
        if k == flag_key {
            ControlFlow::Break(Some(TopLevel::Flag))
        } else if k == str_key {
            ControlFlow::Break(read_json_str(line, v_start).map(|(val, _)| TopLevel::Str(val)))
        } else {
            ControlFlow::Continue(None)
        }
    }) {
        Walk::Break(v) => v,
        Walk::Done | Walk::Invalid => None,
    }
}

/// Whether a JSON object contains `key` at the top level (stops immediately without skipping the
/// value).
pub fn has_top_level_key(line: &[u8], key: &[u8]) -> bool {
    matches!(
        walk_top_level(line, |k, _| {
            if k == key {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(None)
            }
        }),
        Walk::Break(())
    )
}

/// Whether raw JSON message `content` (a string, a content block object, or an array of
/// strings/blocks) contains at least one text block.
pub(super) fn has_text_block(content: &[u8]) -> bool {
    content.starts_with(b"\"")
        || (content.starts_with(b"{") && is_text_block_obj(content))
        || json_array_any(content, |elem| {
            elem.starts_with(b"\"") || is_text_block_obj(elem)
        })
}

fn is_text_block_obj(obj: &[u8]) -> bool {
    let mut has_text = false;
    let mut ok_type = true;
    matches!(
        walk_top_level(obj, |k, v_start| {
            if k == b"text" {
                if obj.get(v_start) == Some(&b'"') {
                    has_text = true;
                }
                ControlFlow::Continue(None)
            } else if k == b"type" {
                let Some((val, end)) = read_json_str(obj, v_start) else {
                    if obj.get(v_start..v_start + 4) == Some(b"null")
                        && is_json_delim(obj.get(v_start + 4))
                    {
                        return ControlFlow::Continue(Some(v_start + 4));
                    }
                    ok_type = false;
                    return ControlFlow::Break(());
                };
                if val.as_ref() != b"text" {
                    ok_type = false;
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(Some(end))
            } else {
                ControlFlow::Continue(None)
            }
        }),
        Walk::Done
    ) && has_text
        && ok_type
}

/// Calls `pred` on each raw JSON element of a top-level JSON array `[...]`, stopping as soon as
/// `pred` returns `true`.
pub fn json_array_any(array: &[u8], mut pred: impl FnMut(&[u8]) -> bool) -> bool {
    let mut i = skip_ws(array, 0);
    if array.get(i) != Some(&b'[') {
        return false;
    }
    i += 1;
    loop {
        i = skip_ws(array, i);
        if matches!(array.get(i), Some(&b']') | None) {
            return false;
        }
        let Some(end) = skip_value(array, i) else {
            return false;
        };
        if pred(&array[i..end]) {
            return true;
        }
        i = skip_ws(array, end);
        match array.get(i) {
            Some(&b',') => i += 1,
            _ => return false,
        }
    }
}

#[inline]
fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while let Some(&c) = b.get(i) {
        if matches!(c, b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        } else {
            break;
        }
    }
    i
}

/// Byte index of the closing `"` for a JSON string whose contents start at `i`, plus whether any
/// backslash escape was encountered.
fn find_string_end(b: &[u8], mut i: usize) -> Option<(usize, bool)> {
    let mut escaped = false;
    while let Some(offset) = memchr::memchr2(b'"', b'\\', &b[i..]) {
        let at = i + offset;
        if b[at] == b'"' {
            return Some((at, escaped));
        }
        escaped = true;
        i = at + 2;
        if i > b.len() {
            return None;
        }
    }
    None
}

#[inline]
fn unescape_json_str<'a>(raw: &'a [u8], escaped: bool) -> Option<Cow<'a, [u8]>> {
    if !escaped {
        return Some(Cow::Borrowed(&raw[1..raw.len() - 1]));
    }
    serde_json::from_slice::<String>(raw)
        .ok()
        .map(|s| Cow::Owned(s.into_bytes()))
}

#[inline]
pub(super) fn read_json_str<'a>(line: &'a [u8], v_start: usize) -> Option<(Cow<'a, [u8]>, usize)> {
    if line.get(v_start) != Some(&b'"') {
        return None;
    }
    let (v_end, escaped) = find_string_end(line, v_start + 1)?;
    let val = unescape_json_str(&line[v_start..=v_end], escaped)?;
    Some((val, v_end + 1))
}

#[inline]
fn is_json_delim(b: Option<&u8>) -> bool {
    matches!(
        b,
        None | Some(b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
    )
}

#[inline]
pub(super) fn read_json_bool(line: &[u8], v_start: usize) -> Option<(bool, usize)> {
    if line.get(v_start..v_start + 4) == Some(b"true") && is_json_delim(line.get(v_start + 4)) {
        Some((true, v_start + 4))
    } else if line.get(v_start..v_start + 5) == Some(b"false")
        && is_json_delim(line.get(v_start + 5))
    {
        Some((false, v_start + 5))
    } else {
        None
    }
}

/// Skips one JSON value starting at `start`, returning the index immediately after it.
pub(super) fn skip_value(b: &[u8], start: usize) -> Option<usize> {
    match *b.get(start)? {
        b'"' => find_string_end(b, start + 1).map(|(end, _)| end + 1),
        open @ (b'{' | b'[') => {
            let close = if open == b'{' { b'}' } else { b']' };
            let mut depth = 1usize;
            let mut i = start + 1;
            while let Some(offset) = memchr::memchr3(b'"', open, close, &b[i..]) {
                let at = i + offset;
                match b[at] {
                    b'"' => i = find_string_end(b, at + 1)?.0 + 1,
                    c if c == open => {
                        depth += 1;
                        i = at + 1;
                    }
                    _ => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(at + 1);
                        }
                        i = at + 1;
                    }
                }
            }
            None
        }
        b't' => (b.get(start..start + 4) == Some(b"true") && is_json_delim(b.get(start + 4)))
            .then_some(start + 4),
        b'f' => (b.get(start..start + 5) == Some(b"false") && is_json_delim(b.get(start + 5)))
            .then_some(start + 5),
        b'n' => (b.get(start..start + 4) == Some(b"null") && is_json_delim(b.get(start + 4)))
            .then_some(start + 4),
        b'-' | b'0'..=b'9' => {
            let mut i = start + 1;
            while let Some(&c) = b.get(i) {
                if matches!(c, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                    break;
                }
                if !matches!(c, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') {
                    return None;
                }
                i += 1;
            }
            Some(i)
        }
        _ => None,
    }
}

pub fn walk(dir: &Path, depth: usize, found: &mut dyn FnMut(PathBuf)) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_dir = match entry.file_type() {
            Ok(t) if t.is_symlink() => path.is_dir(),
            Ok(t) => t.is_dir(),
            Err(_) => false,
        };
        if !is_dir {
            found(path);
        } else if depth > 0 {
            subdirs.push(path);
        }
    }
    if subdirs.len() >= 8 {
        let batches: Vec<Vec<PathBuf>> = subdirs
            .into_par_iter()
            .map(|sub| {
                let mut out = Vec::new();
                walk(&sub, depth - 1, &mut |p| out.push(p));
                out
            })
            .collect();
        for path in batches.into_iter().flatten() {
            found(path);
        }
    } else {
        for sub in subdirs {
            walk(&sub, depth - 1, found);
        }
    }
}

pub fn lines(body: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = body;
    std::iter::from_fn(move || {
        while !rest.is_empty() {
            let (line, next) = match memchr::memchr(b'\n', rest) {
                Some(i) => (&rest[..i], &rest[i + 1..]),
                None => (rest, &rest[rest.len()..]),
            };
            rest = next;
            if !line.is_empty() {
                return Some(line);
            }
        }
        None
    })
}

pub fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

pub fn file_name(path: &Path) -> &str {
    path.file_name().and_then(|n| n.to_str()).unwrap_or("")
}

pub fn timestamp(s: &str) -> Option<i64> {
    s.parse::<jiff::Timestamp>().ok().map(|t| t.as_second())
}

struct ExtractedText(Option<String>);

enum FieldKind {
    Unset,
    Text,
    Other,
}

/// Accepts a JSON string as `Some(Cow)`, ignores any other JSON value as `None` without failing.
struct OptString<'de>(Option<Cow<'de, str>>);

impl<'de> Deserialize<'de> for OptString<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Option<Cow<'de, str>>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("optional string")
            }
            fn visit_borrowed_str<E: serde::de::Error>(
                self,
                v: &'de str,
            ) -> Result<Self::Value, E> {
                Ok(Some(Cow::Borrowed(v)))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Some(Cow::Owned(v.to_owned())))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(Some(Cow::Owned(v)))
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(None)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(None)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(None)
            }
        }
        deserializer.deserialize_any(V).map(OptString)
    }
}

/// Parses a block's `"type"` field: `"text"` or `null` keeps the block; anything else rejects it.
struct BlockType(FieldKind);

impl<'de> Deserialize<'de> for BlockType {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = FieldKind;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("block type")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(if v == "text" {
                    FieldKind::Text
                } else {
                    FieldKind::Other
                })
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(FieldKind::Unset)
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(FieldKind::Unset)
            }
            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(FieldKind::Other)
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(FieldKind::Other)
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(FieldKind::Other)
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(FieldKind::Other)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(FieldKind::Other)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(FieldKind::Other)
            }
        }
        deserializer.deserialize_any(V).map(BlockType)
    }
}

fn extract_block_text<'de, A: serde::de::MapAccess<'de>>(
    mut map: A,
) -> Result<Option<Cow<'de, str>>, A::Error> {
    let mut kind = FieldKind::Unset;
    let mut text: Option<Cow<'de, str>> = None;
    while let Some(key) = map.next_key::<Cow<'de, str>>()? {
        match key.as_ref() {
            "type" => kind = map.next_value::<BlockType>()?.0,
            "text" => text = map.next_value::<OptString<'de>>()?.0,
            _ => {
                map.next_value::<serde::de::IgnoredAny>()?;
            }
        }
    }
    Ok(matches!(kind, FieldKind::Unset | FieldKind::Text)
        .then_some(text)
        .flatten())
}

struct AppendItem<'a> {
    out: &'a mut String,
    any: &'a mut bool,
}

impl AppendItem<'_> {
    fn push(&mut self, s: &str) {
        if *self.any {
            self.out.push('\n');
        }
        self.out.push_str(s);
        *self.any = true;
    }
}

impl<'de> serde::de::DeserializeSeed<'de> for AppendItem<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for AppendItem<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("string or content block")
    }

    fn visit_str<E: serde::de::Error>(mut self, v: &str) -> Result<(), E> {
        self.push(v);
        Ok(())
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(mut self, map: A) -> Result<(), A::Error> {
        if let Some(text) = extract_block_text(map)? {
            self.push(&text);
        }
        Ok(())
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

impl<'de> Deserialize<'de> for ExtractedText {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Option<String>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("string, content block, or list of blocks")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Some(v.to_owned()))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(Some(v))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                Ok(extract_block_text(map)?.map(Cow::into_owned))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = String::new();
                let mut any = false;
                while seq
                    .next_element_seed(AppendItem {
                        out: &mut out,
                        any: &mut any,
                    })?
                    .is_some()
                {}
                Ok(any.then_some(out))
            }
        }
        deserializer.deserialize_any(V).map(ExtractedText)
    }
}

/// Message content that's a string, a single block object, or a list of strings/blocks, as text:
/// the text entries joined. `None` if there's no text. Streams past non-text blocks and unknown
/// fields without buffering them.
pub fn text_of(content: &RawValue) -> Option<String> {
    serde_json::from_str::<ExtractedText>(content.get()).ok()?.0
}

/// Text trimmed and cut to `MAX_TEXT`, or `None` if there's none.
pub fn clean(text: &str) -> Option<String> {
    let t = text.trim();
    (!t.is_empty()).then(|| truncate(t, MAX_TEXT).to_owned())
}

/// A trimmed, non-empty absolute folder path, or `None`.
pub fn clean_cwd(path: &str) -> Option<String> {
    let p = clean(path)?;
    Path::new(&p).is_absolute().then_some(p)
}

/// A prompt's text, or `None` if the agent wrote it: a message that's only a wrapper tag, like
/// `<environment_context>…</environment_context>`.
pub fn prompt(text: &str) -> Option<String> {
    let t = text.trim();
    if wrapper_tag(t) {
        return None;
    }
    clean(t)
}

fn wrapper_tag(t: &str) -> bool {
    let mut rest = t;
    while let Some(after) = rest.strip_prefix('<') {
        let Some(end) = after.find(['>', ' ', '/']) else {
            return false;
        };
        let tag = &after[..end];
        let valid = !tag.starts_with(['_', '-'])
            && tag.contains(['_', '-'])
            && tag
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
        if !valid {
            return false;
        }
        let Some(gt) = after[end..].find('>') else {
            return false;
        };
        // Reject paths like `<my-org/my-repo>`: `/` immediately after the tag name is only valid
        // as a self-closing `<my-tag/>`.
        if after.as_bytes()[end] == b'/' && gt != 1 {
            return false;
        }
        let open_end = end + gt;
        if after[..open_end].ends_with('/') {
            rest = after[open_end + 1..].trim_start();
            if rest.is_empty() {
                return true;
            }
            continue;
        }
        let close = format!("</{tag}>");
        match after[open_end + 1..].find(&close) {
            Some(i) => {
                rest = after[open_end + 1 + i + close.len()..].trim_start();
                if rest.is_empty() {
                    return true;
                }
            }
            None => return true,
        }
    }
    false
}

pub fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Formats a raw model identifier into a compact, readable label:
/// `claude-opus-5-5` → `opus 5.5`, `claude-3-5-sonnet-20241022` → `sonnet 3.5`,
/// `gemini-2.5-pro-preview-06-05` → `gemini 2.5 pro`, `gpt-5.3-codex` → `gpt-5.3 codex`,
/// `o4-mini-2025-04-16` → `o4-mini`.
pub fn short_model(model: &str) -> String {
    let raw = model.trim();
    if raw.is_empty() {
        return String::new();
    }
    let s = raw.split('[').next().unwrap_or(raw).trim();
    // Strip routing/provider paths like `anthropic/`, `google/`, `publishers/google/models/`.
    let s = s
        .rsplit_once('/')
        .map_or(s, |(_, rest)| if rest.is_empty() { s } else { rest });
    let s = strip_vendor_dot(s);
    // Strip Vertex `@YYYYMMDD` or `@001` tags.
    let s = s
        .split_once('@')
        .map_or(s, |(base, _)| if base.is_empty() { s } else { base });
    let (s, had_bedrock_rev, extra_tag) = strip_colon_tag(s);

    let mut parts: Vec<&str> = s.split('-').filter(|p| !p.is_empty()).collect();
    if let Some(tag) = extra_tag {
        parts.push(tag);
    }
    if parts.is_empty() {
        return raw.to_owned();
    }

    // Drop inline release-channel tags (`preview`, `exp`, `experimental`) and date stamps.
    let mut clean = Vec::with_capacity(parts.len());
    clean.push(parts[0]);
    let mut i = 1;
    while i < parts.len() {
        if is_release_channel(parts[i]) {
            i += 1;
            if i + 2 < parts.len() && is_iso_date(parts[i], parts[i + 1], parts[i + 2]) {
                i += 3;
            } else if i < parts.len() && (is_compact_date(parts[i]) || is_mmdd(parts[i])) {
                i += 1;
            } else if i + 1 < parts.len()
                && is_month(parts[i])
                && (is_year(parts[i + 1]) || is_day(parts[i + 1]))
            {
                i += 2;
            }
        } else if i + 2 < parts.len() && is_iso_date(parts[i], parts[i + 1], parts[i + 2]) {
            i += 3;
        } else if is_compact_date(parts[i]) {
            i += 1;
        } else {
            clean.push(parts[i]);
            i += 1;
        }
    }

    // Peel trailing date stamps, zero-padded revisions, `latest`, and Bedrock `-vN` suffixes.
    while clean.len() > 1 {
        let n = clean.len();
        if n >= 4 && is_iso_date(clean[n - 3], clean[n - 2], clean[n - 1]) {
            clean.truncate(n - 3);
        } else if (n >= 3 && is_month(clean[n - 2]) && is_year(clean[n - 1]))
            || (n >= 4
                && is_month(clean[n - 2])
                && is_day(clean[n - 1])
                && !is_short_digits(clean[n - 3])
                && clean[..n - 2]
                    .iter()
                    .any(|p| p.bytes().any(|b| b.is_ascii_digit())))
        {
            clean.truncate(n - 2);
        } else if is_compact_date(clean[n - 1])
            || is_leading_zero_mmdd(clean[n - 1])
            || is_revision_digits(clean[n - 1])
            || clean[n - 1].eq_ignore_ascii_case("latest")
            || clean[n - 1].eq_ignore_ascii_case("maas")
            || (is_version_suffix(clean[n - 1])
                && ((had_bedrock_rev && n > 2)
                    || clean[..n - 1]
                        .iter()
                        .any(|p| p.bytes().any(|b| b.is_ascii_digit()))))
        {
            clean.pop();
        } else {
            break;
        }
    }

    let formatted = format_model(&clean);
    if formatted.is_empty() {
        raw.to_owned()
    } else {
        formatted
    }
}

fn strip_vendor_dot(s: &str) -> &str {
    const VENDORS: &[&str] = &[
        "anthropic",
        "google",
        "openai",
        "meta",
        "amazon",
        "mistral",
        "cohere",
        "deepseek",
        "qwen",
        "ai21",
        "stability",
    ];
    let bytes = s.as_bytes();
    let mut start = 0;
    while let Some(rel) = bytes[start..].iter().position(|&b| b == b'.') {
        let dot = start + rel;
        let seg = &s[start..dot];
        let rest = &s[dot + 1..];
        if !rest.is_empty() && VENDORS.iter().any(|v| seg.eq_ignore_ascii_case(v)) {
            return rest;
        }
        // Walk dotted region/vendor prefixes (including hyphenated regions like `us-gov.anthropic.`).
        if !seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            break;
        }
        start = dot + 1;
    }
    s
}

fn strip_colon_tag(s: &str) -> (&str, bool, Option<&str>) {
    let Some((base, tag)) = s.rsplit_once(':') else {
        return (s, false, None);
    };
    if base.is_empty() {
        return (s, false, None);
    }
    if !tag.is_empty() && tag.bytes().all(|b| b.is_ascii_digit()) {
        return (base, true, None);
    }
    const ROUTING_TAGS: &[&str] = &[
        "free", "beta", "exacto", "extended", "nitro", "floor", "online",
    ];
    if ROUTING_TAGS.iter().any(|t| tag.eq_ignore_ascii_case(t)) {
        return (base, false, None);
    }
    if tag.eq_ignore_ascii_case("thinking") {
        return (base, false, Some(tag));
    }
    (s, false, None)
}

fn is_release_channel(s: &str) -> bool {
    s.eq_ignore_ascii_case("preview")
        || s.eq_ignore_ascii_case("exp")
        || s.eq_ignore_ascii_case("experimental")
}

fn is_year(s: &str) -> bool {
    s.len() == 4 && s.starts_with("20") && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_month(s: &str) -> bool {
    s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()) && matches!(s.parse::<u8>(), Ok(1..=12))
}

fn is_day(s: &str) -> bool {
    s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()) && matches!(s.parse::<u8>(), Ok(1..=31))
}

fn is_iso_date(y: &str, m: &str, d: &str) -> bool {
    is_year(y) && is_month(m) && is_day(d)
}

fn is_compact_date(s: &str) -> bool {
    s.len() == 8
        && s.bytes().all(|b| b.is_ascii_digit())
        && is_year(&s[..4])
        && is_month(&s[4..6])
        && is_day(&s[6..8])
}

fn is_mmdd(s: &str) -> bool {
    s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()) && is_month(&s[..2]) && is_day(&s[2..4])
}

fn is_leading_zero_mmdd(s: &str) -> bool {
    s.starts_with('0') && is_mmdd(s)
}

fn is_revision_digits(s: &str) -> bool {
    s.len() == 3 && s.starts_with("00") && s.as_bytes()[2].is_ascii_digit()
}

fn is_version_suffix(s: &str) -> bool {
    let bytes = s.as_bytes();
    (2..=3).contains(&bytes.len())
        && bytes[0].eq_ignore_ascii_case(&b'v')
        && bytes[1..].iter().all(u8::is_ascii_digit)
}

fn is_version_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && s.bytes().any(|b| b.is_ascii_digit())
}

fn is_short_digits(s: &str) -> bool {
    (1..=2).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn format_model(tokens: &[&str]) -> String {
    if tokens.is_empty() {
        return String::new();
    }
    if tokens[0].eq_ignore_ascii_case("claude") && tokens.len() > 1 {
        return format_claude(tokens[0], &tokens[1..]);
    }
    if tokens[0].eq_ignore_ascii_case("gemini") && tokens.len() > 1 {
        return format_gemini(tokens);
    }
    if tokens[0].eq_ignore_ascii_case("gpt") && tokens.len() > 1 {
        return format_gpt(tokens);
    }
    tokens.join("-")
}

fn format_claude(family: &str, rest: &[&str]) -> String {
    let mut tier: Vec<&str> = Vec::new();
    let mut version: Vec<&str> = Vec::new();
    let mut tail: Vec<&str> = Vec::new();
    if is_version_token(rest[0]) || is_version_suffix(rest[0]) {
        // Legacy order: `3-5-sonnet`, `3-7-sonnet-thinking`, `2.1`, `v2`.
        let mut i = 0;
        while i < rest.len() && (is_version_token(rest[i]) || is_version_suffix(rest[i])) {
            version.push(rest[i]);
            i += 1;
        }
        if i < rest.len() {
            tier.push(rest[i]);
            tail.extend_from_slice(&rest[i + 1..]);
        } else {
            tier.push(family);
        }
    } else {
        // Current order: `opus-4-6`, `opus-4-6-thinking`, `sonnet-4.5`, `opus-5`.
        let mut i = 0;
        while i < rest.len() && !is_version_token(rest[i]) {
            tier.push(rest[i]);
            i += 1;
        }
        while i < rest.len() && is_version_token(rest[i]) {
            version.push(rest[i]);
            i += 1;
        }
        tail.extend_from_slice(&rest[i..]);
    }
    let mut out = Vec::new();
    if !tier.is_empty() {
        out.push(tier.join(" "));
    }
    if !version.is_empty() {
        out.push(version.join("."));
    }
    if !tail.is_empty() {
        out.push(tail.join(" "));
    }
    out.join(" ")
}

fn format_gemini(tokens: &[&str]) -> String {
    let mut out = Vec::with_capacity(tokens.len());
    out.push(tokens[0].to_owned());
    let mut i = 1;
    // Only dot-join consecutive short digits immediately after `gemini` (e.g. `4-0` → `4.0`).
    if i < tokens.len() && is_short_digits(tokens[i]) && !tokens[i].starts_with('0') {
        let start = i;
        while i < tokens.len() && is_short_digits(tokens[i]) {
            i += 1;
        }
        out.push(tokens[start..i].join("."));
    }
    while i < tokens.len() {
        out.push(tokens[i].to_owned());
        i += 1;
    }
    out.join(" ")
}

fn format_gpt(tokens: &[&str]) -> String {
    let head = format!("{}-{}", tokens[0], tokens[1]);
    if tokens.len() == 2 {
        head
    } else {
        format!("{head} {}", tokens[2..].join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuids() {
        assert!(is_uuid("0f1e2d3c-4b5a-4968-8778-a6b5c4d3e2f1"));
        assert!(!is_uuid("0f1e2d3c-4b5a-4968-8778-a6b5c4d3e2f"));
        assert!(!is_uuid("agent-a0123456789abcdef"));
        assert!(!is_uuid("0f1e2d3cx4b5a-4968-8778-a6b5c4d3e2f1"));
    }

    #[test]
    fn names_are_unique_and_found() {
        let names: std::collections::HashSet<&str> = AGENTS.iter().map(|a| a.name()).collect();
        assert_eq!(names.len(), AGENTS.len());
        for agent in AGENTS {
            assert_eq!(by_name(agent.name()).map(|a| a.name()), Some(agent.name()));
        }
        assert!(by_name("nope").is_none());
    }

    #[test]
    fn content_text() {
        let raw = |s: &str| serde_json::from_str::<Box<RawValue>>(s).unwrap();
        assert_eq!(text_of(&raw(r#""plain""#)).as_deref(), Some("plain"));
        let blocks = r#"[{"type":"text","text":"a"},{"type":"tool_use","name":"x"},{"text":"b"},{"type":"thinking","thinking":"no"}]"#;
        assert_eq!(text_of(&raw(blocks)).as_deref(), Some("a\nb"));
        assert_eq!(
            text_of(&raw(r#"{"text":"single part"}"#)).as_deref(),
            Some("single part")
        );
        assert_eq!(
            text_of(&raw(
                r#"["plain",{"text":"part"},{"type":"thinking","text":"skip"}]"#
            ))
            .as_deref(),
            Some("plain\npart")
        );
        assert_eq!(text_of(&raw(r#"[{"functionResponse":{}}]"#)), None);
        // Streaming visitor ignores non-string text fields on non-text blocks and scalar/null items.
        assert_eq!(
            text_of(&raw(
                r#"[null,42,{"type":"tool_use","text":123,"input":{"huge":[1,2,3]}},{"type":"text","text":"kept"}]"#
            ))
            .as_deref(),
            Some("kept")
        );
    }

    #[test]
    fn prompts() {
        assert_eq!(prompt("  fix the bug \n").as_deref(), Some("fix the bug"));
        assert_eq!(
            prompt("<environment_context>\n<cwd>/x</cwd>\n</environment_context>"),
            None
        );
        assert_eq!(
            prompt("<local-command-stdout>ok</local-command-stdout>"),
            None
        );
        assert_eq!(prompt("<task-notification> <task-id>1</task-id>"), None);
        assert_eq!(
            prompt("<environment_context>a</environment_context>\n<turn_aborted>b</turn_aborted>"),
            None
        );
        assert_eq!(
            prompt("<my-button>click</my-button>\nwhy isn't this rendering?").as_deref(),
            Some("<my-button>click</my-button>\nwhy isn't this rendering?")
        );
        assert_eq!(
            prompt("<my-button disabled />\nwhy isn't this rendering?").as_deref(),
            Some("<my-button disabled />\nwhy isn't this rendering?")
        );
        assert_eq!(
            prompt("<my-button/>\nwhy?").as_deref(),
            Some("<my-button/>\nwhy?")
        );
        assert_eq!(
            prompt("<my-org/my-repo> won't build").as_deref(),
            Some("<my-org/my-repo> won't build")
        );
        assert_eq!(
            prompt("<my-button /> differs from <my-button>ok</my-button>").as_deref(),
            Some("<my-button /> differs from <my-button>ok</my-button>")
        );
        assert_eq!(prompt("<my-button />"), None);
        assert_eq!(
            prompt("<div>html is fine</div>").as_deref(),
            Some("<div>html is fine</div>")
        );
        assert_eq!(prompt(" \n "), None);
    }

    #[test]
    fn caps_long_text_on_char_boundary() {
        let text = "é".repeat(MAX_TEXT);
        let out = clean(&text).unwrap();
        assert!(out.len() <= MAX_TEXT);
        assert!(out.chars().all(|c| c == 'é'));
    }

    #[test]
    fn lines_skip_empty() {
        let got: Vec<&[u8]> = lines(b"a\n\nb\nc").collect();
        assert_eq!(got, [b"a" as &[u8], b"b", b"c"]);
    }

    #[test]
    fn top_level_json_scanner() {
        let pad = "x".repeat(4096);
        assert_eq!(
            top_level_str(br#"{"type": "user", "n": 1}"#, b"type").as_deref(),
            Some(&b"user"[..])
        );
        // Unicode-escaped keys and values are unescaped cleanly.
        assert_eq!(
            top_level_str(br#"{"typ\u0065": "\u0075ser"}"#, b"type").as_deref(),
            Some(&b"user"[..])
        );
        // Sandwiched between two large fields and nested decoys inside objects/strings.
        let sandwiched = format!(
            r#"{{"a":"{pad}\"}}","nested":{{"type":"fake","arr":[1,{{"type":"fake2"}}]}},"type" : "assistant","b":"{pad}"}}"#
        );
        assert_eq!(
            top_level_str(sandwiched.as_bytes(), b"type").as_deref(),
            Some(&b"assistant"[..])
        );
        assert_eq!(
            top_level_str(br#"{"nested":{"type":"user"},"other":true}"#, b"type"),
            None
        );
        assert!(has_top_level_key(br#"{"$set":{"summary":"hi"}}"#, b"$set"));
        assert!(has_top_level_key(
            br#"{"\u0024set":{"summary":"hi"}}"#,
            b"$set"
        ));
        assert!(!has_top_level_key(
            br#"{"content":"fix \"$set\"","nested":{"$set":1}}"#,
            b"$set"
        ));
        assert!(matches!(
            top_level_flag_or_str(br#"{"$set":{"summary":"hi"}}"#, b"$set", b"type"),
            Some(TopLevel::Flag)
        ));
        assert!(matches!(
            top_level_flag_or_str(br#"{"type":"user","content":"$set"}"#, b"$set", b"type"),
            Some(TopLevel::Str(ref v)) if v.as_ref() == b"user"
        ));
        assert!(json_array_any(
            br#"[{"type":"tool_result","content":"{\"type\":\"text\"}"},{"type" : "text","text":"ok"}]"#,
            |elem| top_level_str(elem, b"type").as_deref() == Some(b"text")
        ));
        assert!(!json_array_any(
            br#"[{"type":"tool_result","content":"{\"type\":\"text\"}"}]"#,
            |elem| top_level_str(elem, b"type").as_deref() == Some(b"text")
        ));
        assert_eq!(
            top_level_field(br#"{"msg": {"content": [1, 2]}, "type": "user"}"#, b"msg"),
            Some(&br#"{"content": [1, 2]}"#[..])
        );
        // Strict delimiter checking and 3-state Walk validation on malformed/truncated JSON.
        assert_eq!(read_json_bool(br#"true,"#, 0), Some((true, 4)));
        assert_eq!(read_json_bool(br#"trueish,"#, 0), None);
        assert_eq!(
            walk_top_level(br#"{"a": 1}"#, |_, _| ControlFlow::<(), _>::Continue(None)),
            Walk::Done
        );
        assert_eq!(
            walk_top_level(br#"{}"#, |_, _| ControlFlow::<(), _>::Continue(None)),
            Walk::Done
        );
        assert_eq!(
            walk_top_level(br#"{"a": 1"#, |_, _| ControlFlow::<(), _>::Continue(None)),
            Walk::Invalid
        );
        assert_eq!(
            walk_top_level(br#"{"a": }"#, |_, _| ControlFlow::<(), _>::Continue(None)),
            Walk::Invalid
        );
        assert_eq!(
            walk_top_level(br#"{"a": 1} junk"#, |_, _| ControlFlow::<(), _>::Continue(
                None
            )),
            Walk::Invalid
        );
    }

    #[test]
    fn summary_merge_preserves_earlier_fields_and_cleans() {
        let abs = if cfg!(windows) {
            r"C:\a\shop"
        } else {
            "/a/shop"
        };
        let mut s = Summary::default();
        s.merge(Summary {
            title: Some("  First  ".into()),
            cwd: Some(abs.into()),
            hidden: false,
            archived: Some(true),
            ..Summary::default()
        });
        s.merge(Summary {
            title: Some("   ".into()),
            auto_title: Some("Auto".into()),
            cwd: Some("relative/path".into()),
            hidden: true,
            archived: Some(false),
        });
        assert_eq!(s.title.as_deref(), Some("First"));
        assert_eq!(s.auto_title.as_deref(), Some("Auto"));
        assert_eq!(s.cwd.as_deref(), Some(abs));
        assert!(s.hidden);
        assert_eq!(s.archived, Some(false));
    }

    #[test]
    fn model_names() {
        // Claude (current, legacy, modifiers, Bedrock, Vertex, context tags)
        assert_eq!(short_model("claude-opus-5-5"), "opus 5.5");
        assert_eq!(short_model("claude-fable-5-1"), "fable 5.1");
        assert_eq!(short_model("claude-opus-5"), "opus 5");
        assert_eq!(short_model("claude-haiku-4-5-20251001"), "haiku 4.5");
        assert_eq!(short_model("claude-3-5-sonnet-20241022"), "sonnet 3.5");
        assert_eq!(short_model("claude-sonnet-4.5"), "sonnet 4.5");
        assert_eq!(short_model("claude-opus-4-7[1m]"), "opus 4.7");
        assert_eq!(short_model("claude-sonnet-4-5@20250929"), "sonnet 4.5");
        assert_eq!(short_model("anthropic/claude-opus-5-5"), "opus 5.5");
        assert_eq!(
            short_model("us.anthropic.claude-sonnet-4-5-20250929"),
            "sonnet 4.5"
        );
        assert_eq!(
            short_model("us.anthropic.claude-3-5-sonnet-20241022-v2:0"),
            "sonnet 3.5"
        );
        assert_eq!(
            short_model("us-gov.anthropic.claude-sonnet-4-5-20250929-v1:0"),
            "sonnet 4.5"
        );
        assert_eq!(short_model("claude-opus-4-6-thinking"), "opus 4.6 thinking");
        assert_eq!(short_model("claude-opus-5-5-max"), "opus 5.5 max");
        assert_eq!(
            short_model("claude-3-7-sonnet-thinking"),
            "sonnet 3.7 thinking"
        );
        assert_eq!(short_model("claude-2.1"), "claude 2.1");

        // Gemini (neon, effort tiers, preview dates, provider paths, Vertex revisions)
        assert_eq!(short_model("gemini-4-neon"), "gemini 4 neon");
        assert_eq!(short_model("gemini-4-neon-preview"), "gemini 4 neon");
        assert_eq!(short_model("gemini-4-neon-high"), "gemini 4 neon high");
        assert_eq!(short_model("gemini-4-neon-xhigh"), "gemini 4 neon xhigh");
        assert_eq!(short_model("gemini-4-carbon-high"), "gemini 4 carbon high");
        assert_eq!(
            short_model("gemini-4-neon-preview-high"),
            "gemini 4 neon high"
        );
        assert_eq!(short_model("gemini-4.0-neon"), "gemini 4.0 neon");
        assert_eq!(short_model("gemini-4-0-neon"), "gemini 4.0 neon");
        assert_eq!(
            short_model("gemini-2.5-pro-preview-06-05"),
            "gemini 2.5 pro"
        );
        assert_eq!(
            short_model("gemini-2.5-flash-lite-preview-06-17"),
            "gemini 2.5 flash lite"
        );
        assert_eq!(short_model("google/gemini-2.5-pro"), "gemini 2.5 pro");
        assert_eq!(
            short_model("publishers/google/models/gemini-2.5-flash-001"),
            "gemini 2.5 flash"
        );

        // OpenAI / GPT / o-series
        assert_eq!(short_model("gpt-6-astra"), "gpt-6 astra");
        assert_eq!(short_model("gpt-5.4"), "gpt-5.4");
        assert_eq!(short_model("gpt-5.3-codex"), "gpt-5.3 codex");
        assert_eq!(short_model("gpt-5.3-codex-mini"), "gpt-5.3 codex mini");
        assert_eq!(short_model("gpt-5-mini-2025-08-07"), "gpt-5 mini");
        assert_eq!(short_model("gpt-4o-2024-11-20"), "gpt-4o");
        assert_eq!(short_model("openai/gpt-5.4"), "gpt-5.4");
        assert_eq!(short_model("o4-mini-2025-04-16"), "o4-mini");
        assert_eq!(short_model("o3-2025-04-16"), "o3");

        // Other providers & edge cases
        assert_eq!(short_model("deepseek/deepseek-r1-0528:free"), "deepseek-r1");
        assert_eq!(short_model("deepseek/deepseek-v3-0324"), "deepseek-v3");
        assert_eq!(short_model("deepseek-v3"), "deepseek-v3");
        assert_eq!(short_model("us.amazon.nova-pro-v1:0"), "nova-pro");
        assert_eq!(short_model("gpt-oss-120b-maas"), "gpt-oss 120b");
        assert_eq!(short_model("moonshotai/kimi-k2.5"), "kimi-k2.5");
        assert_eq!(short_model(""), "");

        // Regression tests: UTF-8 safety, `+` signs, Gemini MM-YYYY/MM-DD, Bedrock claude-v2, `:thinking`.
        assert_eq!(short_model("foo-a🚀bcd"), "foo-a🚀bcd");
        assert_eq!(short_model("foo-0中"), "foo-0中");
        assert_eq!(short_model("foo-aéééa"), "foo-aéééa");
        assert_eq!(short_model("model-2025-+1-+5"), "model-2025-+1-+5");
        assert_eq!(
            short_model("gemini-2.5-flash-preview-09-2025"),
            "gemini 2.5 flash"
        );
        assert_eq!(
            short_model("gemini-2.5-flash-lite-preview-09-2025"),
            "gemini 2.5 flash lite"
        );
        assert_eq!(short_model("gemini-2.5-pro-03-25"), "gemini 2.5 pro");
        assert_eq!(short_model("anthropic.claude-v2:1"), "claude v2");
        assert_eq!(short_model("anthropic.claude-v2"), "claude v2");
        assert_eq!(short_model("CLAUDE-2.1"), "CLAUDE 2.1");
        assert_eq!(short_model("claude-opus-4-6:thinking"), "opus 4.6 thinking");
        assert_eq!(
            short_model("claude-3-7-sonnet-20250219-thinking"),
            "sonnet 3.7 thinking"
        );
    }
}
