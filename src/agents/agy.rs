use std::borrow::Cow;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use percent_encoding::percent_decode_str;

use super::{
    Agent, Event, Format, Lines, Msg, Role, Store, Summary, Walk, clean, file_name,
    is_schema_error, is_uuid, open_db, prompt, read_json_str, timestamp, walk_top_level,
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

    /// Titles, folders, and subagent flags live in `conversation_summaries.db`; archive flags live
    /// in per-conversation `annotations/<id>.pbtxt` files.
    fn summary_files(&self, root: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let db = root.join("conversation_summaries.db");
        if db.is_file() {
            files.push(db);
        }
        if let Ok(entries) = fs::read_dir(root.join("annotations")) {
            let mut notes: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| file_name(p).strip_suffix(".pbtxt").is_some_and(is_uuid))
                .collect();
            notes.sort();
            files.extend(notes);
        }
        files
    }

    fn summaries(&self, file: &Path) -> Option<Vec<(String, Summary)>> {
        if let Some(id) = self.summary_session_id(file) {
            let text = fs::read_to_string(file).ok()?;
            // Proto3 omits default `archived: false` when rewritten, so absence means unarchived.
            let archived = pbtxt_bool(&text, "archived").unwrap_or(false);
            return Some(vec![(
                id,
                Summary {
                    archived: Some(archived),
                    ..Summary::default()
                },
            )]);
        }
        if file_name(file).ends_with(".pbtxt") {
            return Some(Vec::new());
        }
        let conn = open_db(file)?;
        let queries = [
            "SELECT conversation_id, title, workspace_uris,
                    COALESCE(parent_conversation_id, '') <> ''
                        OR COALESCE(nesting_depth, 0) > 0
                        OR COALESCE(source, '') = 'CORTEX_TRAJECTORY_SOURCE_SUBAGENT'
             FROM conversation_summaries
             WHERE conversation_id IS NOT NULL",
            "SELECT conversation_id, title, workspace_uris,
                    COALESCE(parent_conversation_id, '') <> ''
                        OR COALESCE(nesting_depth, 0) > 0
             FROM conversation_summaries
             WHERE conversation_id IS NOT NULL",
            "SELECT conversation_id, title, workspace_uris,
                    COALESCE(parent_conversation_id, '') <> ''
                        OR COALESCE(source, '') = 'CORTEX_TRAJECTORY_SOURCE_SUBAGENT'
             FROM conversation_summaries
             WHERE conversation_id IS NOT NULL",
            "SELECT conversation_id, title, workspace_uris,
                    COALESCE(parent_conversation_id, '') <> ''
             FROM conversation_summaries
             WHERE conversation_id IS NOT NULL",
            "SELECT conversation_id, title, workspace_uris, 0
             FROM conversation_summaries
             WHERE conversation_id IS NOT NULL",
        ];
        for sql in queries {
            let mut stmt = match conn.prepare(sql) {
                Ok(stmt) => stmt,
                Err(e) if is_schema_error(&e) => continue,
                Err(_) => return None,
            };
            let rows = stmt
                .query_map([], |r| {
                    let title: Option<String> = r.get(1)?;
                    let uris: Option<String> = r.get(2)?;
                    let summary = Summary {
                        title: title.as_deref().and_then(clean),
                        auto_title: None,
                        cwd: uris.as_deref().and_then(folder),
                        hidden: r.get(3)?,
                        archived: None,
                    };
                    Ok((r.get(0)?, summary))
                })
                .ok()?;
            return rows.collect::<Result<_, _>>().ok();
        }
        None
    }

    fn removed_summaries(&self, file: &Path) -> Vec<(String, Summary)> {
        let Some(id) = self.summary_session_id(file) else {
            return Vec::new();
        };
        vec![(
            id,
            Summary {
                archived: Some(false),
                ..Summary::default()
            },
        )]
    }

    fn summary_session_id(&self, file: &Path) -> Option<String> {
        file_name(file)
            .strip_suffix(".pbtxt")
            .filter(|id| is_uuid(id))
            .map(str::to_owned)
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
        // Single-pass top-level scan: skips huge `thinking`, `tool_calls`, and `media` fields
        // unread via SIMD instead of running serde over every PLANNER_RESPONSE.
        let mut source: Option<Cow<'_, [u8]>> = None;
        let mut kind: Option<Cow<'_, [u8]>> = None;
        let mut created_at: Option<Cow<'_, [u8]>> = None;
        let mut model: Option<Cow<'_, [u8]>> = None;
        let mut content: Option<Cow<'_, [u8]>> = None;
        if walk_top_level(line, |k, v_start| match k {
            b"type" => {
                let Some((val, end)) = read_json_str(line, v_start) else {
                    return ControlFlow::Break(());
                };
                if !matches!(&*val, b"USER_INPUT" | b"PLANNER_RESPONSE") {
                    return ControlFlow::Break(());
                }
                kind = Some(val);
                ControlFlow::Continue(Some(end))
            }
            b"source" => {
                let Some((val, end)) = read_json_str(line, v_start) else {
                    return ControlFlow::Break(());
                };
                if !matches!(&*val, b"USER_EXPLICIT" | b"MODEL") {
                    return ControlFlow::Break(());
                }
                source = Some(val);
                ControlFlow::Continue(Some(end))
            }
            b"created_at" => {
                if let Some((val, end)) = read_json_str(line, v_start) {
                    created_at = Some(val);
                    ControlFlow::Continue(Some(end))
                } else {
                    ControlFlow::Continue(None)
                }
            }
            b"model" => {
                if let Some((val, end)) = read_json_str(line, v_start) {
                    model = Some(val);
                    ControlFlow::Continue(Some(end))
                } else {
                    ControlFlow::Continue(None)
                }
            }
            b"content" => {
                if let Some((val, end)) = read_json_str(line, v_start) {
                    content = Some(val);
                    ControlFlow::Continue(Some(end))
                } else {
                    ControlFlow::Continue(None)
                }
            }
            _ => ControlFlow::Continue(None),
        }) != Walk::Done
        {
            return None;
        }
        let content_str = content
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or_default();
        let (role, text) = match (source.as_deref(), kind.as_deref()) {
            (Some(b"USER_EXPLICIT"), Some(b"USER_INPUT")) => (Role::User, request(content_str)),
            (Some(b"MODEL"), Some(b"PLANNER_RESPONSE")) => (Role::Assistant, clean(content_str)),
            _ => return None,
        };
        let model = model
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok())
            .and_then(clean);
        let Some(text) = text else {
            return (role == Role::Assistant)
                .then_some(model)
                .flatten()
                .map(Event::Model);
        };
        let at = created_at
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok())
            .and_then(timestamp);
        Some(Event::Msg(Msg {
            role,
            text,
            at,
            model,
            folder: None,
        }))
    }
}

