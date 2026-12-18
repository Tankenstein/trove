use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::{
    Agent, Event, Format, Header, Lines, Msg, Role, Store, Summary, clean, file_name, is_uuid,
    lines, prompt, timestamp, top_level_str, top_level_str_and_field, walk,
};
use crate::env::Env;

pub struct Codex;

impl Agent for Codex {
    fn name(&self) -> &'static str {
        "codex"
    }

    fn color(&self) -> u8 {
        110
    }

    fn roots(&self, env: &Env) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = env.path_var("CODEX_HOME").into_iter().collect();
        roots.push(env.home.join(".codex"));
        roots
    }

    fn stores(&self, root: &Path) -> Vec<Store> {
        [
            Store::active(root.join("sessions")),
            Store::archived(root.join("archived_sessions")),
        ]
        .into_iter()
        .filter(|s| s.path.is_dir())
        .collect()
    }

    fn chats(&self, store: &Path, found: &mut dyn FnMut(PathBuf)) {
        walk(store, 3, &mut |path| {
            let name = file_name(&path);
            if name.starts_with("rollout-") && name.ends_with(".jsonl") {
                found(path);
            }
        });
    }

    fn format(&self) -> Format<'_> {
        Format::Lines(self)
    }

    fn summary_files(&self, root: &Path) -> Vec<PathBuf> {
        let index = root.join("session_index.jsonl");
        if index.is_file() {
            vec![index]
        } else {
            Vec::new()
        }
    }

    fn summaries(&self, file: &Path) -> Option<Vec<(String, Summary)>> {
        let data = fs::read(file).ok()?;
        let names = thread_names(&data).map(|(id, name)| {
            let summary = Summary {
                title: Some(name),
                ..Summary::default()
            };
            (id, summary)
        });
        Some(names.collect())
    }

    fn resume(&self, id: &str, _file: &Path) -> Vec<String> {
        vec!["codex".into(), "resume".into(), id.into()]
    }
}

impl Lines for Codex {
    fn session_id(&self, file: &Path) -> Option<String> {
        let stem = file.file_stem()?.to_str()?;
        let id = stem.get(stem.len().checked_sub(36)?..)?;
        is_uuid(id).then(|| id.to_owned())
    }

    fn start_header(&self, _file: &Path, first_line: &[u8]) -> Header {
        header(first_line).unwrap_or_default()
    }

    fn line(&self, line: &[u8]) -> Option<Event> {
        self::line(line)
    }

    fn repeats_messages(&self) -> bool {
        true
    }
}

/// `session_index.jsonl` gets a line each time a thread is named.
fn thread_names(data: &[u8]) -> impl Iterator<Item = (String, String)> + '_ {
    #[derive(Deserialize)]
    struct Entry {
        id: String,
        thread_name: Option<String>,
    }
    lines(data)
        .filter_map(|line| serde_json::from_slice::<Entry>(line).ok())
        .filter_map(|e| Some((e.id, clean(&e.thread_name?)?)))
}

#[derive(Deserialize)]
struct MetaLine<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    timestamp: Option<Cow<'a, str>>,
    payload: MetaPayload,
}

#[derive(Deserialize)]
struct MetaPayload {
    #[serde(default)]
    id: String,
    #[serde(default)]
    cwd: String,
    source: Option<serde_json::Value>,
    thread_source: Option<String>,
    timestamp: Option<String>,
}

#[derive(Deserialize)]
struct TurnLine<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    payload: Turn,
}

#[derive(Deserialize)]
struct Turn {
    model: Option<String>,
}

#[derive(Deserialize)]
struct EventLine<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    timestamp: Option<Cow<'a, str>>,
    #[serde(borrow)]
    payload: EventPayload<'a>,
}

#[derive(Deserialize)]
struct EventPayload<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    message: Option<Cow<'a, str>>,
    #[serde(borrow)]
    item: Option<Item<'a>>,
}

#[derive(Deserialize)]
struct Item<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow, default)]
    content: Vec<Part<'a>>,
}

#[derive(Deserialize)]
struct ResponseLine<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    timestamp: Option<Cow<'a, str>>,
    #[serde(borrow)]
    payload: ResponsePayload<'a>,
}

#[derive(Deserialize)]
struct ResponsePayload<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    role: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    content: Vec<Part<'a>>,
}

#[derive(Deserialize)]
struct Part<'a> {
    #[serde(borrow)]
    text: Option<Cow<'a, str>>,
}

