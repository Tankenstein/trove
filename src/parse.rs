use std::collections::VecDeque;
use std::path::Path;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::agents::{Chat, Event, Lines, Msg, Role, clean, clean_cwd, lines, prompt, truncate};
use crate::index::MAX_MESSAGES;

const CHUNK: usize = 2 << 20;
const RECENT: usize = 64;

/// What's kept between reads of a chat's file.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct State {
    pub next_msg: u32,
    pub cwd: String,
    #[serde(skip)]
    pub hidden: bool,
    pub recent: VecDeque<u64>,
    /// A hash of the end of what was read, to tell next time that the file only grew.
    pub tail: u64,
}

#[derive(Default, Debug)]
pub struct Parsed {
    pub messages: Vec<(u32, Role, String)>,
    pub sid: Option<String>,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub auto_title: Option<String>,
    pub first_prompt: Option<String>,
    pub n_user: i64,
    pub model: Option<String>,
    pub started: Option<i64>,
    pub last_prompt: Option<String>,
}

pub struct Block<'a> {
    pub data: &'a [u8],
    pub at_start: bool,
    pub eof: bool,
    pub parallel: bool,
}

pub fn parse(
    format: &dyn Lines,
    file: &Path,
    block: Block<'_>,
    state: &mut State,
    out: &mut Parsed,
) -> usize {
    let end = complete_len(block.data, block.eof);
    let body = &block.data[..end];
    if block.at_start
        && let Some(first) = lines(body).next()
    {
        let header = format.start_header(file, first);
        if out.sid.is_none() {
            out.sid = format.session_id(file).or(header.id);
        }
        if let Some(cwd) = header.cwd.as_deref().and_then(clean_cwd) {
            state.cwd = cwd.clone();
            out.cwd = Some(cwd);
        }
        state.hidden |= header.hidden;
        out.started = out.started.or(header.started);
        out.model = non_empty(header.model).or(out.model.take());
        out.title = non_empty(header.title).or(out.title.take());
        out.auto_title = non_empty(header.auto_title).or(out.auto_title.take());
    } else if out.sid.is_none() {
        out.sid = format.session_id(file);
    }
    if state.hidden {
        return end;
    }
    if let Some(cwd) = format
        .resolve_cwd(file, body, &state.cwd)
        .as_deref()
        .and_then(clean_cwd)
    {
        state.cwd = cwd.clone();
        out.cwd = Some(cwd);
    }

    let events: Vec<Event> = if block.parallel && body.len() > CHUNK {
        let parts: Vec<Vec<Event>> = chunks(body, CHUNK)
            .par_iter()
            .map(|c| scan(format, c))
            .collect();
        parts.into_iter().flatten().collect()
    } else {
        scan(format, body)
    };

    for event in events {
        match event {
            Event::Msg(Msg {
                role,
                text,
                at,
                model,
                folder,
            }) => {
                if format.repeats_messages() {
                    let h = hash(role, &text);
                    if state.recent.contains(&h) {
                        continue;
                    }
                    if state.recent.len() == RECENT {
                        state.recent.pop_front();
                    }
                    state.recent.push_back(h);
                }
                if state.cwd.is_empty()
                    && let Some(folder) = folder.as_deref().and_then(clean_cwd)
                {
                    state.cwd = folder.clone();
                    out.cwd = Some(folder);
                }
                out.started = out.started.or(at);
                if let Some(model) = non_empty(model) {
                    out.model = Some(model);
                }
                record(out, state, role, text);
            }
            Event::Title(t) => {
                if let Some(t) = clean(&t) {
                    out.title = Some(t);
                }
            }
            Event::AutoTitle(t) => {
                if let Some(t) = clean(&t) {
                    out.auto_title = Some(t);
                }
            }
            Event::Model(m) => {
                if let Some(m) = clean(&m) {
                    out.model = Some(m);
                }
            }
        }
    }
    end
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.as_deref().and_then(clean)
}

fn scan(format: &dyn Lines, body: &[u8]) -> Vec<Event> {
    lines(body).filter_map(|line| format.line(line)).collect()
}

fn record(out: &mut Parsed, state: &mut State, role: Role, text: String) {
    if role == Role::User {
        out.n_user += 1;
        let line = first_line(&text);
        out.first_prompt.get_or_insert_with(|| line.clone());
        out.last_prompt = Some(line);
    }
    if state.next_msg < MAX_MESSAGES {
        state.next_msg += 1;
        out.messages.push((state.next_msg, role, text));
    }
}

/// A chat read whole from a database, as `parse` would have found it reading a file from the start.
pub fn whole(id: &str, chat: Chat) -> (Parsed, State) {
    let cwd = clean_cwd(&chat.cwd);
    let mut state = State {
        cwd: cwd.clone().unwrap_or_default(),
        hidden: chat.hidden,
        ..State::default()
    };
    let mut out = Parsed {
        sid: Some(id.to_owned()),
        cwd,
        title: non_empty(chat.title),
        model: non_empty(chat.model),
        started: chat.started,
        ..Parsed::default()
    };
    if chat.hidden {
        return (out, state);
    }
    for (role, text) in chat.messages {
        let text = match role {
            Role::User => prompt(&text),
            Role::Assistant => clean(&text),
        };
        if let Some(text) = text {
            record(&mut out, &mut state, role, text);
        }
    }
    (out, state)
}

/// A final line without a newline counts only at EOF and when it's valid JSON; otherwise it's
/// still being written or continues in the next block.
fn complete_len(data: &[u8], eof: bool) -> usize {
    let start = match memchr::memrchr(b'\n', data) {
        Some(i) if i + 1 == data.len() => return data.len(),
        Some(i) => i + 1,
        None => 0,
    };
    if !eof {
        return start;
    }
    let tail = &data[start..];
    let whole = tail.trim_ascii_end().ends_with(b"}")
        && serde_json::from_slice::<serde::de::IgnoredAny>(tail).is_ok();
    if whole { data.len() } else { start }
}

fn chunks(body: &[u8], size: usize) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < body.len() {
        let mut end = (start + size).min(body.len());
        if end < body.len() {
            end = memchr::memchr(b'\n', &body[end..]).map_or(body.len(), |i| end + i + 1);
        }
        out.push(&body[start..end]);
        start = end;
    }
    out
}

fn hash(role: Role, text: &str) -> u64 {
    let tag: &[u8] = match role {
        Role::User => b"u",
        Role::Assistant => b"a",
    };
    fnv(tag.iter().chain(text.as_bytes()))
}

/// FNV-1a: stable across Rust versions, because the hashes are stored.
pub fn fnv<'a>(bytes: impl IntoIterator<Item = &'a u8>) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn first_line(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    truncate(line, 300).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_last_line_is_left_for_later() {
        assert_eq!(complete_len(b"{\"a\":1}\n{\"b\":", true), 8);
        assert_eq!(complete_len(b"{\"a\":1}\n{\"b\":2}", true), 15);
        assert_eq!(complete_len(b"{\"a\":1}\n{\"b\":2}", false), 8);
        assert_eq!(complete_len(b"{\"a\":1}\n", true), 8);
        assert_eq!(complete_len(b"", true), 0);
        assert_eq!(complete_len(b"{\"a\"", true), 0);
    }

    #[test]
    fn chunks_end_on_newlines() {
        let body = b"aaaa\nbb\ncccccc\nd\n";
        let parts = chunks(body, 3);
        assert_eq!(parts.concat(), body);
        assert!(parts.iter().all(|p| p.ends_with(b"\n")));
    }
}
