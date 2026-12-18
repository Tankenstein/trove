//! Pi, Copilot CLI, Gemini CLI, OpenCode and Antigravity CLI, in fake homes built to match their
//! storage formats.

mod common;

use std::fs;
use std::path::Path;

use common::{Home, append, messages, set_age, titles, write_lines};
use rusqlite::{Connection, params};
use serde_json::json;
use trove::shell::{Quoting, quote};
use trove::{resume, search};

fn cd(dir: &str) -> String {
    format!("cd {}", quote(dir, Quoting::Posix))
}

fn file_uri(path: &str) -> String {
    let encoded = path.replace('\\', "/").replace(' ', "%20");
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

fn resume_command(conn: &Connection, title: &str) -> String {
    let s = search::load(conn)
        .unwrap()
        .into_iter()
        .find(|s| s.title == title)
        .expect("chat exists");
    resume::command(&s, Quoting::Posix)
}

#[test]
fn pi() {
    let home = Home::new();
    let shop = home.project("shop");
    let path = home
        .path()
        .join(".pi/agent/sessions/--shop--/2026-01-02T03-04-05-000Z_0199abcd.jsonl");
    write_lines(
        &path,
        &[
            json!({"type": "session", "version": 3, "id": "0199abcd", "timestamp": "2026-01-02T03:04:05.000Z", "cwd": shop}).to_string(),
            json!({"type": "message", "id": "a1", "parentId": null, "timestamp": "2026-01-02T03:04:06.000Z",
                   "message": {"role": "user", "content": "the login form double-submits"}}).to_string(),
            json!({"type": "message", "id": "b2", "parentId": "a1", "timestamp": "2026-01-02T03:04:07.000Z",
                   "message": {"role": "assistant", "provider": "anthropic", "model": "claude-sonnet-4-5",
                               "content": [{"type": "thinking", "thinking": "hmm"}, {"type": "text", "text": "Debounce the handler."},
                                           {"type": "toolCall", "name": "edit"}]}}).to_string(),
            json!({"type": "message", "id": "c3", "parentId": "b2", "message": {"role": "toolResult", "content": "edited"}}).to_string(),
            json!({"type": "session_info", "id": "d4", "name": "Login double submit"}).to_string(),
        ],
    );
    let conn = home.refresh();
    assert_eq!(titles(&conn, "debounce"), ["Login double submit"]);
    assert_eq!(
        messages(&conn, "Login double submit"),
        ["the login form double-submits", "Debounce the handler."]
    );
    let s = &search::load(&conn).unwrap()[0];
    assert_eq!(
        (s.agent.name(), s.cwd.as_str(), s.model.as_str()),
        ("pi", shop.as_str(), "claude-sonnet-4-5")
    );
    // Pi resumes by file, which works from anywhere.
    assert_eq!(
        resume_command(&conn, "Login double submit"),
        format!(
            "{} && pi --session {}",
            cd(&shop),
            quote(&path.display().to_string(), Quoting::Posix)
        )
    );

    append(&path, &[json!({"type": "message", "id": "e5", "message": {"role": "user", "content": "now add a test"}}).to_string()]);
    assert_eq!(messages(&home.refresh(), "Login double submit").len(), 3);

    // PI_CODING_AGENT_DIR expands `~` and keeps the default `~/.pi/agent` store alongside it.
    let alt = home
        .path()
        .join("custom-pi/sessions/--shop--/2026-01-03T03-04-05-000Z_0199ef01.jsonl");
    write_lines(
        &alt,
        &[
            json!({"type": "session", "version": 3, "id": "0199ef01", "cwd": shop}).to_string(),
            json!({"type": "message", "id": "a1", "message": {"role": "user", "content": "custom pi dir"}}).to_string(),
        ],
    );
    let env = home.env().with("PI_CODING_AGENT_DIR", "~/custom-pi");
    let conn = home.refresh_with(&env);
    assert_eq!(search::load(&conn).unwrap().len(), 2);

    // PI_CODING_AGENT_SESSION_DIR stores flat `<time>_<id>.jsonl` directly inside the directory,
    // and bare `/skill:<name>` prompts stay searchable.
    let flat = home
        .path()
        .join("flat-pi/2026-01-04T03-04-05-000Z_0199f002.jsonl");
    write_lines(
        &flat,
        &[
            json!({"type": "session", "version": 3, "id": "0199f002", "cwd": shop}).to_string(),
            json!({"type": "message", "id": "a1", "message": {"role": "user", "content": "<skill name=\"review\" location=\"/s/SKILL.md\">\nBody\n</skill>"}}).to_string(),
        ],
    );
    let env = env.with("PI_CODING_AGENT_SESSION_DIR", "~/flat-pi");
    let conn = home.refresh_with(&env);
    assert_eq!(search::load(&conn).unwrap().len(), 3);
    assert_eq!(titles(&conn, "review"), ["/skill:review"]);
}

#[test]
fn copilot() {
    let home = Home::new();
    let app = home.project("app");
    let id = "3f2a9b1c-0000-4000-8000-000000000001";
    let dir = home.path().join(".copilot/session-state").join(id);
    write_lines(
        &dir.join("events.jsonl"),
        &[
            json!({"type": "session.start", "id": "a", "parentId": null, "timestamp": "2026-01-02T03:04:05Z",
                   "data": {"sessionId": id, "selectedModel": "gpt-5.4", "context": {"cwd": app}}}).to_string(),
            json!({"type": "user.message", "id": "b", "parentId": "a", "timestamp": "2026-01-02T03:04:06Z",
                   "data": {"content": "why is checkout slow"}}).to_string(),
            json!({"type": "tool.execution_start", "id": "c", "parentId": "b", "data": {"toolName": "bash"}}).to_string(),
            json!({"type": "assistant.message", "id": "d", "parentId": "c", "timestamp": "2026-01-02T03:04:09Z",
                   "data": {"content": "An N+1 query in the cart.", "model": "gpt-5.4", "toolRequests": []}}).to_string(),
        ],
    );
    fs::write(
        dir.join("workspace.yaml"),
        format!("id: {id}\nname: Checkout speed\ncwd: {app}\n"),
    )
    .unwrap();
    let conn = home.refresh();
    assert_eq!(titles(&conn, "cart"), ["Checkout speed"]);
    assert_eq!(
        messages(&conn, "Checkout speed"),
        ["why is checkout slow", "An N+1 query in the cart."]
    );
    let s = &search::load(&conn).unwrap()[0];
    assert_eq!(
        (s.agent.name(), s.sid.as_str(), s.cwd.as_str()),
        ("copilot", id, app.as_str())
    );
    assert_eq!(
        resume_command(&conn, "Checkout speed"),
        format!("{} && copilot --resume={id}", cd(&app))
    );

    // Updating workspace.yaml alone (without touching events.jsonl) updates title and folder.
    let app_v2 = home.project("app-v2");
    fs::write(
        dir.join("workspace.yaml"),
        format!("id: {id}\nname: Renamed checkout\nsummary: Cart N+1\ncwd: {app_v2}\n"),
    )
    .unwrap();
    let conn = home.refresh();
    assert_eq!(titles(&conn, "renamed"), ["Renamed checkout"]);
    assert_eq!(
        resume_command(&conn, "Renamed checkout"),
        format!("{} && copilot --resume={id}", cd(&app_v2))
    );

    // Appending a new message while workspace.yaml is unchanged must NOT revert cwd to app v1.
    append(
        &dir.join("events.jsonl"),
        &[json!({"type": "user.message", "id": "e", "parentId": "d",
                   "data": {"content": "verify cache hit rate"}})
        .to_string()],
    );
    let conn = home.refresh();
    assert_eq!(titles(&conn, "hit rate"), ["Renamed checkout"]);
    assert_eq!(
        resume_command(&conn, "Renamed checkout"),
        format!("{} && copilot --resume={id}", cd(&app_v2))
    );

    // `session.resume` updates the model, and legacy flat `<uuid>.jsonl` sessions are indexed.
    append(
        &dir.join("events.jsonl"),
        &[json!({"type": "session.resume", "id": "f", "data": {"selectedModel": "claude-opus-4-6"}}).to_string()],
    );
    let legacy_id = "3f2a9b1c-0000-4000-8000-000000000099";
    write_lines(
        &home
            .path()
            .join(".copilot/session-state")
            .join(format!("{legacy_id}.jsonl")),
        &[
            json!({"type": "session.start", "id": "a", "timestamp": "2026-01-02T03:04:05Z",
                   "data": {"sessionId": legacy_id, "selectedModel": "gpt-5.4", "context": {"cwd": app}}}).to_string(),
            json!({"type": "user.message", "id": "b", "data": {"content": "legacy flat session"}}).to_string(),
        ],
    );
    let conn = home.refresh();
    let all = search::load(&conn).unwrap();
    let resumed = all.iter().find(|s| s.sid == id).unwrap();
    assert_eq!(resumed.model, "claude-opus-4-6");
    let legacy = all.iter().find(|s| s.sid == legacy_id).unwrap();
    assert_eq!(legacy.title, "legacy flat session");
}

#[test]
fn gemini() {
    let home = Home::new();
    let shop = home.project("shop");
    let id = "3f2a9b1c-1111-4000-8000-000000000002";
    let project = home.path().join(".gemini/tmp/shop");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join(".project_root"), format!("{shop}\n")).unwrap();
    let reply = json!({"id": "m2", "timestamp": "2026-01-02T03:04:07Z", "type": "gemini", "content": "Pin the toolchain.", "model": "gemini-3-pro"});
    let mut updated = reply.clone();
    updated["tokens"] = json!({"input": 10});
    write_lines(
        &project.join("chats/session-2026-01-02T03-04-3f2a9b1c.jsonl"),
        &[
            json!({"sessionId": id, "projectHash": "ab12", "startTime": "2026-01-02T03:04:05Z", "lastUpdated": "t", "kind": "main"}).to_string(),
            json!({"id": "m1", "timestamp": "2026-01-02T03:04:06Z", "type": "user", "content": [{"text": "the build breaks on CI"}]}).to_string(),
            reply.to_string(),
            // The same message again, with its token counts.
            updated.to_string(),
            json!({"id": "m3", "type": "user", "content": [{"functionResponse": {"name": "shell"}}]}).to_string(),
            json!({"$set": {"summary": "CI build failure"}}).to_string(),
        ],
    );
    write_lines(
        &project.join("chats/parent-id/session-sub.jsonl"),
        &[json!({"sessionId": "sub", "kind": "subagent"}).to_string()],
    );
    write_lines(
        &project.join("chats/session-2026-01-03T00-00-yolo.jsonl"),
        &[
            json!({"sessionId": "--yolo", "kind": "main"}).to_string(),
            json!({"id": "m1", "type": "user", "content": [{"text": "an id that reads as an option"}]}).to_string(),
        ],
    );
    let conn = home.refresh();
    assert_eq!(titles(&conn, "toolchain"), ["CI build failure"]);
    assert_eq!(
        messages(&conn, "CI build failure"),
        ["the build breaks on CI", "Pin the toolchain."]
    );
    let s = &search::load(&conn).unwrap()[0];
    assert_eq!(
        (s.agent.name(), s.sid.as_str(), s.cwd.as_str()),
        ("gemini", id, shop.as_str())
    );
    assert_eq!(search::load(&conn).unwrap().len(), 1);
    assert_eq!(
        resume_command(&conn, "CI build failure"),
        format!("{} && gemini --resume {id}", cd(&shop))
    );
}

