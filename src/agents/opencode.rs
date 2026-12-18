use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    Agent, Chat, Database, Format, Role, Store, clean, file_name, is_schema_error, text_of,
    top_level_str,
};
use crate::env::Env;

pub struct OpenCode;

impl Agent for OpenCode {
    fn name(&self) -> &'static str {
        "opencode"
    }

    fn color(&self) -> u8 {
        138
    }

    fn roots(&self, env: &Env) -> Vec<PathBuf> {
        let default_data = env.home.join(".local").join("share");
        let data = env
            .path_var("XDG_DATA_HOME")
            .unwrap_or_else(|| default_data.clone());
        let data_dir = data.join("opencode");
        let mut roots = Vec::new();
        if let Some(db) = env.path_var("OPENCODE_DB")
            && db != Path::new(":memory:")
        {
            if db.is_relative() {
                roots.push(data_dir.join(db));
            } else {
                roots.push(db);
            }
        }
        roots.push(data_dir);
        roots.push(default_data.join("opencode"));
        roots
    }

    fn stores(&self, root: &Path) -> Vec<Store> {
        let is_dir = file_name(root) == "opencode" && root.is_dir();
        let is_db = root.is_file()
            && root.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                e.eq_ignore_ascii_case("db")
                    || e.eq_ignore_ascii_case("sqlite")
                    || e.eq_ignore_ascii_case("sqlite3")
            });
        if is_dir || is_db {
            vec![Store::active(root.to_owned())]
        } else {
            Vec::new()
        }
    }

    /// `opencode.db`, other release channels (`opencode-dev.db`), or an explicit `OPENCODE_DB`.
    fn chats(&self, store: &Path, found: &mut dyn FnMut(PathBuf)) {
        if store.is_file() {
            found(store.to_owned());
            return;
        }
        let Ok(entries) = std::fs::read_dir(store) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = file_name(&path);
            if name.starts_with("opencode") && name.ends_with(".db") {
                found(path);
            }
        }
    }

    fn format(&self) -> Format<'_> {
        Format::Database(self)
    }

    fn resume(&self, id: &str, _file: &Path) -> Vec<String> {
        vec!["opencode".into(), "--session".into(), id.into()]
    }
}

impl Database for OpenCode {
    /// Each non-subagent session with a version stamp combining `time_updated`, message/event
    /// sequence, and archive timestamp. Supports both OpenCode v2 (`session_v2`/`session_message`)
    /// and v1 (`session`/`message`/`part`), preferring v2 on upgraded databases.
    fn versions(&self, conn: &Connection) -> Option<Vec<(String, i64)>> {
        let has_v2 = has_table(conn, "session_v2")? && has_table(conn, "session_message")?;
        let has_v1 =
            has_table(conn, "session")? && has_table(conn, "message")? && has_table(conn, "part")?;
        if !has_v2 && !has_v1 {
            return None;
        }
        let has_events = has_table(conn, "event_sequence")?;

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut any_ok = false;
        if has_v2 {
            match versions_v2(conn, has_events) {
                QueryResult::Ok(rows) => {
                    any_ok = true;
                    for (id, version) in rows {
                        if seen.insert(id.clone()) {
                            out.push((id, version));
                        }
                    }
                }
                QueryResult::SchemaMismatch => {}
                QueryResult::DbError => return None,
            }
        }
        if has_v1 {
            match versions_v1(conn, has_events) {
                QueryResult::Ok(rows) => {
                    any_ok = true;
                    for (id, version) in rows {
                        if seen.insert(id.clone()) {
                            out.push((id, version));
                        }
                    }
                }
                QueryResult::SchemaMismatch => {}
                QueryResult::DbError => return None,
            }
        }
        any_ok.then_some(out)
    }

    fn read(&self, conn: &Connection, id: &str) -> Option<Chat> {
        let has_v2 = has_table(conn, "session_v2")? && has_table(conn, "session_message")?;
        if has_v2 {
            match read_v2(conn, id) {
                QueryResult::Ok(Some(chat)) => return Some(chat),
                QueryResult::Ok(None) | QueryResult::SchemaMismatch => {}
                QueryResult::DbError => return None,
            }
        }
        let has_v1 =
            has_table(conn, "session")? && has_table(conn, "message")? && has_table(conn, "part")?;
        if has_v1 {
            match read_v1(conn, id) {
                QueryResult::Ok(chat) => return chat,
                QueryResult::SchemaMismatch | QueryResult::DbError => return None,
            }
        }
        None
    }
}

