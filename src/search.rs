use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};

use crate::agents::{self, Agent, Role};
use crate::index::{neighbor_rows, row_role, row_session, session_rows};
use crate::text;

#[derive(Clone, Debug)]
pub struct Session {
    pub id: i64,
    pub agent: &'static dyn Agent,
    pub sid: String,
    pub cwd: String,
    /// The chat's file, or the database it's in.
    pub file: PathBuf,
    pub title: String,
    pub last_prompt: String,
    pub model: String,
    pub messages: i64,
    pub started: i64,
    pub updated: i64,
    pub archived: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub idx: usize,
    pub rows: Vec<i64>,
}

const MATCHES: usize = 3;

pub struct Excerpt {
    pub row: i64,
    pub role: Role,
    pub text: String,
}

impl Excerpt {
    fn new(row: i64, text: String) -> Excerpt {
        let role = row_role(row).unwrap_or(Role::Assistant);
        Excerpt { row, role, text }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    terms: Vec<String>,
    folded: text::Folded,
    /// Non-empty input that produced no searchable tokens (e.g. pure punctuation).
    unmatched: bool,
}

impl Query {
    pub fn folded(&self) -> &text::Folded {
        &self.folded
    }
}

pub fn load(conn: &Connection) -> Result<Vec<Session>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, agent, sid, cwd, title, auto_title, first_prompt, updated, archived,
                last_prompt, model, n_messages, started, file FROM sessions
         WHERE hidden = 0 AND n_user > 0 ORDER BY updated DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        let title: String = r.get(4)?;
        let auto_title: String = r.get(5)?;
        let first_prompt: String = r.get(6)?;
        let title = [title, auto_title, first_prompt]
            .into_iter()
            .find(|t| !t.is_empty())
            .unwrap_or_default();
        let Some(agent) = agents::by_name(r.get_ref(1)?.as_str()?) else {
            return Ok(None);
        };
        Ok(Some(Session {
            id: r.get(0)?,
            agent,
            sid: r.get(2)?,
            cwd: r.get(3)?,
            title,
            updated: r.get(7)?,
            archived: r.get(8)?,
            last_prompt: r.get(9)?,
            model: r.get(10)?,
            messages: r.get(11)?,
            started: r.get(12)?,
            file: PathBuf::from(r.get::<_, String>(13)?),
        }))
    })?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for s in rows {
        let Some(s) = s? else { continue };
        if plain_id(&s.sid) && seen.insert((s.agent.name(), s.sid.clone())) {
            out.push(s);
        }
    }
    Ok(out)
}

/// Ids come from the agents' files and are passed to their CLIs, so one that could pass for an
/// option isn't resumable.
fn plain_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        // Ignore NFD combining marks inside words so e.g. `re\u{0301}sume\u{0301}` stays one token,
        // matching FTS5's `unicode61 remove_diacritics 2`.
        if text::is_combining(c) {
            continue;
        }
        if c.is_alphanumeric() {
            cur.extend(c.to_lowercase());
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub fn query(conn: &Connection, text: &str) -> Result<Query> {
    let mut exists = conn.prepare_cached("SELECT 1 FROM fts WHERE fts MATCH ?1 LIMIT 1")?;
    let mut q = Query::default();
    let mut all_tokens = Vec::new();
    for word in words(text) {
        let forms = forms(&word);
        for (i, form) in forms.iter().enumerate() {
            let tokens = tokens(form);
            if tokens.is_empty() {
                continue;
            }
            let term = format!("\"{}\"*", tokens.join(" "));
            if i + 1 == forms.len() || exists.exists([&term])? {
                q.terms.push(term);
                all_tokens.extend(tokens);
                break;
            }
        }
    }
    q.folded = text::Folded::new(&all_tokens);
    q.unmatched = !text.trim().is_empty() && q.terms.is_empty();
    Ok(q)
}

fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    for c in text.chars() {
        if c == '"' || c.is_whitespace() && !quoted {
            quoted ^= c == '"';
            if !word.trim().is_empty() {
                out.push(std::mem::take(&mut word));
            }
            word.clear();
        } else {
            word.push(c);
        }
    }
    if !word.trim().is_empty() {
        out.push(word);
    }
    out
}

fn forms(word: &str) -> Vec<String> {
    let url = match word.split_once("://") {
        Some((_, rest)) => rest,
        None => {
            let host = word.split(['/', '?', '#']).next().unwrap_or("");
            if host.len() == word.len() || !host.contains('.') || host.starts_with('.') {
                return vec![word.to_owned()];
            }
            word
        }
    };
    let base = url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let mut parts: Vec<&str> = base.split('/').collect();
    let mut out = vec![parts.join("/")];
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    while parts.len() > 3 && !parts.last().is_some_and(|p| numeric(p)) {
        parts.pop();
        out.push(parts.join("/"));
    }
    out
}

