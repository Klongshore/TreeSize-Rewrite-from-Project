//! Thin Win32 bindings: raw volume access, the USN change journal, drives, elevation.

#![allow(non_snake_case, clippy::upper_case_acronyms)]

use std::ffi::c_void;
use std::io;
use std::ptr::null_mut;

type HANDLE = isize;
const INVALID_HANDLE_VALUE: HANDLE = -1;

#[link(name = "kernel32")]
extern "system" {
    fn CreateFileW(name: *const u16, access: u32, share: u32, sa: *mut c_void, disp: u32, flags: u32, tmpl: HANDLE) -> HANDLE;
    fn DeviceIoControl(h: HANDLE, code: u32, inb: *const c_void, inlen: u32, outb: *mut c_void, outlen: u32, ret: *mut u32, ov: *mut c_void) -> i32;
    fn ReadFile(h: HANDLE, buf: *mut u8, len: u32, read: *mut u32, ov: *mut c_void) -> i32;
    fn SetFilePointerEx(h: HANDLE, dist: i64, newpos: *mut i64, method: u32) -> i32;
    fn CloseHandle(h: HANDLE) -> i32;
    fn GetLogicalDrives() -> u32;
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn GetVolumeInformationW(root: *const u16, name: *mut u16, namelen: u32, serial: *mut u32, maxcomp: *mut u32, flags: *mut u32, fs: *mut u16, fslen: u32) -> i32;
    fn GetDiskFreeSpaceExW(root: *const u16, avail: *mut u64, total: *mut u64, free: *mut u64) -> i32;
    fn GetDiskFreeSpaceW(root: *const u16, spc: *mut u32, bps: *mut u32, free: *mut u32, total: *mut u32) -> i32;
    fn GetTimeZoneInformation(tzi: *mut u8) -> u32;
    fn AttachConsole(pid: u32) -> i32;
    fn GetStdHandle(n: u32) -> HANDLE;
}

