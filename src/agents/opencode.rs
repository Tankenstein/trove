use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;

use super::{Agent, Chat, Database, Format, Role, clean, file_name};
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
            .unwrap_or_else(|| env.home.join(".local/share"));
        vec![data.join("opencode")]
    }

    fn stores(&self, root: &Path) -> Vec<(PathBuf, bool)> {
        if file_name(root) == "opencode" && root.is_dir() {
            vec![(root.to_owned(), false)]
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
        queries.iter().find_map(|sql| {
            let mut stmt = conn.prepare(sql).ok()?;
            let rows = stmt.query_map([], |r| {
                let (id, updated, seq, archived): (String, i64, i64, i64) =
                    (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
                let version = updated
                    .wrapping_mul(1_000_003)
                    .wrapping_add(archived.wrapping_mul(31))
                    ^ seq;
                Ok((id, version))
            });
            rows.ok()?.collect::<rusqlite::Result<Vec<_>>>().ok()
        })
    }

    fn read(&self, conn: &Connection, id: &str) -> Option<Chat> {
        let session = read_session(conn, id)?;
        let mut chat = Chat {
            cwd: session.directory.unwrap_or_default(),
            title: session
                .title
                .filter(|t| !t.starts_with("New session - "))
                .and_then(|t| clean(&t)),
            model: session.model.as_deref().and_then(model_of),
            started: session.created.map(|ms| ms / 1000),
            updated: session.updated.unwrap_or(0) / 1000,
            archived: session.archived.is_some(),
            hidden: session.parent.is_some(),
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
        let rows = stmt
            .query_map([id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })
            .ok()?;
        let mut current: Option<(String, Role, Vec<String>)> = None;
        for row in rows {
            let (message_id, Some(message), Some(part)) = row.ok()? else {
                continue;
            };
            let Ok(message) = serde_json::from_str::<Message>(&message) else {
                continue;
            };
            let role = match message.role.as_str() {
                "user" => Role::User,
                // A summary is what compaction wrote in place of the messages before it.
                "assistant" if message.summary != Some(serde_json::Value::Bool(true)) => {
                    Role::Assistant
                }
                _ => continue,
            };
            if role == Role::Assistant
                && let Some(model) = message.model_id.as_deref().and_then(clean)
            {
                chat.model = Some(model);
            }
            if current.as_ref().is_none_or(|(m, _, _)| *m != message_id) {
                chat.messages.extend(
                    current
                        .take()
                        .map(|(_, role, texts)| (role, texts.join("\n"))),
                );
                current = Some((message_id, role, Vec::new()));
            }
            // Synthetic text is what opencode adds, not what anyone typed or replied.
            if let Ok(part) = serde_json::from_str::<Part>(&part)
                && part.kind == "text"
                && !part.synthetic.unwrap_or(false)
                && !part.ignored.unwrap_or(false)
                && let (Some(text), Some((_, _, texts))) = (part.text, current.as_mut())
            {
                texts.push(text);
            }
        }
        chat.messages
            .extend(current.map(|(_, role, texts)| (role, texts.join("\n"))));
        chat.messages.retain(|(_, text)| !text.trim().is_empty());
        Some(chat)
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
        let Ok(mut stmt) = conn.prepare_cached(sql) else {
            continue;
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
struct Message {
    role: String,
    #[serde(rename = "modelID")]
    model_id: Option<String>,
    summary: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Part {
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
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