#[test]
fn agy() {
    let home = Home::new();
    let shop = home.project("my shop");
    let root = home.path().join(".gemini/antigravity-cli");
    let transcript = |id: &str| {
        root.join("brain")
            .join(id)
            .join(".system_generated/logs/transcript_full.jsonl")
    };
    let user = |text: &str| {
        json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "created_at": "2026-01-02T03:04:05Z",
               "content": format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nopen files\n</ADDITIONAL_METADATA>")})
        .to_string()
    };
    let (id, subagent) = (common::id(1), common::id(2));
    let path = transcript(&id);
    write_lines(
        &path,
        &[
            user("checkout charges twice"),
            json!({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "model": "gemini-4", "tool_calls": [{"name": "run_command"}]}).to_string(),
            json!({"step_index": 2, "source": "MODEL", "type": "GENERIC", "content": "tool output"}).to_string(),
            json!({"step_index": 3, "source": "MODEL", "type": "PLANNER_RESPONSE", "model": "gemini-4", "content": "Made the charge idempotent."}).to_string(),
        ],
    );
    write_lines(&transcript(&subagent), &[user("a subagent's task")]);
    let conn = home.refresh();
    assert_eq!(titles(&conn, "idempotent"), ["checkout charges twice"]);

    let db = Connection::open(root.join("conversation_summaries.db")).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY,
             title TEXT, workspace_uris TEXT,
             parent_conversation_id TEXT)",
    )
    .unwrap();
    let uris = json!([file_uri(&shop)]).to_string();
    db.execute(
        "INSERT INTO conversation_summaries VALUES (?1, 'Double charges', ?2, ''), (?3, '', ?2, ?1)",
        params![id, uris, subagent],
    )
    .unwrap();
    let conn = home.refresh();
    assert_eq!(titles(&conn, ""), ["Double charges"]);
    let subagent_fts: i64 = conn
        .query_row(
            "SELECT count(*) FROM fts WHERE text LIKE '%subagent%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        subagent_fts, 0,
        "hidden agy subagent rows are cleared from FTS"
    );
    // Appends to a hidden subagent stay unindexed, a new pre-hidden subagent is skipped upfront,
    // and NULL summary columns don't break reads.
    let pre_hidden = common::id(4);
    append(&transcript(&subagent), &[user("more subagent noise")]);
    write_lines(
        &transcript(&pre_hidden),
        &[user("pre-hidden subagent text")],
    );
    db.execute(
        "INSERT INTO conversation_summaries VALUES (?1, NULL, NULL, NULL), (?2, '', ?3, ?4)",
        params![common::id(99), pre_hidden, uris, id],
    )
    .unwrap();
    let conn = home.refresh();
    let subagent_fts: i64 = conn
        .query_row(
            "SELECT count(*) FROM fts WHERE text LIKE '%subagent%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(subagent_fts, 0);
    assert_eq!(
        messages(&conn, "Double charges"),
        ["checkout charges twice", "Made the charge idempotent."]
    );
    let s = &search::load(&conn).unwrap()[0];
    assert_eq!(
        (s.sid.as_str(), s.model.as_str(), s.started),
        (id.as_str(), "gemini-4", 1_767_323_045)
    );
    assert_eq!(
        resume_command(&conn, "Double charges"),
        format!("{} && agy --conversation {id}", cd(&shop))
    );

    db.execute(
        "UPDATE conversation_summaries SET title = 'Idempotent charges'",
        [],
    )
    .unwrap();
    append(&path, &[user("and refunds?")]);
    let conn = home.refresh();
    assert_eq!(titles(&conn, "refunds"), ["Idempotent charges"]);
    assert_eq!(
        resume_command(&conn, "Idempotent charges"),
        format!("{} && agy --conversation {id}", cd(&shop))
    );

    // Rewriting the transcript in place without touching conversation_summaries.db still
    // preserves the summary's title, cwd, and hidden subagent filtering.
    write_lines(
        &path,
        &[
            user("rewound checkout question"),
            json!({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "model": "gemini-4", "content": "Rewound answer."}).to_string(),
        ],
    );
    let conn = home.refresh();
    assert_eq!(titles(&conn, "rewound"), ["Idempotent charges"]);
    assert_eq!(
        resume_command(&conn, "Idempotent charges"),
        format!("{} && agy --conversation {id}", cd(&shop))
    );

    drop(db);
    fs::remove_file(root.join("conversation_summaries.db")).unwrap();
    write_lines(&transcript(&common::id(3)), &[user("a newer chat")]);
    let conn = home.refresh();
    assert_eq!(titles(&conn, "newer"), ["a newer chat"]);
    assert_eq!(titles(&conn, "rewound"), ["Idempotent charges"]);

    // `annotations/<id>.pbtxt` toggles archived status without breaking incremental appends.
    let notes = root.join("annotations").join(format!("{id}.pbtxt"));
    fs::create_dir_all(notes.parent().unwrap()).unwrap();
    fs::write(&notes, "archived: true\n").unwrap();
    let conn = home.refresh();
    assert!(
        search::load(&conn)
            .unwrap()
            .iter()
            .find(|s| s.sid == id)
            .unwrap()
            .archived
    );
    append(&path, &[user("follow up while archived")]);
    let conn = home.refresh();
    let archived_chat = search::load(&conn)
        .unwrap()
        .into_iter()
        .find(|s| s.sid == id)
        .unwrap();
    assert!(archived_chat.archived);
    assert!(messages(&conn, "Idempotent charges").contains(&"follow up while archived".into()));

    fs::write(&notes, "archived: false\n").unwrap();
    set_age(&notes, 0);
    let conn = home.refresh();
    assert!(
        !search::load(&conn)
            .unwrap()
            .iter()
            .find(|s| s.sid == id)
            .unwrap()
            .archived
    );

    // Proto3 omits default `archived: false` on rewrite, and deleting the `.pbtxt` also unarchives.
    fs::write(&notes, "archived: true # re-archived\n").unwrap();
    set_age(&notes, 20);
    let conn = home.refresh();
    assert!(
        search::load(&conn)
            .unwrap()
            .iter()
            .find(|s| s.sid == id)
            .unwrap()
            .archived
    );
    fs::write(&notes, "last_user_view_time { seconds: 1767323050 }\n").unwrap();
    set_age(&notes, 10);
    let conn = home.refresh();
    assert!(
        !search::load(&conn)
            .unwrap()
            .iter()
            .find(|s| s.sid == id)
            .unwrap()
            .archived,
        "rewriting .pbtxt without archived: must unarchive"
    );
    fs::write(&notes, "archived: true;\n").unwrap();
    set_age(&notes, 5);
    let conn = home.refresh();
    assert!(
        search::load(&conn)
            .unwrap()
            .iter()
            .find(|s| s.sid == id)
            .unwrap()
            .archived
    );
    fs::remove_file(&notes).unwrap();
    let conn = home.refresh();
    assert!(
        !search::load(&conn)
            .unwrap()
            .iter()
            .find(|s| s.sid == id)
            .unwrap()
            .archived,
        "deleting .pbtxt must unarchive"
    );
}