enum QueryResult<T> {
    Ok(T),
    SchemaMismatch,
    DbError,
}

fn has_table(conn: &Connection, table: &str) -> Option<bool> {
    let mut stmt = conn
        .prepare_cached("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1")
        .ok()?;
    stmt.exists([table]).ok()
}

fn pack_version(updated: i64, primary_seq: i64, event_seq: i64, archived: i64, tag: i64) -> i64 {
    let seq = primary_seq.wrapping_add(event_seq.wrapping_mul(1_000_003));
    updated
        .wrapping_mul(1_000_003)
        .wrapping_add(archived.wrapping_mul(31))
        ^ seq
        ^ tag
}

fn versions_v2(conn: &Connection, has_events: bool) -> QueryResult<Vec<(String, i64)>> {
    const V2_TAG: i64 = 0x5632_0000;
    const WITH_EVENTS: &[&str] = &[
        "SELECT s.id, COALESCE(s.time_updated, 0),
                COALESCE(m.ms, 0), COALESCE(e.es, 0),
                COALESCE(s.time_archived, 0)
         FROM session_v2 s
         LEFT JOIN (SELECT session_id, MAX(seq) AS ms FROM session_message GROUP BY session_id) m
           ON m.session_id = s.id
         LEFT JOIN (SELECT aggregate_id, MAX(seq) AS es FROM event_sequence GROUP BY aggregate_id) e
           ON e.aggregate_id = s.id
         WHERE s.id IS NOT NULL AND COALESCE(s.parent_id, '') = ''",
        "SELECT s.id, COALESCE(s.time_updated, 0),
                COALESCE(m.ms, 0), COALESCE(e.es, 0), 0
         FROM session_v2 s
         LEFT JOIN (SELECT session_id, MAX(seq) AS ms FROM session_message GROUP BY session_id) m
           ON m.session_id = s.id
         LEFT JOIN (SELECT aggregate_id, MAX(seq) AS es FROM event_sequence GROUP BY aggregate_id) e
           ON e.aggregate_id = s.id
         WHERE s.id IS NOT NULL AND COALESCE(s.parent_id, '') = ''",
        "SELECT s.id, COALESCE(s.time_updated, 0),
                COALESCE(m.ms, 0), 0, COALESCE(s.time_archived, 0)
         FROM session_v2 s
         LEFT JOIN (SELECT session_id, MAX(seq) AS ms FROM session_message GROUP BY session_id) m
           ON m.session_id = s.id
         WHERE s.id IS NOT NULL AND COALESCE(s.parent_id, '') = ''",
        "SELECT s.id, COALESCE(s.time_updated, 0), COALESCE(m.ms, 0), 0, 0
         FROM session_v2 s
         LEFT JOIN (SELECT session_id, MAX(seq) AS ms FROM session_message GROUP BY session_id) m
           ON m.session_id = s.id
         WHERE s.id IS NOT NULL AND COALESCE(s.parent_id, '') = ''",
    ];
    const WITHOUT_EVENTS: &[&str] = &[
        "SELECT s.id, COALESCE(s.time_updated, 0),
                COALESCE(m.ms, 0), 0, COALESCE(s.time_archived, 0)
         FROM session_v2 s
         LEFT JOIN (SELECT session_id, MAX(seq) AS ms FROM session_message GROUP BY session_id) m
           ON m.session_id = s.id
         WHERE s.id IS NOT NULL AND COALESCE(s.parent_id, '') = ''",
        "SELECT s.id, COALESCE(s.time_updated, 0), COALESCE(m.ms, 0), 0, 0
         FROM session_v2 s
         LEFT JOIN (SELECT session_id, MAX(seq) AS ms FROM session_message GROUP BY session_id) m
           ON m.session_id = s.id
         WHERE s.id IS NOT NULL AND COALESCE(s.parent_id, '') = ''",
    ];
    query_versions(
        conn,
        if has_events {
            WITH_EVENTS
        } else {
            WITHOUT_EVENTS
        },
        V2_TAG,
    )
}

