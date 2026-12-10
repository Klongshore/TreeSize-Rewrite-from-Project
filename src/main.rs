#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod cache;
mod model;
mod ntfs;
mod scan;
mod walk;
#[cfg(windows)]
mod gui;
#[cfg(windows)]
mod shellmenu;
#[cfg(windows)]
mod win;

use model::{fmt_size, Tree};
use scan::{Progress, ScanResult};

const USAGE: &str = "WhatsEatingMyDrive - fast disk space viewer

Usage:
  WhatsEatingMyDrive                     open the window
  WhatsEatingMyDrive C:                  open the window and scan C:
  WhatsEatingMyDrive --cli C: [--full] [--top N] [--depth D] [--find PATH]
                                 scan from the command line and print the biggest folders
                                 (--full ignores the cache; --find prints one folder's totals)
  WhatsEatingMyDrive --image FILE        read an NTFS image file (for testing)";

fn print_tree(t: &Tree, n: u32, depth: usize, max_depth: usize, top: usize) {
    let node = &t.nodes[n as usize];
    println!(
        "{:>10}  {:>9} files  {}{}{}",
        fmt_size(node.size),
        node.files,
        "  ".repeat(depth),
        node.name,
        if node.is_dir && depth > 0 { "\\" } else { "" }
    );
    if depth < max_depth {
        for &c in node.children.iter().take(top) {
            print_tree(t, c, depth + 1, max_depth, top);
        }
    }
}

/// Find a node by path like `C:\\Users\\me` (case-insensitive).
fn find(t: &Tree, path: &str) -> Option<u32> {
    let mut n = t.root;
    for part in path.split(['\\', '/']).skip(1).filter(|p| !p.is_empty()) {
        n = *t.nodes[n as usize].children.iter().find(|&&c| t.nodes[c as usize].name.eq_ignore_ascii_case(part))?;
    }
    Some(n)
}

fn report(res: Result<ScanResult, String>, top: usize, depth: usize, find_path: Option<String>) -> i32 {
    match res {
        Ok(r) => {
            if let Some(p) = find_path {
                match find(&r.tree, &p) {
                    Some(n) => {
                        let node = &r.tree.nodes[n as usize];
                        println!("FOUND size={} files={} path={}", node.size, node.files, p);
                    }
                    None => println!("NOT FOUND path={p}"),
                }
            }
            print_tree(&r.tree, r.tree.root, 0, depth, top);
            println!();
            println!("Method:  {}", r.method);
            println!("Entries: {}", r.tree.nodes.len());
            println!("Time:    {:.3} s", r.elapsed.as_secs_f64());
            if let Some(h) = r.cache_writer {
                let _ = h.join();
            }
            0
        }
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.iter().any(|a| a.eq_ignore_ascii_case(name));
    let value = |name: &str| {
        args.iter().position(|a| a.eq_ignore_ascii_case(name)).and_then(|i| args.get(i + 1)).cloned()
    };
    let top: usize = value("--top").and_then(|v| v.parse().ok()).unwrap_or(15);
    let depth: usize = value("--depth").and_then(|v| v.parse().ok()).unwrap_or(2);

    #[cfg(windows)]
    {
        model::TZ_OFFSET_SECS.store(win::local_tz_offset_secs(), std::sync::atomic::Ordering::Relaxed);
        if flag("--cli") || flag("--image") || flag("--help") || flag("-h") {
            win::attach_parent_console();
        }
    }

    if flag("--help") || flag("-h") {
        println!("{USAGE}");
        return;
    }
    let prog = Progress::default();
    if let Some(img) = value("--image") {
        std::process::exit(report(scan::scan_image(&img, &prog), top, depth, value("--find")));
    }

    #[cfg(windows)]
    {
        let drive = args
            .iter()
            .find(|a| a.len() == 2 && a.ends_with(':') || a.len() == 3 && a.ends_with(":\\"))
            .and_then(|a| a.chars().next())
            .map(|c| c.to_ascii_uppercase());
        if flag("--cli") {
            let letter = drive.unwrap_or('C');
            std::process::exit(report(scan::scan_drive(letter, flag("--full"), &prog), top, depth, value("--find")));
        }
        if let Err(e) = gui::run(drive) {
            eprintln!("{e}");
        }
    }
    #[cfg(not(windows))]
    {
        match value("--walk") {
            Some(p) => std::process::exit(report(scan::scan_path(&p, &prog), top, depth, value("--find"))),
            None => println!("{USAGE}\n  WhatsEatingMyDrive --walk DIR          (non-Windows dev builds only)"),
        }
    }
}
