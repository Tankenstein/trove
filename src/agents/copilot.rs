use std::borrow::Cow;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    Agent, Event, Format, Header, JsonStr, Lines, Msg, Role, Store, Summary, Walk, clean,
    file_name, is_uuid, prompt, read_json_str, skip_value, text_of, timestamp, walk_top_level,
};
use crate::env::Env;

pub struct Copilot;

impl Agent for Copilot {
    fn name(&self) -> &'static str {
        "copilot"
    }

    fn color(&self) -> u8 {
        72
    }

    fn roots(&self, env: &Env) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = env.path_var("COPILOT_HOME").into_iter().collect();
        roots.push(env.home.join(".copilot"));
        roots
    }

    fn stores(&self, root: &Path) -> Vec<Store> {
        let sessions = root.join("session-state");
        if sessions.is_dir() {
            vec![Store::active(sessions)]
        } else {
            Vec::new()
        }
    }

    fn chats(&self, store: &Path, found: &mut dyn FnMut(PathBuf)) {
        let Ok(entries) = fs::read_dir(store) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_dir = entry
                .file_type()
                .is_ok_and(|t| t.is_dir() || (t.is_symlink() && path.is_dir()));
            if is_dir {
                found(path.join("events.jsonl"));
            } else if file_name(&path).strip_suffix(".jsonl").is_some_and(is_uuid) {
                // Legacy flat `<uuid>.jsonl` session layout.
                found(path);
            }
        }
    }

    fn format(&self) -> Format<'_> {
        Format::Lines(self)
    }

    /// `workspace.yaml` holds each chat's title, summary, and current folder, and can change
    /// without `events.jsonl` growing.
    fn summary_files(&self, root: &Path) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(root.join("session-state")) else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir() || t.is_symlink()))
            .map(|e| e.path().join("workspace.yaml"))
            .collect();
        files.sort();
        files
    }

    fn summaries(&self, file: &Path) -> Option<Vec<(String, Summary)>> {
        let Some(id) = self.summary_session_id(file) else {
            return Some(Vec::new());
        };
        let yaml = fs::read_to_string(file).ok()?;
        Some(vec![(id, parse_workspace_yaml(&yaml))])
    }

    fn summary_session_id(&self, file: &Path) -> Option<String> {
        if file_name(file) != "workspace.yaml" {
            return None;
        }
        let id = file_name(file.parent()?);
        (!id.is_empty()).then(|| id.to_owned())
    }

    fn resume(&self, id: &str, _file: &Path) -> Vec<String> {
        vec!["copilot".into(), format!("--resume={id}")]
    }
}

impl Lines for Copilot {
    fn session_id(&self, file: &Path) -> Option<String> {
        if file_name(file) == "events.jsonl" {
            Some(file_name(file.parent()?).to_owned()).filter(|id| !id.is_empty())
        } else {
            file_name(file)
                .strip_suffix(".jsonl")
                .filter(|id| is_uuid(id))
                .map(str::to_owned)
        }
    }

    /// The first event starts the session, with its initial folder and model.
    fn start_header(&self, _file: &Path, first_line: &[u8]) -> Header {
        start(first_line).unwrap_or_default()
    }

    fn line(&self, b: &[u8]) -> Option<Event> {
        let Envelope {
            kind,
            data,
            timestamp: ts,
        } = scan_envelope(b)?;
        let data = data?;
        // Single-pass scan over `data`: rejects subagent turns and handles model-only/empty-tool
        // turns without rescanning huge `toolRequests`/`reasoningOpaque` payloads.
        let scanned = scan_data(data, &kind)?;
        match &*kind {
            b"session.model_change" | b"session.resume" => return scanned.model.map(Event::Model),
            b"assistant.message" if scanned.empty_content => {
                return scanned.model.map(Event::Model);
            }
            b"user.message" | b"assistant.message" => {}
            _ => return None,
        }
        let d: Data = serde_json::from_slice(data).ok()?;
        let role = match &*kind {
            b"user.message" if d.source.as_deref().is_none_or(typed) => Role::User,
            b"assistant.message" => Role::Assistant,
            _ => return None,
        };
        let model = d.model.as_deref().and_then(clean);
        let text = d.content.and_then(text_of).and_then(|t| match role {
            Role::User => prompt(&t),
            Role::Assistant => clean(&t),
        });
        let Some(text) = text else {
            return (role == Role::Assistant)
                .then_some(model)
                .flatten()
                .map(Event::Model);
        };
        let at = ts
            .as_deref()
            .and_then(|s| std::str::from_utf8(s).ok().and_then(timestamp));
        Some(Event::Msg(Msg {
            role,
            text,
            at,
            model,
            folder: None,
        }))
    }
}

