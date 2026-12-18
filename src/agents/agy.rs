use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};

use percent_encoding::percent_decode_str;
use serde::Deserialize;

use super::{
    Agent, Event, Format, Lines, Msg, Role, Store, Summary, clean, file_name, is_uuid, open_db,
    prompt, timestamp, top_level_str,
};
use crate::env::Env;

/// Antigravity CLI.
pub struct Agy;

impl Agent for Agy {
    fn name(&self) -> &'static str {
        "agy"
    }

    fn color(&self) -> u8 {
        80
    }

    fn roots(&self, env: &Env) -> Vec<PathBuf> {
        vec![env.home.join(".gemini").join("antigravity-cli")]
    }

    fn stores(&self, root: &Path) -> Vec<Store> {
        let brain = root.join("brain");
        if file_name(root) == "antigravity-cli" && brain.is_dir() {
            vec![Store::active(brain)]
        } else {
            Vec::new()
        }
    }

    /// Each chat has a folder named by its id. Under each chat's folder, `transcript.jsonl` cuts
    /// long messages short so we read `transcript_full.jsonl`.
    fn chats(&self, store: &Path, found: &mut dyn FnMut(PathBuf)) {
        let Ok(entries) = fs::read_dir(store) else {
            return;
        };
        for entry in entries.flatten() {
            if is_uuid(&entry.file_name().to_string_lossy()) {
                found(
                    entry
                        .path()
                        .join(".system_generated")
                        .join("logs")
                        .join("transcript_full.jsonl"),
                );
            }
        }
    }

    fn format(&self) -> Format<'_> {
        Format::Lines(self)
    }

    /// The chats' titles and folders are only in agy's database.
    fn summary_files(&self, root: &Path) -> Vec<PathBuf> {
        let db = root.join("conversation_summaries.db");
        if db.is_file() { vec![db] } else { Vec::new() }
    }

    fn summaries(&self, db: &Path) -> Option<Vec<(String, Summary)>> {
        let conn = open_db(db)?;
        let mut stmt = conn
            .prepare(
                "SELECT conversation_id, title, workspace_uris,
                        COALESCE(parent_conversation_id, '') <> ''
                 FROM conversation_summaries",
            )
            .ok()?;
        let rows = stmt
            .query_map([], |r| {
                let title: Option<String> = r.get(1)?;
                let uris: Option<String> = r.get(2)?;
                let summary = Summary {
                    title: title.as_deref().and_then(clean),
                    auto_title: None,
                    cwd: uris.as_deref().and_then(folder),
                    hidden: r.get(3)?,
                };
                Ok((r.get(0)?, summary))
            })
            .ok()?;
        rows.collect::<Result<_, _>>().ok()
    }

    fn resume(&self, id: &str, _file: &Path) -> Vec<String> {
        vec!["agy".into(), "--conversation".into(), id.into()]
    }
}

impl Lines for Agy {
    fn session_id(&self, file: &Path) -> Option<String> {
        let id = file_name(file.ancestors().nth(3)?);
        is_uuid(id).then(|| id.to_owned())
    }

    fn line(&self, line: &[u8]) -> Option<Event> {
        // Most steps are tool calls and their output, skipped unread.
        if !matches!(
            top_level_str(line, b"type").as_deref(),
            Some(b"USER_INPUT" | b"PLANNER_RESPONSE")
        ) {
            return None;
        }
        let step: Step = serde_json::from_slice(line).ok()?;
        let content = step.content.as_deref().unwrap_or_default();
        let (role, text) = match (&*step.source, &*step.kind) {
            ("USER_EXPLICIT", "USER_INPUT") => (Role::User, request(content)),
            ("MODEL", "PLANNER_RESPONSE") => (Role::Assistant, clean(content)),
            _ => return None,
        };
        let model = step.model.as_deref().and_then(clean);
        let Some(text) = text else {
            return (role == Role::Assistant)
                .then_some(model)
                .flatten()
                .map(Event::Model);
        };
        Some(Event::Msg(Msg {
            role,
            text,
            at: step.created_at.as_deref().and_then(timestamp),
            model,
            folder: None,
        }))
    }
}

/// agy wraps what was typed in `<USER_REQUEST>` and follows it with context of its own.
fn request(content: &str) -> Option<String> {
    let rest = content.trim_start().strip_prefix("<USER_REQUEST>")?;
    prompt(rest.split_once("</USER_REQUEST>")?.0)
}

/// The first local folder in a JSON list of workspace URIs.
fn folder(uris: &str) -> Option<String> {
    let uris: Vec<String> = serde_json::from_str(uris).ok()?;
    uris.iter().find_map(|uri| {
        let rest = uri
            .strip_prefix("file://localhost")
            .or_else(|| uri.strip_prefix("file://"))?;
        let decoded = percent_decode_str(rest).decode_utf8().ok()?;
        let path = strip_windows_uri_slash(&decoded);
        let path = if cfg!(windows) {
            Cow::Owned(path.replace('/', "\\"))
        } else {
            Cow::Borrowed(path)
        };
        Path::new(&*path).is_absolute().then(|| path.into_owned())
    })
}

