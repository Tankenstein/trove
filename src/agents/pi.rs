use std::borrow::Cow;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    Agent, Event, Format, Header, JsonStr, Lines, Msg, Role, Store, Walk, clean, file_name,
    has_text_block, prompt, read_json_str, skip_value, text_of, timestamp, walk, walk_top_level,
};
use crate::env::Env;

pub struct Pi;

impl Agent for Pi {
    fn name(&self) -> &'static str {
        "pi"
    }

    fn color(&self) -> u8 {
        141
    }

    fn roots(&self, env: &Env) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        if let Some(dir) = env.path_var("PI_CODING_AGENT_SESSION_DIR") {
            roots.push(dir);
        }
        if let Some(dir) = env.path_var("PI_CODING_AGENT_DIR") {
            roots.push(dir);
        }
        roots.push(env.home.join(".pi").join("agent"));
        roots
    }

    fn stores(&self, root: &Path) -> Vec<Store> {
        let mut stores: Vec<Store> = [root.join("sessions"), root.join("agent").join("sessions")]
            .into_iter()
            .filter(|dir| is_pi_store(dir))
            .map(Store::active)
            .collect();
        if stores.is_empty() && is_pi_store(root) {
            stores.push(Store::active(root.to_owned()));
        }
        stores
    }

    fn chats(&self, store: &Path, found: &mut dyn FnMut(PathBuf)) {
        walk(store, 1, &mut |path| {
            if session_id_str(file_name(&path)).is_some() {
                found(path);
            }
        });
    }

    fn format(&self) -> Format<'_> {
        Format::Lines(self)
    }

    fn resume(&self, _id: &str, file: &Path) -> Vec<String> {
        vec![
            "pi".into(),
            "--session".into(),
            file.to_string_lossy().into_owned(),
        ]
    }
}

impl Lines for Pi {
    fn session_id(&self, file: &Path) -> Option<String> {
        session_id_str(file_name(file)).map(str::to_owned)
    }

    fn start_header(&self, _file: &Path, first_line: &[u8]) -> Header {
        serde_json::from_slice::<Session>(first_line)
            .ok()
            .filter(|s| s.kind == "session")
            .map_or_else(Header::default, |s| Header {
                id: s.id.as_deref().and_then(clean),
                cwd: s.cwd,
                started: s.timestamp.as_deref().and_then(timestamp),
                ..Header::default()
            })
    }

