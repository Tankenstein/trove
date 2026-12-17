use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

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
                    && e.file_type().is_ok_and(|t| t.is_dir() || t.is_symlink())
            })
            .map(|e| e.path())
            .collect();
        dots.sort();
        roots.extend(dots);
    }
    let mut seen_roots = HashSet::new();
    roots.retain(|root| root.is_absolute() && seen_roots.insert(root.clone()));

    let mut seen = HashSet::new();
    let mut seen_files = HashSet::new();
    let mut out = Discovery::default();
    for root in &roots {
        for &agent in AGENTS {
            let stores = agent.stores(root);
            if stores.is_empty() {
                continue;
            }
            for (store, archived) in stores {
                if first_visit(&mut seen, agent, &store) {
                    agent.chats(&store, &mut |path| {
                        if let Some((key, item)) = found(path, agent, archived)
                            && seen_files.insert((agent.name(), key))
                        {
                            out.files.push(item);
                        }
                    });
                }
            }
            for file in agent.summary_files(root) {
                if first_visit(&mut seen, agent, &file) {
                    out.summary_files.push((agent, file));
                }
            }
        }
    }
    out
}

/// Whether `path` exists and `agent` hasn't seen it yet under another name: stores are often
/// shared between roots through symlinks.
fn first_visit(seen: &mut HashSet<(&str, PathBuf)>, agent: &dyn Agent, path: &Path) -> bool {
    match fs::canonicalize(path) {
        Ok(real) => seen.insert((agent.name(), real)),
        Err(_) => false,
    }
}

#[cfg(unix)]
type FileKey = (u64, u64);
#[cfg(not(unix))]
type FileKey = PathBuf;

fn found(path: PathBuf, agent: &'static dyn Agent, archived: bool) -> Option<(FileKey, Found)> {
    path.to_str()?;
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
    #[cfg(unix)]
    let (ino, key) = {
        use std::os::unix::fs::MetadataExt;
        let ino = meta.ino();
        (ino, (meta.dev(), ino))
    };
    #[cfg(not(unix))]
    let (ino, key) = (0, path.clone());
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