/// Words in more messages than this only filter: scoring them is slow and says little.
const SCORED_ROWS: usize = 3000;

#[derive(Default)]
struct Acc {
    matched: usize,
    current: f64,
    total: f64,
    top: Vec<(f64, i64)>,
}

impl Acc {
    fn offer(&mut self, score: f64, row: i64) {
        if let Some(existing) = self.top.iter_mut().find(|(_, r)| *r == row) {
            existing.0 += score;
            return;
        }
        // Don't pad top matches with unscored common-word rows when a scored match exists.
        if score == 0.0 && self.top.iter().any(|&(s, _)| s > 0.0) {
            return;
        }
        if self.top.len() < MATCHES {
            self.top.push((score, row));
        } else if let Some(worst) = self.top.iter_mut().min_by(|a, b| a.0.total_cmp(&b.0))
            && score > worst.0
        {
            *worst = (score, row);
        }
    }

    fn record(&mut self, word: usize, score: f64, role: Option<Role>, rowid: i64) {
        if self.matched == word {
            self.matched = word + 1;
            self.current = score;
        } else {
            self.current = self.current.max(score);
        }
        if role.is_some() {
            self.offer(score, rowid);
        }
    }
}

pub fn search(
    conn: &Connection,
    sessions: &[Session],
    query: &Query,
    here: &Path,
    now: i64,
) -> Result<Vec<Hit>> {
    if query.unmatched {
        return Ok(Vec::new());
    }
    let base = BasePath::new(here);
    let near = |s: &Session| base.contains(&s.cwd);
    let terms = &query.terms;
    if terms.is_empty() {
        let mut near_hits = Vec::new();
        let mut far_hits = Vec::with_capacity(sessions.len());
        for (idx, s) in sessions.iter().enumerate() {
            let hit = Hit {
                idx,
                rows: Vec::new(),
            };
            if near(s) {
                near_hits.push(hit);
            } else {
                far_hits.push(hit);
            }
        }
        near_hits.extend(far_hits);
        return Ok(near_hits);
    }

    let postings = collect_postings(conn, terms)?;
    if postings.is_empty() {
        return Ok(Vec::new());
    }

    let pos: HashMap<i64, usize> = sessions
        .iter()
        .enumerate()
        .map(|(i, s)| (s.id, i))
        .collect();
    let mut acc: HashMap<usize, Acc> = HashMap::new();
    for (word, (term_idx, rows)) in postings.into_iter().enumerate() {
        apply_term(conn, &terms[term_idx], word, rows, &pos, &mut acc)?;
        acc.retain(|_, a| a.matched == word + 1);
        if acc.is_empty() {
            return Ok(Vec::new());
        }
        for a in acc.values_mut() {
            a.total += a.current;
        }
    }

    Ok(rank_hits(sessions, acc, &base, now))
}