struct Envelope<'a> {
    kind: JsonStr<'a>,
    data: Option<&'a [u8]>,
    timestamp: Option<JsonStr<'a>>,
}

struct DataScan {
    model: Option<String>,
    empty_content: bool,
}

fn scan_envelope(b: &[u8]) -> Option<Envelope<'_>> {
    let mut kind: Option<JsonStr<'_>> = None;
    let mut data: Option<&[u8]> = None;
    let mut ts: Option<JsonStr<'_>> = None;
    let walked = walk_top_level(b, |k, v_start| match k {
        b"agentId" => {
            if let Some((val, end)) = read_json_str(b, v_start) {
                if !val.is_empty() {
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(Some(end))
            } else {
                ControlFlow::Continue(None)
            }
        }
        b"type" => {
            let Some((val, end)) = read_json_str(b, v_start) else {
                return ControlFlow::Break(());
            };
            if !matches!(
                &*val,
                b"user.message"
                    | b"assistant.message"
                    | b"session.model_change"
                    | b"session.resume"
            ) {
                return ControlFlow::Break(());
            }
            kind = Some(val);
            ControlFlow::Continue(Some(end))
        }
        b"data" => {
            let Some(end) = skip_value(b, v_start) else {
                return ControlFlow::Break(());
            };
            data = Some(&b[v_start..end]);
            ControlFlow::Continue(Some(end))
        }
        b"timestamp" => {
            if let Some((val, end)) = read_json_str(b, v_start) {
                ts = Some(val);
                ControlFlow::Continue(Some(end))
            } else {
                ControlFlow::Continue(None)
            }
        }
        _ => ControlFlow::Continue(None),
    });
    if walked != Walk::Done {
        return None;
    }
    kind.map(|kind| Envelope {
        kind,
        data,
        timestamp: ts,
    })
}

fn scan_data(data: &[u8], kind: &[u8]) -> Option<DataScan> {
    let model_key: Option<&[u8]> = match kind {
        b"session.model_change" => Some(b"newModel"),
        b"session.resume" => Some(b"selectedModel"),
        b"assistant.message" => Some(b"model"),
        _ => None,
    };
    let check_empty = kind == b"assistant.message";
    let mut model: Option<JsonStr<'_>> = None;
    let mut empty_content = false;
    let walked = walk_top_level(data, |k, v_start| {
        if matches!(k, b"agentId" | b"parentToolCallId") {
            if let Some((val, end)) = read_json_str(data, v_start) {
                if !val.is_empty() {
                    return ControlFlow::Break(());
                }
                return ControlFlow::Continue(Some(end));
            }
            return ControlFlow::Continue(None);
        }
        if model_key == Some(k) {
            if let Some((val, end)) = read_json_str(data, v_start) {
                model = Some(val);
                return ControlFlow::Continue(Some(end));
            }
            return ControlFlow::Continue(None);
        }
        if check_empty && k == b"content" {
            let Some(end) = skip_value(data, v_start) else {
                return ControlFlow::Break(());
            };
            empty_content = &data[v_start..end] == b"\"\"";
            return ControlFlow::Continue(Some(end));
        }
        ControlFlow::Continue(None)
    });
    (walked == Walk::Done).then(|| DataScan {
        model: model.and_then(|m| std::str::from_utf8(&m).ok().and_then(clean)),
        empty_content,
    })
}