fn versions_v1(conn: &Connection, has_events: bool) -> QueryResult<Vec<(String, i64)>> {
    const WITH_EVENTS: &[&str] = &[
        "SELECT s.id, COALESCE(s.time_updated, 0),
                0, COALESCE(e.es, 0), COALESCE(s.time_archived, 0)
         FROM session s
         LEFT JOIN (SELECT aggregate_id, MAX(seq) AS es FROM event_sequence GROUP BY aggregate_id) e
           ON e.aggregate_id = s.id
         WHERE s.id IS NOT NULL AND COALESCE(s.parent_id, '') = ''",
        "SELECT s.id, COALESCE(s.time_updated, 0), 0, COALESCE(e.es, 0), 0
         FROM session s
         LEFT JOIN (SELECT aggregate_id, MAX(seq) AS es FROM event_sequence GROUP BY aggregate_id) e
           ON e.aggregate_id = s.id
         WHERE s.id IS NOT NULL AND COALESCE(s.parent_id, '') = ''",
        "SELECT s.id, COALESCE(s.time_updated, 0),
                COALESCE(p.pt, 0), 0, COALESCE(s.time_archived, 0)
         FROM session s
         LEFT JOIN (SELECT session_id, MAX(time_updated) AS pt FROM part GROUP BY session_id) p
           ON p.session_id = s.id
         WHERE s.id IS NOT NULL AND COALESCE(s.parent_id, '') = ''",
        "SELECT id, COALESCE(time_updated, 0), 0, 0, COALESCE(time_archived, 0)
         FROM session
         WHERE id IS NOT NULL AND COALESCE(parent_id, '') = ''",
        "SELECT s.id, COALESCE(s.time_updated, 0), COALESCE(p.pt, 0), 0, 0
         FROM session s
         LEFT JOIN (SELECT session_id, MAX(time_updated) AS pt FROM part GROUP BY session_id) p
           ON p.session_id = s.id
         WHERE s.id IS NOT NULL AND COALESCE(s.parent_id, '') = ''",
        "SELECT id, COALESCE(time_updated, 0), 0, 0, 0
         FROM session
         WHERE id IS NOT NULL AND COALESCE(parent_id, '') = ''",
    ];
    const WITHOUT_EVENTS: &[&str] = &[
        "SELECT s.id, COALESCE(s.time_updated, 0),
                COALESCE(p.pt, 0), 0, COALESCE(s.time_archived, 0)
         FROM session s
         LEFT JOIN (SELECT session_id, MAX(time_updated) AS pt FROM part GROUP BY session_id) p
           ON p.session_id = s.id
         WHERE s.id IS NOT NULL AND COALESCE(s.parent_id, '') = ''",
        "SELECT id, COALESCE(time_updated, 0), 0, 0, COALESCE(time_archived, 0)
         FROM session
         WHERE id IS NOT NULL AND COALESCE(parent_id, '') = ''",
        "SELECT s.id, COALESCE(s.time_updated, 0), COALESCE(p.pt, 0), 0, 0
         FROM session s
         LEFT JOIN (SELECT session_id, MAX(time_updated) AS pt FROM part GROUP BY session_id) p
           ON p.session_id = s.id
         WHERE s.id IS NOT NULL AND COALESCE(s.parent_id, '') = ''",
        "SELECT id, COALESCE(time_updated, 0), 0, 0, 0
         FROM session
         WHERE id IS NOT NULL AND COALESCE(parent_id, '') = ''",
    ];
    query_versions(
        conn,
        if has_events {
            WITH_EVENTS
        } else {
            WITHOUT_EVENTS
        },
        0,
    )
}

