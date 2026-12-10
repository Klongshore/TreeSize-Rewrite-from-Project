//! The window: drive picker, scan buttons, and a virtualised tree table.

use crate::model::{fmt_filetime, fmt_size, SortKey, Tree, NONE};
use crate::scan::{Progress, ScanResult};
use crate::shellmenu::MenuAction;
use crate::win;
use std::sync::atomic::AtomicU64;
use eframe::egui;
use egui_extras::{Column, TableBuilder};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

#[derive(PartialEq, Clone, Copy)]
enum View {
    Tree,
    Largest,
}

enum OpDone {
    Deleted(u32, Result<bool, String>),
    Refreshed(u32, Tree),
}

struct Scanning {
    progress: Arc<Progress>,
    rx: Receiver<Result<ScanResult, String>>,
    letter: char,
}

pub struct App {
    drives: Vec<win::DriveInfo>,
    drive_ix: usize,
    is_admin: bool,
    scanning: Option<Scanning>,
    tree: Option<Tree>,
    expanded: Vec<bool>,
    rows: Vec<(u32, u16)>,
    rows_dirty: bool,
    selected: Option<u32>,
    sort_key: SortKey,
    descending: bool,
    dirs_first: bool,
    view: View,
    largest: Vec<u32>,
    status: String,
    copy_request: Option<String>,
    scanned_letter: char,
    cluster: u64,
    menu_for: Option<u32>,
    confirm_delete: Option<u32>,
    op: Option<(String, Receiver<OpDone>)>,
}

impl App {
    pub fn new(initial: Option<char>) -> App {
        let drives = win::list_drives();
        let want = initial.unwrap_or('C').to_ascii_uppercase();
        let drive_ix = drives.iter().position(|d| d.letter == want).unwrap_or(0);
        let mut app = App {
            drives,
            drive_ix,
            is_admin: win::is_admin(),
            scanning: None,
            tree: None,
            expanded: Vec::new(),
            rows: Vec::new(),
            rows_dirty: false,
            selected: None,
            sort_key: SortKey::Size,
            descending: true,
            dirs_first: true,
            view: View::Tree,
            largest: Vec::new(),
            status: String::new(),
            copy_request: None,
            scanned_letter: 'C',
            cluster: 4096,
            menu_for: None,
            confirm_delete: None,
            op: None,
        };
        if initial.is_some() {
            app.start_scan(false);
        }
        app
    }

    fn start_scan(&mut self, force_full: bool) {
        let Some(d) = self.drives.get(self.drive_ix) else { return };
        let letter = d.letter;
        let progress = Arc::new(Progress::default());
        let (tx, rx) = channel();
        let p2 = progress.clone();
        std::thread::spawn(move || {
            let _ = tx.send(crate::scan::scan_drive(letter, force_full, &p2));
        });
        self.scanning = Some(Scanning { progress, rx, letter });
    }

    fn rebuild_rows(&mut self) {
        self.rows.clear();
        let Some(t) = &self.tree else { return };
        let mut stack: Vec<(u32, u16)> = vec![(t.root, 0)];
        while let Some((n, depth)) = stack.pop() {
            self.rows.push((n, depth));
            if self.expanded[n as usize] {
                for &c in t.nodes[n as usize].children.iter().rev() {
                    stack.push((c, depth + 1));
                }
            }
        }
        self.rows_dirty = false;
    }

    fn resort(&mut self) {
        if let Some(t) = &mut self.tree {
            t.sort(self.sort_key, self.descending, self.dirs_first);
            self.rows_dirty = true;
        }
    }