    fn line(&self, b: &[u8]) -> Option<Event> {
        let mut kind: Option<JsonStr<'_>> = None;
        let mut msg_raw: Option<&[u8]> = None;
        let mut ts: Option<JsonStr<'_>> = None;
        let mut name: Option<JsonStr<'_>> = None;
        let mut model_id: Option<JsonStr<'_>> = None;
        let walked = walk_top_level(b, |k, v_start| match k {
            b"type" => {
                let Some((val, end)) = read_json_str(b, v_start) else {
                    return ControlFlow::Break(());
                };
                if !matches!(&*val, b"message" | b"session_info" | b"model_change") {
                    return ControlFlow::Break(());
                }
                kind = Some(val);
                ControlFlow::Continue(Some(end))
            }
            b"message" => {
                let Some(end) = skip_value(b, v_start) else {
                    return ControlFlow::Break(());
                };
                msg_raw = Some(&b[v_start..end]);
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
            b"name" => {
                if let Some((val, end)) = read_json_str(b, v_start) {
                    name = Some(val);
                    ControlFlow::Continue(Some(end))
                } else {
                    ControlFlow::Continue(None)
                }
            }
            b"modelId" => {
                if let Some((val, end)) = read_json_str(b, v_start) {
                    model_id = Some(val);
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
        match &*kind? {
            b"message" => {
                let msg_raw = msg_raw?;
                let mut role: Option<Role> = None;
                let mut content: Option<&[u8]> = None;
                let mut msg_model: Option<JsonStr<'_>> = None;
                let msg_walk = walk_top_level(msg_raw, |k, v_start| match k {
                    b"role" => {
                        let Some((val, end)) = read_json_str(msg_raw, v_start) else {
                            return ControlFlow::Break(());
                        };
                        role = match &*val {
                            b"user" => Some(Role::User),
                            b"assistant" => Some(Role::Assistant),
                            // Skips `toolResult`, `bashExecution`, `compactionSummary`, etc. unread.
                            _ => return ControlFlow::Break(()),
                        };
                        ControlFlow::Continue(Some(end))
                    }
                    b"content" => {
                        let Some(end) = skip_value(msg_raw, v_start) else {
                            return ControlFlow::Break(());
                        };
                        content = Some(&msg_raw[v_start..end]);
                        ControlFlow::Continue(Some(end))
                    }
                    b"model" => {
                        if let Some((val, end)) = read_json_str(msg_raw, v_start) {
                            msg_model = Some(val);
                            ControlFlow::Continue(Some(end))
                        } else {
                            ControlFlow::Continue(None)
                        }
                    }
                    _ => ControlFlow::Continue(None),
                });
                if msg_walk != Walk::Done {
                    return None;
                }
                let role = role?;
                if let Some(content) = content
                    && content.starts_with(b"[")
                    && !has_text_block(content)
                {
                    if role == Role::Assistant {
                        return msg_model
                            .and_then(|m| std::str::from_utf8(&m).ok().and_then(clean))
                            .map(Event::Model);
                    }
                    return None;
                }
                let message: Message = serde_json::from_slice(msg_raw).ok()?;
                let model = message.model.as_deref().and_then(clean);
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
            b"session_info" => name
                .and_then(|n| std::str::from_utf8(&n).ok().and_then(clean))
                .map(Event::Title),
            b"model_change" => model_id
                .and_then(|m| std::str::from_utf8(&m).ok().and_then(clean))
                .map(Event::Model),
            _ => None,
        }
    }
}

/// A prompt as typed: Pi replaces `/skill:name args` with the skill's text followed by the args,
/// and puts the contents of `@file` references before the prompt.
fn typed(text: &str) -> Option<String> {
    if let Some(rest) = text.strip_prefix("<skill name=\"")
        && let Some((name, after_name)) = rest.split_once('"')
        && let Some((_, args)) = split_close(after_name, "</skill>")
    {
        let args = args.trim();
        return Some(if args.is_empty() {
            format!("/skill:{name}")
        } else {
            format!("/skill:{name} {args}")
        });
    }
    let mut words = Vec::new();
    let mut rest = text;
    while let Some(after) = rest.strip_prefix("<file name=\"")
        && let Some((name, after_name)) = after.split_once('"')
        && let Some((_, next)) = split_close(after_name, "</file>")
    {
        words.push(format!("@{name}"));
        rest = next.trim_start();
    }
    if !rest.is_empty() || words.is_empty() {
        words.push(rest.to_owned());
    }
    Some(words.join(" "))
}

/// Splits on a closing tag after the opening tag's `>`, accepting an immediate empty `></tag>` or
/// a line-leading `\n</tag>` so inline mentions like `></file>` inside attached code don't split.
fn split_close<'a>(after_name: &'a str, close: &str) -> Option<(&'a str, &'a str)> {
    let open_end = after_name.find('>')?;
    let body = &after_name[open_end + 1..];
    if let Some(rest) = body.strip_prefix(close) {
        return Some(("", rest));
    }
    let mut at = 0;
    while let Some(rel) = body[at..].find(close) {
        let pos = at + rel;
        if pos > 0 && body.as_bytes()[pos - 1] == b'\n' {
            return Some((&body[..pos], &body[pos + close.len()..]));
        }
        at = pos + close.len();
    }
    body.split_once(close)
}

/// Pi's `sessions` holds `--<encoded cwd>--` folders, or session files directly when configured
/// via `PI_CODING_AGENT_SESSION_DIR` / `--session-dir`.
fn is_pi_store(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        let name = e.file_name();
        let name = name.to_string_lossy();
        let is_cwd_dir = name.len() > 4
            && name.starts_with("--")
            && name.ends_with("--")
            && e.file_type().is_ok_and(|t| t.is_dir() || t.is_symlink());
        is_cwd_dir || session_id_str(&name).is_some()
    })
}

/// Session files are named `<ISO-time>_<id>.jsonl`.
fn session_id_str(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".jsonl")?;
    let (time, id) = stem.split_once('_')?;
    (is_iso_date_prefix(time) && !id.is_empty()).then_some(id)
}

fn is_iso_date_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 10
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
}

#[derive(Deserialize)]
struct Session {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
    cwd: Option<String>,
    timestamp: Option<String>,
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(line: &str) -> Option<(Role, String, Option<String>)> {
        match Pi.line(line.as_bytes()) {
            Some(Event::Msg(m)) => Some((m.role, m.text, m.model)),
            _ => None,
        }
    }

