use std::borrow::Cow;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    Agent, Event, Format, JsonStr, Lines, Msg, Role, Store, Walk, clean, file_name, has_text_block,
    is_uuid, lines, prompt, read_json_bool, read_json_str, skip_value, text_of, timestamp,
    top_level_field, top_level_str, walk, walk_top_level,
};
use crate::env::Env;

pub struct Claude;

impl Agent for Claude {
    fn name(&self) -> &'static str {
        "claude"
    }

    fn color(&self) -> u8 {
        173
    }

    fn roots(&self, env: &Env) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = env.path_var("CLAUDE_CONFIG_DIR").into_iter().collect();
        roots.push(env.home.join(".claude"));
        roots.push(env.config_dir().join("claude"));
        roots
    }

    fn stores(&self, root: &Path) -> Vec<Store> {
        let projects = root.join("projects");
        if projects.is_dir() {
            vec![Store::active(projects)]
        } else {
            Vec::new()
        }
    }

    fn chats(&self, store: &Path, found: &mut dyn FnMut(PathBuf)) {
        walk(store, 1, &mut |path| {
            let in_project = path.parent().is_some_and(|p| p != store);
            if in_project && file_name(&path).strip_suffix(".jsonl").is_some_and(is_uuid) {
                found(path);
            }
        });
    }

    fn format(&self) -> Format<'_> {
        Format::Lines(self)
    }

    fn resume(&self, id: &str, _file: &Path) -> Vec<String> {
        vec!["claude".into(), "--resume".into(), id.into()]
    }
}

impl Lines for Claude {
    fn session_id(&self, file: &Path) -> Option<String> {
        Some(file.file_stem()?.to_str()?.to_owned())
    }

    fn resolve_cwd(&self, file: &Path, data: &[u8], cwd: &str) -> Option<String> {
        if !cwd.is_empty()
            && file
                .parent()
                .map(file_name)
                .is_some_and(|dir| project_dir_matches(dir, cwd))
        {
            return None;
        }
        launch_folder(file, data)
    }

    fn line(&self, line: &[u8]) -> Option<Event> {
        self::line(line)
    }
}

#[derive(Deserialize)]
struct Line<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    message: Option<Message<'a>>,
    #[serde(rename = "isMeta")]
    is_meta: Option<bool>,
    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,
    #[serde(rename = "isCompactSummary")]
    is_compact_summary: Option<bool>,
    #[serde(rename = "isApiErrorMessage")]
    is_api_error_message: Option<bool>,
    #[serde(rename = "isVisibleInTranscriptOnly")]
    is_visible_in_transcript_only: Option<bool>,
    #[serde(borrow)]
    origin: Option<&'a RawValue>,
    #[serde(rename = "customTitle", borrow)]
    custom_title: Option<&'a RawValue>,
    #[serde(rename = "aiTitle", borrow)]
    ai_title: Option<&'a RawValue>,
    #[serde(borrow)]
    summary: Option<&'a RawValue>,
    #[serde(borrow)]
    timestamp: Option<Cow<'a, str>>,
    #[serde(borrow)]
    cwd: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct Origin<'a> {
    #[serde(borrow)]
    kind: Option<Cow<'a, str>>,
}

fn clean_model(model: Option<&str>) -> Option<String> {
    // `<synthetic>` marks replies Claude Code wrote itself.
    model.and_then(clean).filter(|m| !m.starts_with('<'))
}

