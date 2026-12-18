use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::value::RawValue;

use super::{
    Agent, Event, Format, Header, JsonStr, Lines, Msg, Role, Store, Walk, clean, clean_cwd,
    file_name, has_text_block, prompt, read_json_str, short_model, skip_value, text_of, timestamp,
    walk_top_level,
};
use crate::env::Env;

pub struct Gemini;

impl Agent for Gemini {
    fn name(&self) -> &'static str {
        "gemini"
    }

    fn color(&self) -> u8 {
        69
    }

    fn roots(&self, env: &Env) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = env
            .path_var("GEMINI_CLI_HOME")
            .map(|home| home.join(".gemini"))
            .into_iter()
            .collect();
        roots.push(env.home.join(".gemini"));
        // Where chats go under the macOS sandbox.
        roots.push(env.home.join(".cache").join(".gemini"));
        roots
    }

    fn stores(&self, root: &Path) -> Vec<Store> {
        let tmp = root.join("tmp");
        if tmp.is_dir() && file_name(root) == ".gemini" {
            vec![Store::active(tmp)]
        } else {
            Vec::new()
        }
    }

    /// `<project>/chats/session-*.jsonl`. Subagents' chats are a level deeper.
    fn chats(&self, store: &Path, found: &mut dyn FnMut(PathBuf)) {
        let Ok(projects) = fs::read_dir(store) else {
            return;
        };
        for project in projects.flatten() {
            let Ok(chats) = fs::read_dir(project.path().join("chats")) else {
                continue;
            };
            for entry in chats.flatten() {
                let path = entry.path();
                let name = file_name(&path);
                if name.starts_with("session-") && name.ends_with(".jsonl") {
                    found(path);
                }
            }
        }
    }

    fn format(&self) -> Format<'_> {
        Format::Lines(self)
    }

    fn model_label(&self, model: &str) -> String {
        let label = short_model(model);
        if label.len() > 7 && label.as_bytes()[..7].eq_ignore_ascii_case(b"gemini ") {
            label[7..].to_owned()
        } else {
            label
        }
    }

    fn resume(&self, id: &str, _file: &Path) -> Vec<String> {
        vec!["gemini".into(), "--resume".into(), id.into()]
    }
}

impl Lines for Gemini {
    /// File names hold only the start of the id; the header has all of it.
    fn session_id(&self, _file: &Path) -> Option<String> {
        None
    }

    /// The header line has the session's id, start, optional summary, and directories; the
    /// project's folder is recorded in `<project>/.project_root` (falling back to header
    /// `directories` or `~/.gemini/projects.json`).
    fn start_header(&self, file: &Path, first_line: &[u8]) -> Header {
        let Ok(meta) = serde_json::from_slice::<Meta>(first_line) else {
            return Header::default();
        };
        let project = file.parent().and_then(Path::parent);
        let cwd = project
            .and_then(|dir| fs::read_to_string(dir.join(".project_root")).ok())
            .and_then(|root| clean_cwd(&root))
            .or_else(|| {
                meta.directories
                    .as_deref()
                    .and_then(|dirs| dirs.iter().find_map(|d| clean_cwd(d)))
            })
            .or_else(|| project.and_then(project_from_registry));
        Header {
            id: clean(&meta.session_id),
            cwd,
            started: meta.start_time.as_deref().and_then(timestamp),
            auto_title: meta.summary.as_deref().and_then(clean),
            hidden: meta.kind.as_deref() == Some("subagent"),
            ..Header::default()
        }
    }