fn start(line: &[u8]) -> Option<Header> {
    let start: Start = serde_json::from_slice(line).ok()?;
    (start.kind == "session.start").then(|| Header {
        cwd: start.data.context.and_then(|c| c.cwd),
        started: start.timestamp.as_deref().and_then(timestamp),
        model: start.data.selected_model,
        ..Header::default()
    })
}

/// Whether a user message was typed: Copilot also sends skills and other agents' messages as the
/// user's.
fn typed(source: &str) -> bool {
    source.is_empty()
        || matches!(source, "user" | "autopilot")
        || ["command-", "schedule-", "autopilot-", "automation-"]
            .iter()
            .any(|p| source.starts_with(p))
}

/// Single-pass parser for top-level keys in Copilot's `workspace.yaml`, supporting single-line
/// scalars, wrapped multiline plain scalars, and indented block scalars (`|`, `|-`, `>`, `>-`).
fn parse_workspace_yaml(yaml: &str) -> Summary {
    let mut name: Option<String> = None;
    let mut summary: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut user_named: Option<bool> = None;

    let lines: Vec<&str> = yaml.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if line.starts_with([' ', '\t', '#']) {
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim_end();
        if !matches!(key, "name" | "summary" | "cwd" | "user_named") {
            continue;
        }
        let raw = rest.trim();
        if key == "user_named" {
            let v = strip_yaml_comment(raw).trim_matches(['\'', '"']);
            user_named = if v.eq_ignore_ascii_case("true") {
                Some(true)
            } else if v.eq_ignore_ascii_case("false") {
                Some(false)
            } else {
                None
            };
            continue;
        }
        let val = if raw.starts_with(['|', '>']) {
            let folded = raw.starts_with('>');
            let mut block = Vec::new();
            let mut indent: Option<usize> = None;
            while i < lines.len() {
                let next = lines[i];
                if next.trim().is_empty() {
                    block.push("");
                    i += 1;
                    continue;
                }
                let spaces = next.bytes().take_while(|&b| b == b' ').count();
                if spaces == 0 {
                    break;
                }
                let base = *indent.get_or_insert(spaces);
                let cut = spaces.min(base);
                block.push(&next[cut..]);
                i += 1;
            }
            while block.last() == Some(&"") {
                block.pop();
            }
            let joined = if folded {
                block.join(" ")
            } else {
                block.join("\n")
            };
            clean(&joined)
        } else if raw.is_empty() {
            // Wrapped multiline plain scalar (`summary:\n  First line\n  second line`).
            let mut parts = Vec::new();
            while i < lines.len() {
                let next = lines[i];
                if next.trim().is_empty() {
                    i += 1;
                    continue;
                }
                if !next.starts_with([' ', '\t']) {
                    break;
                }
                let trimmed = next.trim();
                if trimmed.starts_with("- ") {
                    break;
                }
                parts.push(trimmed);
                i += 1;
            }
            if parts.is_empty() {
                None
            } else {
                parse_yaml_scalar(&parts.join(" "))
            }
        } else {
            parse_yaml_scalar(raw)
        };
        match key {
            "name" => name = val,
            "summary" => summary = val,
            "cwd" => cwd = val,
            _ => {}
        }
    }
    let (title, auto_title) = if user_named == Some(false) {
        (None, name.or(summary))
    } else {
        (name, summary)
    };
    Summary {
        title,
        auto_title,
        cwd,
        hidden: false,
        archived: None,
    }
}

fn strip_yaml_comment(value: &str) -> &str {
    let bytes = value.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'#' && (i == 0 || matches!(bytes[i - 1], b' ' | b'\t')) {
            return value[..i].trim_end();
        }
    }
    value
}