#[link(name = "shell32")]
extern "system" {
    fn IsUserAnAdmin() -> i32;
    fn ShellExecuteW(hwnd: isize, op: *const u16, file: *const u16, params: *const u16, dir: *const u16, show: i32) -> isize;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A raw handle to a volume such as `\\.\C:`. Needs administrator rights.
pub struct RawVolume {
    h: HANDLE,
}

unsafe impl Send for RawVolume {}

impl RawVolume {
    pub fn open(letter: char) -> io::Result<RawVolume> {
        let path = wide(&format!("\\\\.\\{letter}:"));
        let h = unsafe { CreateFileW(path.as_ptr(), 0x8000_0000, 3, null_mut(), 3, 0x0800_0000, 0) };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(RawVolume { h })
    }

    fn ioctl(&self, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<usize> {
        let mut ret = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                self.h,
                code,
                input.as_ptr() as *const c_void,
                input.len() as u32,
                out.as_mut_ptr() as *mut c_void,
                out.len() as u32,
                &mut ret,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(ret as usize)
    }

    /// Returns (journal id, first valid USN, next USN), or None if the volume has no journal.
    pub fn query_journal(&self) -> io::Result<Option<JournalInfo>> {
        let mut out = [0u8; 80];
        match self.ioctl(0x0009_00f4, &[], &mut out) {
            Ok(_) => Ok(Some(JournalInfo {
                id: u64::from_le_bytes(out[0..8].try_into().unwrap()),
                first_usn: i64::from_le_bytes(out[8..16].try_into().unwrap()),
                next_usn: i64::from_le_bytes(out[16..24].try_into().unwrap()),
            })),
            // ERROR_JOURNAL_NOT_ACTIVE / ERROR_JOURNAL_DELETE_IN_PROGRESS
            Err(e) if matches!(e.raw_os_error(), Some(1179) | Some(1178)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Read journal entries from `start` up to `end`. Calls `f(record_number, reason)` for each.
    /// Returns Err with raw code 1181 (ERROR_JOURNAL_ENTRY_DELETED) if `start` has been overwritten.
    pub fn read_journal(&self, journal_id: u64, start: i64, end: i64, mut f: impl FnMut(u64, u32)) -> io::Result<()> {
        let mut usn = start;
        let mut out = vec![0u8; 1 << 20];
        while usn < end {
            let mut input = [0u8; 40];
            input[0..8].copy_from_slice(&usn.to_le_bytes());
            input[8..12].copy_from_slice(&u32::MAX.to_le_bytes()); // all reasons
            input[32..40].copy_from_slice(&journal_id.to_le_bytes());
            let n = self.ioctl(0x0009_00bb, &input, &mut out)?;
            if n < 8 {
                break;
            }
            let next = i64::from_le_bytes(out[0..8].try_into().unwrap());
            let mut o = 8;
            while o + 60 <= n {
                let len = u32::from_le_bytes(out[o..o + 4].try_into().unwrap()) as usize;
                if len == 0 || o + len > n {
                    break;
                }
                let major = u16::from_le_bytes([out[o + 4], out[o + 5]]);
                if major == 2 {
                    let frn = u64::from_le_bytes(out[o + 8..o + 16].try_into().unwrap());
                    let rec_usn = i64::from_le_bytes(out[o + 24..o + 32].try_into().unwrap());
                    let reason = u32::from_le_bytes(out[o + 40..o + 44].try_into().unwrap());
                    if rec_usn < end {
                        f(frn & 0x0000_FFFF_FFFF_FFFF, reason);
                    }
                } else if major == 3 {
                    // 128-bit ids (ReFS style); on NTFS the low 48 bits are still the record number
                    let frn = u64::from_le_bytes(out[o + 8..o + 16].try_into().unwrap());
                    let reason = u32::from_le_bytes(out[o + 56..o + 60].try_into().unwrap());
                    f(frn & 0x0000_FFFF_FFFF_FFFF, reason);
                }
                o += len;
            }
            if next <= usn {
                break;
            }
            usn = next;
        }
        Ok(())
    }
}

impl crate::ntfs::Volume for RawVolume {
    fn file_record(&mut self, record_no: u64, buf: &mut [u8]) -> Option<io::Result<bool>> {
        // FSCTL_GET_NTFS_FILE_RECORD returns the record as NTFS currently sees it,
        // including changes still sitting in the cache.
        let input = record_no.to_le_bytes();
        let mut out = vec![0u8; 12 + buf.len()];
        match self.ioctl(0x0009_0068, &input, &mut out) {
            Ok(n) if n >= 12 => {
                // It returns the nearest in-use record at or below the one asked for.
                let got = u64::from_le_bytes(out[0..8].try_into().unwrap()) & 0x0000_FFFF_FFFF_FFFF;
                if got != record_no {
                    return Some(Ok(false));
                }
                let len = (u32::from_le_bytes(out[8..12].try_into().unwrap()) as usize).min(buf.len()).min(n - 12);
                buf.fill(0);
                buf[..len].copy_from_slice(&out[12..12 + len]);
                Some(Ok(&buf[0..4] == b"FILE"))
            }
            Ok(_) => Some(Ok(false)),
            Err(e) => Some(Err(e)),
        }
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if unsafe { SetFilePointerEx(self.h, offset as i64, null_mut(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut done = 0usize;
        while done < buf.len() {
            let want = (buf.len() - done).min(64 << 20) as u32;
            let mut got = 0u32;
            if unsafe { ReadFile(self.h, buf[done..].as_mut_ptr(), want, &mut got, null_mut()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if got == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read from volume"));
            }
            done += got as usize;
        }
        Ok(())
    }
}

impl Drop for RawVolume {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.h) };
    }
}

#[derive(Clone, Copy, Debug)]
pub struct JournalInfo {
    pub id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
}

#[derive(Clone, Debug)]
pub struct DriveInfo {
    pub letter: char,
    pub label: String,
    pub fs: String,
    pub serial: u32,
    pub total: u64,
    pub free: u64,
    pub cluster: u64,
}

impl DriveInfo {
    pub fn display(&self) -> String {
        let label = if self.label.is_empty() { "Local Disk" } else { &self.label };
        format!(
            "{}: {}  ({}, {} free of {})",
            self.letter,
            label,
            self.fs,
            crate::model::fmt_size(self.free),
            crate::model::fmt_size(self.total)
        )
    }
}

pub fn drive_info(letter: char) -> Option<DriveInfo> {
    let root = wide(&format!("{letter}:\\"));
    let mut name = [0u16; 261];
    let mut fs = [0u16; 261];
    let (mut serial, mut maxc, mut flags) = (0u32, 0u32, 0u32);
    let ok = unsafe { GetVolumeInformationW(root.as_ptr(), name.as_mut_ptr(), 261, &mut serial, &mut maxc, &mut flags, fs.as_mut_ptr(), 261) };
    if ok == 0 {
        return None;
    }
    let s = |b: &[u16]| String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())]);
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut avail, &mut total, &mut free) };
    let (mut spc, mut bps, mut f2, mut t2) = (0u32, 0u32, 0u32, 0u32);
    let cluster = if unsafe { GetDiskFreeSpaceW(root.as_ptr(), &mut spc, &mut bps, &mut f2, &mut t2) } != 0 {
        spc as u64 * bps as u64
    } else {
        4096
    };
    Some(DriveInfo { letter, label: s(&name), fs: s(&fs), serial, total, free, cluster: cluster.max(1) })
}

/// Fixed, removable and network drives that are ready.
pub fn list_drives() -> Vec<DriveInfo> {
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| (b'A' + i) as char)
        .filter(|&l| {
            let root = wide(&format!("{l}:\\"));
            // 2 removable, 3 fixed, 4 remote, 6 ramdisk
            matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3 | 4 | 6)
        })
        .filter_map(drive_info)
        .collect()
}