/// Fetches each term's posting list and orders rarest-first; returns empty if any term has no hits.
fn collect_postings(conn: &Connection, terms: &[String]) -> Result<Vec<(usize, Vec<i64>)>> {
    let mut matching = conn.prepare_cached("SELECT rowid FROM fts WHERE fts MATCH ?1")?;
    let mut postings = Vec::with_capacity(terms.len());
    for (i, term) in terms.iter().enumerate() {
        let rows = matching
            .query_map([term], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        postings.push((i, rows));
    }
    postings.sort_by_key(|(_, rows)| rows.len());
    Ok(postings)
}

fn apply_term(
    conn: &Connection,
    term: &str,
    word: usize,
    rows: Vec<i64>,
    pos: &HashMap<i64, usize>,
    acc: &mut HashMap<usize, Acc>,
) -> Result<()> {
    // FTS5 yields rows in ascending rowid order, so a session's rows arrive back-to-back.
    let mut last_sess: Option<(i64, Option<usize>, usize)> = None;
    let mut apply = |rowid: i64, rank: f64| {
        let sess = row_session(rowid);
        let role = row_role(rowid);
        let idx = match &mut last_sess {
            Some((s, idx, unscored_msgs)) if *s == sess => {
                let Some(idx) = *idx else {
                    return;
                };
                if rank == 0.0 {
                    if *unscored_msgs >= MATCHES {
                        return;
                    }
                    if role.is_some() {
                        *unscored_msgs += 1;
                    }
                }
                idx
            }
            _ => {
                let idx = pos
                    .get(&sess)
                    .copied()
                    .filter(|idx| word == 0 || acc.contains_key(idx));
                let count = usize::from(rank == 0.0 && role.is_some());
                last_sess = Some((sess, idx, count));
                let Some(idx) = idx else {
                    return;
                };
                idx
            }
        };
        let score = rank * weight(role);
        let a = if word == 0 {
            acc.entry(idx).or_default()
        } else {
            let Some(a) = acc.get_mut(&idx) else {
                return;
            };
            a
        };
        a.record(word, score, role, rowid);
    };
    if rows.len() > SCORED_ROWS {
        for rowid in rows {
            apply(rowid, 0.0);
        }
    } else {
        drop(rows);
        let mut ranked =
            conn.prepare_cached("SELECT rowid, bm25(fts) FROM fts WHERE fts MATCH ?1")?;
        for row in ranked.query_map([term], |r| Ok((r.get::<_, i64>(0)?, -r.get::<_, f64>(1)?)))? {
            let (rowid, rank) = row?;
            apply(rowid, rank);
        }
    }
    Ok(())
}

fn rank_hits(
    sessions: &[Session],
    acc: HashMap<usize, Acc>,
    base: &BasePath,
    now: i64,
) -> Vec<Hit> {
    let top = acc
        .values()
        .map(|a| a.total)
        .fold(f64::MIN_POSITIVE, f64::max);
    let longest = acc
        .keys()
        .map(|&idx| sessions[idx].messages.max(0))
        .max()
        .unwrap_or(0);
    let size =
        |s: &Session| ((1 + s.messages.max(0)) as f64).ln() / ((1 + longest) as f64).ln().max(1.0);
    let mut scored: Vec<(f64, Hit)> = acc
        .into_iter()
        .map(|(idx, mut a)| {
            let s = &sessions[idx];
            let days = now.saturating_sub(s.updated).max(0) as f64 / 86_400.0;
            let score = a.total / top
                + 0.3 * (-days / 30.0).exp()
                + 0.1 * size(s)
                + if base.contains(&s.cwd) { 0.2 } else { 0.0 };
            a.top
                .sort_by(|x, y| y.0.total_cmp(&x.0).then(x.1.cmp(&y.1)));
            let rows = a.top.into_iter().map(|(_, row)| row).collect();
            (score, Hit { idx, rows })
        })
        .collect();
    scored.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then(
                sessions[a.1.idx]
                    .updated
                    .cmp(&sessions[b.1.idx].updated)
                    .reverse(),
            )
            .then(a.1.idx.cmp(&b.1.idx))
    });
    scored.into_iter().map(|(_, h)| h).collect()
}

fn weight(role: Option<Role>) -> f64 {
    match role {
        None => 3.0,
        Some(Role::User) => 1.5,
        Some(Role::Assistant) => 1.0,
    }
}

pub fn snippet(conn: &Connection, query: &Query, row: i64) -> Result<Option<Excerpt>> {
    let text = text(conn, row)?;
    Ok(text.map(|text| Excerpt::new(row, excerpt(&text, &query.folded, 300))))
}

fn text(conn: &Connection, row: i64) -> Result<Option<String>> {
    Ok(conn
        // By rowid alone: adding MATCH here makes FTS5 walk every occurrence of a common word.
        .prepare_cached("SELECT text FROM fts WHERE rowid = ?1")?
        .query_row([row], |r| r.get(0))
        .optional()?)
}

fn excerpt(text: &str, tokens: &text::Folded, len: usize) -> String {
    let at = text::first_match_byte(text, tokens).unwrap_or(0);
    let back = (len / 3).min(40);
    let mut start = if back == 0 {
        at
    } else {
        text[..at]
            .char_indices()
            .rev()
            .nth(back - 1)
            .map_or(0, |(i, _)| i)
    };
    if start > 0 {
        start = text[start..at]
            .char_indices()
            .find(|&(_, c)| c.is_whitespace())
            .map_or(at, |(i, c)| start + i + c.len_utf8());
    }
    let end = text[start..]
        .char_indices()
        .nth(len)
        .map_or(text.len(), |(i, _)| start + i);
    let mut out = String::with_capacity((end - start) + 6);
    if start > 0 {
        out.push('…');
    }
    out.push_str(&text[start..end]);
    if end < text.len() {
        out.push('…');
    }
    out
}