fn parse_yaml_scalar(value: &str) -> Option<String> {
    let value = if value.starts_with('"') {
        serde_json::from_str(value).ok()?
    } else if let Some(quoted) = value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
        quoted.replace("''", "'")
    } else {
        let plain = strip_yaml_comment(value);
        if matches!(plain, "" | "null" | "Null" | "NULL" | "~") {
            return None;
        }
        plain.to_owned()
    };
    clean(&value)
}

#[derive(Deserialize)]
struct Data<'a> {
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(borrow)]
    source: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct Start {
    #[serde(rename = "type")]
    kind: String,
    timestamp: Option<String>,
    data: StartData,
}

#[derive(Deserialize)]
struct StartData {
    #[serde(rename = "selectedModel")]
    selected_model: Option<String>,
    context: Option<Context>,
}

#[derive(Deserialize)]
struct Context {
    cwd: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages() {
        let user = r#"{"type":"user.message","id":"b","parentId":"a","timestamp":"2026-01-02T03:04:05Z","data":{"content":"fix login"}}"#;
        let Some(Event::Msg(m)) = Copilot.line(user.as_bytes()) else {
            panic!()
        };
        assert_eq!(
            (m.role, m.text.as_str(), m.at),
            (Role::User, "fix login", Some(1_767_323_045))
        );
        let reply = r#"{"type":"assistant.message","id":"c","parentId":"b","timestamp":"t","data":{"content":"Done.","model":"gpt-5.4","toolRequests":[]}}"#;
        let Some(Event::Msg(m)) = Copilot.line(reply.as_bytes()) else {
            panic!()
        };
        assert_eq!(
            (m.role, m.text.as_str(), m.model.as_deref()),
            (Role::Assistant, "Done.", Some("gpt-5.4"))
        );
        let empty_tool_turn = r#"{"type":"assistant.message","id":"c2","data":{"content":"","model":"claude-opus-4-6","toolRequests":[{"name":"bash","args":{}}]}}"#;
        assert!(
            matches!(Copilot.line(empty_tool_turn.as_bytes()), Some(Event::Model(m)) if m == "claude-opus-4-6")
        );
        let tool =
            r#"{"type":"tool.execution_complete","id":"d","data":{"content":"ran user.message"}}"#;
        assert!(Copilot.line(tool.as_bytes()).is_none());
        let changed =
            r#"{"type":"session.model_change","id":"e","data":{"newModel":"claude-sonnet-4.5"}}"#;
        assert!(
            matches!(Copilot.line(changed.as_bytes()), Some(Event::Model(m)) if m == "claude-sonnet-4.5")
        );
        let resumed = r#"{"type":"session.resume","id":"f","data":{"selectedModel":"gpt-5.3-codex","context":{"cwd":"/a"}}}"#;
        assert!(
            matches!(Copilot.line(resumed.as_bytes()), Some(Event::Model(m)) if m == "gpt-5.3-codex")
        );
    }

    #[test]
    fn only_what_the_user_and_main_agent_said() {
        let text = |line: &str| match Copilot.line(line.as_bytes()) {
            Some(Event::Msg(m)) => Some(m.text),
            _ => None,
        };
        let skipped = [
            r#"{"type":"assistant.message","agentId":"sub-1","data":{"content":"from a sub-agent"}}"#,
            r#"{"type":"assistant.message","data":{"content":"also","parentToolCallId":"call_1"}}"#,
            r#"{"type":"user.message","data":{"content":"skill text","source":"skill-pdf"}}"#,
            r#"{"type":"user.message","data":{"content":"hand-off","source":"agent-2"}}"#,
            r#"{"type":"user.message","data":{"content":"mem","source":"memory"}}"#,
            r#"{"type":"session.model_change","data":{"newModel":"gpt-5.4-mini","agentId":"sub-1"}}"#,
            r#"{"type":"session.resume","agentId":"sub-1","data":{"selectedModel":"gpt-5.4-mini"}}"#,
            r#"{"type":"assistant.message","agentId":"sub-1"#,
            r#"{"type":"assistant.message","data":{"content":"","model":"gpt-5.4","bad":"unterminated"#,
        ];
        for line in skipped {
            assert!(Copilot.line(line.as_bytes()).is_none(), "{line}");
        }
        let command =
            r#"{"type":"user.message","data":{"content":"/review","source":"command-review"}}"#;
        assert_eq!(text(command).as_deref(), Some("/review"));
        let auto =
            r#"{"type":"user.message","data":{"content":"nightly check","source":"automation-1"}}"#;
        assert_eq!(text(auto).as_deref(), Some("nightly check"));
        let pilot = r#"{"type":"user.message","data":{"content":"ship it","source":"autopilot"}}"#;
        assert_eq!(text(pilot).as_deref(), Some("ship it"));
        let nested = r#"{"type":"assistant.message","data":{"content":"Sent.","toolRequests":[{"arguments":{"type":"user.message"}}]}}"#;
        assert_eq!(text(nested).as_deref(), Some("Sent."));
    }