fn line(b: &[u8]) -> Option<Event> {
    let (kind, payload) = top_level_str_and_field(b, b"type", b"payload", |k| {
        matches!(k, b"turn_context" | b"event_msg" | b"response_item")
    })?;
    match &*kind {
        b"turn_context" => {
            let l: TurnLine = serde_json::from_slice(b).ok()?;
            (l.kind == "turn_context")
                .then_some(l.payload.model.as_deref().and_then(clean))
                .flatten()
                .map(Event::Model)
        }
        b"event_msg" => {
            let payload = payload?;
            let (pk, item_raw) = top_level_str_and_field(payload, b"type", b"item", |k| {
                matches!(k, b"user_message" | b"agent_message" | b"item_completed")
            })?;
            match &*pk {
                b"user_message" => event(b, Role::User, "user_message"),
                b"agent_message" => event(b, Role::Assistant, "agent_message"),
                b"item_completed" => match top_level_str(item_raw?, b"type").as_deref()? {
                    b"UserMessage" => item(b, Role::User, "UserMessage"),
                    b"AgentMessage" => item(b, Role::Assistant, "AgentMessage"),
                    _ => None,
                },
                _ => None,
            }
        }
        b"response_item" => {
            let payload = payload?;
            if top_level_str(payload, b"type").as_deref() != Some(b"message") {
                return None;
            }
            match top_level_str(payload, b"role").as_deref()? {
                b"user" => response(b, Role::User, "user"),
                b"assistant" => response(b, Role::Assistant, "assistant"),
                _ => None,
            }
        }
        _ => None,
    }
}

fn header(b: &[u8]) -> Option<Header> {
    if top_level_str(b, b"type").as_deref() != Some(b"session_meta") {
        return None;
    }
    let MetaLine {
        kind,
        timestamp: line_ts,
        payload: p,
    } = serde_json::from_slice(b).ok()?;
    if kind != "session_meta" {
        return None;
    }
    let hidden = p
        .source
        .as_ref()
        .is_some_and(|s| s.is_object() || *s == "exec")
        || matches!(
            p.thread_source.as_deref(),
            Some("subagent" | "guardian_review")
        );
    let started = p
        .timestamp
        .as_deref()
        .and_then(timestamp)
        .or_else(|| line_ts.as_deref().and_then(timestamp));
    Some(Header {
        id: Some(p.id).filter(|id| !id.is_empty()),
        cwd: Some(p.cwd).filter(|cwd| !cwd.is_empty()),
        started,
        hidden,
        ..Header::default()
    })
}

fn event(b: &[u8], role: Role, expected_kind: &str) -> Option<Event> {
    let l: EventLine = serde_json::from_slice(b).ok()?;
    if l.kind != "event_msg" || l.payload.kind != expected_kind {
        return None;
    }
    message(role, &l.payload.message?, l.timestamp.as_deref())
}

fn item(b: &[u8], role: Role, expected_item: &str) -> Option<Event> {
    let l: EventLine = serde_json::from_slice(b).ok()?;
    if l.kind != "event_msg" || l.payload.kind != "item_completed" {
        return None;
    }
    let item = l.payload.item?;
    if item.kind != expected_item {
        return None;
    }
    message(role, &join(&item.content), l.timestamp.as_deref())
}

fn response(b: &[u8], role: Role, expected_role: &str) -> Option<Event> {
    let l: ResponseLine = serde_json::from_slice(b).ok()?;
    if l.kind != "response_item"
        || l.payload.kind != "message"
        || l.payload.role.as_deref() != Some(expected_role)
    {
        return None;
    }
    message(role, &join(&l.payload.content), l.timestamp.as_deref())
}