    fn line(&self, b: &[u8]) -> Option<Event> {
        let mut set_val: Option<&[u8]> = None;
        let mut role: Option<Role> = None;
        let mut content: Option<&[u8]> = None;
        let mut display: Option<&[u8]> = None;
        let mut model: Option<JsonStr<'_>> = None;
        let walked = walk_top_level(b, |k, v_start| match k {
            b"$set" => {
                let Some(end) = skip_value(b, v_start) else {
                    return ControlFlow::Break(());
                };
                set_val = Some(&b[v_start..end]);
                ControlFlow::Continue(Some(end))
            }
            b"type" => {
                let Some((val, end)) = read_json_str(b, v_start) else {
                    return ControlFlow::Break(());
                };
                role = match &*val {
                    b"user" => Some(Role::User),
                    b"gemini" => Some(Role::Assistant),
                    _ => return ControlFlow::Break(()),
                };
                ControlFlow::Continue(Some(end))
            }
            b"content" => {
                let Some(end) = skip_value(b, v_start) else {
                    return ControlFlow::Break(());
                };
                content = Some(&b[v_start..end]);
                ControlFlow::Continue(Some(end))
            }
            b"displayContent" => {
                let Some(end) = skip_value(b, v_start) else {
                    return ControlFlow::Break(());
                };
                display = Some(&b[v_start..end]);
                ControlFlow::Continue(Some(end))
            }
            b"model" => {
                if let Some((val, end)) = read_json_str(b, v_start) {
                    model = Some(val);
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
        if let Some(set_obj) = set_val {
            // Skip multi-MB `{"$set":{"messages":[...]}}` rewrites unread via SIMD.
            let mut summary: Option<JsonStr<'_>> = None;
            let set_walk: Walk<()> = walk_top_level(set_obj, |k, v_start| {
                if k == b"summary"
                    && let Some((val, end)) = read_json_str(set_obj, v_start)
                {
                    summary = Some(val);
                    return ControlFlow::Continue(Some(end));
                }
                ControlFlow::Continue(None)
            });
            return (set_walk == Walk::Done)
                .then_some(summary)
                .flatten()
                .and_then(|v| std::str::from_utf8(&v).ok().and_then(clean))
                .map(Event::AutoTitle);
        }
        let role = role?;
        // Fast-path skip for tool-only turns before deserializing large `toolCalls`/`thoughts`/
        // `functionResponse` payloads.
        match role {
            Role::Assistant => {
                if matches!(content, Some(b"\"\"" | b"[]")) {
                    return model
                        .and_then(|m| std::str::from_utf8(&m).ok().and_then(clean))
                        .map(Event::Model);
                }
            }
            Role::User => {
                let no_display = matches!(display, None | Some(b"\"\"" | b"[]" | b"null"));
                if no_display
                    && let Some(content) = content
                    && content.starts_with(b"[")
                    && !has_text_block(content)
                {
                    return None;
                }
            }
        }
        let l: Record = serde_json::from_slice(b).ok()?;
        let model = l.model.as_deref().and_then(clean);
        // A prompt as typed, before `@file` references were replaced by the files.
        let typed = match role {
            Role::User => l
                .display_content
                .and_then(text_of)
                .filter(|t| !t.trim().is_empty()),
            Role::Assistant => None,
        };
        let text = typed
            .or_else(|| l.content.and_then(text_of))
            .and_then(|t| match role {
                Role::User if is_command(&t) => None,
                Role::User => prompt(&t),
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
            folder: None,
        }))
    }

    fn repeats_messages(&self) -> bool {
        true
    }
}

/// Looks up `<project>` slug in `<gemini_root>/projects.json` (`{"projects":{"/abs":"slug"}}`).
fn project_from_registry(project: &Path) -> Option<String> {
    let slug = file_name(project);
    if slug.is_empty() {
        return None;
    }
    let root = project.parent()?.parent()?;
    let data = fs::read_to_string(root.join("projects.json")).ok()?;
    #[derive(Deserialize)]
    struct Registry {
        projects: BTreeMap<String, String>,
    }
    let reg: Registry = serde_json::from_str(&data).ok()?;
    let mut fallback = None;
    for (path, name) in reg.projects {
        if name == slug
            && let Some(cwd) = clean_cwd(&path)
        {
            if Path::new(&cwd).is_dir() {
                return Some(cwd);
            }
            fallback.get_or_insert(cwd);
        }
    }
    fallback
}

/// Built-in Gemini CLI slash commands that take subcommands/arguments (housekeeping, not prompts).
const BUILTIN_COMMANDS: &[&str] = &[
    "about",
    "auth",
    "bug",
    "chat",
    "clear",
    "compress",
    "copy",
    "docs",
    "editor",
    "exit",
    "extensions",
    "help",
    "ide",
    "init",
    "mcp",
    "memory",
    "model",
    "privacy",
    "quit",
    "restore",
    "resume",
    "rewind",
    "settings",
    "skills",
    "stats",
    "theme",
    "tools",
    "vim",
];

fn is_command(text: &str) -> bool {
    let t = text.trim();
    if t == "?" {
        return true;
    }
    let Some(rest) = t.strip_prefix('/') else {
        return false;
    };
    let mut parts = rest.split_whitespace();
    let Some(cmd) = parts.next() else {
        return false;
    };
    let valid_cmd = !cmd.is_empty()
        && cmd.split(':').all(|seg| {
            !seg.is_empty()
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        });
    if !valid_cmd {
        return false;
    }
    // Bare `/cmd` or `/ns:cmd` (no prose after it), or a built-in housekeeping command with args.
    parts.next().is_none() || BUILTIN_COMMANDS.iter().any(|b| cmd.eq_ignore_ascii_case(b))
}

#[derive(Deserialize)]
struct Meta {
    #[serde(rename = "sessionId")]
    session_id: String,
    #[serde(rename = "startTime")]
    start_time: Option<String>,
    kind: Option<String>,
    summary: Option<String>,
    directories: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Record<'a> {
    #[serde(borrow)]
    timestamp: Option<Cow<'a, str>>,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    #[serde(rename = "displayContent", borrow)]
    display_content: Option<&'a RawValue>,
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(line: &str) -> Option<(Role, String)> {
        match Gemini.line(line.as_bytes()) {
            Some(Event::Msg(m)) => Some((m.role, m.text)),
            _ => None,
        }
    }

    #[test]
    fn records() {
        let user = r#"{"id":"m1","timestamp":"2026-01-02T03:04:05Z","type":"user","content":[{"text":"fix build"}]}"#;
        assert_eq!(msg(user), Some((Role::User, "fix build".into())));
        let single_part = r#"{"id":"m1b","type":"user","content":{"text":"single part prompt"}}"#;
        assert_eq!(
            msg(single_part),
            Some((Role::User, "single part prompt".into()))
        );
        let str_list = r#"{"id":"m1c","type":"user","content":["plain string part"]}"#;
        assert_eq!(
            msg(str_list),
            Some((Role::User, "plain string part".into()))
        );
        let reply = r#"{"id":"m2","timestamp":"t","type":"gemini","content":"Fixed.","model":"gemini-3-pro","thoughts":[],"toolCalls":[]}"#;
        assert_eq!(msg(reply), Some((Role::Assistant, "Fixed.".into())));
        let tool_result =
            r#"{"id":"m3","type":"user","content":[{"functionResponse":{"name":"shell"}}]}"#;
        assert_eq!(msg(tool_result), None);
        let command = r#"{"id":"m4","type":"user","content":[{"text":"/chat save"}]}"#;
        assert_eq!(msg(command), None);
        let namespaced_cmd = r#"{"id":"m4a","type":"user","content":[{"text":"/git:commit"}]}"#;
        assert_eq!(msg(namespaced_cmd), None);
        let help = r#"{"id":"m4b","type":"user","content":[{"text":"?"}]}"#;
        assert_eq!(msg(help), None);
        let path_prompt =
            r#"{"id":"m4c","type":"user","content":[{"text":"/src/main.rs panics on startup"}]}"#;
        assert_eq!(
            msg(path_prompt),
            Some((Role::User, "/src/main.rs panics on startup".into()))
        );
        let endpoint_prompt =
            r#"{"id":"m4c2","type":"user","content":[{"text":"/api returns 500"}]}"#;
        assert_eq!(
            msg(endpoint_prompt),
            Some((Role::User, "/api returns 500".into()))
        );
        let dir_prompt = r#"{"id":"m4c3","type":"user","content":[{"text":"/tmp is full"}]}"#;
        assert_eq!(msg(dir_prompt), Some((Role::User, "/tmp is full".into())));
        let question = r#"{"id":"m4d","type":"user","content":[{"text":"??? what broke"}]}"#;
        assert_eq!(msg(question), Some((Role::User, "??? what broke".into())));
        let mongo =
            r#"{"id":"m4e","type":"user","content":[{"text":"fix MongoDB \"$set\" update"}]}"#;
        assert_eq!(
            msg(mongo),
            Some((Role::User, "fix MongoDB \"$set\" update".into()))
        );
        let context = r#"{"id":"m5","type":"user","content":[{"text":"<session_context>cwd</session_context>"}]}"#;
        assert_eq!(msg(context), None);
        let file = r#"{"id":"m6","type":"user","content":[{"text":"explain @a.rs"},{"text":"--- Content from referenced files ---"}],"displayContent":[{"text":"explain @a.rs"}]}"#;
        assert_eq!(msg(file), Some((Role::User, "explain @a.rs".into())));
        let nested = r#"{"id":"m7","type":"gemini","content":"Ran it.","toolCalls":[{"result":[{"type":"user"}]}]}"#;
        assert_eq!(msg(nested), Some((Role::Assistant, "Ran it.".into())));
        let empty_display = r#"{"id":"m8","type":"user","displayContent":"","content":[{"text":"fallback prompt"}]}"#;
        assert_eq!(
            msg(empty_display),
            Some((Role::User, "fallback prompt".into()))
        );
        let tool_only = r#"{"id":"m9","type":"gemini","content":"","model":"gemini-3-pro","toolCalls":[{"name":"shell"}]}"#;
        assert!(
            matches!(Gemini.line(tool_only.as_bytes()), Some(Event::Model(m)) if m == "gemini-3-pro")
        );
    }

    #[test]
    fn summaries_and_history_rewrites() {
        let summary = r#"{"$set":{"summary":"Fix build"}}"#;
        assert!(
            matches!(Gemini.line(summary.as_bytes()), Some(Event::AutoTitle(t)) if t == "Fix build")
        );
        let rewrite =
            r#"{"$set":{"messages":[{"id":"m1","type":"user","content":[{"text":"again"}]}]}}"#;
        assert!(Gemini.line(rewrite.as_bytes()).is_none());
        assert!(Gemini.line(br#"{"$rewindTo":"m1"}"#).is_none());
    }

    #[test]
    fn header_and_project_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".gemini");
        let chats = root.join("tmp/shop/chats");
        fs::create_dir_all(&chats).unwrap();
        let abs = if cfg!(windows) {
            r"C:\home\a\shop"
        } else {
            "/home/a/shop"
        };
        fs::write(root.join("tmp/shop/.project_root"), format!("{abs}\n")).unwrap();
        let path = chats.join("session-2026-01-02T03-04-3f2a9b1c.jsonl");
        let header = br#"{"sessionId":"3f2a9b1c-0000-4000-8000-000000000000","projectHash":"ab","startTime":"2026-01-02T03:04:05Z","lastUpdated":"t","kind":"main","summary":"Header title"}"#;
        let h = Gemini.start_header(&path, header);
        assert_eq!(h.cwd.as_deref(), Some(abs));
        assert_eq!(h.auto_title.as_deref(), Some("Header title"));
        assert_eq!(
            h.id.as_deref(),
            Some("3f2a9b1c-0000-4000-8000-000000000000")
        );
        assert_eq!((h.hidden, h.started), (false, Some(1_767_323_045)));

        // Fallbacks when `.project_root` is missing: header `directories`, then `projects.json`.
        let hashed_chats = root.join("tmp/slug-hash/chats");
        fs::create_dir_all(&hashed_chats).unwrap();
        let hashed_path = hashed_chats.join("session-2026-01-02T03-04-a.jsonl");
        let dir_header = serde_json::json!({
            "sessionId": "3f2a9b1c-0000-4000-8000-000000000001",
            "directories": [abs],
        })
        .to_string();
        assert_eq!(
            Gemini
                .start_header(&hashed_path, dir_header.as_bytes())
                .cwd
                .as_deref(),
            Some(abs)
        );
        fs::write(
            root.join("projects.json"),
            serde_json::json!({"projects": {abs: "slug-hash"}}).to_string(),
        )
        .unwrap();
        let bare_header = br#"{"sessionId":"3f2a9b1c-0000-4000-8000-000000000002"}"#;
        assert_eq!(
            Gemini
                .start_header(&hashed_path, bare_header)
                .cwd
                .as_deref(),
            Some(abs)
        );
    }

    #[test]
    fn model_labels_drop_redundant_prefix() {
        assert_eq!(
            Gemini.model_label("gemini-2.5-pro-preview-06-05"),
            "2.5 pro"
        );
        assert_eq!(Gemini.model_label("gemini-4-neon-preview"), "4 neon");
        assert_eq!(Gemini.model_label("GEMINI-2.5-PRO"), "2.5 PRO");
        assert_eq!(Gemini.model_label("gemini"), "gemini");
        assert_eq!(Gemini.model_label("auto-gemini-2.5"), "auto-gemini-2.5");
    }
}