fn query_versions(
    conn: &Connection,
    queries: &[&str],
    tag: i64,
) -> QueryResult<Vec<(String, i64)>> {
    for sql in queries {
        let mut stmt = match conn.prepare(sql) {
            Ok(stmt) => stmt,
            Err(e) if is_schema_error(&e) => continue,
            Err(_) => return QueryResult::DbError,
        };
        let Ok(rows) = stmt.query_map([], |r| {
            let (id, updated, primary_seq, event_seq, archived): (String, i64, i64, i64, i64) =
                (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
            Ok((
                id,
                pack_version(updated, primary_seq, event_seq, archived, tag),
            ))
        }) else {
            return QueryResult::DbError;
        };
        return match rows.collect::<rusqlite::Result<Vec<_>>>() {
            Ok(v) => QueryResult::Ok(v),
            Err(_) => QueryResult::DbError,
        };
    }
    QueryResult::SchemaMismatch
}

fn is_default_title(title: &str) -> bool {
    let t = title.trim();
    t.eq_ignore_ascii_case("New session")
        || t.starts_with("New session - ")
        || t.starts_with("Child session - ")
}

fn chat_from_session(session: Session) -> Chat {
    Chat {
        cwd: session.directory.unwrap_or_default(),
        title: session.title.filter(|t| !is_default_title(t)),
        model: session.model.as_deref().and_then(model_of),
        started: session.created.map(|ms| ms / 1000),
        updated: session.updated.unwrap_or(0) / 1000,
        archived: session.archived.is_some_and(|t| t > 0),
        hidden: session.parent.as_deref().is_some_and(|p| !p.is_empty()),
        messages: Vec::new(),
    }
}

fn read_v2(conn: &Connection, id: &str) -> QueryResult<Option<Chat>> {
    let session = match read_session_table(conn, V2_SESSION_QUERIES, id) {
        QueryResult::Ok(Some(s)) => s,
        QueryResult::Ok(None) => return QueryResult::Ok(None),
        QueryResult::SchemaMismatch => return QueryResult::SchemaMismatch,
        QueryResult::DbError => return QueryResult::DbError,
    };
    let mut chat = chat_from_session(session);
    if chat.hidden {
        return QueryResult::Ok(Some(chat));
    }
    let mut stmt = match conn.prepare_cached(
        "SELECT type, data FROM session_message
         WHERE session_id = ?1 AND type IN ('user', 'assistant')
         ORDER BY seq",
    ) {
        Ok(stmt) => stmt,
        Err(e) if is_schema_error(&e) => return QueryResult::SchemaMismatch,
        Err(_) => return QueryResult::DbError,
    };
    let Ok(mut rows) = stmt.query([id]) else {
        return QueryResult::DbError;
    };
    loop {
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(_) => return QueryResult::DbError,
        };
        let Some(kind) = row.get_ref(0).ok().and_then(|v| v.as_str().ok()) else {
            continue;
        };
        let Some(json) = row.get_ref(1).ok().and_then(|v| v.as_str().ok()) else {
            continue;
        };
        match kind {
            "user" => {
                if let Ok(msg) = serde_json::from_str::<V2UserMessage>(json) {
                    if chat.model.is_none()
                        && let Some(m) = msg.model.and_then(|m| m.0)
                    {
                        chat.model = Some(m);
                    }
                    // Keep full text before `parse::whole` runs `wrapper_tag()` + `clean()`.
                    let text = msg
                        .text
                        .filter(|t| !t.trim().is_empty())
                        .map(Cow::into_owned)
                        .or_else(|| {
                            msg.content
                                .and_then(text_of)
                                .filter(|t| !t.trim().is_empty())
                        });
                    if let Some(t) = text {
                        chat.messages.push((Role::User, t));
                    }
                }
            }
            "assistant" => {
                if let Ok(msg) = serde_json::from_str::<V2AssistantMessage>(json) {
                    if let Some(m) = msg
                        .model
                        .and_then(|m| m.0)
                        .or_else(|| msg.model_id.as_deref().and_then(clean))
                    {
                        chat.model = Some(m);
                    }
                    let text = msg
                        .content
                        .and_then(text_of)
                        .filter(|t| !t.trim().is_empty())
                        .or_else(|| {
                            msg.text
                                .filter(|t| !t.trim().is_empty())
                                .map(Cow::into_owned)
                        });
                    if let Some(t) = text {
                        chat.messages.push((Role::Assistant, t));
                    }
                }
            }
            _ => {}
        }
    }
    QueryResult::Ok(Some(chat))
}

