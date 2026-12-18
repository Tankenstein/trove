use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use rayon::prelude::*;

use crate::agents::{AGENTS, Agent};
use crate::env::Env;

#[derive(Clone, Debug)]
pub struct Found {
    pub path: PathBuf,
    pub agent: &'static dyn Agent,
    pub archived: bool,
    pub size: u64,
    pub mtime_ns: i64,
    pub ino: u64,
}

#[derive(Default, Debug)]
pub struct Discovery {
    pub files: Vec<Found>,
    pub summary_files: Vec<(&'static dyn Agent, PathBuf)>,
}

pub fn discover(env: &Env) -> Discovery {
    let mut roots: Vec<PathBuf> = AGENTS.iter().flat_map(|a| a.roots(env)).collect();
    if let Ok(entries) = fs::read_dir(&env.home) {
        let mut dots: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| {
                e.file_name().as_encoded_bytes().starts_with(b".")
                    && e.file_type()
                        .is_ok_and(|t| t.is_dir() || (t.is_symlink() && e.path().is_dir()))
            })
            .map(|e| e.path())
            .collect();
        dots.sort();
        roots.extend(dots);
    }
    let mut seen_roots = HashSet::new();
    roots.retain(|root| root.is_absolute() && seen_roots.insert(root.clone()));

    let mut seen = HashSet::new();
    let mut stores = Vec::new();
    let mut summary_files = Vec::new();
    for root in &roots {
        for &agent in AGENTS {
            let agent_stores = agent.stores(root);
            if agent_stores.is_empty() {
                continue;
            }
            for store in agent_stores {
                if first_visit(&mut seen, agent, &store.path) {
                    stores.push((agent, store));
                }
            }
            for file in agent.summary_files(root) {
                if file.to_str().is_some() && first_visit(&mut seen, agent, &file) {
                    summary_files.push((agent, file));
                }
            }
        }
    }

    let candidates: Vec<_> = if stores.len() > 1 {
        let batches: Vec<Vec<_>> = stores
            .into_par_iter()
            .map(|(agent, store)| {
                let mut out = Vec::new();
                agent.chats(&store.path, &mut |path| {
                    out.push((agent, path, store.archived))
                });
                out
            })
            .collect();
        batches.into_iter().flatten().collect()
    } else {
        let mut out = Vec::new();
        for (agent, store) in stores {
            agent.chats(&store.path, &mut |path| {
                out.push((agent, path, store.archived))
            });
        }
        out
    };
    let items: Vec<_> = if candidates.len() >= 128 {
        candidates
            .into_par_iter()
            .filter_map(|(agent, path, archived)| found(path, agent, archived))
            .collect()
    } else {
        candidates
            .into_iter()
            .filter_map(|(agent, path, archived)| found(path, agent, archived))
            .collect()
    };
    let mut seen_files = HashSet::with_capacity(items.len());
    let mut files = Vec::with_capacity(items.len());
    for (key, item) in items {
        if seen_files.insert((item.agent.name(), key)) {
            files.push(item);
        }
    }
    Discovery {
        files,
        summary_files,
    }
}

/// Whether `path` exists and `agent` hasn't seen it yet under another name: stores are often
/// shared between roots through symlinks.
fn first_visit(seen: &mut HashSet<(&str, FileKey)>, agent: &dyn Agent, path: &Path) -> bool {
    file_key(path).is_some_and(|key| seen.insert((agent.name(), key)))
}

#[cfg(unix)]
type FileKey = (u64, u64);
#[cfg(not(unix))]
type FileKey = PathBuf;

#[cfg(unix)]
fn file_key(path: &Path) -> Option<FileKey> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_key(path: &Path) -> Option<FileKey> {
    fs::canonicalize(path).ok()
}

pub(crate) fn file_mtime_ino(meta: &fs::Metadata) -> (i64, u64) {
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(meta);
    #[cfg(not(unix))]
    let ino = 0;
    (mtime_ns, ino)
}

fn found(path: PathBuf, agent: &'static dyn Agent, archived: bool) -> Option<(FileKey, Found)> {
    path.to_str()?;
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let (mtime_ns, ino) = file_mtime_ino(&meta);
    #[cfg(unix)]
    let key = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), ino)
    };
    #[cfg(not(unix))]
    let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    Some((
        key,
        Found {
            path,
            agent,
            archived,
            size: meta.len(),
            mtime_ns,
            ino,
        },
    ))
}