/// Top-level boolean field in a prototext (`.pbtxt`) annotation file, e.g. `archived: true`.
fn pbtxt_bool(text: &str, key: &str) -> Option<bool> {
    let mut found = None;
    for line in text.lines() {
        if line.starts_with([' ', '\t']) {
            continue;
        }
        let Some(rest) = line
            .strip_prefix(key)
            .and_then(|r| r.trim_start().strip_prefix(':'))
        else {
            continue;
        };
        let val = rest
            .split('#')
            .next()
            .unwrap_or("")
            .trim()
            .trim_end_matches([';', ','])
            .trim();
        match val {
            "true" => found = Some(true),
            "false" => found = Some(false),
            _ => {}
        }
    }
    found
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
        let implicit = r#"{"step_index":1,"source":"USER_IMPLICIT","type":"USER_INPUT","content":"<USER_REQUEST>auto</USER_REQUEST>"}"#;
        assert!(Agy.line(implicit.as_bytes()).is_none());
        let reply = r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","content":"Patched the cart.","model":"gemini-4-neon-xhigh","thinking":"lots of thought"}"#;
        let Some(Event::Msg(m)) = Agy.line(reply.as_bytes()) else {
            panic!()
        };
        assert_eq!(
            (m.role, m.text.as_str(), m.model.as_deref()),
            (
                Role::Assistant,
                "Patched the cart.",
                Some("gemini-4-neon-xhigh")
            )
        );
        assert_eq!(
            Agy.model_label("gemini-4-neon-xhigh"),
            "gemini 4 neon xhigh"
        );
        let tool_call = r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","model":"gemini-4","thinking":"very long","tool_calls":[{"name":"shell"}]}"#;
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
        // Truncated/malformed lines are rejected instead of emitting partial messages/models.
        assert!(
            Agy.line(
                br#"{"type":"PLANNER_RESPONSE","source":"MODEL","content":"hi","thinking":"unterminated"#
            )
            .is_none()
        );
        assert!(
            Agy.line(
                br#"{"type":"PLANNER_RESPONSE","source":"MODEL","model":"gemini-4","content":"unterminated"#
            )
            .is_none()
        );
    }

    #[test]
    fn pbtxt_annotations() {
        assert_eq!(pbtxt_bool("archived: true\n", "archived"), Some(true));
        assert_eq!(
            pbtxt_bool("archived: true # inline note\n", "archived"),
            Some(true)
        );
        assert_eq!(pbtxt_bool("archived: true;\n", "archived"), Some(true));
        assert_eq!(
            pbtxt_bool("title: \"Fix\"\narchived: false\n", "archived"),
            Some(false)
        );
        assert_eq!(pbtxt_bool("title: \"Fix\"\n", "archived"), None);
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
