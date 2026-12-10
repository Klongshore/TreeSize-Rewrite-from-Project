//! In-memory tree used by the UI. Built from either MFT records or a directory walk.

use crate::ntfs::{Rec, ROOT_RECORD};

pub const NONE: u32 = u32::MAX;

#[derive(Clone, Debug)]
pub struct Node {
    pub name: Box<str>,
    pub parent: u32,
    pub size: u64,  // logical size, includes everything below for folders
    pub alloc: u64, // size on disk
    pub mtime: u64, // FILETIME; for folders the newest thing inside
    pub files: u64, // number of files below (1 for a file)
    pub is_dir: bool,
    pub children: Vec<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey {
    Size,
    Alloc,
    Name,
    Files,
    Modified,
}

pub struct Tree {
    pub nodes: Vec<Node>,
    pub root: u32,
}

impl Tree {
    pub fn new_root(name: &str) -> Tree {
        Tree {
            nodes: vec![Node {
                name: name.into(),
                parent: NONE,
                size: 0,
                alloc: 0,
                mtime: 0,
                files: 0,
                is_dir: true,
                children: Vec::new(),
            }],
            root: 0,
        }
    }

    pub fn add(&mut self, parent: u32, name: Box<str>, is_dir: bool, size: u64, alloc: u64, mtime: u64) -> u32 {
        let id = self.nodes.len() as u32;
        self.nodes.push(Node {
            name,
            parent,
            size,
            alloc,
            mtime,
            files: if is_dir { 0 } else { 1 },
            is_dir,
            children: Vec::new(),
        });
        self.nodes[parent as usize].children.push(id);
        id
    }

    /// Build from MFT records (indexed by record number).
    pub fn from_records(recs: &[Rec], root_name: &str) -> Tree {
        let mut t = Tree::new_root(root_name);
        let mut map = vec![NONE; recs.len()];
        if (ROOT_RECORD as usize) < recs.len() {
            map[ROOT_RECORD as usize] = 0;
        }
        // Create nodes first, then link them, so order in the MFT does not matter.
        for (i, r) in recs.iter().enumerate() {
            if !r.in_use || r.name.is_empty() || i as u64 == ROOT_RECORD {
                continue;
            }
            map[i] = t.nodes.len() as u32;
            t.nodes.push(Node {
                name: r.name.clone(),
                parent: NONE,
                size: if r.is_dir { 0 } else { r.size },
                alloc: if r.is_dir { 0 } else { r.alloc },
                mtime: r.mtime,
                files: if r.is_dir { 0 } else { 1 },
                is_dir: r.is_dir,
                children: Vec::new(),
            });
        }
        let mut orphans = NONE;
        for (i, r) in recs.iter().enumerate() {
            let me = map[i];
            if me == NONE || me == 0 {
                continue;
            }
            let p = r.parent as usize;
            let mut parent = if p < map.len() { map[p] } else { NONE };
            // Guard against cycles and parents that are files.
            if parent == me || (parent != NONE && !t.nodes[parent as usize].is_dir) {
                parent = NONE;
            }
            if parent == NONE {
                if orphans == NONE {
                    orphans = t.nodes.len() as u32;
                    t.nodes.push(Node {
                        name: "<files with no parent folder>".into(),
                        parent: 0,
                        size: 0,
                        alloc: 0,
                        mtime: 0,
                        files: 0,
                        is_dir: true,
                        children: Vec::new(),
                    });
                    t.nodes[0].children.push(orphans);
                }
                parent = orphans;
            }
            t.nodes[me as usize].parent = parent;
            t.nodes[parent as usize].children.push(me);
        }
        t.finish();
        t
    }

    /// Compute folder totals. Must be called once after building.
    pub fn finish(&mut self) {
        // Iterative post-order traversal (trees can be very deep).
        let mut order = Vec::with_capacity(self.nodes.len());
        let mut stack = vec![self.root];
        let mut visited = vec![false; self.nodes.len()];
        while let Some(n) = stack.pop() {
            if visited[n as usize] {
                continue;
            }
            visited[n as usize] = true;
            order.push(n);
            stack.extend_from_slice(&self.nodes[n as usize].children);
        }
        for &n in order.iter().rev() {
            let n = n as usize;
            if !self.nodes[n].is_dir {
                continue;
            }
            let (mut s, mut a, mut f, mut m) = (0u64, 0u64, 0u64, self.nodes[n].mtime);
            for &c in &self.nodes[n].children {
                let c = &self.nodes[c as usize];
                s += c.size;
                a += c.alloc;
                f += c.files;
                m = m.max(c.mtime);
            }
            let node = &mut self.nodes[n];
            node.size = s;
            node.alloc = a;
            node.files = f;
            node.mtime = m;
        }
        self.sort(SortKey::Size, true, true);
    }

    /// Sort every folder's children. With `dirs_first`, folders come before files.
    pub fn sort(&mut self, key: SortKey, descending: bool, dirs_first: bool) {
        let all: Vec<u32> = (0..self.nodes.len() as u32).collect();
        self.sort_some(&all, key, descending, dirs_first);
    }