fn scan_claude_line(b: &[u8]) -> Option<(JsonStr<'_>, Option<&[u8]>)> {
    let mut kind: Option<Cow<'_, [u8]>> = None;
    let mut msg: Option<&[u8]> = None;
    let walked = walk_top_level(b, |k, v_start| match k {
        b"isMeta"
        | b"isSidechain"
        | b"isCompactSummary"
        | b"isApiErrorMessage"
        | b"isVisibleInTranscriptOnly" => match read_json_bool(b, v_start) {
            Some((true, _)) => ControlFlow::Break(()),
            Some((false, end)) => ControlFlow::Continue(Some(end)),
            None => ControlFlow::Continue(None),
        },
        b"type" => {
            let Some((val, end)) = read_json_str(b, v_start) else {
                return ControlFlow::Break(());
            };
            if !matches!(
                &*val,
                b"user" | b"assistant" | b"custom-title" | b"ai-title" | b"summary"
            ) {
                return ControlFlow::Break(());
            }
            kind = Some(val);
            ControlFlow::Continue(Some(end))
        }
        b"message" => {
            let Some(end) = skip_value(b, v_start) else {
                return ControlFlow::Break(());
            };
            msg = Some(&b[v_start..end]);
            ControlFlow::Continue(Some(end))
        }
        _ => ControlFlow::Continue(None),
    });
    if walked != Walk::Done {
        return None;
    }
    kind.map(|k| (k, msg))
}

fn scan_assistant_msg(msg: &[u8]) -> Option<(Option<&[u8]>, Option<JsonStr<'_>>)> {
    let mut content: Option<&[u8]> = None;
    let mut model: Option<JsonStr<'_>> = None;
    let walked = walk_top_level(msg, |k, v_start| match k {
        b"content" => {
            let Some(end) = skip_value(msg, v_start) else {
                return ControlFlow::Break(());
            };
            content = Some(&msg[v_start..end]);
            ControlFlow::Continue(Some(end))
        }
        b"model" => {
            if let Some((val, end)) = read_json_str(msg, v_start) {
                model = Some(val);
                ControlFlow::Continue(Some(end))
            } else {
                ControlFlow::Continue(None)
            }
        }
        _ => ControlFlow::Continue(None),
    });
    (walked == Walk::Done).then_some((content, model))
}

fn line(b: &[u8]) -> Option<Event> {
    let (kind, msg) = scan_claude_line(b)?;
    match &*kind {
        b"user" => {
            if let Some(msg) = msg
                && let Some(content) = top_level_field(msg, b"content")
                && content.starts_with(b"[")
                && !has_text_block(content)
            {
                return None;
            }
        }
        b"assistant" => {
            if let Some(msg) = msg {
                let (content, model) = scan_assistant_msg(msg)?;
                if let Some(content) = content
                    && content.starts_with(b"[")
                    && !has_text_block(content)
                {
                    let model = model.and_then(|m| {
                        std::str::from_utf8(&m)
                            .ok()
                            .and_then(|s| clean_model(Some(s)))
                    });
                    return model.map(Event::Model);
                }
            }
        }
        b"custom-title" | b"ai-title" | b"summary" => {}
        _ => return None,
    }

    let l: Line = serde_json::from_slice(b).ok()?;
    match &*l.kind {
        "user" => message(l, Role::User),
        "assistant" => message(l, Role::Assistant),
        "custom-title" => string(l.custom_title).map(Event::Title),
        "ai-title" => string(l.ai_title).map(Event::AutoTitle),
        "summary" => string(l.summary).map(Event::AutoTitle),
        _ => None,
    }
}

fn message(l: Line, role: Role) -> Option<Event> {
    if l.is_meta == Some(true)
        || l.is_sidechain == Some(true)
        || l.is_compact_summary == Some(true)
        || l.is_api_error_message == Some(true)
        || l.is_visible_in_transcript_only == Some(true)
    {
        return None;
    }
    if role == Role::User
        && let Some(origin) = l.origin
        && let Ok(Origin { kind: Some(kind) }) = serde_json::from_str::<Origin>(origin.get())
        && kind != "human"
    {
        return None;
    }
    let message = l.message?;
    let model = clean_model(message.model.as_deref());
    let text = message.content.and_then(text_of).and_then(|t| match role {
        Role::User => typed(&t).and_then(|u| prompt(&u)),
        Role::Assistant => clean(&t),
    });
    let Some(text) = text else {
        return (role == Role::Assistant)
            .then_some(model)
            .flatten()
            .map(Event::Model);
    };
    Some(Event::Msg(Msg {
        role,
        text,
        at: l.timestamp.as_deref().and_then(timestamp),
        model,
        folder: l.cwd.map(Cow::into_owned),
    }))
}