pub fn is_admin() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}

/// Start a new elevated copy of this program (shows the UAC prompt). Returns true if it launched.
pub fn relaunch_as_admin(args: &str) -> bool {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return false,
    };
    let exe = wide(&exe.to_string_lossy());
    let op = wide("runas");
    let params = wide(args);
    let r = unsafe { ShellExecuteW(0, op.as_ptr(), exe.as_ptr(), params.as_ptr(), std::ptr::null(), 1) };
    r > 32
}

pub fn open_in_explorer(path: &str, is_dir: bool) {
    let arg = if is_dir { format!("\"{path}\"") } else { format!("/select,\"{path}\"") };
    let _ = std::process::Command::new("explorer.exe").raw_arg_compat(&arg).spawn();
}

trait RawArg {
    fn raw_arg_compat(&mut self, a: &str) -> &mut Self;
}
impl RawArg for std::process::Command {
    fn raw_arg_compat(&mut self, a: &str) -> &mut Self {
        use std::os::windows::process::CommandExt;
        self.raw_arg(a)
    }
}

/// The release build is a GUI program; for --cli, print to the console we were started from.
/// If output is redirected to a file or pipe it already works, so leave it alone.
pub fn attach_parent_console() {
    unsafe {
        let h = GetStdHandle(0xFFFF_FFF5); // STD_OUTPUT_HANDLE
        if h == 0 || h == INVALID_HANDLE_VALUE {
            AttachConsole(0xFFFF_FFFF);
        }
    }
}

pub fn local_tz_offset_secs() -> i64 {
    let mut tzi = [0u8; 172];
    let r = unsafe { GetTimeZoneInformation(tzi.as_mut_ptr()) };
    let bias = i32::from_le_bytes(tzi[0..4].try_into().unwrap());
    let std_bias = i32::from_le_bytes(tzi[84..88].try_into().unwrap());
    let dst_bias = i32::from_le_bytes(tzi[168..172].try_into().unwrap());
    let total = bias + if r == 2 { dst_bias } else { std_bias };
    -(total as i64) * 60
}
