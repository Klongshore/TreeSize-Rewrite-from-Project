# WhatsEatingMyDrive

A fast disk space viewer for Windows, in the spirit of TreeSize and WizTree.
Pick a drive and it shows every folder and file, biggest folders first, then files.

## Why it's fast

**It reads the NTFS Master File Table directly.** Every file on an NTFS drive has a
small record in the MFT that holds its name, parent folder, size and dates. Reading
the MFT from start to finish gives the whole tree in one sequential pass, without
opening folders or checking files one at a time. This needs administrator rights.

**Re-scans only look at what changed.** After a scan, the results are saved to
`%LOCALAPPDATA%\WhatsEatingMyDrive\` together with the drive's position in the NTFS
*change journal* (the USN journal). Windows writes an entry to that journal every
time a file is created, deleted, renamed or written. On the next scan the app reads
the journal from where it left off and re-reads only the MFT records of files that
changed. If the journal was reset, or so much has changed that old entries were
overwritten, it falls back to a full MFT read automatically. **Full rescan**
ignores the cache.

**Without administrator rights** (or on a non-NTFS drive) it falls back to a
parallel folder walk. It's correct but slower, and every scan is a full scan.

## Using it

- Choose a drive and press **Scan**. Click ⏵ (or double-click a row) to open a
  folder. Use the arrow keys to move around and open or close folders.
- Click a column header to sort by it. **Folders first** keeps folders above files.
- **Largest files** lists the 1,000 biggest files on the drive.
- Right-click any file or folder to get Windows' own right-click menu (Copy, Cut,
  Open with, Properties, Send to, and items added by your apps), plus:
  - **Refresh folder**: re-scans just that folder.
  - **Delete to Recycle Bin…**: asks "are you sure" first, then updates the totals.
    The Delete key does the same.
  - **Copy path** and **Show in Explorer**.
- If you're not running as administrator, a banner offers **Restart as administrator**.
  To skip that every time, right-click `WhatsEatingMyDrive.exe` → Properties →
  Compatibility → *Run this program as an administrator*.

### Command line

```
WhatsEatingMyDrive.exe C:                     open the window and scan C:
WhatsEatingMyDrive.exe --cli C: [--full] [--depth 2] [--top 15] [--find C:\Some\Folder]
```

`--cli` prints the biggest folders, the method used and how long it took.

## Notes on the numbers

- **Size** is the file's length. **On disk** is the space it takes up on disk (small files
  stored inside the MFT take 0; compressed and sparse files take less than their size).
- Hard links are counted once, so totals match the space actually used.
- NTFS's own system files (`$MFT`, `$LogFile`, ...) appear in the drive's top folder
  because they really do take up space.
- **Refresh folder** uses a folder walk for that folder, so its *On disk* values are
  rounded up to whole clusters.

## Building

Install Rust from https://rustup.rs, then:

```
cargo build --release
```

The program is `target\release\WhatsEatingMyDrive.exe`, a single file with nothing to install.

To build the Windows program from Linux, install `mingw-w64` and run
`rustup target add x86_64-pc-windows-gnu` and then
`cargo build --release --target x86_64-pc-windows-gnu`.

Every push runs a GitHub Actions check (`.github/workflows/build.yml`). It builds
the program and runs the unit tests. It then does a real full MFT scan of the
runner's C: drive, changes files, and checks that the incremental re-scan and a
full re-scan both match what's really on disk. The built `.exe` is attached to each run.

The MFT parser's unit test can also run against any NTFS image:
`NTFS_TEST_IMAGE=/path/to/ntfs.img cargo test` (make one with `mkntfs` from ntfs-3g).

## Source layout

| File | What it does |
|---|---|
| `src/ntfs.rs` | Reads and parses MFT records (works on a raw volume or an image file) |
| `src/win.rs` | Win32 calls: raw volume access, the change journal, drives, elevation |
| `src/scan.rs` | Picks full read, incremental update, or folder walk |
| `src/cache.rs` | Saves and loads the per-drive cache |
| `src/walk.rs` | Parallel folder walk fallback |
| `src/model.rs` | The in-memory tree, totals and sorting |
| `src/gui.rs` | The window (egui) |
| `src/shellmenu.rs` | Windows right-click menu and Recycle Bin |

## Roadmap

- Several drives at once
- USB drives (FAT32 / exFAT): show the last results instantly, then refresh in the background
- Cloud drives
