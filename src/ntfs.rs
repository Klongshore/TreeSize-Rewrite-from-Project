//! Raw NTFS Master File Table reader.
//!
//! This module is platform independent: it works on anything that implements
//! [`Volume`] (a raw volume handle on Windows, or an image file for tests).
//! Every file on an NTFS volume has a 1 KiB (sometimes 4 KiB) record in the
//! MFT that holds its name, parent directory, size and timestamps, so reading
//! the MFT sequentially gives us the whole tree without touching a single
//! directory or opening a single file.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;

/// Record number of the root directory on every NTFS volume.
pub const ROOT_RECORD: u64 = 5;
const REF_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// Something we can do sector-aligned reads from.
pub trait Volume: Send {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;

    /// Ask the file system for one MFT record (sees changes not yet written to disk).
    /// Returns None if this volume type cannot do that, Some(Ok(false)) if the record is free.
    /// The returned record has its fixups already applied.
    fn file_record(&mut self, _record_no: u64, _buf: &mut [u8]) -> Option<io::Result<bool>> {
        None
    }
}

impl Volume for std::fs::File {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        use std::io::{Read, Seek, SeekFrom};
        self.seek(SeekFrom::Start(offset))?;
        self.read_exact(buf)
    }
}

/// One file or directory as stored in the cache and used to build the tree.
#[derive(Clone, Debug, Default)]
pub struct Rec {
    pub seq: u16,
    pub parent: u64, // record number of the parent directory
    pub name: Box<str>,
    pub size: u64,
    pub alloc: u64,
    pub mtime: u64, // Windows FILETIME (100ns since 1601)
    pub is_dir: bool,
    pub in_use: bool,
    pub name_rank: u8, // which $FILE_NAME namespace the name came from (lower is better)
}

#[derive(Clone, Debug)]
pub struct Geometry {
    pub bytes_per_sector: u64,
    pub bytes_per_cluster: u64,
    pub record_size: u64,
    pub mft_lcn: u64,
}

#[derive(Clone, Debug)]
pub struct Run {
    pub lcn: Option<u64>, // None = sparse
    pub clusters: u64,
}

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64le(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

pub fn read_geometry(vol: &mut dyn Volume) -> io::Result<Geometry> {
    let mut boot = vec![0u8; 512];
    vol.read_at(0, &mut boot)?;
    if &boot[3..11] != b"NTFS    " {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not an NTFS volume"));
    }
    let bps = u16le(&boot, 0x0B) as u64;
    let spc = boot[0x0D] as u64;
    let bpc = bps * spc;
    let mft_lcn = u64le(&boot, 0x30);
    let cpr = boot[0x40] as i8;
    let record_size = if cpr < 0 { 1u64 << (-cpr as u32) } else { cpr as u64 * bpc };
    if bps == 0 || bpc == 0 || record_size < 256 || record_size > 65536 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad NTFS boot sector"));
    }
    Ok(Geometry { bytes_per_sector: bps, bytes_per_cluster: bpc, record_size, mft_lcn })
}

/// Apply the update-sequence fixups in place. Returns false if the record is torn.
fn apply_fixups(rec: &mut [u8]) -> bool {
    if rec.len() < 48 || &rec[0..4] != b"FILE" {
        return false;
    }
    let usa_off = u16le(rec, 4) as usize;
    let usa_cnt = u16le(rec, 6) as usize;
    if usa_cnt < 2 || usa_off + usa_cnt * 2 > rec.len() {
        return false;
    }
    let stride = rec.len() / (usa_cnt - 1);
    if stride < 256 {
        return false;
    }
    let usn = [rec[usa_off], rec[usa_off + 1]];
    for i in 1..usa_cnt {
        let end = i * stride;
        if end > rec.len() {
            break;
        }
        if rec[end - 2..end] != usn {
            return false;
        }
        rec[end - 2] = rec[usa_off + i * 2];
        rec[end - 1] = rec[usa_off + i * 2 + 1];
    }
    true
}

