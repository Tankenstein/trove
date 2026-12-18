use std::borrow::Cow;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    Agent, Event, Format, Header, JsonStr, Lines, Msg, Role, Store, Summary, Walk, clean,
    file_name, has_top_level_key, is_uuid, lines, prompt, read_json_str, skip_value, timestamp,
    top_level_str, walk, walk_top_level,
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
    #[serde(borrow)]
    payload: MetaPayload<'a>,
}

#[derive(Deserialize)]
struct MetaPayload<'a> {
    id: Option<String>,
    session_id: Option<String>,
    cwd: Option<String>,
    #[serde(borrow)]
    source: Option<&'a RawValue>,
    thread_source: Option<String>,
    timestamp: Option<String>,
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
    #[serde(borrow)]
    content: Option<Vec<Part<'a>>>,
}

#[derive(Deserialize)]
struct ResponsePayload<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    role: Option<Cow<'a, str>>,
    #[serde(borrow)]
    content: Option<Vec<Part<'a>>>,
}

#[derive(Deserialize)]
struct Part<'a> {
    #[serde(borrow)]
    text: Option<Cow<'a, str>>,
}

struct Envelope<'a> {
    kind: JsonStr<'a>,
    payload: Option<&'a [u8]>,
    timestamp: Option<JsonStr<'a>>,
}

fn scan_envelope(b: &[u8]) -> Option<Envelope<'_>> {
    let mut kind: Option<JsonStr<'_>> = None;
    let mut payload: Option<&[u8]> = None;
    let mut ts: Option<JsonStr<'_>> = None;
    let walked = walk_top_level(b, |k, v_start| match k {
        b"type" => {
            let Some((val, end)) = read_json_str(b, v_start) else {
                return ControlFlow::Break(());
            };
            if !matches!(&*val, b"turn_context" | b"event_msg" | b"response_item") {
                return ControlFlow::Break(());
            }
            kind = Some(val);
            ControlFlow::Continue(Some(end))
        }
        b"payload" => {
            let Some(end) = skip_value(b, v_start) else {
                return ControlFlow::Break(());
            };
            payload = Some(&b[v_start..end]);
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
        payload,
        timestamp: ts,
    })
}

fn scan_turn_model(payload: &[u8]) -> Option<String> {
    let mut model: Option<JsonStr<'_>> = None;
    let walked: Walk<()> = walk_top_level(payload, |k, v_start| {
        if k == b"model"
            && let Some((val, end)) = read_json_str(payload, v_start)
        {
            model = Some(val);
            return ControlFlow::Continue(Some(end));
        }
        ControlFlow::Continue(None)
    });
    (walked == Walk::Done)
        .then_some(model)
        .flatten()
        .and_then(|m| std::str::from_utf8(&m).ok().and_then(clean))
}

fn scan_event_payload(payload: &[u8]) -> Option<(JsonStr<'_>, Option<&[u8]>)> {
    let mut kind: Option<JsonStr<'_>> = None;
    let mut item_raw: Option<&[u8]> = None;
    match walk_top_level(payload, |k, v_start| match k {
        b"type" => {
            let Some((val, end)) = read_json_str(payload, v_start) else {
                return ControlFlow::Break(None);
            };
            match &*val {
                // Stop immediately so trailing `images` arrays aren't scanned looking for `item`.
                b"user_message" | b"agent_message" => ControlFlow::Break(Some((val, None))),
                b"item_completed" => {
                    if item_raw.is_some() {
                        ControlFlow::Break(Some((val, item_raw)))
                    } else {
                        kind = Some(val);
                        ControlFlow::Continue(Some(end))
                    }
                }
                _ => ControlFlow::Break(None),
            }
        }
        b"item" => {
            let Some(end) = skip_value(payload, v_start) else {
                return ControlFlow::Break(None);
            };
            item_raw = Some(&payload[v_start..end]);
            if let Some(k) = kind.take() {
                return ControlFlow::Break(Some((k, item_raw)));
            }
            ControlFlow::Continue(Some(end))
        }
        _ => ControlFlow::Continue(None),
    }) {
        Walk::Break(early) => early,
        Walk::Done => kind.map(|k| (k, item_raw)),
        Walk::Invalid => None,
    }
}