fn join(content: &[Part<'_>]) -> String {
    let texts: Vec<&str> = content.iter().filter_map(|p| p.text.as_deref()).collect();
    texts.join("\n")
}

fn message(role: Role, text: &str, at: Option<&str>) -> Option<Event> {
    let text = match role {
        // Codex sends the project's AGENTS.md as a prompt.
        Role::User
            if text
                .trim_start()
                .starts_with("# AGENTS.md instructions for ") =>
        {
            return None;
        }
        Role::User => prompt(text)?,
        Role::Assistant => clean(text)?,
    };
    Some(Event::Msg(Msg {
        at: at.and_then(timestamp),
        ..Msg::new(role, text)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(line: &str) -> Option<(Role, String)> {
        match super::line(line.as_bytes()) {
            Some(Event::Msg(m)) => Some((m.role, m.text)),
            _ => None,
        }
    }

    #[test]
    fn model_per_turn() {
        let turn = r#"{"timestamp":"t","type":"turn_context","payload":{"turn_id":"x","cwd":"/x","model":"gpt-6-astra","effort":"xhigh"}}"#;
        assert!(
            matches!(super::line(turn.as_bytes()), Some(Event::Model(m)) if m == "gpt-6-astra")
        );
    }

    #[test]
    fn all_message_shapes() {
        let cases = [
            (
                r#"{"timestamp":"t","type":"event_msg","payload":{"type":"user_message","message":"hi there","images":[]}}"#,
                Role::User,
                "hi there",
            ),
            (
                r#"{"timestamp":"t","type":"event_msg","payload":{"type":"agent_message","message":"hello"}}"#,
                Role::Assistant,
                "hello",
            ),
            (
                r#"{"timestamp":"t","ordinal":9,"type":"event_msg","payload":{"type":"item_completed","thread_id":"x","turn_id":"y","item":{"type":"UserMessage","id":"i","content":[{"type":"text","text":"new style","text_elements":[]}]}}}"#,
                Role::User,
                "new style",
            ),
            (
                r#"{"timestamp":"t","type":"event_msg","payload":{"type":"item_completed","item":{"id":"i","type":"UserMessage","content":[{"type":"text","text":"reordered keys"}]}}}"#,
                Role::User,
                "reordered keys",
            ),
            (
                r#"{"timestamp":"t","ordinal":10,"type":"event_msg","payload":{"type":"item_completed","thread_id":"x","turn_id":"y","item":{"type":"AgentMessage","id":"i","content":[{"type":"Text","text":"reply"}]}}}"#,
                Role::Assistant,
                "reply",
            ),
            (
                r#"{"timestamp":"t","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"old style"}]}}"#,
                Role::User,
                "old style",
            ),
            (
                r#"{"timestamp":"t","type":"response_item","payload":{"type":"message","id":"m","role":"assistant","content":[{"type":"output_text","text":"old reply"}]}}"#,
                Role::Assistant,
                "old reply",
            ),
        ];
        for (line, role, text) in cases {
            assert_eq!(msg(line), Some((role, text.to_owned())), "{line}");
        }
    }

    #[test]
    fn skips_noise() {
        let lines = [
            r#"{"timestamp":"t","type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"<permissions>"}]}}"#,
            r#"{"timestamp":"t","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>\n<cwd>/x</cwd>\n</environment_context>"}]}}"#,
            r##"{"timestamp":"t","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# AGENTS.md instructions for /x\n\n<INSTRUCTIONS>"}]}}"##,
            r#"{"timestamp":"t","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{}"}}"#,
            r#"{"timestamp":"t","type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","output":"lots"}}}"#,
            r#"{"timestamp":"t","type":"event_msg","payload":{"type":"token_count","info":{}}}"#,
            r#"{"timestamp":"t","type":"compacted","payload":{"message":"","replacement_history":[{"type":"message","role":"user","content":[{"type":"input_text","text":"repeat"}]}]}}"#,
            r#"{"timestamp":"t","type":"turn_context","payload":{"cwd":"/x"}}"#,
            r#"{"timestamp":"t","type":"event_msg","payload":{"type":"error","message":"boom","details":{"type":"user_message"}}}"#,
        ];
        for line in lines {
            assert!(super::line(line.as_bytes()).is_none(), "{line}");
        }
        // Real message with nested decoy `"type":"session_meta"` and keys past byte 2048.
        let pad = "a".repeat(3000);
        let reordered = format!(
            r#"{{"payload":{{"message":"{pad}","nested":{{"type":"session_meta"}},"type":"user_message"}},"type":"event_msg","timestamp":"t"}}"#
        );
        assert_eq!(msg(&reordered), Some((Role::User, pad)));
    }

    #[test]
    fn session_header() {
        let visible = r#"{"timestamp":"2026-01-02T03:04:05Z","type":"session_meta","payload":{"id":"abc","cwd":"/Users/a/shop","originator":"codex_cli_rs","source":"cli","base_instructions":{"text":"long"}}}"#;
        let h = header(visible.as_bytes()).unwrap();
        assert_eq!(
            (h.id.as_deref(), h.cwd.as_deref(), h.hidden, h.started),
            (
                Some("abc"),
                Some("/Users/a/shop"),
                false,
                Some(1_767_323_045)
            )
        );
        assert!(
            super::line(visible.as_bytes()).is_none(),
            "headers are read by `header`"
        );

        let subagent = r#"{"timestamp":"t","type":"session_meta","payload":{"id":"s","cwd":"/x","source":{"subagent":{"other":"guardian"}},"thread_source":"guardian_review"}}"#;
        assert!(header(subagent.as_bytes()).unwrap().hidden);

        let old = r#"{"timestamp":"t","type":"session_meta","payload":{"id":"o","timestamp":"t","cwd":"/x","originator":"codex_cli_rs","cli_version":"0.47.0","instructions":"…"}}"#;
        assert!(!header(old.as_bytes()).unwrap().hidden);
        assert!(header(br#"{"timestamp":"t","type":"event_msg","payload":{}}"#).is_none());
    }

    #[test]
    fn ids_come_from_file_names() {
        let p =
            Path::new("/x/rollout-2026-01-02T03-04-05-0192a3b4-c5d6-7e8f-9a0b-1c2d3e4f5a6b.jsonl");
        assert_eq!(
            Codex.session_id(p).as_deref(),
            Some("0192a3b4-c5d6-7e8f-9a0b-1c2d3e4f5a6b")
        );
        assert_eq!(Codex.session_id(Path::new("/x/rollout-bad.jsonl")), None);
    }

    #[test]
    fn instructions_are_not_prompts() {
        let agents = r##"{"timestamp":"t","type":"event_msg","payload":{"type":"user_message","message":"# AGENTS.md instructions for /x\n\n<INSTRUCTIONS>…"}}"##;
        assert!(super::line(agents.as_bytes()).is_none());
    }

    #[test]
    fn names_from_the_session_index() {
        let data = b"{\"id\":\"a\",\"thread_name\":\"First\"}\n{\"id\":\"b\"}\n{\"id\":\"a\",\"thread_name\":\"Renamed\"}\n";
        assert_eq!(
            thread_names(data).collect::<Vec<_>>(),
            [("a".into(), "First".into()), ("a".into(), "Renamed".into())]
        );
    }
}
