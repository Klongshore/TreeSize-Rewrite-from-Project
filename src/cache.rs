//! On-disk cache of MFT records plus the USN journal position they are valid for.

use crate::ntfs::Rec;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;

const MAGIC: &[u8; 8] = b"DRVSZ\x00\x01\x00";

pub struct Cache {
    pub serial: u32,
    pub journal_id: u64,
    pub next_usn: i64,
    pub recs: Vec<Rec>,
}

pub fn cache_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("WhatsEatingMyDrive")
}

pub fn cache_path(serial: u32) -> PathBuf {
    cache_dir().join(format!("volume-{serial:08X}.cache"))
}

pub fn save(c: &Cache) -> io::Result<()> {
    std::fs::create_dir_all(cache_dir())?;
    let path = cache_path(c.serial);
    let tmp = path.with_extension("tmp");
    {
        let mut w = BufWriter::with_capacity(4 << 20, std::fs::File::create(&tmp)?);
        w.write_all(MAGIC)?;
        w.write_all(&c.serial.to_le_bytes())?;
        w.write_all(&c.journal_id.to_le_bytes())?;
        w.write_all(&c.next_usn.to_le_bytes())?;
        w.write_all(&(c.recs.len() as u64).to_le_bytes())?;
        let used = c.recs.iter().filter(|r| r.in_use).count() as u64;
        w.write_all(&used.to_le_bytes())?;
        for (i, r) in c.recs.iter().enumerate() {
            if !r.in_use {
                continue;
            }
            w.write_all(&(i as u64).to_le_bytes())?;
            w.write_all(&r.parent.to_le_bytes())?;
            w.write_all(&r.size.to_le_bytes())?;
            w.write_all(&r.alloc.to_le_bytes())?;
            w.write_all(&r.mtime.to_le_bytes())?;
            w.write_all(&r.seq.to_le_bytes())?;
            w.write_all(&[r.is_dir as u8, r.name_rank])?;
            let nb = r.name.as_bytes();
            let nl = nb.len().min(u16::MAX as usize);
            w.write_all(&(nl as u16).to_le_bytes())?;
            w.write_all(&nb[..nl])?;
        }
        w.flush()?;
    }
    std::fs::rename(&tmp, &path)
}

pub fn load(serial: u32) -> Option<Cache> {
    let data = std::fs::read(cache_path(serial)).ok()?;
    parse(&data, serial)
}

fn parse(d: &[u8], serial: u32) -> Option<Cache> {
    let mut o = 0usize;
    let mut take = |n: usize| -> Option<&[u8]> {
        let s = d.get(o..o + n)?;
        o += n;
        Some(s)
    };
    if take(8)? != MAGIC {
        return None;
    }
    let u64_ = |b: &[u8]| u64::from_le_bytes(b.try_into().unwrap());
    let ser = u32::from_le_bytes(take(4)?.try_into().ok()?);
    if ser != serial {
        return None;
    }
    let journal_id = u64_(take(8)?);
    let next_usn = u64_(take(8)?) as i64;
    let len = u64_(take(8)?) as usize;
    let used = u64_(take(8)?) as usize;
    if len > 1 << 32 || used > len {
        return None;
    }
    let mut recs = vec![Rec::default(); len];
    for _ in 0..used {
        let h = take(44)?;
        let idx = u64_(&h[0..8]) as usize;
        let r = recs.get_mut(idx)?;
        r.parent = u64_(&h[8..16]);
        r.size = u64_(&h[16..24]);
        r.alloc = u64_(&h[24..32]);
        r.mtime = u64_(&h[32..40]);
        r.seq = u16::from_le_bytes([h[40], h[41]]);
        r.is_dir = h[42] != 0;
        r.name_rank = h[43];
        let nl = u16::from_le_bytes(take(2)?.try_into().ok()?) as usize;
        r.name = String::from_utf8_lossy(take(nl)?).into();
        r.in_use = true;
    }
    Some(Cache { serial, journal_id, next_usn, recs })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip() {
        let mut recs = vec![Rec::default(); 10];
        recs[5] = Rec { in_use: true, is_dir: true, name: ".".into(), parent: 5, seq: 5, ..Default::default() };
        recs[7] = Rec { in_use: true, name: "héllo.txt".into(), parent: 5, size: 123, alloc: 4096, mtime: 99, seq: 3, ..Default::default() };
        let c = Cache { serial: 0xABCD, journal_id: 42, next_usn: 1000, recs };
        let mut buf = Vec::new();
        // reuse save's format via a temp dir
        std::env::set_var("LOCALAPPDATA", std::env::temp_dir().join("dsz-test"));
        save(&c).unwrap();
        buf.extend(std::fs::read(cache_path(0xABCD)).unwrap());
        let back = parse(&buf, 0xABCD).unwrap();
        assert_eq!(back.journal_id, 42);
        assert_eq!(back.next_usn, 1000);
        assert_eq!(&*back.recs[7].name, "héllo.txt");
        assert_eq!(back.recs[7].size, 123);
        assert!(back.recs[5].is_dir && !back.recs[6].in_use);
    }
}