fn read_v1(conn: &Connection, id: &str) -> QueryResult<Option<Chat>> {
    let session = match read_session_table(conn, V1_SESSION_QUERIES, id) {
        QueryResult::Ok(Some(s)) => s,
        QueryResult::Ok(None) => return QueryResult::Ok(None),
        QueryResult::SchemaMismatch => return QueryResult::SchemaMismatch,
        QueryResult::DbError => return QueryResult::DbError,
    };
    let mut chat = chat_from_session(session);
    if chat.hidden {
        return QueryResult::Ok(Some(chat));
    }
    // Push text-part filtering into SQLite JSON1 so multi-MB tool/patch/reasoning blobs stay out
    // of the ORDER BY temp B-tree; CASE guarantees json_valid runs before json_extract.
    let mut stmt = match conn.prepare_cached(
        "SELECT m.id, m.data, p.data
         FROM message m
         LEFT JOIN part p
           ON p.message_id = m.id
          AND CASE WHEN json_valid(p.data) THEN json_extract(p.data, '$.type') END = 'text'
          AND CASE WHEN json_valid(p.data) THEN COALESCE(json_extract(p.data, '$.synthetic'), 0) ELSE 1 END = 0
          AND CASE WHEN json_valid(p.data) THEN COALESCE(json_extract(p.data, '$.ignored'), 0) ELSE 1 END = 0
         WHERE m.session_id = ?1
         ORDER BY m.time_created, m.id, p.id",
    ) {
        Ok(stmt) => stmt,
        Err(e) if is_schema_error(&e) => return QueryResult::SchemaMismatch,
        Err(_) => return QueryResult::DbError,
    };
    let Ok(mut rows) = stmt.query([id]) else {
        return QueryResult::DbError;
    };
    let mut last_id: Option<String> = None;
    let mut current: Option<(Role, Vec<String>)> = None;
    loop {
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(_) => return QueryResult::DbError,
        };
        let Some(message_id) = row.get_ref(0).ok().and_then(|v| v.as_str().ok()) else {
            continue;
        };
        if last_id.as_deref() != Some(message_id) {
            if let Some((role, texts)) = current.take()
                && !texts.is_empty()
            {
                chat.messages.push((role, texts.join("\n")));
            }
            match &mut last_id {
                Some(s) => {
                    s.clear();
                    s.push_str(message_id);
                }
                None => last_id = Some(message_id.to_owned()),
            }
            let role = row
                .get_ref(1)
                .ok()
                .and_then(|v| v.as_str().ok())
                .and_then(|json| parse_message(json, &mut chat.model));
            current = role.map(|role| (role, Vec::new()));
        }
        if let Some((_, texts)) = current.as_mut()
            && let Some(part) = row.get_ref(2).ok().and_then(|v| v.as_str().ok())
            && let Some(text) = parse_text_part(part)
        {
            texts.push(text);
        }
    }
    if let Some((role, texts)) = current
        && !texts.is_empty()
    {
        chat.messages.push((role, texts.join("\n")));
    }
    QueryResult::Ok(Some(chat))
}

fn parse_message(json: &str, model: &mut Option<String>) -> Option<Role> {
    let message: Message = serde_json::from_str(json).ok()?;
    let role = match &*message.role {
        "user" => Role::User,
        // A summary is what compaction wrote in place of the messages before it.
        "assistant" if message.summary.is_none_or(|s| s.get() != "true") => Role::Assistant,
        _ => return None,
    };
    if role == Role::Assistant {
        if let Some(m) = message
            .model_id
            .as_deref()
            .and_then(clean)
            .or_else(|| message.model.and_then(|m| m.0))
        {
            *model = Some(m);
        }
    } else if model.is_none()
        && let Some(m) = message.model.and_then(|m| m.0)
    {
        *model = Some(m);
    }
    Some(role)
}

/// Synthetic/ignored text is what opencode adds, not what anyone typed or replied.
fn parse_text_part(json: &str) -> Option<String> {
    if top_level_str(json.as_bytes(), b"type").as_deref() != Some(b"text") {
        return None;
    }
    let part: Part = serde_json::from_str(json).ok()?;
    if part.kind != "text" || part.synthetic.unwrap_or(false) || part.ignored.unwrap_or(false) {
        return None;
    }
    part.text.map(Cow::into_owned)
}

const V2_SESSION_QUERIES: &[&str] = &[
    "SELECT directory, title, time_created, time_updated, time_archived, parent_id, model
     FROM session_v2 WHERE id = ?1",
    "SELECT directory, title, time_created, time_updated, time_archived, parent_id, NULL
     FROM session_v2 WHERE id = ?1",
    "SELECT directory, title, time_created, time_updated, NULL, parent_id, NULL
     FROM session_v2 WHERE id = ?1",
];