pub fn decode_runs(b: &[u8]) -> Vec<Run> {
    let mut runs = Vec::new();
    let mut i = 0;
    let mut lcn: i64 = 0;
    while i < b.len() && b[i] != 0 {
        let h = b[i];
        let len_sz = (h & 0x0F) as usize;
        let off_sz = (h >> 4) as usize;
        i += 1;
        if len_sz == 0 || len_sz > 8 || off_sz > 8 || i + len_sz + off_sz > b.len() {
            break;
        }
        let mut len: u64 = 0;
        for k in 0..len_sz {
            len |= (b[i + k] as u64) << (8 * k);
        }
        i += len_sz;
        if off_sz == 0 {
            runs.push(Run { lcn: None, clusters: len });
        } else {
            let mut off: i64 = 0;
            for k in 0..off_sz {
                off |= (b[i + k] as i64) << (8 * k);
            }
            // sign extend
            let shift = 64 - 8 * off_sz as u32;
            off = (off << shift) >> shift;
            lcn += off;
            runs.push(Run { lcn: Some(lcn as u64), clusters: len });
        }
        i += off_sz;
    }
    runs
}

/// What a single MFT record contributes (it may be an extension of another record).
#[derive(Default, Debug)]
pub struct Parsed {
    pub record_no: u64,
    pub base: u64, // 0 if this is a base record
    pub seq: u16,
    pub in_use: bool,
    pub is_dir: bool,
    pub name: Option<(Box<str>, u64, u8)>, // name, parent record, rank
    pub size: Option<(u64, u64)>,          // logical size, allocated size
    pub mtime: Option<u64>,
    pub attr_list: Option<AttrListSrc>,
    pub mft_runs: Vec<(u64, Vec<Run>)>, // (lowest vcn, runs) for unnamed $DATA, used for $MFT itself
}

#[derive(Debug)]
pub enum AttrListSrc {
    Resident(Vec<u8>),
    NonResident(Vec<Run>, u64),
}

fn namespace_rank(ns: u8) -> u8 {
    match ns {
        1 | 3 => 0, // Win32, Win32+DOS
        0 => 1,     // POSIX
        _ => 2,     // DOS 8.3 only
    }
}

/// Parse one MFT record (fixups must already be applied).
pub fn parse_record(rec: &[u8], record_no: u64, want_runs: bool) -> Parsed {
    let mut p = Parsed { record_no, ..Default::default() };
    let flags = u16le(rec, 0x16);
    p.in_use = flags & 1 != 0;
    p.is_dir = flags & 2 != 0;
    p.seq = u16le(rec, 0x10);
    p.base = u64le(rec, 0x20) & REF_MASK;
    if !p.in_use {
        return p;
    }
    let used = (u32le(rec, 0x18) as usize).min(rec.len());
    let mut off = u16le(rec, 0x14) as usize;
    while off + 16 <= used {
        let atype = u32le(rec, off);
        if atype == 0xFFFF_FFFF {
            break;
        }
        let alen = u32le(rec, off + 4) as usize;
        if alen < 16 || off + alen > used {
            break;
        }
        let a = &rec[off..off + alen];
        let nonres = a[8] != 0;
        let name_len = a[9];
        let res_value = || -> Option<&[u8]> {
            if nonres || a.len() < 0x18 {
                return None;
            }
            let vl = u32le(a, 0x10) as usize;
            let vo = u16le(a, 0x14) as usize;
            a.get(vo..vo + vl)
        };
        match atype {
            0x10 => {
                // $STANDARD_INFORMATION
                if let Some(v) = res_value() {
                    if v.len() >= 16 {
                        p.mtime = Some(u64le(v, 8));
                    }
                }
            }
            0x20 => {
                // $ATTRIBUTE_LIST
                if nonres {
                    if a.len() >= 0x40 {
                        let ro = u16le(a, 0x20) as usize;
                        let real = u64le(a, 0x30);
                        if ro < a.len() {
                            p.attr_list = Some(AttrListSrc::NonResident(decode_runs(&a[ro..]), real));
                        }
                    }
                } else if let Some(v) = res_value() {
                    p.attr_list = Some(AttrListSrc::Resident(v.to_vec()));
                }
            }
            0x30 => {
                // $FILE_NAME
                if let Some(v) = res_value() {
                    if v.len() >= 0x42 {
                        let parent = u64le(v, 0) & REF_MASK;
                        let nlen = v[0x40] as usize;
                        let rank = namespace_rank(v[0x41]);
                        let better = match &p.name {
                            None => true,
                            Some((_, _, r)) => rank < *r,
                        };
                        if better && v.len() >= 0x42 + nlen * 2 {
                            let units: Vec<u16> =
                                (0..nlen).map(|k| u16le(v, 0x42 + k * 2)).collect();
                            let name = String::from_utf16_lossy(&units).into_boxed_str();
                            p.name = Some((name, parent, rank));
                        }
                    }
                }
            }
            0x80 if name_len == 0 => {
                // unnamed $DATA = the file's contents
                if nonres {
                    if a.len() >= 0x40 {
                        let lowest_vcn = u64le(a, 0x10);
                        let flags = u16le(a, 0x0C);
                        if lowest_vcn == 0 {
                            let alloc = u64le(a, 0x28);
                            let real = u64le(a, 0x30);
                            // compressed or sparse: the compressed size field holds what is really on disk
                            let on_disk = if flags & 0x8001 != 0 && a.len() >= 0x48 {
                                u64le(a, 0x40)
                            } else {
                                alloc
                            };
                            p.size = Some((real, on_disk));
                        }
                        if want_runs {
                            let ro = u16le(a, 0x20) as usize;
                            if ro < a.len() {
                                p.mft_runs.push((lowest_vcn, decode_runs(&a[ro..])));
                            }
                        }
                    }
                } else if let Some(v) = res_value() {
                    // resident data lives inside the MFT record, takes no clusters
                    p.size = Some((v.len() as u64, 0));
                }
            }
            _ => {}
        }
        off += alen;
    }
    p
}

