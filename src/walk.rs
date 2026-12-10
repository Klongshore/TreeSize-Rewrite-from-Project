//! Fallback scanner: parallel directory walk. Used for non-NTFS drives or when
//! the app is not running as administrator. On Windows the size and timestamp
//! come back with each directory listing, so no per-file calls are made.

use crate::model::Tree;
use rayon::prelude::*;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

struct DirOut {
    name: Box<str>,
    mtime: u64,
    files: Vec<(Box<str>, u64, u64)>, // name, size, mtime
    dirs: Vec<DirOut>,
}

fn to_filetime(t: std::io::Result<std::time::SystemTime>) -> u64 {
    match t.ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()) {
        Some(d) => d.as_secs() * 10_000_000 + d.subsec_nanos() as u64 / 100 + 116_444_736_000_000_000,
        None => 0,
    }
}

fn walk_dir(path: &Path, name: Box<str>, mtime: u64, progress: &AtomicU64) -> DirOut {
    let mut out = DirOut { name, mtime, files: Vec::new(), dirs: Vec::new() };
    let mut subdirs = Vec::new();
    if let Ok(rd) = std::fs::read_dir(path) {
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            // Never follow symlinks or junctions: their contents are counted where they really live.
            if ft.is_symlink() {
                continue;
            }
            let name: Box<str> = e.file_name().to_string_lossy().into();
            let md = e.metadata();
            let mtime = md.as_ref().map(|m| to_filetime(m.modified())).unwrap_or(0);
            if ft.is_dir() {
                subdirs.push((e.path(), name, mtime));
            } else {
                let size = md.map(|m| m.len()).unwrap_or(0);
                out.files.push((name, size, mtime));
            }
        }
    }
    progress.fetch_add(out.files.len() as u64 + 1, Ordering::Relaxed);
    out.dirs = subdirs
        .into_par_iter()
        .map(|(p, n, m)| walk_dir(&p, n, m, progress))
        .collect();
    out
}

fn add(t: &mut Tree, parent: u32, d: DirOut, cluster: u64) {
    let id = t.add(parent, d.name, true, 0, 0, d.mtime);
    for (n, s, m) in d.files {
        t.add(id, n, false, s, s.div_ceil(cluster) * cluster, m);
    }
    for sub in d.dirs {
        add(t, id, sub, cluster);
    }
}

pub fn scan(root: &Path, root_name: &str, cluster: u64, progress: &AtomicU64) -> Tree {
    let top = walk_dir(root, "".into(), 0, progress);
    let mut t = Tree::new_root(root_name);
    for (n, s, m) in top.files {
        t.add(0, n, false, s, s.div_ceil(cluster) * cluster, m);
    }
    for sub in top.dirs {
        add(&mut t, 0, sub, cluster);
    }
    t.finish();
    t
}