fn scan_response_role(payload: &[u8]) -> Option<Role> {
    let mut is_msg = false;
    let mut role: Option<Role> = None;
    match walk_top_level(payload, |k, v_start| match k {
        b"type" => {
            let Some((val, end)) = read_json_str(payload, v_start) else {
                return ControlFlow::Break(None);
            };
            if &*val != b"message" {
                return ControlFlow::Break(None);
            }
            is_msg = true;
            if let Some(r) = role {
                return ControlFlow::Break(Some(r));
            }
            ControlFlow::Continue(Some(end))
        }
        b"role" => {
            let Some((val, end)) = read_json_str(payload, v_start) else {
                return ControlFlow::Break(None);
            };
            let r = match &*val {
                b"user" => Role::User,
                b"assistant" => Role::Assistant,
                _ => return ControlFlow::Break(None),
            };
            if is_msg {
                return ControlFlow::Break(Some(r));
            }
            role = Some(r);
            ControlFlow::Continue(Some(end))
        }
        _ => ControlFlow::Continue(None),
    }) {
        Walk::Break(r) => r,
        Walk::Done => is_msg.then_some(role).flatten(),
        Walk::Invalid => None,
    }
}

fn line(b: &[u8]) -> Option<Event> {
    let Envelope {
        kind,
        payload,
        timestamp: ts,
    } = scan_envelope(b)?;
    let payload = payload?;
    let at = ts.as_deref().and_then(|t| std::str::from_utf8(t).ok());
    match &*kind {
        b"turn_context" => scan_turn_model(payload).map(Event::Model),
        b"event_msg" => {
            let (pk, item_raw) = scan_event_payload(payload)?;
            match &*pk {
                b"user_message" => event(payload, Role::User, "user_message", at),
                b"agent_message" => event(payload, Role::Assistant, "agent_message", at),
                b"item_completed" => match top_level_str(item_raw?, b"type").as_deref()? {
                    b"UserMessage" => item(payload, Role::User, "UserMessage", at),
                    b"AgentMessage" => item(payload, Role::Assistant, "AgentMessage", at),
                    _ => None,
                },
                _ => None,
            }
        }
        b"response_item" => match scan_response_role(payload)? {
            Role::User => response(payload, Role::User, "user", at),
            Role::Assistant => response(payload, Role::Assistant, "assistant", at),
        },
        _ => None,
    }
}

fn is_hidden_source(raw: &RawValue) -> bool {
    let s = raw.get().trim();
    if s.starts_with('"') {
        return serde_json::from_str::<Cow<'_, str>>(s)
            .ok()
            .is_some_and(|v| matches!(&*v, "exec" | "mcp"));
    }
    if s.starts_with('{') {
        let bytes = s.as_bytes();
        return has_top_level_key(bytes, b"subagent") || has_top_level_key(bytes, b"internal");
    }
    false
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
    let hidden = p.source.is_some_and(is_hidden_source)
        || matches!(
            p.thread_source.as_deref(),
            Some("subagent" | "guardian_review")
        );
    let started = p
        .timestamp
        .as_deref()
        .and_then(timestamp)
        .or_else(|| line_ts.as_deref().and_then(timestamp));
    let id = [p.id, p.session_id]
        .into_iter()
        .flatten()
        .find(|s| !s.is_empty());
    let cwd = p.cwd.filter(|cwd| !cwd.is_empty());
    Some(Header {
        id,
        cwd,
        started,
        hidden,
        ..Header::default()
    })
}

fn event(payload: &[u8], role: Role, expected_kind: &str, at: Option<&str>) -> Option<Event> {
    let p: EventPayload = serde_json::from_slice(payload).ok()?;
    if p.kind != expected_kind {
        return None;
    }
    message(role, &p.message?, at)
}

fn item(payload: &[u8], role: Role, expected_item: &str, at: Option<&str>) -> Option<Event> {
    let p: EventPayload = serde_json::from_slice(payload).ok()?;
    if p.kind != "item_completed" {
        return None;
    }
    let item = p.item?;
    if item.kind != expected_item {
        return None;
    }
    message(role, &join(item.content.as_deref().unwrap_or_default()), at)
}

fn response(payload: &[u8], role: Role, expected_role: &str, at: Option<&str>) -> Option<Event> {
    let p: ResponsePayload = serde_json::from_slice(payload).ok()?;
    if p.kind != "message" || p.role.as_deref() != Some(expected_role) {
        return None;
    }
    message(role, &join(p.content.as_deref().unwrap_or_default()), at)
}