/// Merge a parsed record into the record table.
pub fn merge(recs: &mut Vec<Rec>, p: Parsed) {
    if !p.in_use {
        return;
    }
    let target = if p.base != 0 { p.base } else { p.record_no } as usize;
    if target >= recs.len() {
        recs.resize(target + 1, Rec::default());
    }
    merge_into(&mut recs[target], p);
}

fn merge_into(r: &mut Rec, p: Parsed) {
    if p.base == 0 {
        r.in_use = true;
        r.seq = p.seq;
        r.is_dir = p.is_dir;
    }
    if let Some((name, parent, rank)) = p.name {
        if r.name.is_empty() || rank < r.name_rank {
            r.name = name;
            r.parent = parent;
            r.name_rank = rank;
        }
    }
    if let Some((s, a)) = p.size {
        r.size = s;
        r.alloc = a;
    }
    if let Some(t) = p.mtime {
        r.mtime = t;
    }
}

/// An open NTFS volume with the location of its MFT resolved.
pub struct Mft {
    pub geo: Geometry,
    pub runs: Vec<Run>,
    pub total_records: u64,
}

impl Mft {
    pub fn open(vol: &mut dyn Volume) -> io::Result<Mft> {
        let geo = read_geometry(vol)?;
        let mut rec0 = vec![0u8; geo.record_size as usize];
        read_aligned(vol, &geo, geo.mft_lcn * geo.bytes_per_cluster, &mut rec0)?;
        if !apply_fixups(&mut rec0) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "MFT record 0 is damaged"));
        }
        let p = parse_record(&rec0, 0, true);
        let mft_size = p.size.map(|s| s.0).unwrap_or(0);
        let mut pieces = p.mft_runs;
        // A very fragmented $MFT keeps the rest of its run list in extension records.
        if let Some(src) = p.attr_list {
            let first = Mft { geo: geo.clone(), runs: pieces.iter().flat_map(|x| x.1.clone()).collect(), total_records: 0 };
            let list = first.read_attr_list(vol, &src)?;
            for (atype, ext) in list {
                if atype == 0x80 && ext != 0 {
                    let mut buf = vec![0u8; geo.record_size as usize];
                    first.read_record(vol, ext, &mut buf)?;
                    if apply_fixups(&mut buf) {
                        let ep = parse_record(&buf, ext, true);
                        pieces.extend(ep.mft_runs);
                    }
                }
            }
        }
        pieces.sort_by_key(|x| x.0);
        pieces.dedup_by_key(|x| x.0);
        let runs: Vec<Run> = pieces.into_iter().flat_map(|x| x.1).collect();
        let total_records = mft_size / geo.record_size;
        Ok(Mft { geo, runs, total_records })
    }

    /// Byte offset on the volume of a given record.
    fn record_offset(&self, record_no: u64) -> Option<u64> {
        let mut byte = record_no * self.geo.record_size;
        let bpc = self.geo.bytes_per_cluster;
        for r in &self.runs {
            let len = r.clusters * bpc;
            if byte < len {
                return r.lcn.map(|l| l * bpc + byte);
            }
            byte -= len;
        }
        None
    }

    pub fn read_record(&self, vol: &mut dyn Volume, record_no: u64, buf: &mut [u8]) -> io::Result<()> {
        let off = self
            .record_offset(record_no)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "record outside MFT"))?;
        read_aligned(vol, &self.geo, off, buf)
    }

    /// Get one record with fixups applied, from the file system if it can, else from disk.
    /// Returns false if the record is free or unreadable.
    fn fetch(&self, vol: &mut dyn Volume, record_no: u64, buf: &mut [u8]) -> io::Result<bool> {
        if let Some(r) = vol.file_record(record_no, buf) {
            return r;
        }
        self.read_record(vol, record_no, buf)?;
        Ok(apply_fixups(buf))
    }

    /// Returns (attribute type, record number holding it) pairs.
    fn read_attr_list(&self, vol: &mut dyn Volume, src: &AttrListSrc) -> io::Result<Vec<(u32, u64)>> {
        let data = match src {
            AttrListSrc::Resident(v) => v.clone(),
            AttrListSrc::NonResident(runs, real) => {
                let bpc = self.geo.bytes_per_cluster;
                let mut out = Vec::new();
                for r in runs {
                    let mut chunk = vec![0u8; (r.clusters * bpc) as usize];
                    if let Some(l) = r.lcn {
                        vol.read_at(l * bpc, &mut chunk)?;
                    }
                    out.extend_from_slice(&chunk);
                }
                out.truncate(*real as usize);
                out
            }
        };
        let mut res = Vec::new();
        let mut o = 0;
        while o + 0x1A <= data.len() {
            let t = u32le(&data, o);
            let l = u16le(&data, o + 4) as usize;
            if l == 0 {
                break;
            }
            res.push((t, u64le(&data, o + 0x10) & REF_MASK));
            o += l;
        }
        Ok(res)
    }

    /// Read one file's current state straight from its MFT record(s).
    /// Returns None if the record is free (file was deleted).
    pub fn read_file(&self, vol: &mut dyn Volume, record_no: u64) -> io::Result<Option<Rec>> {
        let rs = self.geo.record_size as usize;
        let mut buf = vec![0u8; rs];
        if !self.fetch(vol, record_no, &mut buf)? {
            return Ok(None);
        }
        let mut p = parse_record(&buf, record_no, false);
        if !p.in_use || p.base != 0 {
            return Ok(None);
        }
        let attr_list = p.attr_list.take();
        let mut rec = Rec::default();
        merge_into(&mut rec, p);
        if let Some(src) = attr_list {
            let mut seen = std::collections::HashSet::new();
            for (_, ext) in self.read_attr_list(vol, &src)? {
                if ext != record_no && seen.insert(ext) {
                    if self.fetch(vol, ext, &mut buf)? {
                        let ep = parse_record(&buf, ext, false);
                        if ep.in_use && ep.base == record_no {
                            merge_into(&mut rec, ep);
                        }
                    }
                }
            }
        }
        Ok(Some(rec))
    }

    /// Read the whole MFT. `progress` is updated with the number of records read.
    pub fn read_all(&self, vol: &mut dyn Volume, progress: &AtomicU64) -> io::Result<Vec<Rec>> {
        let rs = self.geo.record_size as usize;
        let bpc = self.geo.bytes_per_cluster;
        let total = self.total_records;
        const CHUNK: u64 = 8 << 20;
        let (tx, rx) = mpsc::sync_channel::<(u64, Vec<u8>)>(4);

        // Parser runs on its own thread so disk reads and parsing overlap.
        let parser = std::thread::spawn(move || {
            use rayon::prelude::*;
            let mut recs: Vec<Rec> = Vec::with_capacity(total as usize);
            recs.resize(total as usize, Rec::default());
            for (first, mut buf) in rx {
                let parsed: Vec<Parsed> = buf
                    .par_chunks_mut(rs)
                    .enumerate()
                    .filter_map(|(i, rec)| {
                        if rec.len() < rs || !apply_fixups(rec) {
                            return None;
                        }
                        let p = parse_record(rec, first + i as u64, false);
                        p.in_use.then_some(p)
                    })
                    .collect();
                for p in parsed {
                    merge(&mut recs, p);
                }
            }
            recs
        });

        let mut record_no = 0u64;
        'outer: for r in &self.runs {
            let mut vcn_bytes = 0u64;
            let run_bytes = r.clusters * bpc;
            while vcn_bytes < run_bytes {
                if record_no >= total {
                    break 'outer;
                }
                let want = (run_bytes - vcn_bytes).min(CHUNK).min((total - record_no) * rs as u64);
                let want = want.div_ceil(self.geo.bytes_per_sector) * self.geo.bytes_per_sector;
                let mut buf = vec![0u8; want as usize];
                if let Some(l) = r.lcn {
                    vol.read_at(l * bpc + vcn_bytes, &mut buf)?;
                }
                let n = want / rs as u64;
                if tx.send((record_no, buf)).is_err() {
                    break 'outer;
                }
                record_no += n;
                vcn_bytes += want;
                progress.store(record_no, Ordering::Relaxed);
            }
        }
        drop(tx);
        parser.join().map_err(|_| io::Error::other("MFT parser thread panicked"))
    }
}