fn strip_windows_uri_slash(path: &str) -> &str {
    if cfg!(windows) {
        let bytes = path.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            return &path[1..];
        }
    }
    path
}

#[derive(Deserialize)]
struct Step<'a> {
    #[serde(borrow)]
    source: Cow<'a, str>,
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    created_at: Option<Cow<'a, str>>,
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(borrow)]
    content: Option<Cow<'a, str>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(line: &str) -> Option<(Role, String)> {
        match Agy.line(line.as_bytes()) {
            Some(Event::Msg(m)) => Some((m.role, m.text)),
            _ => None,
        }
    }

    #[test]
    fn steps() {
        let user = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-01-02T03:04:05Z","content":"<USER_REQUEST>\nfix checkout\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nopen files\n</ADDITIONAL_METADATA>"}"#;
        assert_eq!(msg(user), Some((Role::User, "fix checkout".into())));
        let settings = r#"{"step_index":1,"source":"USER_EXPLICIT","type":"USER_INPUT","model":"should-ignore","content":"<USER_SETTINGS_CHANGE>mode</USER_SETTINGS_CHANGE>"}"#;
        assert!(Agy.line(settings.as_bytes()).is_none());
        let reply = r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","content":"Patched the cart.","model":"gemini-4"}"#;
        assert_eq!(
            msg(reply),
            Some((Role::Assistant, "Patched the cart.".into()))
        );
        let tool_call = r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","model":"gemini-4","tool_calls":[{"name":"shell"}]}"#;
        assert!(matches!(Agy.line(tool_call.as_bytes()), Some(Event::Model(m)) if m == "gemini-4"));
        let output = r#"{"step_index":4,"source":"MODEL","type":"GENERIC","content":"{\"type\":\"USER_INPUT\"}"}"#;
        assert!(Agy.line(output.as_bytes()).is_none());
        let system =
            r#"{"step_index":5,"source":"SYSTEM","type":"SYSTEM_MESSAGE","content":"reminder"}"#;
        assert!(Agy.line(system.as_bytes()).is_none());
        let escaped = r#"{"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","model":"claude\u002dopus-4-6","content":"ok"}"#;
        let Some(Event::Msg(m)) = Agy.line(escaped.as_bytes()) else {
            panic!()
        };
        assert_eq!(m.model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(Agy.model_label("claude-opus-4-6"), "opus 4.6");

        // Huge tool payloads with type anywhere (start, sandwiched, tail) or whitespace work.
        let pad = "a".repeat(8192);
        let huge_tail = format!(
            r#"{{"content":"{pad}","model":"gemini-4","source":"MODEL","step_index":7,"type": "PLANNER_RESPONSE"}}"#
        );
        assert_eq!(msg(&huge_tail), Some((Role::Assistant, pad.clone())));
        let huge_sandwiched = format!(
            r#"{{"content":"{pad}","type":"PLANNER_RESPONSE","source":"MODEL","extra":"{pad}"}}"#
        );
        assert_eq!(msg(&huge_sandwiched), Some((Role::Assistant, pad.clone())));
        let huge_noise = format!(
            r#"{{"step_index":8,"source":"MODEL","type":"GENERIC","meta":{{"type":"USER_INPUT"}},"content":"{pad}"}}"#
        );
        assert!(Agy.line(huge_noise.as_bytes()).is_none());
    }

    #[test]
    fn workspace_folders() {
        #[cfg(not(windows))]
        {
            assert_eq!(
                folder(r#"["file:///home/a/my%20shop"]"#).as_deref(),
                Some("/home/a/my shop")
            );
            assert_eq!(
                folder(r#"["file://localhost/home/a/shop"]"#).as_deref(),
                Some("/home/a/shop")
            );
            assert_eq!(
                folder(r#"["https://example.com/x", "file:///home/a/x"]"#).as_deref(),
                Some("/home/a/x")
            );
        }
        #[cfg(windows)]
        {
            assert_eq!(
                folder(r#"["file:///C:/Users/a/my%20shop"]"#).as_deref(),
                Some(r"C:\Users\a\my shop")
            );
            assert_eq!(
                folder(r#"["file://localhost/C:/Users/a/shop"]"#).as_deref(),
                Some(r"C:\Users\a\shop")
            );
        }
        assert_eq!(folder("[]"), None);
        assert_eq!(folder(r#"["file://relative"]"#), None);
    }

    #[test]
    fn session_ids() {
        let path = Path::new(
            "/h/.gemini/antigravity-cli/brain/3f2a9b1c-0000-4000-8000-000000000001/.system_generated/logs/transcript_full.jsonl",
        );
        assert_eq!(
            Agy.session_id(path).as_deref(),
            Some("3f2a9b1c-0000-4000-8000-000000000001")
        );
    }
}
