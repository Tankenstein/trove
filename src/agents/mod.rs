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
#[derive(Debug, Default)]
pub struct Summary {
    pub title: Option<String>,
    pub auto_title: Option<String>,
    pub cwd: Option<String>,
    pub hidden: bool,
}

impl Summary {
    /// Merges a later summary entry for the same chat: non-empty fields replace earlier ones,
    /// and `hidden` is sticky.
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
    }
}

/// Read-only, since the agent may be writing to it.
pub fn open_db(db: &Path) -> Option<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db, flags).ok()?;
    conn.busy_timeout(Duration::from_secs(2)).ok()?;
    Some(conn)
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

/// Visits each top-level `(key, value_start)` in a JSON object using SIMD string/value skipping.
/// The visitor returns `ControlFlow::Break(result)` to stop early, `ControlFlow::Continue(Some(end))`
/// when it already consumed the value, or `ControlFlow::Continue(None)` to let the walker skip it.
fn walk_top_level<R>(
    line: &[u8],
    mut visit: impl FnMut(&[u8], usize) -> ControlFlow<R, Option<usize>>,
) -> Option<R> {
    let mut i = skip_ws(line, 0);
    if line.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    loop {
        i = skip_ws(line, i);
        if line.get(i) != Some(&b'"') {
            return None;
        }
        let k_start = i;
        let (k_end, k_escaped) = find_string_end(line, k_start + 1)?;
        i = skip_ws(line, k_end + 1);
        if line.get(i) != Some(&b':') {
            return None;
        }
        let v_start = skip_ws(line, i + 1);
        let key = unescape_json_str(&line[k_start..=k_end], k_escaped)?;
        let v_end = match visit(&key, v_start) {
            ControlFlow::Break(res) => return Some(res),
            ControlFlow::Continue(Some(end)) => end,
            ControlFlow::Continue(None) => skip_value(line, v_start)?,
        };
        i = skip_ws(line, v_end);
        match line.get(i) {
            Some(&b',') => i += 1,
            _ => return None,
        }
    }
}

/// Returns the raw JSON value bytes for a top-level key in a JSON object, skipping nested values
/// with SIMD string scanning. Handles JSON whitespace around `:` and avoids false positives from
/// nested fields or strings.
pub fn top_level_field<'a>(line: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    walk_top_level(line, |k, v_start| {
        if k == key {
            ControlFlow::Break(skip_value(line, v_start).map(|end| &line[v_start..end]))
        } else {
            ControlFlow::Continue(None)
        }
    })?
}

/// Returns the unquoted bytes of a top-level JSON string field (stopping as soon as the key is
/// found, without scanning the rest of the line).
pub fn top_level_str<'a>(line: &'a [u8], key: &[u8]) -> Option<JsonStr<'a>> {
    walk_top_level(line, |k, v_start| {
        if k == key {
            ControlFlow::Break(read_json_str(line, v_start).map(|(val, _)| val))
        } else {
            ControlFlow::Continue(None)
        }
    })?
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
    if let Some(early) = walk_top_level(line, |k, v_start| {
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
        return early;
    }
    kind.map(|k| (k, field))
}

/// Single-pass probe over a JSON object's top-level keys: stops immediately with `TopLevel::Flag`
/// when `flag_key` is found, or `TopLevel::Str` when string field `str_key` is found.
pub fn top_level_flag_or_str<'a>(
    line: &'a [u8],
    flag_key: &[u8],
    str_key: &[u8],
) -> Option<TopLevel<'a>> {
    walk_top_level(line, |k, v_start| {
        if k == flag_key {
            ControlFlow::Break(Some(TopLevel::Flag))
        } else if k == str_key {
            ControlFlow::Break(read_json_str(line, v_start).map(|(val, _)| TopLevel::Str(val)))
        } else {
            ControlFlow::Continue(None)
        }
    })?
}

/// Whether a JSON object contains `key` at the top level (stops immediately without skipping the
/// value).
pub fn has_top_level_key(line: &[u8], key: &[u8]) -> bool {
    walk_top_level(line, |k, _| {
        if k == key {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(None)
        }
    })
    .is_some()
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
fn read_json_str<'a>(line: &'a [u8], v_start: usize) -> Option<(Cow<'a, [u8]>, usize)> {
    if line.get(v_start) != Some(&b'"') {
        return None;
    }
    let (v_end, escaped) = find_string_end(line, v_start + 1)?;
    let val = unescape_json_str(&line[v_start..=v_end], escaped)?;
    Some((val, v_end + 1))
}

/// Skips one JSON value starting at `start`, returning the index immediately after it.
fn skip_value(b: &[u8], start: usize) -> Option<usize> {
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
        _ => {
            let mut i = start + 1;
            while let Some(&c) = b.get(i) {
                if matches!(c, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                    break;
                }
                i += 1;
            }
            Some(i)
        }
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

#[derive(Deserialize)]
struct Block<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<Cow<'a, str>>,
    #[serde(borrow)]
    text: Option<Cow<'a, str>>,
}

/// Message content that's either a string or a list of blocks, as text: the blocks that are
/// text, joined. `None` if there's no text.
pub fn text_of(content: &RawValue) -> Option<String> {
    let raw = content.get();
    if raw.starts_with('"') {
        return serde_json::from_str(raw).ok();
    }
    let blocks: Vec<Block> = serde_json::from_str(raw).ok()?;
    let texts: Vec<&str> = blocks
        .iter()
        .filter(|b| b.kind.as_deref().is_none_or(|k| k == "text"))
        .filter_map(|b| b.text.as_deref())
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n"))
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

/// `claude-opus-5-5` → `opus 5.5`, `claude-3-5-sonnet-20241022` → `sonnet 3.5`; other models as
/// they are.
pub fn short_model(model: &str) -> String {
    let model = model.split('[').next().unwrap_or(model);
    let stripped = model
        .strip_prefix("anthropic/")
        .or_else(|| model.split_once(".anthropic.").map(|(_, r)| r))
        .unwrap_or(model);
    let Some(rest) = stripped.strip_prefix("claude-") else {
        return model.to_owned();
    };
    let (mut names, mut version) = (Vec::new(), Vec::new());
    for part in rest.split(['-', '.', '@']) {
        if part.is_empty() {
            continue;
        }
        if !part.chars().all(|c| c.is_ascii_digit()) {
            names.push(part);
        } else if part.len() < 8 {
            version.push(part);
        }
    }
    format!("{} {}", names.join(" "), version.join("."))
        .trim()
        .to_owned()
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
        assert_eq!(text_of(&raw(r#"[{"functionResponse":{}}]"#)), None);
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
            ..Summary::default()
        });
        s.merge(Summary {
            title: Some("   ".into()),
            auto_title: Some("Auto".into()),
            cwd: Some("relative/path".into()),
            hidden: true,
        });
        assert_eq!(s.title.as_deref(), Some("First"));
        assert_eq!(s.auto_title.as_deref(), Some("Auto"));
        assert_eq!(s.cwd.as_deref(), Some(abs));
        assert!(s.hidden);
    }

    #[test]
    fn model_names() {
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
        assert_eq!(short_model("gpt-6-astra"), "gpt-6-astra");
    }
}