/// Read `buf.len()` bytes at `off`, widening to sector boundaries as raw volume handles require.
pub fn read_aligned(vol: &mut dyn Volume, geo: &Geometry, off: u64, buf: &mut [u8]) -> io::Result<()> {
    let bps = geo.bytes_per_sector;
    let start = off / bps * bps;
    let end = (off + buf.len() as u64).div_ceil(bps) * bps;
    if start == off && end == off + buf.len() as u64 {
        return vol.read_at(off, buf);
    }
    let mut tmp = vec![0u8; (end - start) as usize];
    vol.read_at(start, &mut tmp)?;
    let s = (off - start) as usize;
    buf.copy_from_slice(&tmp[s..s + buf.len()]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Set NTFS_TEST_IMAGE to an NTFS image (e.g. made with mkntfs) to run this.
    /// Checks that reading single records (the incremental path) agrees with the full read.
    #[test]
    fn single_record_reads_match_full_read() {
        let Ok(path) = std::env::var("NTFS_TEST_IMAGE") else { return };
        let mut f = std::fs::File::open(path).unwrap();
        let mft = Mft::open(&mut f).unwrap();
        let all = mft.read_all(&mut f, &AtomicU64::new(0)).unwrap();
        let mut checked = 0;
        for (i, r) in all.iter().enumerate() {
            let one = mft.read_file(&mut f, i as u64).unwrap();
            match one {
                Some(o) if r.in_use => {
                    assert_eq!((&*o.name, o.parent, o.size, o.alloc, o.mtime, o.is_dir),
                               (&*r.name, r.parent, r.size, r.alloc, r.mtime, r.is_dir), "record {i}");
                    checked += 1;
                }
                None => assert!(!r.in_use || r.name.is_empty(), "record {i} missing"),
                Some(_) => {}
            }
        }
        assert!(checked > 1000);
    }

    #[test]
    fn data_runs_decode() {
        // 0x21: 1-byte length, 2-byte offset. len 0x18 at lcn 0x5634, then sparse run of 0x10
        let runs = decode_runs(&[0x21, 0x18, 0x34, 0x56, 0x01, 0x10, 0x00]);
        assert_eq!(runs.len(), 2);
        assert_eq!((runs[0].lcn, runs[0].clusters), (Some(0x5634), 0x18));
        assert_eq!((runs[1].lcn, runs[1].clusters), (None, 0x10));
    }
}