pub fn preview(
    conn: &Connection,
    query: &Query,
    session: i64,
    matches: &[i64],
) -> Result<Vec<Excerpt>> {
    let (meta, last) = session_rows(session);
    let range = (meta + 1, last);
    let mut out = BTreeMap::new();
    for sql in [
        "SELECT rowid, text FROM fts WHERE rowid BETWEEN ?1 AND ?2 ORDER BY rowid LIMIT 2",
        "SELECT rowid, text FROM fts WHERE rowid BETWEEN ?1 AND ?2 ORDER BY rowid DESC LIMIT 6",
    ] {
        let mut stmt = conn.prepare_cached(sql)?;
        for row in stmt.query_map(range, |r| Ok((r.get(0)?, r.get(1)?)))? {
            let (row, text) = row?;
            out.insert(row, Excerpt::new(row, text));
        }
    }
    let mut around =
        conn.prepare_cached("SELECT rowid, text FROM fts WHERE rowid BETWEEN ?1 AND ?2")?;
    for &row in matches {
        let (from, to) = neighbor_rows(row, 1);
        for neighbour in around.query_map([from, to], |r| Ok((r.get(0)?, r.get(1)?)))? {
            let (n, text): (i64, String) = neighbour?;
            if n == row {
                out.insert(n, Excerpt::new(n, excerpt(&text, &query.folded, 1200)));
            } else {
                // Keep any centered excerpt already placed for an adjacent matching message.
                out.entry(n).or_insert_with(|| Excerpt::new(n, text));
            }
        }
    }
    Ok(out.into_values().collect())
}