    #[test]
    fn messages() {
        let user = r#"{"type":"message","id":"a1","parentId":null,"timestamp":"2026-01-02T03:04:05.000Z","message":{"role":"user","content":"fix it","timestamp":1767323045000}}"#;
        assert_eq!(msg(user), Some((Role::User, "fix it".into(), None)));
        let reply = r#"{"type":"message","id":"b2","parentId":"a1","timestamp":"t","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hm"},{"type":"text","text":"Done."},{"type":"toolCall","name":"bash"}],"provider":"anthropic","model":"claude-sonnet-4-5"}}"#;
        assert_eq!(
            msg(reply),
            Some((
                Role::Assistant,
                "Done.".into(),
                Some("claude-sonnet-4-5".into())
            ))
        );
        let tool_only = r#"{"type":"message","id":"b3","message":{"role":"assistant","content":[{"type":"thinking","thinking":"long"},{"type":"toolCall","name":"bash"}],"model":"claude-opus-4-6"}}"#;
        assert!(matches!(
            Pi.line(tool_only.as_bytes()),
            Some(Event::Model(m)) if m == "claude-opus-4-6"
        ));
        let tool = r#"{"type":"message","id":"c3","message":{"role":"toolResult","content":[{"type":"text","text":"output"}]}}"#;
        assert_eq!(msg(tool), None);
    }

    #[test]
    fn prompts_as_typed() {
        let skill = "<skill name=\"review\" location=\"/s/review/SKILL.md\">\nReferences are relative to /s.\n\nRead the diff.\n</skill>\n\nthe auth change";
        assert_eq!(
            typed(skill).as_deref(),
            Some("/skill:review the auth change")
        );
        assert_eq!(
            typed(&skill[..skill.find("\n\nthe").unwrap()]).as_deref(),
            Some("/skill:review")
        );
        let inline_mention = "<skill name=\"docs\" location=\"/s/SKILL.md\">\nMention </skill> inline here.\n</skill>\n\ncheck formatting";
        assert_eq!(
            typed(inline_mention).as_deref(),
            Some("/skill:docs check formatting")
        );
        let files = "<file name=\"/a/x.rs\">\nfn x() { let s = \"></file>\"; }\n</file>\n<file name=\"/a/y.png\"></file>\nwhat do these do";
        assert_eq!(
            typed(files).as_deref(),
            Some("@/a/x.rs @/a/y.png what do these do")
        );
        assert_eq!(
            typed("<file name=\"/a/x.rs\">\nbody\n</file>").as_deref(),
            Some("@/a/x.rs")
        );
        assert_eq!(
            typed("<file name=\"/a/x.rs\">unclosed").as_deref(),
            Some("<file name=\"/a/x.rs\">unclosed")
        );
    }

    #[test]
    fn names_and_models() {
        let named = r#"{"type":"session_info","id":"d4","name":"Refactor auth"}"#;
        assert!(matches!(Pi.line(named.as_bytes()), Some(Event::Title(t)) if t == "Refactor auth"));
        let changed = r#"{"type":"model_change","id":"e5","provider":"openai","modelId":"gpt-6"}"#;
        assert!(matches!(Pi.line(changed.as_bytes()), Some(Event::Model(m)) if m == "gpt-6"));
        let truncated = r#"{"type":"model_change","modelId":"gpt-6","extra":"unterminated"#;
        assert!(Pi.line(truncated.as_bytes()).is_none());
    }

    #[test]
    fn header_and_file_names() {
        let header = br#"{"type":"session","version":3,"id":"0199abcd","timestamp":"2026-01-02T03:04:05.000Z","cwd":"/home/a/shop"}"#;
        let h = Pi.start_header(Path::new("/x"), header);
        assert_eq!(
            (h.id.as_deref(), h.cwd.as_deref(), h.started),
            (Some("0199abcd"), Some("/home/a/shop"), Some(1_767_323_045))
        );
        let path = Path::new(
            "/h/.pi/agent/sessions/--home-a-shop--/2026-01-02T03-04-05-000Z_0199abcd.jsonl",
        );
        assert_eq!(Pi.session_id(path).as_deref(), Some("0199abcd"));
        assert_eq!(Pi.session_id(Path::new("/x/notes.jsonl")), None);
        assert_eq!(Pi.session_id(Path::new("/x/1_notes.jsonl")), None);
        assert_eq!(Pi.resume("0199abcd", path)[..2], ["pi", "--session"]);
    }
}