    fn poll_scan(&mut self, ctx: &egui::Context) {
        let Some(s) = &self.scanning else { return };
        match s.rx.try_recv() {
            Ok(Ok(res)) => {
                let letter = s.letter;
                let t = res.tree;
                self.status = format!(
                    "{}:  {} in {} files  ·  {}  ·  {:.2} s",
                    letter,
                    fmt_size(t.nodes[t.root as usize].size),
                    t.nodes[t.root as usize].files,
                    res.method,
                    res.elapsed.as_secs_f64()
                );
                self.expanded = vec![false; t.nodes.len()];
                self.expanded[t.root as usize] = true;
                self.largest = t.largest_files(1000);
                self.tree = Some(t);
                self.selected = None;
                self.scanned_letter = letter;
                self.cluster = self.drives.iter().find(|d| d.letter == letter).map(|d| d.cluster).unwrap_or(4096);
                self.scanning = None;
                if self.sort_key != SortKey::Size || !self.descending || !self.dirs_first {
                    self.resort();
                }
                self.rows_dirty = true;
                // Drive free space may have changed.
                if let Some(d) = self.drives.iter_mut().find(|d| d.letter == letter) {
                    if let Some(n) = win::drive_info(letter) {
                        *d = n;
                    }
                }
            }
            Ok(Err(e)) => {
                self.status = format!("Scan failed: {e}");
                self.scanning = None;
            }
            Err(_) => ctx.request_repaint_after(std::time::Duration::from_millis(100)),
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            let busy = self.scanning.is_some();
            let cur = self.drives.get(self.drive_ix).map(|d| d.display()).unwrap_or_else(|| "No drives".into());
            egui::ComboBox::from_id_salt("drive")
                .width(320.0)
                .selected_text(cur)
                .show_ui(ui, |ui| {
                    for (i, d) in self.drives.iter().enumerate() {
                        ui.selectable_value(&mut self.drive_ix, i, d.display());
                    }
                });
            if ui.add_enabled(!busy, egui::Button::new("🔍 Scan")).on_hover_text("Uses the cached results and only re-reads files that changed since the last scan (NTFS, administrator)").clicked() {
                self.start_scan(false);
            }
            if ui.add_enabled(!busy, egui::Button::new("⟳ Full rescan")).on_hover_text("Ignore the cache and read everything again").clicked() {
                self.start_scan(true);
            }
            if ui.button("↻ Drives").on_hover_text("Refresh the drive list").clicked() {
                let cur = self.drives.get(self.drive_ix).map(|d| d.letter);
                self.drives = win::list_drives();
                self.drive_ix = cur.and_then(|c| self.drives.iter().position(|d| d.letter == c)).unwrap_or(0);
            }
            ui.separator();
            ui.selectable_value(&mut self.view, View::Tree, "Folder tree");
            ui.selectable_value(&mut self.view, View::Largest, "Largest files");
            ui.separator();
            if ui.checkbox(&mut self.dirs_first, "Folders first").changed() {
                self.resort();
            }
            if !self.is_admin {
                ui.separator();
                ui.colored_label(egui::Color32::from_rgb(220, 160, 40), "⚠ Not administrator: using the slower folder walk.");
                if ui.button("🛡 Restart as administrator").clicked() {
                    let arg = self.drives.get(self.drive_ix).map(|d| format!("{}:", d.letter)).unwrap_or_default();
                    if win::relaunch_as_admin(&arg) {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        });
    }

    fn table(&mut self, ui: &mut egui::Ui) {
        if self.rows_dirty {
            self.rebuild_rows();
        }
        let Some(tree) = &self.tree else {
            ui.centered_and_justified(|ui| {
                ui.label("Pick a drive and press Scan.");
            });
            return;
        };
        let row_h = 20.0;
        let count = match self.view {
            View::Tree => self.rows.len(),
            View::Largest => self.largest.len(),
        };
        let mut toggle: Option<u32> = None;
        let mut select: Option<u32> = None;
        let mut header_clicks: Vec<SortKey> = Vec::new();
        let mut menu_for: Option<u32> = None;
        let view = self.view;

        TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::initial(460.0).at_least(150.0).clip(true))
            .column(Column::initial(90.0))
            .column(Column::initial(120.0))
            .column(Column::initial(90.0))
            .column(Column::initial(80.0))
            .column(Column::remainder().at_least(120.0))
            .header(22.0, |mut h| {
                for (label, key) in [
                    (if view == View::Tree { "Name" } else { "Path" }, SortKey::Name),
                    ("Size", SortKey::Size),
                    ("% of parent", SortKey::Size),
                    ("On disk", SortKey::Alloc),
                    ("Files", SortKey::Files),
                    ("Modified", SortKey::Modified),
                ] {
                    h.col(|ui| {
                        let arrow = if self.sort_key == key && label != "% of parent" {
                            if self.descending { " ⏷" } else { " ⏶" }
                        } else {
                            ""
                        };
                        let b = egui::Button::new(egui::RichText::new(format!("{label}{arrow}")).strong()).frame(false);
                        if ui.add(b).clicked() && view == View::Tree {
                            header_clicks.push(key);
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(row_h, count, |mut row| {
                    let (n, depth) = match view {
                        View::Tree => self.rows[row.index()],
                        View::Largest => (self.largest[row.index()], 0),
                    };
                    let node = &tree.nodes[n as usize];
                    row.set_selected(self.selected == Some(n));
                    row.col(|ui| {
                        if view == View::Tree {
                            ui.add_space(depth as f32 * 16.0);
                            if node.is_dir && !node.children.is_empty() {
                                let icon = if self.expanded[n as usize] { "⏷" } else { "⏵" };
                                if ui.add(egui::Button::new(icon).frame(false).small()).clicked() {
                                    toggle = Some(n);
                                }
                            } else {
                                ui.add_space(18.0);
                            }
                            let icon = if node.is_dir { "📁" } else { "📄" };
                            ui.label(format!("{icon} {}", node.name));
                        } else {
                            ui.label(tree.path(n));
                        }
                    });
                    row.col(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(fmt_size(node.size));
                        });
                    });
                    row.col(|ui| {
                        let parent_size = if node.parent != NONE { tree.nodes[node.parent as usize].size } else { node.size };
                        let frac = if parent_size > 0 { node.size as f32 / parent_size as f32 } else { 0.0 };
                        let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 14.0), egui::Sense::hover());
                        let p = ui.painter();
                        p.rect_filled(rect, 2.0, ui.visuals().extreme_bg_color);
                        let mut fill = rect;
                        fill.set_width(rect.width() * frac.clamp(0.0, 1.0));
                        let color = if node.is_dir { egui::Color32::from_rgb(70, 130, 200) } else { egui::Color32::from_rgb(110, 170, 110) };
                        p.rect_filled(fill, 2.0, color);
                        p.text(rect.center(), egui::Align2::CENTER_CENTER, format!("{:.1}%", frac * 100.0), egui::FontId::proportional(11.0), ui.visuals().strong_text_color());
                    });
                    row.col(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(fmt_size(node.alloc));
                        });
                    });
                    row.col(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(if node.is_dir { format!("{}", node.files) } else { String::new() });
                        });
                    });
                    row.col(|ui| {
                        ui.label(fmt_filetime(node.mtime));
                    });
                    let resp = row.response();
                    if resp.clicked() {
                        select = Some(n);
                    }
                    if resp.double_clicked() && node.is_dir && view == View::Tree {
                        toggle = Some(n);
                    }
                    if resp.secondary_clicked() {
                        select = Some(n);
                    }
                    if resp.secondary_clicked() {
                        menu_for = Some(n);
                    }
                });
            });

        for key in header_clicks {
            if self.sort_key == key {
                self.descending = !self.descending;
            } else {
                self.sort_key = key;
                self.descending = key != SortKey::Name;
            }
            self.resort();
        }
        if let Some(n) = select {
            self.selected = Some(n);
        }
        if menu_for.is_some() {
            self.menu_for = menu_for;
        }
        if let Some(n) = toggle {
            self.expanded[n as usize] = !self.expanded[n as usize];
            self.rows_dirty = true;
        }
        self.keyboard(ui);
    }

    /// Show the Windows right-click menu for a row and carry out our own actions.
    fn run_menu(&mut self, n: u32) {
        let Some(t) = &self.tree else { return };
        let busy = self.scanning.is_some() || self.op.is_some();
        let path = t.path(n);
        let node = &t.nodes[n as usize];
        let is_dir = node.is_dir;
        match crate::shellmenu::show(&path, is_dir, n != t.root && !busy) {
            MenuAction::Refresh if !busy => {
                if n == t.root {
                    self.start_scan(false);
                } else {
                    self.start_refresh(n, path);
                }
            }
            MenuAction::Refresh => self.status = "Wait for the current scan to finish first.".into(),
            MenuAction::Delete => self.confirm_delete = Some(n),
            MenuAction::CopyPath => {
                self.copy_request = Some(path);
            }
            MenuAction::OpenInExplorer => win::open_in_explorer(&path, is_dir && n == t.root),
            MenuAction::ShellCommand | MenuAction::None => {}
        }
    }

    fn start_refresh(&mut self, n: u32, path: String) {
        let (tx, rx) = channel();
        let cluster = self.cluster;
        let label = format!("Refreshing {path}");
        std::thread::spawn(move || {
            let p = AtomicU64::new(0);
            let sub = crate::walk::scan(std::path::Path::new(&path), &path, cluster, &p);
            let _ = tx.send(OpDone::Refreshed(n, sub));
        });
        self.op = Some((label, rx));
    }

    fn start_delete(&mut self, n: u32) {
        let Some(t) = &self.tree else { return };
        let path = t.path(n);
        let (tx, rx) = channel();
        let label = format!("Moving {path} to the Recycle Bin");
        std::thread::spawn(move || {
            let _ = tx.send(OpDone::Deleted(n, crate::shellmenu::recycle(&path)));
        });
        self.op = Some((label, rx));
    }

    fn poll_op(&mut self, ctx: &egui::Context) {
        let Some((_, rx)) = &self.op else { return };
        let done = match rx.try_recv() {
            Ok(d) => d,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return;
            }
            Err(_) => {
                self.op = None;
                return;
            }
        };
        self.op = None;
        let Some(t) = &mut self.tree else { return };
        match done {
            OpDone::Deleted(n, Ok(true)) => {
                self.status = format!("Moved {} to the Recycle Bin.", t.nodes[n as usize].name);
                t.remove(n);
                if self.selected == Some(n) {
                    self.selected = None;
                }
                let anc = t.ancestors(n);
                t.sort_some(&anc, self.sort_key, self.descending, self.dirs_first);
                self.largest = t.largest_files(1000);
            }
            OpDone::Deleted(n, Ok(false)) => {
                self.status = format!("{} was not deleted (cancelled, or still in use).", t.nodes[n as usize].name);
            }
            OpDone::Deleted(_, Err(e)) => self.status = e,
            OpDone::Refreshed(n, sub) => {
                let first_new = t.nodes.len() as u32;
                t.graft(n, sub);
                let mut which: Vec<u32> = (first_new..t.nodes.len() as u32).collect();
                which.push(n);
                which.extend(t.ancestors(n));
                t.sort_some(&which, self.sort_key, self.descending, self.dirs_first);
                self.expanded.resize(t.nodes.len(), false);
                self.largest = t.largest_files(1000);
                self.status = format!("Refreshed {}.", t.path(n));
            }
        }
        self.rows_dirty = true;
    }

    fn delete_dialog(&mut self, ctx: &egui::Context) {
        let Some(n) = self.confirm_delete else { return };
        let Some(t) = &self.tree else { return };
        let node = &t.nodes[n as usize];
        let path = t.path(n);
        let what = if node.is_dir {
            format!("this folder ({}, {} files)", fmt_size(node.size), node.files)
        } else {
            format!("this file ({})", fmt_size(node.size))
        };
        let mut choice: Option<bool> = None;
        let resp = egui::Modal::new(egui::Id::unique("confirm-delete")).show(ctx, |ui| {
            ui.set_max_width(520.0);
            ui.heading("Move to Recycle Bin?");
            ui.add_space(6.0);
            ui.label(format!("Are you sure you want to move {what} to the Recycle Bin?"));
            ui.add_space(4.0);
            ui.label(egui::RichText::new(&path).monospace());
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("🗑 Move to Recycle Bin").clicked() {
                    choice = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    choice = Some(false);
                }
            });
        });
        if resp.should_close() && choice.is_none() {
            choice = Some(false);
        }
        match choice {
            Some(true) => {
                self.confirm_delete = None;
                self.start_delete(n);
            }
            Some(false) => self.confirm_delete = None,
            None => {}
        }
    }

    fn keyboard(&mut self, ui: &egui::Ui) {
        if self.view != View::Tree {
            return;
        }
        let Some(sel) = self.selected else { return };
        let (right, left) = ui.input(|i| (i.key_pressed(egui::Key::ArrowRight), i.key_pressed(egui::Key::ArrowLeft)));
        let (down, up) = ui.input(|i| (i.key_pressed(egui::Key::ArrowDown), i.key_pressed(egui::Key::ArrowUp)));
        if right && !self.expanded[sel as usize] {
            self.expanded[sel as usize] = true;
            self.rows_dirty = true;
        }
        if left && self.expanded[sel as usize] {
            self.expanded[sel as usize] = false;
            self.rows_dirty = true;
        }
        if ui.input(|i| i.key_pressed(egui::Key::Delete)) && self.confirm_delete.is_none() && self.op.is_none() {
            if self.tree.as_ref().is_some_and(|t| t.root != sel) {
                self.confirm_delete = Some(sel);
            }
        }
        if down || up {
            if let Some(pos) = self.rows.iter().position(|r| r.0 == sel) {
                let np = if down { (pos + 1).min(self.rows.len() - 1) } else { pos.saturating_sub(1) };
                self.selected = Some(self.rows[np].0);
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_scan(&ctx);
        self.poll_op(&ctx);
        if let Some(p) = self.copy_request.take() {
            ctx.copy_text(p);
        }

        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(4.0);
            self.top_bar(ui);
            ui.add_space(4.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            if let Some((label, _)) = &self.op {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(label);
                });
            } else if let Some(s) = &self.scanning {
                let phase = s.progress.phase.lock().unwrap().clone();
                let done = s.progress.done.load(std::sync::atomic::Ordering::Relaxed);
                let total = s.progress.total.load(std::sync::atomic::Ordering::Relaxed);
                ui.horizontal(|ui| {
                    ui.spinner();
                    if total > 0 {
                        ui.add(egui::ProgressBar::new(done as f32 / total as f32).desired_width(240.0).show_percentage());
                        ui.label(format!("{phase}: {done} / {total}"));
                    } else {
                        ui.label(format!("{phase}… {done} items"));
                    }
                });
            } else {
                let sel = self.selected.and_then(|n| self.tree.as_ref().map(|t| t.path(n)));
                ui.horizontal(|ui| {
                    ui.label(&self.status);
                    if let Some(p) = sel {
                        ui.separator();
                        ui.label(p);
                    }
                });
            }
        });
        egui::CentralPanel::default().show(ui, |ui| {
            self.table(ui);
        });
        self.delete_dialog(&ctx);
        if let Some(n) = self.menu_for.take() {
            self.run_menu(n);
        }
    }
}

pub fn run(initial: Option<char>) -> eframe::Result {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("WhatsEatingMyDrive").with_inner_size([1200.0, 760.0]),
        ..Default::default()
    };
    eframe::run_native("WhatsEatingMyDrive", opts, Box::new(move |_cc| Ok(Box::new(App::new(initial)))))
}