/// Every prompt and reply of a chat, in order.
pub fn transcript(conn: &Connection, session: i64) -> Result<Vec<Excerpt>> {
    let (meta, last) = session_rows(session);
    let mut stmt = conn.prepare_cached(
        "SELECT rowid, text FROM fts WHERE rowid BETWEEN ?1 AND ?2 ORDER BY rowid",
    )?;
    let rows = stmt.query_map([meta + 1, last], |r| Ok(Excerpt::new(r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(crate) struct BasePath {
    #[cfg(any(target_os = "macos", windows))]
    parts: Vec<std::ffi::OsString>,
    #[cfg(not(any(target_os = "macos", windows)))]
    path: PathBuf,
}

impl BasePath {
    pub(crate) fn new(base: &Path) -> Self {
        #[cfg(any(target_os = "macos", windows))]
        {
            BasePath {
                parts: base
                    .components()
                    .map(|c| c.as_os_str().to_os_string())
                    .collect(),
            }
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            BasePath {
                path: base.to_path_buf(),
            }
        }
    }

    pub(crate) fn contains(&self, path: &str) -> bool {
        #[cfg(any(target_os = "macos", windows))]
        {
            if self.parts.is_empty() {
                return false;
            }
            let mut a = Path::new(path).components();
            for b in &self.parts {
                let Some(c) = a.next() else {
                    return false;
                };
                let c = c.as_os_str();
                if c.eq_ignore_ascii_case(b) {
                    continue;
                }
                if c.is_ascii() && b.is_ascii() {
                    return false;
                }
                if c.to_string_lossy().to_lowercase() != b.to_string_lossy().to_lowercase() {
                    return false;
                }
            }
            true
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            !self.path.as_os_str().is_empty() && Path::new(path).starts_with(&self.path)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpts_start_near_the_match() {
        let fold = |s: &str| text::Folded::new(&[s.into()]);
        let text = format!(
            "{} the needle is here and more follows",
            "filler words ".repeat(20)
        );
        let e = excerpt(&text, &fold("needle"), 30);
        assert!(
            e.starts_with('…') && e.contains("needle") && e.ends_with('…'),
            "{e}"
        );
        assert!(e.find("needle").unwrap() < 45, "{e}");
        assert_eq!(
            excerpt("Needle first", &fold("needle"), 100),
            "Needle first"
        );
        assert_eq!(excerpt("no match here", &fold("zzz"), 5), "no ma…");

        let accented = format!("{} café au lait", "filler words ".repeat(20));
        let e = excerpt(&accented, &fold("cafe"), 30);
        assert!(e.contains("café"), "{e}");
    }

    #[test]
    fn acc_accumulates_duplicate_rows_and_prefers_scored_matches() {
        let mut acc = Acc::default();
        acc.offer(0.0, 1);
        acc.offer(0.0, 2);
        acc.offer(0.0, 3);
        acc.offer(10.0, 1);
        acc.offer(5.0, 4);
        assert!(acc.top.iter().any(|&(s, r)| r == 1 && s == 10.0));
        assert!(acc.top.iter().any(|&(s, r)| r == 4 && s == 5.0));

        let mut acc = Acc::default();
        acc.offer(8.0, 10);
        acc.offer(0.0, 20);
        assert_eq!(acc.top, [(8.0, 10)]);
    }

    #[test]
    fn ids() {
        assert!(plain_id("0f1e2d3c-4b5a-4968-8778-a6b5c4d3e2f1"));
        assert!(plain_id("ses_3f2aB"));
        assert!(!plain_id(""));
        assert!(!plain_id("--yolo"));
        assert!(!plain_id("a b"));
        assert!(!plain_id("a;b"));
    }

    #[test]
    fn query_words() {
        assert_eq!(words("stripe  Webhook"), ["stripe", "Webhook"]);
        assert_eq!(
            words(r#"fix "retry path" now"#),
            ["fix", "retry path", "now"]
        );
        assert_eq!(words(r#""unfinished quote"#), ["unfinished quote"]);
        assert_eq!(words(r#"" ""#), Vec::<String>::new());
    }

    #[test]
    fn url_forms() {
        assert_eq!(forms("pull/501"), ["pull/501"]);
        assert_eq!(forms("src/main.rs"), ["src/main.rs"]);
        assert_eq!(forms("main.rs"), ["main.rs"]);
        assert_eq!(
            forms("https://github.com/acme/shop/pull/501/files?w=1#diff-9"),
            [
                "github.com/acme/shop/pull/501/files",
                "github.com/acme/shop/pull/501"
            ]
        );
        assert_eq!(
            forms("https://github.com/acme/shop/pull/999"),
            ["github.com/acme/shop/pull/999"]
        );
        assert_eq!(
            forms("https://github.com/acme/shop/blob/main/src/x.rs#L10"),
            [
                "github.com/acme/shop/blob/main/src/x.rs",
                "github.com/acme/shop/blob/main/src",
                "github.com/acme/shop/blob/main",
                "github.com/acme/shop/blob",
                "github.com/acme/shop",
            ]
        );
        assert_eq!(forms("github.com/acme/shop/"), ["github.com/acme/shop"]);
        assert_eq!(forms("http://localhost:3000/api"), ["localhost:3000/api"]);
    }

    #[test]
    fn nfd_tokens_stay_joined() {
        assert_eq!(tokens("re\u{0301}sume\u{0301} café"), ["resume", "café"]);
        assert_eq!(tokens("cafe\u{0301}s"), ["cafes"]);
    }

    #[test]
    fn base_path_matching() {
        let base = BasePath::new(Path::new("/Users/a/Shop"));
        assert!(base.contains("/Users/a/Shop"));
        assert!(base.contains("/Users/a/Shop/api"));
        assert!(!base.contains("/Users/a/Shop2"));
        assert!(!base.contains("/Users/a"));
        assert!(!BasePath::new(Path::new("")).contains("/Users/a/Shop"));
        if cfg!(any(target_os = "macos", windows)) {
            assert!(base.contains("/users/a/shop/web"));
        }
    }

    #[test]
    fn common_word_above_scored_rows_filters_and_ranks() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::index::open(&dir.path().join("index.db")).unwrap();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        for sid in 1..=2i64 {
            conn.execute(
                "INSERT INTO sessions(id, file, chat, agent, sid, cwd, title, n_user, n_messages, updated)
                 VALUES (?1, ?2, '', 'claude', ?3, '/a', ?4, 1, 1600, ?5)",
                rusqlite::params![
                    sid,
                    format!("/f{sid}"),
                    format!("s{sid}"),
                    format!("Chat {sid}"),
                    1000 + sid
                ],
            )
            .unwrap();
            for m in 1..=1600u32 {
                let rowid = (sid << 24) | ((m as i64) << 2) | 1;
                let text = if sid == 1 && m == 1500 {
                    "commonword rareneedle"
                } else {
                    "commonword filler"
                };
                conn.execute(
                    "INSERT INTO fts(rowid, text) VALUES (?1, ?2)",
                    rusqlite::params![rowid, text],
                )
                .unwrap();
            }
        }
        conn.execute_batch("COMMIT").unwrap();

        let sessions = load(&conn).unwrap();
        let broad = query(&conn, "commonword").unwrap();
        let hits = search(&conn, &sessions, &broad, Path::new("/"), 2000).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.rows.len() == MATCHES));

        let mixed = query(&conn, "commonword rareneedle").unwrap();
        let hits = search(&conn, &sessions, &mixed, Path::new("/"), 2000).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(sessions[hits[0].idx].sid, "s1");
    }
}