/// A prompt as typed: Claude Code adds system reminders and IDE context blocks to it, and wraps
/// commands and shell input in tags.
fn typed(text: &str) -> Option<String> {
    let text = if text.contains('<') {
        let text = strip_blocks(
            Cow::Borrowed(text),
            "<system-reminder>",
            "</system-reminder>",
        );
        let text = strip_blocks(text, "<ide_opened_file>", "</ide_opened_file>");
        strip_blocks(text, "<ide_selection>", "</ide_selection>")
    } else {
        Cow::Borrowed(text)
    };
    let t = text.trim();
    if t.starts_with("<command-") {
        let name = inner(t, "<command-name>", "</command-name>").unwrap_or("");
        let args = inner(t, "<command-args>", "</command-args>")
            .unwrap_or("")
            .trim();
        return (!args.is_empty()).then(|| format!("{name} {args}"));
    }
    if t.starts_with("<bash-input>") {
        return inner(t, "<bash-input>", "</bash-input>").map(str::to_owned);
    }
    if t.starts_with("[Request interrupted by user") {
        return None;
    }
    Some(t.to_owned())
}

fn strip_blocks<'a>(text: Cow<'a, str>, open: &str, close: &str) -> Cow<'a, str> {
    if !text.contains(open) {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut rest: &str = &text;
    while let Some(start) = rest.find(open) {
        let Some(end) = rest[start..].find(close) else {
            break;
        };
        out.push_str(&rest[..start]);
        rest = &rest[start + end + close.len()..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn inner<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.find(open)? + open.len();
    let end = text[start..].find(close)?;
    Some(&text[start..start + end])
}

fn string(raw: Option<&RawValue>) -> Option<String> {
    let s: String = serde_json::from_str(raw?.get()).ok()?;
    clean(&s)
}

/// Claude Code resumes a chat only in the folder its project folder is named after, which the
/// chat may have moved on from.
fn launch_folder(file: &Path, data: &[u8]) -> Option<String> {
    let dir = file.parent().map(file_name)?;
    lines(data).take(256).find_map(|line| {
        let raw = top_level_str(line, b"cwd")?;
        let cwd = std::str::from_utf8(&raw).ok()?;
        project_dir_matches(dir, cwd).then(|| cwd.to_owned())
    })
}

// Claude Code names a project folder after its path: characters outside `[a-zA-Z0-9]` become
// `-` (one per UTF-16 unit), and names over 200 characters are cut there and get a hash suffix.
fn project_dir_matches(dir_name: &str, cwd: &str) -> bool {
    let mut enc = String::with_capacity(cwd.len());
    for c in cwd.chars() {
        if c.is_ascii_alphanumeric() {
            enc.push(c);
        } else {
            (0..c.len_utf16()).for_each(|_| enc.push('-'));
        }
    }
    if enc.len() <= 200 {
        dir_name == enc
    } else {
        dir_name.len() > 201
            && dir_name.starts_with(&enc[..200])
            && dir_name.as_bytes()[200] == b'-'
    }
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
    fn when_and_which_model() {
        let reply = r#"{"message":{"model":"claude-opus-5-5","role":"assistant","content":[{"type":"text","text":"hi"}]},"type":"assistant","timestamp":"2026-01-02T03:04:05.678Z"}"#;
        let Some(Event::Msg(m)) = super::line(reply.as_bytes()) else {
            panic!()
        };
        assert_eq!(m.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(m.at, Some(1_767_323_045));
        let user = r#"{"type":"user","message":{"content":"hi"},"cwd":"/p/api"}"#;
        let Some(Event::Msg(m)) = super::line(user.as_bytes()) else {
            panic!()
        };
        assert_eq!(m.folder.as_deref(), Some("/p/api"));
    }

    #[test]
    fn prompts_as_typed() {
        let typed = |text: &str| typed(text).and_then(|t| prompt(&t));
        assert_eq!(
            typed("<system-reminder>ctx</system-reminder>hello").as_deref(),
            Some("hello")
        );
        assert_eq!(
            typed("why does <system-reminder> appear in logs?").as_deref(),
            Some("why does <system-reminder> appear in logs?")
        );
        assert_eq!(typed("<system-reminder>only</system-reminder>"), None);
        assert_eq!(typed("[Request interrupted by user for tool use]"), None);
        assert_eq!(
            typed("<command-message>review</command-message>\n<command-name>/review</command-name>\n<command-args>501</command-args>").as_deref(),
            Some("/review 501")
        );
        assert_eq!(
            typed("<command-name>/model</command-name>\n<command-args></command-args>"),
            None
        );
        assert_eq!(
            typed("<bash-input>git status</bash-input>").as_deref(),
            Some("git status")
        );
        assert_eq!(
            typed("<ide_opened_file>The user opened src/main.rs</ide_opened_file>\n<ide_selection>fn main()</ide_selection>\nfix startup").as_deref(),
            Some("fix startup")
        );
        assert_eq!(
            typed("<ide_opened_file>src/main.rs</ide_opened_file>\n<command-name>/review</command-name><command-args>42</command-args>").as_deref(),
            Some("/review 42")
        );
    }

    #[test]
    fn prompts_and_replies() {
        let user = r#"{"parentUuid":null,"type":"user","message":{"role":"user","content":"find the flaky test"},"cwd":"/p"}"#;
        assert_eq!(msg(user), Some((Role::User, "find the flaky test".into())));

        let blocks = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"look at this"},{"type":"image","source":{}}]}}"#;
        assert_eq!(msg(blocks), Some((Role::User, "look at this".into())));

        let reply = r#"{"message":{"role":"assistant","content":[{"type":"text","text":"It's a race."}]},"type":"assistant"}"#;
        assert_eq!(msg(reply), Some((Role::Assistant, "It's a race.".into())));

        let plain_reply = r#"{"type":"assistant","message":{"role":"assistant","content":"Plain string reply."}}"#;
        assert_eq!(
            msg(plain_reply),
            Some((Role::Assistant, "Plain string reply.".into()))
        );
    }

    #[test]
    fn text_next_to_a_tool_result_is_kept() {
        let line = r#"{"type":"user","message":{"content":[{"tool_use_id":"t1","type":"tool_result","content":"ok"},{"type":"text","text":"actually use postgres"}]}}"#;
        assert_eq!(
            msg(line),
            Some((Role::User, "actually use postgres".into()))
        );
        let nested = r#"{"type":"user","message":{"content":[{"tool_use_id":"t1","type":"tool_result","content":[{"type":"text","text":"tool says hi"}]}]}}"#;
        assert_eq!(msg(nested), None);
        let mentioned =
            r#"{"type":"user","tool_use_id":"meta","message":{"content":"check tool_use_id"}}"#;
        assert_eq!(
            msg(mentioned),
            Some((Role::User, "check tool_use_id".into()))
        );
        let pad = "x".repeat(8192);
        let huge_tool_and_text = format!(
            r#"{{"type":"user","message":{{"content":[{{"tool_use_id":"t1","type":"tool_result","content":"{pad}"}},{{"type":"text","text":"kept after big output"}}]}}}}"#
        );
        assert_eq!(
            msg(&huge_tool_and_text),
            Some((Role::User, "kept after big output".into()))
        );
        let huge_reply_tail_type = format!(
            r#"{{"message":{{"role":"assistant","content":[{{"type":"thinking","thinking":"{pad}"}},{{"type":"text","text":"tail reply"}}]}},"type":"assistant"}}"#
        );
        assert_eq!(
            msg(&huge_reply_tail_type),
            Some((Role::Assistant, "tail reply".into()))
        );
        // Arbitrary JSON whitespace, spaced blocks after >64 bytes, and typeless text blocks.
        let space_before_colon =
            r#"{"type":"assistant","message":{"content":[{"type" :"text","text":"spaced"}]}}"#;
        assert_eq!(
            msg(space_before_colon),
            Some((Role::Assistant, "spaced".into()))
        );
        let tab_after_colon = "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\t\"text\",\"text\":\"tabbed\"}]}}";
        assert_eq!(
            msg(tab_after_colon),
            Some((Role::Assistant, "tabbed".into()))
        );
        let delayed_spaced = format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"thinking","thinking":"{pad}"}},{{"type": "text", "text": "after thinking"}}]}}}}"#
        );
        assert_eq!(
            msg(&delayed_spaced),
            Some((Role::Assistant, "after thinking".into()))
        );
        let typeless = r#"{"type":"assistant","message":{"content":[{"text":"no type key"}]}}"#;
        assert_eq!(msg(typeless), Some((Role::Assistant, "no type key".into())));
        // Textless assistant turns still preserve Event::Model (unless excluded or <synthetic>).
        let tool_model = r#"{"type":"assistant","message":{"model":"claude-opus-4-6","content":[{"type":"tool_use","name":"Read","input":{}}]}}"#;
        assert!(
            matches!(super::line(tool_model.as_bytes()), Some(Event::Model(m)) if m == "claude-opus-4-6")
        );
        let synth_model = r#"{"type":"assistant","message":{"model":"<synthetic>","content":[{"type":"tool_use","name":"Read","input":{}}]}}"#;
        assert!(super::line(synth_model.as_bytes()).is_none());
        let sidechain_model = r#"{"type":"assistant","isSidechain":true,"message":{"model":"claude-opus-4-6","content":[{"type":"tool_use","name":"Read","input":{}}]}}"#;
        assert!(super::line(sidechain_model.as_bytes()).is_none());
        let api_err = r#"{"type":"assistant","isApiErrorMessage":true,"message":{"model":"<synthetic>","content":[{"type":"text","text":"API Error: 529 Overloaded"}]}}"#;
        assert!(super::line(api_err.as_bytes()).is_none());
        let transcript_only = r#"{"type":"assistant","isVisibleInTranscriptOnly":true,"message":{"content":[{"type":"text","text":"No response requested."}]}}"#;
        assert!(super::line(transcript_only.as_bytes()).is_none());
        // Array-of-string content is kept, trailing exclusion flags work, and truncated JSON is rejected.
        let str_array = r#"{"type":"user","message":{"content":["bare string item"]}}"#;
        assert_eq!(
            msg(str_array),
            Some((Role::User, "bare string item".into()))
        );
        let trailing_err = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"err"}]},"isApiErrorMessage":true}"#;
        assert!(super::line(trailing_err.as_bytes()).is_none());
        let truncated = r#"{"type":"assistant","message":{"model":"claude-opus-4-6","content":[{"type":"tool_use"}]},"bad":"unterminated"#;
        assert!(super::line(truncated.as_bytes()).is_none());
    }

    #[test]
    fn skips_noise() {
        let tool_result = r#"{"type":"user","message":{"content":[{"tool_use_id":"t1","type":"tool_result","content":"ok"}]}}"#;
        let thinking =
            r#"{"message":{"content":[{"type":"thinking","thinking":"hmm"}]},"type":"assistant"}"#;
        let tool_use = r#"{"message":{"content":[{"type":"tool_use","name":"Bash","input":{}}]},"type":"assistant"}"#;
        let meta = r#"{"type":"user","isMeta":true,"message":{"content":"Caveat: …"}}"#;
        let sidechain =
            r#"{"type":"user","isSidechain":true,"message":{"content":"subagent task"}}"#;
        let compact = r#"{"type":"user","isCompactSummary":true,"message":{"content":"This session is being continued…"}}"#;
        let notification = r#"{"type":"user","origin":{"kind":"task-notification"},"message":{"content":"<task-notification>…"}}"#;
        let other = r#"{"type":"file-history-snapshot","snapshot":{}}"#;
        for line in [
            tool_result,
            thinking,
            tool_use,
            meta,
            sidechain,
            compact,
            notification,
            other,
        ] {
            assert!(super::line(line.as_bytes()).is_none(), "{line}");
        }
        let human =
            r#"{"type":"user","origin":{"kind":"human"},"message":{"content":"real prompt"}}"#;
        assert!(msg(human).is_some());
    }

    #[test]
    fn titles() {
        let custom = r#"{"type":"custom-title","customTitle":"Billing refactor","sessionId":"x"}"#;
        assert!(
            matches!(super::line(custom.as_bytes()), Some(Event::Title(t)) if t == "Billing refactor")
        );
        let ai = r#"{"type":"ai-title","aiTitle":"Fix webhook retries","sessionId":"x"}"#;
        assert!(
            matches!(super::line(ai.as_bytes()), Some(Event::AutoTitle(t)) if t == "Fix webhook retries")
        );
        let summary = r#"{"type":"summary","summary":"Old summary","leafUuid":"u"}"#;
        assert!(
            matches!(super::line(summary.as_bytes()), Some(Event::AutoTitle(t)) if t == "Old summary")
        );
    }

    #[test]
    fn project_folder_encoding() {
        assert!(project_dir_matches(
            "-Users-a-Projects-shop",
            "/Users/a/Projects/shop"
        ));
        assert!(project_dir_matches(
            "-Users-a-my-app--claude-worktrees-x",
            "/Users/a/my_app/.claude/worktrees/x"
        ));
        assert!(project_dir_matches("-Users-a-caf-", "/Users/a/café"));
        assert!(project_dir_matches("-Users-a-x--", "/Users/a/x😀"));
        assert!(!project_dir_matches(
            "-Users-a-Projects-shop",
            "/Users/a/Projects/shop/api"
        ));

        let long = format!("/Users/a/{}", "d".repeat(250));
        let mut enc = format!("-Users-a-{}", "d".repeat(250))[..200].to_string();
        enc.push_str("-1x2y3z");
        assert!(project_dir_matches(&enc, &long));
    }

    #[test]
    fn launch_folder_is_the_encoded_one() {
        let path = Path::new(
            "/h/.claude/projects/-Users-a-shop/7c6b5a49-3827-4165-8e0d-9f8a7b6c5d4e.jsonl",
        );
        let body = b"{\"type\":\"user\",\"cwd\":\"/Users/a/shop/api\"}\n{\"type\":\"user\",\"cwd\":\"/Users/a/shop\"}\n";
        assert_eq!(launch_folder(path, body).as_deref(), Some("/Users/a/shop"));
        assert_eq!(launch_folder(path, b"{\"cwd\":\"/elsewhere\"}\n"), None);

        let path =
            Path::new("/h/projects/-Users-a-q-dir/7c6b5a49-3827-4165-8e0d-9f8a7b6c5d4e.jsonl");
        assert_eq!(
            launch_folder(path, br#"{"cwd":"/Users/a/q\"dir"}"#).as_deref(),
            Some("/Users/a/q\"dir")
        );
        let path =
            Path::new("/h/projects/-Users-a-my-app/7c6b5a49-3827-4165-8e0d-9f8a7b6c5d4e.jsonl");
        let shadowed = br#"{"message":{"content":[{"input":{"cwd":"/Users/a/my-app"}}]},"cwd":"/Users/a/my_app"}"#;
        assert_eq!(
            launch_folder(path, shadowed).as_deref(),
            Some("/Users/a/my_app")
        );
    }
}