#[test]
fn unreadable_summary_db_is_retried_when_readable() {
    let home = Home::new();
    let shop = home.project("shop");
    let root = home.path().join(".gemini/antigravity-cli");
    let id = common::id(10);
    let path = root
        .join("brain")
        .join(&id)
        .join(".system_generated/logs/transcript_full.jsonl");
    write_lines(
        &path,
        &[
            json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT",
                   "content": "<USER_REQUEST>\ninitial prompt\n</USER_REQUEST>"})
            .to_string(),
        ],
    );
    let db_path = root.join("conversation_summaries.db");
    fs::write(&db_path, "not a sqlite database").unwrap();
    let conn = home.refresh();
    assert_eq!(titles(&conn, "initial"), ["initial prompt"]);

    // Replacing the unreadable file with a real DB applies its title and folder on next refresh.
    fs::remove_file(&db_path).unwrap();
    let db = Connection::open(&db_path).unwrap();
    db.execute_batch(
        "CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY,
             title TEXT, workspace_uris TEXT, parent_conversation_id TEXT);",
    )
    .unwrap();
    let uris = json!([file_uri(&shop)]).to_string();
    db.execute(
        "INSERT INTO conversation_summaries VALUES (?1, 'Recovered title', ?2, '')",
        params![id, uris],
    )
    .unwrap();
    let conn = home.refresh();
    assert_eq!(titles(&conn, "initial"), ["Recovered title"]);
    assert_eq!(
        resume_command(&conn, "Recovered title"),
        format!("{} && agy --conversation {id}", cd(&shop))
    );
}

