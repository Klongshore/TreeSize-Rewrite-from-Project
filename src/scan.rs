//! Chooses the fastest way to scan a drive and keeps the incremental cache up to date.

use crate::model::Tree;
use crate::ntfs::{Mft, Rec, Volume};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Progress {
    pub phase: Mutex<String>,
    pub done: AtomicU64,
    pub total: AtomicU64,
}

impl Progress {
    pub fn set_phase(&self, s: &str, total: u64) {
        *self.phase.lock().unwrap() = s.to_string();
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }
}

pub struct ScanResult {
    pub tree: Tree,
    pub method: String,
    pub elapsed: Duration,
    /// Background thread writing the cache; join it before exiting if you care.
    pub cache_writer: Option<std::thread::JoinHandle<()>>,
}

/// Full MFT read of any NTFS volume source (raw volume or image file).
pub fn read_mft_full(vol: &mut dyn Volume, mft: &Mft, prog: &Progress) -> std::io::Result<Vec<Rec>> {
    prog.set_phase("Reading the Master File Table", mft.total_records);
    mft.read_all(vol, &prog.done)
}

/// Scan an NTFS image file (used for testing on any OS).
pub fn scan_image(path: &str, prog: &Progress) -> Result<ScanResult, String> {
    let t0 = Instant::now();
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mft = Mft::open(&mut f).map_err(|e| e.to_string())?;
    let recs = read_mft_full(&mut f, &mft, prog).map_err(|e| e.to_string())?;
    let tree = Tree::from_records(&recs, "\\");
    Ok(ScanResult { tree, method: "MFT (image)".into(), elapsed: t0.elapsed(), cache_writer: None })
}

#[cfg(windows)]
pub fn scan_drive(letter: char, force_full: bool, prog: &Progress) -> Result<ScanResult, String> {
    use crate::win;
    let t0 = Instant::now();
    let info = win::drive_info(letter).ok_or_else(|| format!("Drive {letter}: is not ready"))?;
    let root_name = format!("{letter}:\\");

    let walk = |reason: &str| -> Result<ScanResult, String> {
        prog.set_phase("Walking folders", 0);
        let tree = crate::walk::scan(std::path::Path::new(&root_name), &root_name, info.cluster, &prog.done);
        Ok(ScanResult { tree, method: format!("Folder walk ({reason})"), elapsed: t0.elapsed(), cache_writer: None })
    };

    if !info.fs.eq_ignore_ascii_case("NTFS") {
        return walk(&format!("{} drive, MFT needs NTFS", info.fs));
    }
    let mut vol = match win::RawVolume::open(letter) {
        Ok(v) => v,
        Err(e) if e.raw_os_error() == Some(5) => return walk("not running as administrator"),
        Err(e) => return walk(&format!("could not open volume: {e}")),
    };
    let mft = match Mft::open(&mut vol) {
        Ok(m) => m,
        Err(e) => return walk(&format!("could not read MFT: {e}")),
    };
    let journal = vol.query_journal().ok().flatten();

    let mut method = String::new();
    let mut recs: Option<Vec<Rec>> = None;

    if let (false, Some(j)) = (force_full, journal) {
        prog.set_phase("Loading cache", 0);
        if let Some(cache) = crate::cache::load(info.serial) {
            if cache.journal_id != j.id {
                method = "MFT full read (change journal was recreated)".into();
            } else if cache.next_usn < j.first_usn {
                method = "MFT full read (too many changes since last scan)".into();
            } else if cache.next_usn <= j.next_usn {
                prog.set_phase("Reading change journal", 0);
                let mut changed = std::collections::BTreeSet::new();
                let r = vol.read_journal(j.id, cache.next_usn, j.next_usn, |rn, _| {
                    changed.insert(rn);
                });
                let mut c = cache.recs;
                if r.is_ok() && changed.len() < (c.len() / 4).max(50_000) {
                    prog.set_phase("Updating changed files", changed.len() as u64);
                    if (mft.total_records as usize) > c.len() {
                        c.resize(mft.total_records as usize, Rec::default());
                    }
                    let mut ok = true;
                    for &rn in &changed {
                        let rn_us = rn as usize;
                        if rn_us >= c.len() {
                            c.resize(rn_us + 1, Rec::default());
                        }
                        match mft.read_file(&mut vol, rn) {
                            Ok(Some(r)) => c[rn_us] = r,
                            Ok(None) => c[rn_us] = Rec::default(),
                            Err(_) => {
                                ok = false;
                                break;
                            }
                        }
                        prog.done.fetch_add(1, Ordering::Relaxed);
                    }
                    if ok {
                        method = format!("Incremental: {} changed entries from change journal", changed.len());
                        recs = Some(c);
                    } else {
                        method = "MFT full read (incremental update failed)".into();
                    }
                } else {
                    method = "MFT full read (change journal could not be used)".into();
                }
            }
        } else {
            method = "MFT full read (no cache yet)".into();
        }
    }
    let recs = match recs {
        Some(r) => r,
        None => {
            if method.is_empty() {
                method = if journal.is_none() {
                    "MFT full read (no change journal on this drive)".into()
                } else {
                    "MFT full read".into()
                };
            }
            read_mft_full(&mut vol, &mft, prog).map_err(|e| format!("Reading MFT failed: {e}"))?
        }
    };

    prog.set_phase("Building tree", 0);
    let tree = Tree::from_records(&recs, &root_name);
    let elapsed = t0.elapsed();

    let cache_writer = journal.map(|j| {
        let serial = info.serial;
        std::thread::spawn(move || {
            let _ = crate::cache::save(&crate::cache::Cache { serial, journal_id: j.id, next_usn: j.next_usn, recs });
        })
    });
    Ok(ScanResult { tree, method, elapsed, cache_writer })
}

/// Non-Windows builds can only walk a folder (useful for development).
#[cfg(not(windows))]
pub fn scan_path(path: &str, prog: &Progress) -> Result<ScanResult, String> {
    let t0 = Instant::now();
    prog.set_phase("Walking folders", 0);
    let tree = crate::walk::scan(std::path::Path::new(path), path, 4096, &prog.done);
    Ok(ScanResult { tree, method: "Folder walk".into(), elapsed: t0.elapsed(), cache_writer: None })
}
