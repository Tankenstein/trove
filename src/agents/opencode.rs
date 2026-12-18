use std::borrow::Cow;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, ErrorCode, OptionalExtension};
use serde::Deserialize;
use serde_json::value::RawValue;

use super::{Agent, Chat, Database, Format, Role, Store, clean, file_name, top_level_str};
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
        let data = env
            .path_var("XDG_DATA_HOME")
            .unwrap_or_else(|| env.home.join(".local").join("share"));
        vec![data.join("opencode")]
    }

    fn stores(&self, root: &Path) -> Vec<Store> {
        if file_name(root) == "opencode" && root.is_dir() {
            vec![Store::active(root.to_owned())]
        } else {
            Vec::new()
        }
    }

    /// `opencode.db`, and the databases of other release channels (`opencode-dev.db`).
    fn chats(&self, store: &Path, found: &mut dyn FnMut(PathBuf)) {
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
    /// Each session with its last update and, where the database has one, the sequence number
    /// of its latest event, which also moves while a reply streams in.
    fn versions(&self, conn: &Connection) -> Option<Vec<(String, i64)>> {
        let queries = [
            "SELECT s.id, COALESCE(s.time_updated, 0), COALESCE(MAX(e.seq), 0), COALESCE(s.time_archived, 0)
             FROM session s
             LEFT JOIN event_sequence e ON e.aggregate_id = s.id GROUP BY s.id",
            "SELECT s.id, COALESCE(s.time_updated, 0),
                    COALESCE((SELECT MAX(p.time_updated) FROM part p WHERE p.session_id = s.id), 0),
                    COALESCE(s.time_archived, 0)
             FROM session s",
            "SELECT id, COALESCE(time_updated, 0), 0, COALESCE(time_archived, 0) FROM session",
            "SELECT s.id, COALESCE(s.time_updated, 0),
                    COALESCE((SELECT MAX(p.time_updated) FROM part p WHERE p.session_id = s.id), 0),
                    0
             FROM session s",
            "SELECT id, COALESCE(time_updated, 0), 0, 0 FROM session",
        ];
        for sql in queries {
            let mut stmt = match conn.prepare(sql) {
                Ok(stmt) => stmt,
                Err(e) if is_schema_error(&e) => continue,
                Err(_) => return None,
            };
            let rows = stmt
                .query_map([], |r| {
                    let (id, updated, seq, archived): (String, i64, i64, i64) =
                        (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
                    let version = updated
                        .wrapping_mul(1_000_003)
                        .wrapping_add(archived.wrapping_mul(31))
                        ^ seq;
                    Ok((id, version))
                })
                .ok()?;
            return rows.collect::<rusqlite::Result<Vec<_>>>().ok();
        }
        None
    }

    fn read(&self, conn: &Connection, id: &str) -> Option<Chat> {
        let session = read_session(conn, id)?;
        let mut chat = Chat {
            cwd: session.directory.unwrap_or_default(),
            title: session.title.filter(|t| !t.starts_with("New session - ")),
            model: session.model.as_deref().and_then(model_of),
            started: session.created.map(|ms| ms / 1000),
            updated: session.updated.unwrap_or(0) / 1000,
            archived: session.archived.is_some_and(|t| t > 0),
            hidden: session.parent.as_deref().is_some_and(|p| !p.is_empty()),
            messages: Vec::new(),
        };
        if chat.hidden {
            return Some(chat);
        }
        let mut stmt = conn
            .prepare_cached(
                "SELECT m.id, m.data, p.data FROM message m JOIN part p ON p.message_id = m.id
                 WHERE m.session_id = ?1 ORDER BY m.time_created, m.id, p.id",
            )
            .ok()?;
        let mut rows = stmt.query([id]).ok()?;
        let mut last_id: Option<String> = None;
        let mut current: Option<(Role, Vec<String>)> = None;
        while let Some(row) = rows.next().ok()? {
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
        Some(chat)
    }
}

fn parse_message(json: &str, model: &mut Option<String>) -> Option<Role> {
    let message: Message = serde_json::from_str(json).ok()?;
    let role = match &*message.role {
        "user" => Role::User,
        // A summary is what compaction wrote in place of the messages before it.
        "assistant" if message.summary.is_none_or(|s| s.get() != "true") => Role::Assistant,
        _ => return None,
    };
    if role == Role::Assistant
        && let Some(m) = message.model_id.as_deref().and_then(clean)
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

fn is_schema_error(err: &rusqlite::Error) -> bool {
    match err {
        rusqlite::Error::SqlInputError { error, msg, .. } => {
            error.code == ErrorCode::Unknown && msg.starts_with("no such ")
        }
        rusqlite::Error::SqliteFailure(error, Some(msg)) => {
            error.code == ErrorCode::Unknown && msg.starts_with("no such ")
        }
        _ => false,
    }
}

fn read_session(conn: &Connection, id: &str) -> Option<Session> {
    let queries = [
        "SELECT directory, title, time_created, time_updated, time_archived, parent_id, model
         FROM session WHERE id = ?1",
        "SELECT directory, title, time_created, time_updated, time_archived, parent_id, NULL
         FROM session WHERE id = ?1",
        "SELECT directory, title, time_created, time_updated, NULL, parent_id, NULL
         FROM session WHERE id = ?1",
    ];
    for sql in queries {
        let mut stmt = match conn.prepare_cached(sql) {
            Ok(stmt) => stmt,
            Err(e) if is_schema_error(&e) => continue,
            Err(_) => return None,
        };
        return stmt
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
            .ok()?;
    }
    None
}

/// The model's id from a `{"id": …, "providerID": …}` column.
fn model_of(json: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Model {
        id: Option<String>,
        #[serde(rename = "modelID")]
        model_id: Option<String>,
    }
    let model = serde_json::from_str::<Model>(json).ok()?;
    model.id.or(model.model_id).as_deref().and_then(clean)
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
    #[serde(borrow)]
    summary: Option<&'a RawValue>,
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
    fn models() {
        assert_eq!(
            model_of(r#"{"id":"claude-opus-5","providerID":"anthropic"}"#).as_deref(),
            Some("claude-opus-5")
        );
        assert_eq!(model_of("not json"), None);
        assert_eq!(
            OpenCode.resume("ses_1", Path::new("/x")),
            ["opencode", "--session", "ses_1"]
        );
    }
}
