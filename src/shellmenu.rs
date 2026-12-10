//! Windows' own right-click menu (the one Explorer shows), with our items added on top,
//! plus moving things to the Recycle Bin.

#![allow(non_snake_case, clippy::upper_case_acronyms)]

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};

type HWND = isize;
type HMENU = isize;
type HRESULT = i32;

#[repr(C)]
#[derive(Clone, Copy)]
struct GUID(u32, u16, u16, [u8; 8]);

const IID_ISHELLFOLDER: GUID = GUID(0x000214E6, 0, 0, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_ICONTEXTMENU: GUID = GUID(0x000214E4, 0, 0, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_ICONTEXTMENU2: GUID = GUID(0x000214F4, 0, 0, [0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_ICONTEXTMENU3: GUID = GUID(0xBCFCE0A0, 0xEC17, 0x11D0, [0x8D, 0x10, 0x00, 0xA0, 0xC9, 0x0F, 0x27, 0x19]);

#[repr(C)]
struct POINT {
    x: i32,
    y: i32,
}

#[repr(C)]
struct CMINVOKECOMMANDINFO {
    cbSize: u32,
    fMask: u32,
    hwnd: HWND,
    lpVerb: *const u8,
    lpParameters: *const u8,
    lpDirectory: *const u8,
    nShow: i32,
    dwHotKey: u32,
    hIcon: isize,
}

#[repr(C)]
struct WNDCLASSW {
    style: u32,
    lpfnWndProc: unsafe extern "system" fn(HWND, u32, usize, isize) -> isize,
    cbClsExtra: i32,
    cbWndExtra: i32,
    hInstance: isize,
    hIcon: isize,
    hCursor: isize,
    hbrBackground: isize,
    lpszMenuName: *const u16,
    lpszClassName: *const u16,
}

#[repr(C)]
struct SHFILEOPSTRUCTW {
    hwnd: HWND,
    wFunc: u32,
    pFrom: *const u16,
    pTo: *const u16,
    fFlags: u16,
    fAnyOperationsAborted: i32,
    hNameMappings: *mut c_void,
    lpszProgressTitle: *const u16,
}

#[link(name = "shell32")]
extern "system" {
    fn SHParseDisplayName(name: *const u16, bc: *mut c_void, pidl: *mut *mut c_void, sfgao_in: u32, sfgao_out: *mut u32) -> HRESULT;
    fn SHBindToParent(pidl: *const c_void, riid: *const GUID, out: *mut *mut c_void, last: *mut *const c_void) -> HRESULT;
    fn SHFileOperationW(op: *mut SHFILEOPSTRUCTW) -> i32;
}
#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(r: *mut c_void, flags: u32) -> HRESULT;
    fn CoTaskMemFree(p: *mut c_void);
}
#[link(name = "user32")]
extern "system" {
    fn CreatePopupMenu() -> HMENU;
    fn DestroyMenu(m: HMENU) -> i32;
    fn AppendMenuW(m: HMENU, flags: u32, id: usize, text: *const u16) -> i32;
    fn TrackPopupMenuEx(m: HMENU, flags: u32, x: i32, y: i32, hwnd: HWND, tpm: *mut c_void) -> i32;
    fn GetMenuItemCount(m: HMENU) -> i32;
    fn GetMenuItemID(m: HMENU, pos: i32) -> u32;
    fn DeleteMenu(m: HMENU, pos: u32, flags: u32) -> i32;
    fn GetCursorPos(p: *mut POINT) -> i32;
    fn GetActiveWindow() -> HWND;
    fn SetForegroundWindow(h: HWND) -> i32;
    fn RegisterClassW(c: *const WNDCLASSW) -> u16;
    fn CreateWindowExW(ex: u32, class: *const u16, name: *const u16, style: u32, x: i32, y: i32, w: i32, h: i32, parent: HWND, menu: HMENU, inst: isize, param: *mut c_void) -> HWND;
    fn DefWindowProcW(h: HWND, m: u32, w: usize, l: isize) -> isize;
    fn PostMessageW(h: HWND, m: u32, w: usize, l: isize) -> i32;
}
#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> isize;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Calls vtable slot `n` of a COM object.
unsafe fn vtbl(obj: *mut c_void, n: usize) -> *const c_void {
    *(*(obj as *const *const *const c_void)).add(n)
}
unsafe fn release(obj: *mut c_void) {
    if !obj.is_null() {
        let f: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(vtbl(obj, 2));
        f(obj);
    }
}
unsafe fn query(obj: *mut c_void, iid: &GUID) -> *mut c_void {
    let f: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT = std::mem::transmute(vtbl(obj, 0));
    let mut out = null_mut();
    if f(obj, iid, &mut out) < 0 {
        return null_mut();
    }
    out
}

thread_local! {
    // The menu currently shown, so the helper window can forward submenu messages to it.
    static ACTIVE_CM2: Cell<*mut c_void> = const { Cell::new(null_mut()) };
    static ACTIVE_CM3: Cell<*mut c_void> = const { Cell::new(null_mut()) };
    static HELPER: Cell<HWND> = const { Cell::new(0) };
}

/// "Open with", "Send to" and similar submenus are filled in lazily through window messages.
unsafe extern "system" fn helper_proc(h: HWND, msg: u32, w: usize, l: isize) -> isize {
    const WM_DRAWITEM: u32 = 0x2B;
    const WM_MEASUREITEM: u32 = 0x2C;
    const WM_INITMENUPOPUP: u32 = 0x117;
    const WM_MENUCHAR: u32 = 0x120;
    if matches!(msg, WM_DRAWITEM | WM_MEASUREITEM | WM_INITMENUPOPUP | WM_MENUCHAR) {
        let cm3 = ACTIVE_CM3.with(|c| c.get());
        if !cm3.is_null() {
            let f: unsafe extern "system" fn(*mut c_void, u32, usize, isize, *mut isize) -> HRESULT = std::mem::transmute(vtbl(cm3, 7));
            let mut res = 0isize;
            if f(cm3, msg, w, l, &mut res) >= 0 {
                return res;
            }
        } else {
            let cm2 = ACTIVE_CM2.with(|c| c.get());
            if !cm2.is_null() {
                let f: unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> HRESULT = std::mem::transmute(vtbl(cm2, 6));
                if f(cm2, msg, w, l) >= 0 {
                    return 0;
                }
            }
        }
    }
    DefWindowProcW(h, msg, w, l)
}

fn helper_window() -> HWND {
    HELPER.with(|hw| {
        if hw.get() == 0 {
            unsafe {
                let class = wide("WhatsEatingMyDriveMenuHelper");
                let inst = GetModuleHandleW(null());
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: helper_proc,
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: inst,
                    hIcon: 0,
                    hCursor: 0,
                    hbrBackground: 0,
                    lpszMenuName: null(),
                    lpszClassName: class.as_ptr(),
                };
                RegisterClassW(&wc);
                // WS_EX_TOOLWINDOW, WS_POPUP; never shown
                let h = CreateWindowExW(0x80, class.as_ptr(), class.as_ptr(), 0x8000_0000, 0, 0, 0, 0, GetActiveWindow(), 0, inst, null_mut());
                hw.set(h);
            }
        }
        hw.get()
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    None,
    Refresh,
    Delete,
    CopyPath,
    OpenInExplorer,
    /// Windows handled the command itself (copy, cut, properties, open with...).
    ShellCommand,
}

const ID_REFRESH: usize = 1;
const ID_DELETE: usize = 2;
const ID_COPY_PATH: usize = 3;
const ID_EXPLORER: usize = 4;
const SHELL_FIRST: u32 = 100;

unsafe fn verb_of(cm: *mut c_void, id: u32) -> String {
    let f: unsafe extern "system" fn(*mut c_void, usize, u32, *mut u32, *mut u16, u32) -> HRESULT = std::mem::transmute(vtbl(cm, 5));
    let mut buf = [0u16; 128];
    // GCS_VERBW = 4
    if f(cm, (id - SHELL_FIRST) as usize, 4, null_mut(), buf.as_mut_ptr(), 128) < 0 {
        return String::new();
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
    String::from_utf16_lossy(&buf[..n]).to_ascii_lowercase()
}

/// Show the right-click menu for `path` at the mouse position and run the choice.
/// Our own actions are returned for the app to carry out.
pub fn show(path: &str, is_dir: bool, can_delete: bool) -> MenuAction {
    unsafe {
        CoInitializeEx(null_mut(), 0x2); // apartment threaded; fine if already initialised
        let owner = helper_window();
        let menu = CreatePopupMenu();
        if is_dir {
            AppendMenuW(menu, 0, ID_REFRESH, wide("Refresh folder").as_ptr());
        }
        AppendMenuW(menu, if can_delete { 0 } else { 1 }, ID_DELETE, wide("Delete to Recycle Bin…").as_ptr());
        AppendMenuW(menu, 0, ID_COPY_PATH, wide("Copy path").as_ptr());
        AppendMenuW(menu, 0, ID_EXPLORER, wide("Show in Explorer").as_ptr());
        AppendMenuW(menu, 0x800, 0, null()); // separator

        // Ask the shell for its menu items for this file or folder.
        let mut cm: *mut c_void = null_mut();
        let wpath = wide(path);
        let mut pidl = null_mut();
        if SHParseDisplayName(wpath.as_ptr(), null_mut(), &mut pidl, 0, null_mut()) >= 0 {
            let mut folder = null_mut();
            let mut child: *const c_void = null();
            if SHBindToParent(pidl, &IID_ISHELLFOLDER, &mut folder, &mut child) >= 0 {
                let get_ui: unsafe extern "system" fn(*mut c_void, HWND, u32, *const *const c_void, *const GUID, *mut u32, *mut *mut c_void) -> HRESULT =
                    std::mem::transmute(vtbl(folder, 10));
                let mut out = null_mut();
                if get_ui(folder, owner, 1, &child, &IID_ICONTEXTMENU, null_mut(), &mut out) >= 0 {
                    cm = out;
                }
                release(folder);
            }
            CoTaskMemFree(pidl);
        }
        if !cm.is_null() {
            let qcm: unsafe extern "system" fn(*mut c_void, HMENU, u32, u32, u32, u32) -> HRESULT = std::mem::transmute(vtbl(cm, 3));
            let first_shell_pos = GetMenuItemCount(menu) as u32;
            // CMF_NORMAL | CMF_EXPLORE
            qcm(cm, menu, first_shell_pos, SHELL_FIRST, 0x7FFF, 0x4);
            // Rename only works inside Explorer, and Delete goes through our own confirmation.
            let mut i = GetMenuItemCount(menu) - 1;
            while i >= first_shell_pos as i32 {
                let id = GetMenuItemID(menu, i);
                if id != u32::MAX && id >= SHELL_FIRST {
                    let v = verb_of(cm, id);
                    if v == "rename" || v == "delete" {
                        DeleteMenu(menu, i as u32, 0x400);
                    }
                }
                i -= 1;
            }
            ACTIVE_CM2.with(|c| c.set(query(cm, &IID_ICONTEXTMENU2)));
            ACTIVE_CM3.with(|c| c.set(query(cm, &IID_ICONTEXTMENU3)));
        }

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(owner);
        // TPM_RETURNCMD | TPM_RIGHTBUTTON
        let cmd = TrackPopupMenuEx(menu, 0x100 | 0x2, pt.x, pt.y, owner, null_mut()) as u32;
        PostMessageW(owner, 0, 0, 0);

        let action = match cmd as usize {
            0 => MenuAction::None,
            ID_REFRESH => MenuAction::Refresh,
            ID_DELETE => MenuAction::Delete,
            ID_COPY_PATH => MenuAction::CopyPath,
            ID_EXPLORER => MenuAction::OpenInExplorer,
            _ if !cm.is_null() && cmd >= SHELL_FIRST => {
                let mut info = CMINVOKECOMMANDINFO {
                    cbSize: std::mem::size_of::<CMINVOKECOMMANDINFO>() as u32,
                    fMask: 0,
                    hwnd: GetActiveWindow(),
                    lpVerb: (cmd - SHELL_FIRST) as usize as *const u8,
                    lpParameters: null(),
                    lpDirectory: null(),
                    nShow: 1,
                    dwHotKey: 0,
                    hIcon: 0,
                };
                if info.hwnd == 0 {
                    info.hwnd = owner;
                }
                let invoke: unsafe extern "system" fn(*mut c_void, *mut CMINVOKECOMMANDINFO) -> HRESULT = std::mem::transmute(vtbl(cm, 4));
                invoke(cm, &mut info);
                MenuAction::ShellCommand
            }
            _ => MenuAction::None,
        };

        for slot in [&ACTIVE_CM2, &ACTIVE_CM3] {
            let p = slot.with(|c| c.replace(null_mut()));
            release(p);
        }
        release(cm);
        DestroyMenu(menu);
        action
    }
}

/// Move a file or folder to the Recycle Bin (we have already asked "are you sure").
/// Returns Ok(true) if it is gone afterwards.
pub fn recycle(path: &str) -> Result<bool, String> {
    unsafe {
        CoInitializeEx(null_mut(), 0x2);
        let mut from: Vec<u16> = path.encode_utf16().collect();
        from.push(0);
        from.push(0); // list is double-null terminated
        let mut op = SHFILEOPSTRUCTW {
            hwnd: GetActiveWindow(),
            wFunc: 3, // FO_DELETE
            pFrom: from.as_ptr(),
            pTo: null(),
            fFlags: 0x40 | 0x10, // FOF_ALLOWUNDO | FOF_NOCONFIRMATION
            fAnyOperationsAborted: 0,
            hNameMappings: null_mut(),
            lpszProgressTitle: null(),
        };
        let r = SHFileOperationW(&mut op);
        if r != 0 {
            return Err(format!("Windows could not move it to the Recycle Bin (code {r:#x})"));
        }
        Ok(op.fAnyOperationsAborted == 0 && std::fs::symlink_metadata(path).is_err())
    }
}