fn join(content: &[Part<'_>]) -> String {
    let texts: Vec<&str> = content.iter().filter_map(|p| p.text.as_deref()).collect();
    texts.join("\n")
}

fn is_skill_fragment(text: &str) -> bool {
    let mut rest = text.trim();
    let mut matched = false;
    while let Some(after) = rest.strip_prefix("<skill>").or_else(|| {
        let body = rest.strip_prefix("<skill ")?;
        let gt = body.find('>')?;
        Some(&body[gt + 1..])
    }) {
        let Some((_, tail)) = after.split_once("</skill>") else {
            return false;
        };
        matched = true;
        rest = tail.trim_start();
        if rest.is_empty() {
            return true;
        }
    }
    matched && rest.is_empty()
}

fn message(role: Role, text: &str, at: Option<&str>) -> Option<Event> {
    let text = match role {
        // Codex sends the project's AGENTS.md and triggered <skill> fragments as user prompts.
        Role::User
            if text
                .trim_start()
                .starts_with("# AGENTS.md instructions for ")
                || is_skill_fragment(text) =>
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
        let truncated = r#"{"timestamp":"t","type":"turn_context","payload":{"model":"gpt-6-astra","extra":"unterminated"#;
        assert!(super::line(truncated.as_bytes()).is_none());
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

        let internal = r#"{"timestamp":"t","type":"session_meta","payload":{"id":"i","cwd":"/x","source":{"internal":"memory_consolidation"}}}"#;
        assert!(header(internal.as_bytes()).unwrap().hidden);

        let mcp = r#"{"timestamp":"t","type":"session_meta","payload":{"id":"m","cwd":"/x","source":"mcp"}}"#;
        assert!(header(mcp.as_bytes()).unwrap().hidden);

        // Custom interactive host sources (e.g. atlas, chatgpt) must stay visible, and
        // `session_id` works both alone and alongside `id`.
        let custom = r#"{"timestamp":"t","type":"session_meta","payload":{"session_id":"c1","cwd":"/x","source":{"custom":"atlas"}}}"#;
        let h = header(custom.as_bytes()).unwrap();
        assert_eq!((h.id.as_deref(), h.hidden), (Some("c1"), false));
        let both_ids = r#"{"timestamp":"t","type":"session_meta","payload":{"session_id":"c2","id":"c2","cwd":"/x","source":"cli"}}"#;
        let h = header(both_ids.as_bytes()).unwrap();
        assert_eq!(
            (h.id.as_deref(), h.cwd.as_deref(), h.hidden),
            (Some("c2"), Some("/x"), false)
        );

        let old = r#"{"timestamp":"t","type":"session_meta","payload":{"id":"o","timestamp":"t","cwd":"/x","originator":"codex_cli_rs","cli_version":"0.47.0","instructions":"…"}}"#;
        assert!(!header(old.as_bytes()).unwrap().hidden);
        // Explicit JSON null on `id` must not drop `session_id`, `cwd`, or `hidden`.
        let null_id = r#"{"timestamp":"t","type":"session_meta","payload":{"id":null,"session_id":"s2","cwd":"/x","source":{"subagent":{"other":"x"}}}}"#;
        let h = header(null_id.as_bytes()).unwrap();
        assert_eq!(
            (h.id.as_deref(), h.cwd.as_deref(), h.hidden),
            (Some("s2"), Some("/x"), true)
        );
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
        let skill = r#"{"timestamp":"t","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<skill>\n<name>review</name>\nbody\n</skill>"}]}}"#;
        assert!(super::line(skill.as_bytes()).is_none());
        let attr_skill = r#"{"timestamp":"t","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<skill name=\"review\">body</skill>"}]}}"#;
        assert!(super::line(attr_skill.as_bytes()).is_none());
        let two_with_prose = r#"{"timestamp":"t","type":"event_msg","payload":{"type":"user_message","message":"<skill>a</skill> vs <skill>b</skill>"}}"#;
        assert_eq!(
            msg(two_with_prose),
            Some((Role::User, "<skill>a</skill> vs <skill>b</skill>".into()))
        );
        let malformed_tag = r#"{"timestamp":"t","type":"event_msg","payload":{"type":"user_message","message":"<skill is missing </skill>"}}"#;
        assert_eq!(
            msg(malformed_tag),
            Some((Role::User, "<skill is missing </skill>".into()))
        );
        let real_mention = r#"{"timestamp":"t","type":"event_msg","payload":{"type":"user_message","message":"why is <skill> failing to load?"}}"#;
        assert_eq!(
            msg(real_mention),
            Some((Role::User, "why is <skill> failing to load?".into()))
        );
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