    #[test]
    fn yaml_values() {
        let yaml = "name: \"Fix \\\"login\\\"\"\nsummary: >-\n  first line\n  second line\ncwd: /a/b\nempty: null\ntilde: ~\n";
        let s = parse_workspace_yaml(yaml);
        assert_eq!(s.title.as_deref(), Some("Fix \"login\""));
        assert_eq!(s.auto_title.as_deref(), Some("first line second line"));
        assert_eq!(s.cwd.as_deref(), Some("/a/b"));

        let auto_named = "name: 'it''s auto'\nuser_named: False # auto\nsummary:\n  wrapped plain\n  summary text\ncwd: /a/b # note\n";
        let s = parse_workspace_yaml(auto_named);
        assert_eq!(s.title, None);
        assert_eq!(s.auto_title.as_deref(), Some("it's auto"));
        assert_eq!(s.cwd.as_deref(), Some("/a/b"));

        let wrapped = "summary:\n  first wrapped\n  second wrapped\n";
        assert_eq!(
            parse_workspace_yaml(wrapped).auto_title.as_deref(),
            Some("first wrapped second wrapped")
        );
    }

    #[test]
    fn session_start_and_title() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("3f2a");
        fs::create_dir_all(&session).unwrap();
        let path = session.join("events.jsonl");
        let yaml = session.join("workspace.yaml");
        fs::write(
            &yaml,
            "id: 3f2a\nname: \"Login fix\"\nsummary: Fixes the login form\ncwd: /home/a/app/web\n",
        )
        .unwrap();
        let start = br#"{"type":"session.start","id":"a","parentId":null,"timestamp":"2026-01-02T03:04:05Z","data":{"sessionId":"3f2a","selectedModel":"gpt-5.4","context":{"cwd":"/home/a/app"}}}"#;
        let h = Copilot.start_header(&path, start);
        assert_eq!(h.cwd.as_deref(), Some("/home/a/app"));
        assert_eq!(h.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(h.started, Some(1_767_323_045));
        let later = br#"{"type":"user.message","data":{"content":"more"}}"#;
        assert_eq!(Copilot.start_header(&path, later).started, None);
        let [(id, s)] = Copilot.summaries(&yaml).unwrap().try_into().unwrap();
        assert_eq!(id, "3f2a");
        assert_eq!(s.title.as_deref(), Some("Login fix"));
        assert_eq!(s.auto_title.as_deref(), Some("Fixes the login form"));
        assert_eq!(s.cwd.as_deref(), Some("/home/a/app/web"));
        assert_eq!(Copilot.resume("3f2a", &path), ["copilot", "--resume=3f2a"]);

        // Legacy flat `<uuid>.jsonl` session id extraction.
        let legacy =
            Path::new("/h/.copilot/session-state/3f2a9b1c-0000-4000-8000-000000000001.jsonl");
        assert_eq!(
            Copilot.session_id(legacy).as_deref(),
            Some("3f2a9b1c-0000-4000-8000-000000000001")
        );
    }
}