/// An OpenCode database with the tables and columns trove reads.
fn opencode_db(path: &Path) -> Connection {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE session(id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, directory TEXT, title TEXT,
                              version TEXT, model TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER);
         CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
         CREATE TABLE part(id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
         CREATE TABLE event_sequence(aggregate_id TEXT PRIMARY KEY, seq INTEGER);",
    )
    .unwrap();
    conn
}

fn opencode_session(
    conn: &Connection,
    id: &str,
    dir: &str,
    title: &str,
    parent: Option<&str>,
    archived: bool,
) {
    conn.execute(
        "INSERT INTO session(id, parent_id, directory, title, model, time_created, time_updated, time_archived)
         VALUES (?1, ?2, ?3, ?4, ?5, 1767323045000, 1767323050000, ?6)",
        params![id, parent, dir, title, r#"{"id":"claude-opus-5","providerID":"anthropic"}"#, archived.then_some(1767323060000i64)],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO event_sequence(aggregate_id, seq) VALUES (?1, 1)",
        [id],
    )
    .unwrap();
}

fn opencode_message(
    conn: &Connection,
    session: &str,
    id: &str,
    at: i64,
    role: &str,
    parts: &[serde_json::Value],
) {
    let data = if role == "assistant" {
        json!({"role": role, "time": {"created": at}, "modelID": "claude-opus-5"})
    } else {
        json!({"role": role, "time": {"created": at}, "summary": {"diffs": []}})
    };
    conn.execute(
        "INSERT INTO message(id, session_id, time_created, time_updated, data) VALUES (?1, ?2, ?3, ?3, ?4)",
        params![id, session, at, data.to_string()],
    )
    .unwrap();
    for (n, part) in parts.iter().enumerate() {
        conn.execute(
            "INSERT INTO part(id, message_id, session_id, time_created, time_updated, data) VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
            params![format!("{id}_{n}"), id, session, at, part.to_string()],
        )
        .unwrap();
    }
}

#[test]
fn opencode() {
    let home = Home::new();
    let api = home.project("api");
    let path = home.path().join(".local/share/opencode/opencode.db");
    let conn = opencode_db(&path);
    opencode_session(&conn, "ses_1", &api, "Rate limiter", None, false);
    opencode_message(
        &conn,
        "ses_1",
        "msg_1",
        1767323046000,
        "user",
        &[
            json!({"type": "text", "text": "add a rate limiter to the login route"}),
            json!({"type": "text", "text": "<context from opencode>", "synthetic": true}),
            json!({"type": "text", "text": "left out of the context", "ignored": true}),
        ],
    );
    opencode_message(
        &conn,
        "ses_1",
        "msg_2",
        1767323047000,
        "assistant",
        &[
            json!({"type": "reasoning", "text": "thinking about buckets"}),
            json!({"type": "tool", "tool": "edit", "output": {"pad1": "x".repeat(4096), "type": "text", "text": "nested decoy", "pad2": "y".repeat(4096)}}),
            json!({"meta1": "a".repeat(3000), "type": "text", "text": "Added a token bucket.", "meta2": "b".repeat(3000)}),
        ],
    );
    opencode_message(
        &conn,
        "ses_1",
        "msg_c",
        1767323047500,
        "assistant",
        &[json!({"type": "text", "text": "Summary of the conversation so far"})],
    );
    conn.execute(
        "UPDATE message SET data = json_set(data, '$.summary', json('true')) WHERE id = 'msg_c'",
        [],
    )
    .unwrap();
    opencode_session(
        &conn,
        "ses_2",
        &api,
        "Explore the codebase (@explore subagent)",
        Some("ses_1"),
        false,
    );
    opencode_message(
        &conn,
        "ses_2",
        "msg_3",
        1767323048000,
        "user",
        &[json!({"type": "text", "text": "subagent task"})],
    );
    opencode_session(
        &conn,
        "ses_3",
        &api,
        "New session - 2026-01-02T03:04:05.000Z",
        None,
        true,
    );
    opencode_message(
        &conn,
        "ses_3",
        "msg_4",
        1767323049000,
        "user",
        &[json!({"type": "text", "text": "an old question"})],
    );

    // Empty parent_id is not a subagent, and time_archived = 0 is not archived.
    conn.execute(
        "INSERT INTO session(id, parent_id, directory, title, model, time_created, time_updated, time_archived)
         VALUES ('ses_zero', '', ?1, 'Empty parent chat', ?2, 1767323045000, 1767323050000, 0)",
        params![api, r#"{"id":"claude-opus-5"}"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO event_sequence(aggregate_id, seq) VALUES ('ses_zero', 1)",
        [],
    )
    .unwrap();
    opencode_message(
        &conn,
        "ses_zero",
        "msg_z",
        1767323049500,
        "user",
        &[json!({"type": "text", "text": "visible zero archived"})],
    );

    let index = home.refresh();
    assert_eq!(titles(&index, "bucket"), ["Rate limiter"]);
    assert_eq!(
        messages(&index, "Rate limiter"),
        [
            "add a rate limiter to the login route",
            "Added a token bucket."
        ]
    );
    assert!(
        titles(&index, "subagent").is_empty(),
        "subagent sessions are hidden"
    );
    let all = search::load(&index).unwrap();
    let zero = all.iter().find(|s| s.sid == "ses_zero").unwrap();
    assert!(!zero.archived);
    let old = all.iter().find(|s| s.sid == "ses_3").unwrap();
    assert_eq!(
        (old.title.as_str(), old.archived, old.model.as_str()),
        ("an old question", true, "claude-opus-5")
    );
    let s = all.iter().find(|s| s.sid == "ses_1").unwrap();
    assert_eq!(
        (s.agent.name(), s.cwd.as_str(), s.model.as_str()),
        ("opencode", api.as_str(), "claude-opus-5")
    );
    assert_eq!(
        resume_command(&index, "Rate limiter"),
        format!("{} && opencode --session ses_1", cd(&api))
    );

    // A reply arrives: the chat's events move on, and it's read again.
    opencode_message(
        &conn,
        "ses_1",
        "msg_5",
        1767323051000,
        "assistant",
        &[json!({"type": "text", "text": "Also added tests."})],
    );
    conn.execute(
        "UPDATE event_sequence SET seq = 2 WHERE aggregate_id = 'ses_1'",
        [],
    )
    .unwrap();
    let index = home.refresh();
    assert_eq!(messages(&index, "Rate limiter").len(), 3);

    // A deleted session leaves the index.
    conn.execute("DELETE FROM session WHERE id = 'ses_3'", [])
        .unwrap();
    set_age(&path, 0);
    let index = home.refresh();
    assert!(titles(&index, "old question").is_empty());
}

#[test]
fn an_unreadable_opencode_database_is_skipped() {
    let home = Home::new();
    let shop = home.project("shop");
    home.claude(
        ".claude",
        &shop,
        &common::id(1),
        &[common::claude::user("hello", &shop)],
    );
    let path = home.path().join(".local/share/opencode/opencode.db");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "not a database").unwrap();
    let conn = home.refresh();
    assert_eq!(search::load(&conn).unwrap().len(), 1);
}

#[test]
fn opencode_older_schema_and_null_parts_still_index() {
    let home = Home::new();
    let api = home.project("api");
    let path = home.path().join(".local/share/opencode/opencode.db");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let conn = Connection::open(&path).unwrap();
    // Schema without `session.model`, `session.time_archived`, or `event_sequence`.
    conn.execute_batch(
        "CREATE TABLE session(id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, title TEXT,
                              time_created INTEGER, time_updated INTEGER);
         CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
         CREATE TABLE part(id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_updated INTEGER, data TEXT);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session VALUES ('ses_old', NULL, ?1, '  Legacy chat  ', 1767323045000, 1767323050000)",
        [&api],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message VALUES ('m1', 'ses_old', 1767323046000, ?1)",
        [json!({"role": "user"}).to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part VALUES ('p1', 'm1', 'ses_old', 1767323046000, NULL),
                                 ('p2', 'm1', 'ses_old', 1767323046000, ?1)",
        [json!({"type": "text", "text": "works on older schema"}).to_string()],
    )
    .unwrap();
    let index = home.refresh();
    assert_eq!(titles(&index, "legacy"), ["Legacy chat"]);
    assert_eq!(messages(&index, "Legacy chat"), ["works on older schema"]);
}

#[test]
fn opencode_v2_upgrade_and_env_db() {
    let home = Home::new();
    let api = home.project("api");
    let custom_db = home.path().join("custom-oc/my-chats.db");
    fs::create_dir_all(custom_db.parent().unwrap()).unwrap();
    let conn = Connection::open(&custom_db).unwrap();
    // Upgraded DB containing both legacy V1 tables and OpenCode v2 (`session_v2`/`session_message`).
    conn.execute_batch(
        "CREATE TABLE session(id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, title TEXT,
                              model TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER);
         CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
         CREATE TABLE part(id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
         CREATE TABLE session_v2(id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, title TEXT,
                                 model TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER);
         CREATE TABLE session_message(id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER NOT NULL,
                                      time_created INTEGER, time_updated INTEGER, data TEXT);
         CREATE UNIQUE INDEX session_message_session_seq_idx ON session_message(session_id, seq);",
    )
    .unwrap();
    // Migrated session present in both V1 (stale) and V2 (updated): V2 must win.
    conn.execute(
        "INSERT INTO session VALUES ('ses_shared', NULL, ?1, 'Old V1 title', NULL, 1767323045000, 1767323050000, NULL)",
        [&api],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message VALUES ('m_old', 'ses_shared', 1767323046000, 1767323046000, '{\"role\":\"user\"}')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part VALUES ('p_old', 'm_old', 'ses_shared', 1767323046000, 1767323046000, '{\"type\":\"text\",\"text\":\"stale v1 text\"}')",
        [],
    )
    .unwrap();
    // Unmigrated V1-only session still remains visible, and malformed part JSON doesn't fail reads.
    conn.execute(
        "INSERT INTO session VALUES ('ses_v1_only', NULL, ?1, 'Only V1', NULL, 1767323045000, 1767323050000, NULL)",
        [&api],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message VALUES ('m_v1', 'ses_v1_only', 1767323046000, 1767323046000, ?1)",
        [
            json!({"role": "user", "model": {"providerID": "openai", "modelID": "gpt-5.4"}})
                .to_string(),
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO part VALUES ('p_bad', 'm_v1', 'ses_v1_only', 1767323046000, 1767323046000, 'not json'),
                                 ('p_ok', 'm_v1', 'ses_v1_only', 1767323046000, 1767323046000, '{\"type\":\"text\",\"text\":\"v1 fallback model\"}')",
        [],
    )
    .unwrap();

    // V2 rows: migrated session + untitled ("New session") archived session + subagent session.
    conn.execute(
        "INSERT INTO session_v2 VALUES
            ('ses_shared', NULL, ?1, 'Fresh V2 title', NULL, 1767323045000, 1767323060000, NULL),
            ('ses_v2_new', '', ?1, 'New session', '{\"id\":\"gemini-2.5-pro\",\"providerID\":\"google\"}', 1767323045000, 1767323070000, 1767323080000),
            ('ses_v2_sub', 'ses_shared', ?1, 'Subagent', NULL, 1767323045000, 1767323070000, NULL)",
        [&api],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_message VALUES
            ('sm1', 'ses_shared', 'user', 1, 1767323046000, 1767323046000, ?1),
            ('sm2', 'ses_shared', 'tool', 2, 1767323047000, 1767323047000, '{\"output\":\"ignored tool\"}'),
            ('sm3', 'ses_shared', 'assistant', 3, 1767323048000, 1767323048000, ?2),
            ('sm4', 'ses_shared', 'compaction', 4, 1767323049000, 1767323049000, '{\"text\":\"compacted\"}'),
            ('sm5', 'ses_v2_new', 'user', 1, 1767323050000, 1767323050000, '{\"text\":\"\",\"content\":\"bare new session prompt\"}'),
            ('sm6', 'ses_v2_sub', 'user', 1, 1767323050000, 1767323050000, '{\"text\":\"hidden subagent v2\"}')",
        params![
            json!({"text": "upgrade to opencode v2"}).to_string(),
            json!({
                "model": {"id": "claude-opus-4-6", "providerID": "anthropic"},
                "content": [
                    {"type": "reasoning", "text": "internal thought"},
                    {"type": "text", "text": "Migrated cleanly."}
                ]
            })
            .to_string(),
        ],
    )
    .unwrap();
    // Corrupt NULL-id row must not abort scanning valid sessions.
    conn.execute(
        "INSERT INTO session_v2 VALUES (NULL, NULL, ?1, 'Corrupt', NULL, 0, 0, NULL)",
        [&api],
    )
    .unwrap();

    set_age(&custom_db, 10);
    let env = home.env().with("OPENCODE_DB", &custom_db);
    let index = home.refresh_with(&env);
    assert_eq!(titles(&index, "migrated"), ["Fresh V2 title"]);
    assert_eq!(
        messages(&index, "Fresh V2 title"),
        ["upgrade to opencode v2", "Migrated cleanly."]
    );
    assert!(titles(&index, "stale v1").is_empty());
    assert!(titles(&index, "hidden subagent v2").is_empty());
    let all = search::load(&index).unwrap();
    let shared = all.iter().find(|s| s.sid == "ses_shared").unwrap();
    assert_eq!(shared.model, "claude-opus-4-6");
    let v2_new = all.iter().find(|s| s.sid == "ses_v2_new").unwrap();
    assert_eq!(
        (
            v2_new.title.as_str(),
            v2_new.archived,
            v2_new.model.as_str()
        ),
        ("bare new session prompt", true, "gemini-2.5-pro")
    );
    let v1_only = all.iter().find(|s| s.sid == "ses_v1_only").unwrap();
    assert_eq!(v1_only.model, "gpt-5.4");

    // Appending a new V2 message bumps `MAX(seq)` and refreshes the session.
    conn.execute(
        "INSERT INTO session_message VALUES ('sm7', 'ses_shared', 'user', 5, 1767323090000, 1767323090000, '{\"text\":\"second v2 question\"}')",
        [],
    )
    .unwrap();
    set_age(&custom_db, 0);
    let index = home.refresh_with(&env);
    assert_eq!(messages(&index, "Fresh V2 title").len(), 3);

    // OPENCODE_DB also accepts `.sqlite` extension.
    let sqlite_db = custom_db.parent().unwrap().join("alt.sqlite");
    fs::copy(&custom_db, &sqlite_db).unwrap();
    let sqlite_env = home.env().with("OPENCODE_DB", &sqlite_db);
    let index = home.refresh_with(&sqlite_env);
    assert_eq!(titles(&index, "migrated"), ["Fresh V2 title"]);
}

#[test]
fn multi_root_summary_files_preserve_discovery_precedence() {
    let home = Home::new();
    let shop = home.project("shop");
    let sid = common::id(42);
    home.codex(
        ".codex",
        &sid,
        &common::codex::session(&sid, &shop, "multi root codex prompt", "Done."),
    );
    // Secondary root `.codex-2` sorts after `.codex` in discovery order; its title must always win
    // even when only `.codex/session_index.jsonl` changes later.
    fs::create_dir_all(home.path().join(".codex-2/sessions")).unwrap();
    let idx1 = home.path().join(".codex/session_index.jsonl");
    let idx2 = home.path().join(".codex-2/session_index.jsonl");
    write_lines(
        &idx1,
        &[json!({"id": sid, "thread_name": "Root One"}).to_string()],
    );
    write_lines(
        &idx2,
        &[json!({"id": sid, "thread_name": "Root Two Wins"}).to_string()],
    );
    set_age(&idx1, 20);
    set_age(&idx2, 20);
    let conn = home.refresh();
    assert_eq!(titles(&conn, "codex prompt"), ["Root Two Wins"]);

    // Modify ONLY root 1's summary file; root 2 (later in discovery order) must still win!
    write_lines(
        &idx1,
        &[json!({"id": sid, "thread_name": "Root One Updated"}).to_string()],
    );
    set_age(&idx1, 5);
    let conn = home.refresh();
    assert_eq!(titles(&conn, "codex prompt"), ["Root Two Wins"]);
}