const V1_SESSION_QUERIES: &[&str] = &[
    "SELECT directory, title, time_created, time_updated, time_archived, parent_id, model
     FROM session WHERE id = ?1",
    "SELECT directory, title, time_created, time_updated, time_archived, parent_id, NULL
     FROM session WHERE id = ?1",
    "SELECT directory, title, time_created, time_updated, NULL, parent_id, NULL
     FROM session WHERE id = ?1",
];

fn read_session_table(
    conn: &Connection,
    queries: &[&str],
    id: &str,
) -> QueryResult<Option<Session>> {
    for sql in queries {
        let mut stmt = match conn.prepare_cached(sql) {
            Ok(stmt) => stmt,
            Err(e) if is_schema_error(&e) => continue,
            Err(_) => return QueryResult::DbError,
        };
        return match stmt
            .query_row([id], |r| {
                Ok(Session {
                    directory: r.get(0)?,
                    title: r.get(1)?,
                    created: r.get(2)?,
                    updated: r.get(3)?,
                    archived: r.get(4)?,
                    parent: r.get(5)?,
                    model: r.get(6)?,
                })
            })
            .optional()
        {
            Ok(s) => QueryResult::Ok(s),
            Err(_) => QueryResult::DbError,
        };
    }
    QueryResult::SchemaMismatch
}

/// Model identifier in OpenCode rows: accepts a plain string, `{"id": …}`, or `{"modelID": …}`,
/// ignoring unexpected JSON shapes instead of dropping the parent message.
struct ModelRef(Option<String>);

impl<'de> Deserialize<'de> for ModelRef {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Option<String>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("model string or object")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(clean(v))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut id: Option<String> = None;
                let mut model_id: Option<String> = None;
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "id" => {
                            if let Some(s) = map.next_value::<Option<Cow<'de, str>>>()?
                                && let Some(c) = clean(&s)
                            {
                                id = Some(c);
                            }
                        }
                        "modelID" => {
                            if let Some(s) = map.next_value::<Option<Cow<'de, str>>>()?
                                && let Some(c) = clean(&s)
                            {
                                model_id = Some(c);
                            }
                        }
                        _ => {
                            map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(id.or(model_id))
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
        }
        deserializer.deserialize_any(V).map(ModelRef)
    }
}

/// The model's id from a `{"id": …, "providerID": …}` (or plain string) column.
fn model_of(json: &str) -> Option<String> {
    serde_json::from_str::<ModelRef>(json).ok()?.0
}

struct Session {
    directory: Option<String>,
    title: Option<String>,
    created: Option<i64>,
    updated: Option<i64>,
    archived: Option<i64>,
    parent: Option<String>,
    model: Option<String>,
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(borrow)]
    role: Cow<'a, str>,
    #[serde(rename = "modelID", borrow)]
    model_id: Option<Cow<'a, str>>,
    model: Option<ModelRef>,
    #[serde(borrow)]
    summary: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct V2UserMessage<'a> {
    #[serde(borrow)]
    text: Option<Cow<'a, str>>,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    model: Option<ModelRef>,
}

#[derive(Deserialize)]
struct V2AssistantMessage<'a> {
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    #[serde(borrow)]
    text: Option<Cow<'a, str>>,
    model: Option<ModelRef>,
    #[serde(rename = "modelID", borrow)]
    model_id: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct Part<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    text: Option<Cow<'a, str>>,
    synthetic: Option<bool>,
    ignored: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_and_default_titles() {
        assert_eq!(
            model_of(r#"{"id":"claude-opus-5","providerID":"anthropic"}"#).as_deref(),
            Some("claude-opus-5")
        );
        assert_eq!(
            model_of(r#""claude-opus-4-6""#).as_deref(),
            Some("claude-opus-4-6")
        );
        assert_eq!(
            model_of(r#"{"id":"","modelID":"gpt-5.4"}"#).as_deref(),
            Some("gpt-5.4")
        );
        assert_eq!(model_of("not json"), None);
        assert!(is_default_title("New session"));
        assert!(is_default_title("New session - 2026-01-02T03:04:05.000Z"));
        assert!(is_default_title("Child session - 2026-01-02T03:04:05.000Z"));
        assert!(!is_default_title("Fix new session bug"));
        assert_eq!(
            OpenCode.resume("ses_1", Path::new("/x")),
            ["opencode", "--session", "ses_1"]
        );
    }
}