    /// Sort the children of just the given folders.
    pub fn sort_some(&mut self, which: &[u32], key: SortKey, descending: bool, dirs_first: bool) {
        use rayon::prelude::*;
        let nodes = &self.nodes;
        let mut lists: Vec<(u32, Vec<u32>)> = which
            .iter()
            .filter(|&&i| nodes[i as usize].children.len() > 1)
            .map(|&i| (i, nodes[i as usize].children.clone()))
            .collect();
        lists.par_iter_mut().for_each(|(_, ch)| {
            ch.sort_by(|&a, &b| {
                let (na, nb) = (&nodes[a as usize], &nodes[b as usize]);
                if dirs_first && na.is_dir != nb.is_dir {
                    return nb.is_dir.cmp(&na.is_dir);
                }
                let ord = match key {
                    SortKey::Size => na.size.cmp(&nb.size),
                    SortKey::Alloc => na.alloc.cmp(&nb.alloc),
                    SortKey::Files => na.files.cmp(&nb.files),
                    SortKey::Modified => na.mtime.cmp(&nb.mtime),
                    SortKey::Name => na.name.to_lowercase().cmp(&nb.name.to_lowercase()),
                };
                if descending { ord.reverse() } else { ord }
            });
        });
        for (i, ch) in lists {
            self.nodes[i as usize].children = ch;
        }
    }

    pub fn ancestors(&self, n: u32) -> Vec<u32> {
        let mut v = Vec::new();
        let mut p = self.nodes[n as usize].parent;
        while p != NONE {
            v.push(p);
            p = self.nodes[p as usize].parent;
        }
        v
    }

    fn adjust_ancestors(&mut self, n: u32, size: i128, alloc: i128, files: i128) {
        for a in self.ancestors(n) {
            let node = &mut self.nodes[a as usize];
            node.size = (node.size as i128 + size).max(0) as u64;
            node.alloc = (node.alloc as i128 + alloc).max(0) as u64;
            node.files = (node.files as i128 + files).max(0) as u64;
        }
    }

    /// Take a file or folder out of the tree (after it was deleted) and fix the totals above it.
    pub fn remove(&mut self, n: u32) {
        let (s, a, f, p) = {
            let node = &self.nodes[n as usize];
            (node.size, node.alloc, node.files, node.parent)
        };
        if p == NONE {
            return;
        }
        self.adjust_ancestors(n, -(s as i128), -(a as i128), -(f as i128));
        self.nodes[p as usize].children.retain(|&c| c != n);
        self.nodes[n as usize].parent = NONE;
    }

    /// Replace the contents of folder `n` with a freshly scanned tree of that folder.
    /// The old nodes stay in the arena but are no longer reachable.
    pub fn graft(&mut self, n: u32, sub: Tree) {
        let (os, oa, of) = {
            let node = &self.nodes[n as usize];
            (node.size, node.alloc, node.files)
        };
        let base = self.nodes.len() as u32;
        // sub's root maps to `n`; every other node i maps to base + i - 1
        let map = |i: u32| if i == sub.root { n } else { base + i - 1 };
        let sroot = &sub.nodes[sub.root as usize];
        let (ns, na, nf, nm) = (sroot.size, sroot.alloc, sroot.files, sroot.mtime);
        let root_children: Vec<u32> = sroot.children.iter().map(|&c| map(c)).collect();
        for (i, node) in sub.nodes.into_iter().enumerate() {
            if i as u32 == sub.root {
                continue;
            }
            let mut node = node;
            node.parent = map(node.parent);
            for c in node.children.iter_mut() {
                *c = map(*c);
            }
            self.nodes.push(node);
        }
        let me = &mut self.nodes[n as usize];
        me.children = root_children;
        me.size = ns;
        me.alloc = na;
        me.files = nf;
        me.mtime = me.mtime.max(nm);
        self.adjust_ancestors(n, ns as i128 - os as i128, na as i128 - oa as i128, nf as i128 - of as i128);
    }

    pub fn path(&self, mut n: u32) -> String {
        let mut parts = Vec::new();
        while n != NONE {
            parts.push(&*self.nodes[n as usize].name);
            n = self.nodes[n as usize].parent;
        }
        parts.reverse();
        let mut s = String::new();
        for (i, p) in parts.iter().enumerate() {
            if i > 0 && !s.ends_with('\\') {
                s.push('\\');
            }
            s.push_str(p);
        }
        s
    }

    /// The largest `n` files anywhere on the drive.
    pub fn largest_files(&self, n: usize) -> Vec<u32> {
        let mut v: Vec<u32> = Vec::new();
        let mut stack = vec![self.root];
        while let Some(x) = stack.pop() {
            let node = &self.nodes[x as usize];
            if node.is_dir {
                stack.extend_from_slice(&node.children);
            } else {
                v.push(x);
            }
        }
        let n = n.min(v.len());
        if n == 0 {
            return v;
        }
        v.select_nth_unstable_by(n - 1, |&a, &b| self.nodes[b as usize].size.cmp(&self.nodes[a as usize].size));
        v.truncate(n);
        v.sort_by(|&a, &b| self.nodes[b as usize].size.cmp(&self.nodes[a as usize].size));
        v
    }
}

pub fn fmt_size(b: u64) -> String {
    const U: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if b < 1024 {
        return format!("{b} B");
    }
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if v >= 100.0 {
        format!("{v:.0} {}", U[i])
    } else if v >= 10.0 {
        format!("{v:.1} {}", U[i])
    } else {
        format!("{v:.2} {}", U[i])
    }
}

/// Local time zone offset from UTC in seconds, set once at startup.
pub static TZ_OFFSET_SECS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// FILETIME -> "YYYY-MM-DD HH:MM" in local time.
pub fn fmt_filetime(ft: u64) -> String {
    if ft == 0 {
        return String::new();
    }
    let secs = (ft / 10_000_000) as i64 - 11_644_473_600
        + TZ_OFFSET_SECS.load(std::sync::atomic::Ordering::Relaxed);
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    // civil from days (Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", rem / 3600, rem % 3600 / 60)
}
