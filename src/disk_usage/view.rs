use super::{Entry, Request, Session, Stats, Update};
use crate::model::display_path;
use crate::scroll::Floating;
use eframe::egui::{self, Align2, FontId, Rect, pos2, vec2};
use std::{
    collections::{BTreeMap, HashMap},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
};
use windows::{Win32::Storage::FileSystem::GetDiskFreeSpaceExW, core::PCWSTR};

mod treemap;

#[derive(Default, Clone, Copy, PartialEq, Eq, Hash)]
enum Mode {
    #[default]
    Map,
    Tree,
}

fn size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut n = bytes as f64;
    for unit in ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] {
        n /= 1024.0;
        if n < 1024.0 {
            return format!("{n:.1} {unit}");
        }
    }
    unreachable!()
}

struct Drive {
    root: PathBuf,
    capacity: Option<(u64, u64)>,
}

fn drives() -> Vec<Drive> {
    crate::global_search::local_roots()
        .into_iter()
        .map(|root| {
            let name: Vec<_> = root.as_os_str().encode_wide().chain(Some(0)).collect();
            let (mut total, mut free) = (0, 0);
            let capacity = unsafe {
                GetDiskFreeSpaceExW(
                    PCWSTR(name.as_ptr()),
                    None,
                    Some(&mut total),
                    Some(&mut free),
                )
            }
            .ok()
            .map(|()| (total, free));
            Drive { root, capacity }
        })
        .collect()
}

struct Branch {
    parent: Option<usize>,
    path: PathBuf,
    stats: Stats,
    rows: Vec<Entry>,
    loading: bool,
    expanded: BTreeMap<usize, usize>,
}

impl Branch {
    fn new(path: PathBuf, stats: Stats) -> Self {
        Self {
            parent: None,
            path,
            stats,
            rows: Vec::new(),
            loading: true,
            expanded: BTreeMap::new(),
        }
    }

    // Only one row per ancestor changes. Preserve expansion by stable directory ID.
    fn replace(&mut self, row: usize, new: Option<Entry>) {
        let removed = self.rows.remove(row);
        let inserted = new.map(|entry| {
            let pos = self.rows.partition_point(|e| e.order(&entry).is_lt());
            self.rows.insert(pos, entry);
            pos
        });
        if !self.expanded.is_empty() {
            self.expanded = std::mem::take(&mut self.expanded)
                .into_iter()
                .filter_map(|(index, id)| {
                    if index == row {
                        return inserted
                            .filter(|&p| self.rows[p].id == removed.id)
                            .map(|p| (p, id));
                    }
                    let shifted = index - usize::from(index > row);
                    Some((
                        shifted + usize::from(inserted.is_some_and(|pos| pos <= shifted)),
                        id,
                    ))
                })
                .collect();
        }
    }
}

// A run represents consecutive siblings, not a row per file. Only expansion
// points split a run, so even opening a huge folder does not flatten its rows.
struct Run {
    start: usize,
    parent: usize,
    first: usize,
    depth: usize,
}

#[derive(Default)]
struct TreeView {
    branches: HashMap<usize, Branch>,
    runs: Vec<Run>,
    count: usize,
    focus: treemap::Focus,
    trail: Vec<treemap::Focus>,
    selected: Option<(usize, usize)>,
    pending: Option<(usize, usize)>,
}

impl TreeView {
    fn apply_change(&mut self, replacement: Option<Entry>) {
        let (mut id, mut row) = self.pending.take().unwrap();
        let branch = &self.branches[&id];
        let old = &branch.rows[row];
        let removed = old.contribution();
        let added = replacement
            .as_ref()
            .map(Entry::contribution)
            .unwrap_or_default();
        if old.id.is_some() {
            let target = branch.path.join(&old.path);
            let mut retired = Vec::new();
            self.branches.retain(|_, branch| {
                if !branch.path.starts_with(&target) {
                    return true;
                }
                retired.push(std::mem::take(&mut branch.rows));
                false
            });
            if retired.iter().map(Vec::len).sum::<usize>() > 4096 {
                thread::spawn(move || drop(retired));
            }
        }
        let mut change = replacement;
        loop {
            let branch = self.branches.get_mut(&id).unwrap();
            branch.replace(row, change);
            branch.stats.subtract(removed);
            branch.stats.add(added);
            let Some(parent) = branch.parent else { break };
            let stats = branch.stats;
            let rows = &self.branches[&parent].rows;
            row = rows.iter().position(|e| e.id == Some(id)).unwrap();
            change = Some(Entry {
                path: rows[row].path.clone(),
                id: Some(id),
                stats,
            });
            id = parent;
        }
        self.selected = None;
        self.reset_focus();
        self.layout();
    }

    fn layout(&mut self) {
        self.runs.clear();
        self.count = 0;
        let mut stack = vec![(0, 0, 0)];
        while let Some((parent, first, depth)) = stack.pop() {
            let branch = &self.branches[&parent];
            if first >= branch.rows.len() {
                continue;
            }
            self.runs.push(Run {
                start: self.count,
                parent,
                first,
                depth,
            });
            if let Some((&row, &child)) = branch.expanded.range(first..).next() {
                self.count += row + 1 - first;
                stack.push((parent, row + 1, depth));
                stack.push((child, 0, depth + 1));
            } else {
                self.count += branch.rows.len() - first;
            }
        }
    }

    fn row(&self, index: usize) -> (usize, usize, usize) {
        let run = &self.runs[self.runs.partition_point(|run| run.start <= index) - 1];
        (run.parent, run.first + index - run.start, run.depth)
    }

    fn toggle(&mut self, parent: usize, row: usize, session: &Session) {
        let branch = self.branches.get_mut(&parent).unwrap();
        let entry = &branch.rows[row];
        let Some(id) = entry.id else { return };
        if branch.expanded.remove(&row).is_none() {
            branch.expanded.insert(row, id);
            self.load(parent, row, id, session);
        }
        self.layout();
    }

    fn load(&mut self, parent: usize, row: usize, id: usize, session: &Session) {
        if !self.branches.contains_key(&id) {
            let branch = &self.branches[&parent];
            let entry = &branch.rows[row];
            let mut child = Branch::new(branch.path.join(&entry.path), entry.stats);
            child.parent = Some(parent);
            self.branches.insert(id, child);
            let _ = session.requests.send(Request::List(id));
        }
    }
}

struct Confirmation {
    parent: usize,
    row: usize,
    path: PathBuf,
    identity: crate::files::FileIdentity,
}

#[derive(Default)]
pub(crate) struct DiskUsage {
    pub open: bool,
    drives: Vec<Drive>,
    discovery: Option<mpsc::Receiver<Vec<Drive>>>,
    picker: Option<mpsc::Receiver<Option<PathBuf>>>,
    root: Option<PathBuf>,
    session: Option<Session>,
    stats: Stats,
    status: String,
    method: String,
    warning: String,
    tree: TreeView,
    confirmation: Option<Confirmation>,
    operation: Option<crate::files::Operation>,
    deleting: Option<PathBuf>,
    notice: String,
    mode: Mode,
    reset_scroll: bool,
}

impl DiskUsage {
    pub fn open(&mut self, ctx: &egui::Context) {
        self.open = true;
        let (tx, rx) = mpsc::channel();
        self.discovery = Some(rx);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let _ = tx.send(drives());
            ctx.request_repaint();
        });
    }

    pub fn close(&mut self) {
        self.open = false;
        self.picker = None;
        self.discovery = None;
        self.stop();
        self.root = None;
    }

    fn stop(&mut self) {
        self.session = None;
        self.status = "已停止".into();
        self.stats = Stats::default();
        self.warning.clear();
        self.confirmation = None;
        self.notice.clear();
        self.reset_scroll = true;
        let old = std::mem::take(&mut self.tree);
        if old.count > 4096 || old.branches.len() > 1 {
            thread::spawn(move || drop(old));
        }
    }

    fn start(&mut self, root: PathBuf, ctx: &egui::Context) {
        self.stop();
        self.status = "正在扫描…".into();
        self.method = "目录枚举".into();
        self.session = Some(Session::start(root.clone(), ctx.clone()));
        self.root = Some(root);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.discovery
            && let Ok(drives) = rx.try_recv()
        {
            self.drives = drives;
            self.discovery = None;
        }
        if let Some(rx) = &self.picker
            && let Ok(path) = rx.try_recv()
        {
            self.picker = None;
            if let Some(path) = path {
                self.start(path, ctx);
            }
        }
        let Some(session) = &self.session else { return };
        while let Ok(update) = session.updates.try_recv() {
            match update {
                Ok(Update::Changed(replacement, warning)) => {
                    self.tree.apply_change(replacement);
                    self.stats = self.tree.branches[&0].stats;
                    if !warning.is_empty() {
                        self.warning = warning;
                    }
                }
                Ok(Update::Unchanged(error)) => {
                    self.tree.pending = None;
                    self.warning = error;
                }
                Ok(Update::Method(method)) => {
                    self.method = method;
                    self.stats = Stats::default();
                }
                Ok(Update::Progress(stats)) => self.stats = stats,
                Ok(Update::Ready(stats, warning)) => {
                    self.stats = stats;
                    self.warning = warning;
                    self.tree
                        .branches
                        .insert(0, Branch::new(self.root.clone().unwrap(), stats));
                    self.status = "扫描完成".into();
                }
                Ok(Update::Children(id, rows, _, warning)) => {
                    // A late response can belong to a branch removed by a deletion.
                    let Some(branch) = self.tree.branches.get_mut(&id) else {
                        continue;
                    };
                    branch.rows = rows;
                    branch.loading = false;
                    if !warning.is_empty() {
                        self.warning = warning;
                    }
                    self.tree.layout();
                }
                Err(error) => {
                    self.stop();
                    self.status = "扫描失败".into();
                    self.warning = error;
                    break;
                }
            }
        }
    }

    pub fn take_operation(&mut self) -> Option<(&Path, crate::files::Operation)> {
        Some((self.deleting.as_deref()?, self.operation.take()?))
    }

    pub fn operation_progress(&mut self, message: &str) {
        if self.deleting.is_some() && self.tree.pending.is_some() {
            message.clone_into(&mut self.notice);
        }
    }

    pub fn operation_finished(&mut self, result: &Result<String, String>) -> Option<PathBuf> {
        let path = self.deleting.take()?;
        // A new scan owns different IDs; never replay the old patch against it.
        if let Some((parent, row)) = self.tree.pending {
            self.notice = match result {
                Ok(message) | Err(message) => message.clone(),
            };
            let old = self.tree.branches[&parent].rows[row].clone();
            if self
                .session
                .as_ref()
                .unwrap()
                .requests
                .send(Request::Reconcile {
                    parent,
                    old,
                    failed: result.is_err(),
                })
                .is_err()
            {
                self.tree.pending = None;
                self.warning = "扫描会话已结束，请按 F5 重扫".into();
            }
        }
        Some(path)
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        current: Option<&Path>,
        busy: bool,
    ) -> Option<(PathBuf, bool)> {
        if !self.open {
            return None;
        }
        self.poll(ctx);
        let mut locate = None;
        let confirming = self.confirmation.is_some();
        let response = egui::Modal::new(egui::Id::unique("disk-usage")).show(ctx, |ui| {
            let inner = ctx.content_rect().size() * 0.9
                - egui::Frame::popup(ui.style()).total_margin().sum();
            ui.set_width(inner.x);
            ui.set_height(inner.y);
            let compact = inner.x < 1050.;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = if compact { 4. } else { 6. };
                if !compact || self.root.is_none() {
                    ui.heading("磁盘占用");
                }
                if let Some(path) = current
                    && ui
                        .button(if compact {
                            "当前"
                        } else {
                            "扫描当前目录"
                        })
                        .on_hover_text(display_path(path))
                        .clicked()
                {
                    self.start(path.to_owned(), ctx);
                }
                if ui
                    .add_enabled(
                        self.picker.is_none(),
                        crate::theme::primary(
                            ui,
                            if compact {
                                "目录…"
                            } else {
                                "选择目录…"
                            },
                        ),
                    )
                    .clicked()
                {
                    let (tx, rx) = mpsc::channel();
                    self.picker = Some(rx);
                    let ctx = ctx.clone();
                    thread::spawn(move || {
                        let _ = tx.send(rfd::FileDialog::new().set_title("扫描目录").pick_folder());
                        ctx.request_repaint();
                    });
                }
                if self.root.is_some()
                    && ui
                        .button(if compact { "磁盘" } else { "选择磁盘" })
                        .clicked()
                {
                    self.stop();
                    self.root = None;
                    self.open(ctx);
                }
                if !self.tree.branches.is_empty() {
                    ui.separator();
                    ui.selectable_value(&mut self.mode, Mode::Map, "占用图");
                    ui.selectable_value(&mut self.mode, Mode::Tree, "目录树");
                    if self.mode == Mode::Map {
                        self.map_controls(
                            ui,
                            !busy && !confirming && self.tree.pending.is_none(),
                            compact,
                        );
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button(if compact { "关闭" } else { "关闭  Esc" })
                        .clicked()
                    {
                        self.open = false;
                    }
                    if let Some(root) = &self.root {
                        if self.session.is_some() && self.tree.branches.is_empty() {
                            if ui.button("停止扫描").clicked() {
                                self.stop();
                            }
                            ui.spinner();
                        } else if ui
                            .button(if compact {
                                "重扫"
                            } else {
                                "重新扫描  F5"
                            })
                            .clicked()
                            || (!confirming && ui.input(|i| i.key_pressed(egui::Key::F5)))
                        {
                            self.start(root.clone(), ctx);
                        }
                        self.status_bar(ui);
                    }
                });
            });
            ui.separator();
            if self.root.is_some() {
                if !self.tree.branches.is_empty() {
                    let height = ui.available_height();
                    locate = match self.mode {
                        Mode::Map => self.treemap(ui, height),
                        Mode::Tree => self.table(ui, height - 24. - ui.spacing().item_spacing.y),
                    };
                }
            } else {
                ui.label("选择磁盘或目录开始扫描，关闭窗口即停止");
                let height = ui.available_height();
                let mut selected = None;
                egui::ScrollArea::vertical()
                    .max_height(height)
                    .min_scrolled_height(height.min(190.0))
                    .overlay(ui)
                    .show(|ui| {
                        if self.discovery.is_some() {
                            ui.spinner();
                        } else if self.drives.is_empty() {
                            ui.weak("未找到本地磁盘，请选择目录。");
                        }
                        for drive in &self.drives {
                            egui::Frame::group(ui.style())
                                .fill(ui.visuals().faint_bg_color)
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.heading(display_path(&drive.root));
                                        if let Some((total, free)) = drive.capacity {
                                            let used = total.saturating_sub(free);
                                            let fraction = used as f32 / total.max(1) as f32;
                                            ui.scope(|ui| {
                                                ui.visuals_mut().extreme_bg_color =
                                                    ui.visuals().text_edit_bg_color();
                                                ui.add(
                                                    egui::ProgressBar::new(fraction)
                                                        .fill(ui.visuals().hyperlink_color)
                                                        .desired_height(4.0)
                                                        .corner_radius(2)
                                                        .desired_width(if compact {
                                                            96.0
                                                        } else {
                                                            160.0
                                                        }),
                                                );
                                            });
                                            ui.strong(format!("{:.0}%", fraction * 100.0));
                                            ui.label(format!(
                                                "已用 {}   /   {}     可用 {}",
                                                size(used),
                                                size(total),
                                                size(free)
                                            ));
                                        } else {
                                            ui.weak("无法获取容量");
                                        }
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui
                                                    .add(crate::theme::primary(ui, "扫描磁盘"))
                                                    .clicked()
                                                {
                                                    selected = Some(drive.root.clone());
                                                }
                                            },
                                        );
                                    });
                                });
                        }
                    });
                if let Some(path) = selected {
                    self.start(path, ctx);
                }
            }
        });
        if let Some(confirmation) = self.confirmation.take() {
            let mut cancel = false;
            let dialog = egui::Modal::new(egui::Id::unique("disk-delete")).show(ctx, |ui| {
                ui.set_width((ctx.content_rect().width() * 0.65).min(620.));
                ui.heading("永久删除选中项？");
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    "不经过回收站，删除后无法撤销。",
                );
                egui::ScrollArea::vertical()
                    .max_height(150.)
                    .overlay(ui)
                    .show(|ui| {
                        ui.label(display_path(&confirmation.path));
                    });
                ui.label("删除目录时会同时删除其中的全部内容，包括图中未显示的项目。");
                ui.horizontal(|ui| {
                    cancel = ui.button("取消").clicked();
                    ui.add_enabled(
                        !busy,
                        egui::Button::new(
                            egui::RichText::new("确认永久删除").color(ui.visuals().error_fg_color),
                        ),
                    )
                    .clicked()
                })
                .inner
            });
            if dialog.inner {
                use crate::files::Operation;
                let Confirmation {
                    parent,
                    row,
                    path,
                    identity,
                } = confirmation;
                self.tree.selected = None;
                let stats = self.tree.branches[&parent].rows[row].contribution();
                let total = stats.files + stats.folders + stats.links;
                self.deleting = Some(path.clone());
                self.tree.pending = Some((parent, row));
                self.operation = Some(Operation::Checked(
                    vec![(path.clone(), identity)],
                    Box::new(Operation::DiskDelete { path, total }),
                ));
                self.notice = "正在永久删除…".into();
            } else if !cancel && !dialog.should_close() {
                self.confirmation = Some(confirmation);
            }
        }
        if (!confirming && response.should_close()) || !self.open || locate.is_some() {
            self.close();
        }
        locate
    }

    fn status_bar(&self, ui: &mut egui::Ui) {
        let Some(root) = &self.root else { return };
        if let Some(path) = &self.deleting
            && self.tree.pending.is_some()
        {
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.spinner();
                ui.add(egui::Label::new(&self.notice).truncate())
                    .on_hover_ui(|ui| {
                        ui.label(&self.notice);
                        ui.label(display_path(path));
                    });
            });
            return;
        }
        let stats = self.stats;
        let summary = format!(
            "占用 {}   大小 {}   {} 文件   {} 目录",
            size(stats.allocated),
            size(stats.bytes),
            stats.files,
            stats.folders
        );
        let path = if self.mode == Mode::Map {
            self.map_status()
        } else {
            None
        }
        .unwrap_or_else(|| display_path(root));
        let text = if !self.notice.is_empty() {
            format!("{}   {path}   {summary}", self.notice)
        } else if self.tree.branches.is_empty() {
            format!("{}   {summary}   {path}", self.status)
        } else if self.tree.selected.is_some() && self.mode == Mode::Map {
            format!("{path}   ·   {summary}")
        } else {
            format!("{summary}   {path}")
        };
        if !self.warning.is_empty() {
            ui.colored_label(ui.visuals().warn_fg_color, "!")
                .on_hover_text(&self.warning);
        }
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            if self.method == "MFT" {
                ui.colored_label(ui.visuals().hyperlink_color, "MFT")
                    .on_hover_text("顺序读取 NTFS 主文件表");
            }
            ui.add(egui::Label::new(&text).truncate())
                .on_hover_ui(|ui| {
                    ui.label(text);
                    ui.weak(&self.method);
                });
        });
    }

    fn table(&mut self, ui: &mut egui::Ui, height: f32) -> Option<(PathBuf, bool)> {
        let mut toggle = None;
        let mut locate = None;
        let total = self.tree.count;
        let (header, _) =
            ui.allocate_exact_size(vec2(ui.available_width(), 24.0), egui::Sense::hover());
        ui.painter()
            .rect_filled(header, crate::theme::RADIUS, ui.visuals().faint_bg_color);
        let right = header.right() - 18.0;
        let share = "占父目录";
        for (x, label) in [
            (right - 320.0, share),
            (right - 208.0, "磁盘占用"),
            (right - 98.0, "文件大小"),
            (right, "文件数"),
        ] {
            ui.painter().text(
                pos2(x, header.center().y),
                Align2::RIGHT_CENTER,
                label,
                FontId::proportional(13.0),
                ui.visuals().weak_text_color(),
            );
        }
        ui.painter().text(
            header.left_center() + vec2(8.0, 0.0),
            Align2::LEFT_CENTER,
            "名称",
            FontId::proportional(13.0),
            ui.visuals().weak_text_color(),
        );
        if total == 0 {
            ui.allocate_ui(vec2(ui.available_width(), height), |ui| {
                ui.weak(if self.tree.branches[&0].loading {
                    "正在读取明细…"
                } else {
                    "没有可显示的项目"
                });
            });
            return None;
        }
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt("disk-rows")
            .max_height(height)
            .auto_shrink([false, false]);
        if std::mem::take(&mut self.reset_scroll) {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        scroll.overlay(ui).show_rows(24.0, total, |ui, rows| {
            for index in rows {
                let (parent, row, depth) = self.tree.row(index);
                let branch = &self.tree.branches[&parent];
                let entry = &branch.rows[row];
                let directory = entry.id.is_some();
                let expanded = directory && branch.expanded.contains_key(&row);
                let stats = entry.stats;
                let ratio =
                    (stats.allocated as f32 / branch.stats.allocated.max(1) as f32).min(1.0);
                let (rect, response) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 24.0), egui::Sense::click());
                let y = rect.center().y;
                let accent = ui.visuals().hyperlink_color;
                let fg = ui.visuals().text_color();
                let paint = ui.painter();
                if response.hovered() {
                    paint.rect_filled(
                        rect,
                        crate::theme::RADIUS,
                        ui.visuals().widgets.hovered.weak_bg_fill,
                    );
                }
                let x =
                    rect.left() + 12.0 + (depth as f32 * 16.0).min((rect.width() - 570.0).max(0.0));
                if directory {
                    crate::app::paint_chevron(paint, pos2(x, y), expanded);
                }
                let name = entry.path.to_string_lossy().into_owned();
                let bar = Rect::from_center_size(pos2(right - 435.0, y), vec2(100.0, 4.0));
                let mut name_rect = rect;
                name_rect.max.x = bar.left() - 6.0;
                let loading = entry
                    .id
                    .and_then(|id| self.tree.branches.get(&id))
                    .is_some_and(|b| b.loading);
                let label = if loading {
                    format!("读取中…  {name}")
                } else if stats.skipped > 0 {
                    format!("部分未读  {name}")
                } else {
                    name
                };
                ui.painter_at(name_rect).text(
                    pos2(x + 12.0, y),
                    Align2::LEFT_CENTER,
                    &label,
                    FontId::proportional(14.0),
                    if directory { accent } else { fg },
                );
                paint.rect_filled(bar, 2, ui.visuals().text_edit_bg_color());
                if ratio > 0.0 {
                    paint.rect_filled(
                        Rect::from_min_size(
                            bar.min,
                            vec2((bar.width() * ratio).max(1.0), bar.height()),
                        ),
                        2,
                        accent,
                    );
                }
                for (x, value) in [
                    (right - 320.0, format!("{:.1}%", ratio * 100.0)),
                    (right - 208.0, size(stats.allocated)),
                    (right - 98.0, size(stats.bytes)),
                    (right, stats.files.to_string()),
                ] {
                    paint.text(
                        pos2(x, y),
                        Align2::RIGHT_CENTER,
                        value,
                        FontId::proportional(14.0),
                        fg,
                    );
                }
                let path = || branch.path.join(&entry.path);
                response
                    .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &label));
                if response.clicked() && directory {
                    toggle = Some((parent, row));
                }
                if response.double_clicked() && !directory {
                    locate = Some((path(), false));
                }
                entry_menu(response, entry, path, &mut locate);
            }
        });
        if let Some((parent, row)) = toggle {
            self.tree
                .toggle(parent, row, self.session.as_ref().unwrap());
        }
        locate
    }
}

fn entry_menu(
    response: egui::Response,
    entry: &Entry,
    path: impl Fn() -> PathBuf,
    locate: &mut Option<(PathBuf, bool)>,
) {
    response.context_menu(|ui| {
        if ui.button("在面板中定位").clicked() {
            *locate = Some((path(), entry.id.is_some()));
            ui.close();
        }
        if ui.button("复制路径").clicked() {
            ui.ctx().copy_text(display_path(&path()));
            ui.close();
        }
    });
    response.on_hover_ui(|ui| {
        let stats = entry.stats;
        ui.label(display_path(&path()));
        ui.weak(format!(
            "占用 {}，大小 {}，{} 个文件，{} 个子目录",
            size(stats.allocated),
            size(stats.bytes),
            stats.files,
            stats.folders
        ));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn disk_usage_modal_expands_collapses_and_locates() {
        let temp = tempfile::tempdir().unwrap();
        let child = temp.path().join("Assets");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(child.join("large.bin"), vec![1; 9000]).unwrap();
        let ctx = egui::Context::default();
        crate::theme::Theme::Vscode.apply(&ctx);
        let mut view = DiskUsage::default();
        view.open(&ctx);
        let _ = crate::test_frame(&ctx, Default::default(), |_| {
            view.show(&ctx, Some(temp.path()), false);
        });
        assert!(view.root.is_none() && view.session.is_none());
        view.start(temp.path().to_owned(), &ctx);
        let cancel = view.session.as_ref().unwrap().cancel.clone();
        let wait = |view: &mut DiskUsage, count| {
            let start = Instant::now();
            while view.tree.count != count {
                view.poll(&ctx);
                assert!(
                    start.elapsed() < Duration::from_secs(3),
                    "{} {}",
                    view.status,
                    view.warning
                );
                thread::yield_now();
            }
        };
        wait(&mut view, 1);
        let time = std::cell::Cell::new(0.0);
        let frame = |view: &mut DiskUsage, events| {
            time.set(time.get() + 0.02);
            let mut result = None;
            let output = crate::test_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(850., 540.))),
                    time: Some(time.get()),
                    events,
                    ..Default::default()
                },
                |_| {
                    result = view.show(&ctx, None, false);
                },
            );
            let labels: HashMap<_, _> = output
                .shapes
                .iter()
                .filter_map(|shape| {
                    if let egui::Shape::Text(t) = &shape.shape {
                        Some((t.galley.job.text.clone(), t.pos + vec2(4., 6.)))
                    } else {
                        None
                    }
                })
                .collect();
            (labels, result)
        };
        let click = |view: &mut DiskUsage, pos| {
            let mut action = None;
            for pressed in [true, false] {
                let (_, result) = frame(
                    view,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            pressed,
                            button: egui::PointerButton::Primary,
                            modifiers: Default::default(),
                        },
                    ],
                );
                action = action.or(result);
            }
            action
        };
        frame(&mut view, vec![]);
        let start = Instant::now();
        while view.tree.branches.len() < 2 || view.tree.branches.values().any(|b| b.loading) {
            frame(&mut view, vec![]);
            view.poll(&ctx);
            assert!(start.elapsed() < Duration::from_secs(3));
        }
        let (labels, _) = frame(&mut view, vec![]);
        assert!(labels.contains_key("large.bin"));
        click(&mut view, labels["large.bin"]);
        let (labels, _) = frame(&mut view, vec![]);
        click(&mut view, labels["永久删除"]);
        let (labels, _) = frame(&mut view, vec![]);
        assert!(labels.contains_key(&display_path(&child.join("large.bin"))));
        click(&mut view, labels["取消"]);
        assert!(view.take_operation().is_none());
        frame(
            &mut view,
            vec![egui::Event::Key {
                key: egui::Key::Delete,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        let (labels, _) = frame(&mut view, vec![]);
        click(&mut view, labels["确认永久删除"]);
        use crate::files::Operation;
        let Some((_, Operation::Checked(guards, op))) = view.take_operation() else {
            panic!("missing guarded operation")
        };
        assert_eq!(guards[0].0, child.join("large.bin"));
        assert!(
            matches!(&*op, Operation::DiskDelete {path,total:1} if path == &child.join("large.bin"))
        );
        std::fs::write(child.join("large.bin"), vec![1; 12000]).unwrap();
        assert!(crate::files::validate_targets(&guards).is_err());
        assert_eq!(
            view.operation_finished(&Err("目标已变化".into())),
            Some(child.join("large.bin"))
        );
        let start = Instant::now();
        while view.tree.pending.is_some() {
            frame(&mut view, vec![]);
            assert!(start.elapsed() < Duration::from_secs(3));
        }
        assert_eq!(view.stats.bytes, 12000);
        time.set(time.get() + 1.);
        let (labels, _) = frame(&mut view, vec![]);
        click(&mut view, labels["Assets"]);
        assert!(view.tree.trail.is_empty());
        click(&mut view, labels["Assets"]);
        assert_eq!(view.tree.trail.len(), 1);
        let (labels, _) = frame(&mut view, vec![]);
        click(&mut view, labels["上一级"]);
        assert!(view.tree.trail.is_empty());
        click(&mut view, labels["目录树"]);
        let (labels, _) = frame(&mut view, vec![]);
        let folder = labels["Assets"];
        click(&mut view, folder);
        wait(&mut view, 2);
        let (labels, _) = frame(&mut view, vec![]);
        assert!(labels.contains_key("large.bin"));
        click(&mut view, folder);
        assert_eq!(view.tree.count, 1);
        click(&mut view, folder);
        let (labels, _) = frame(&mut view, vec![]);
        let file = labels["large.bin"];
        // Keep the previous folder click out of egui's triple-click interval.
        time.set(time.get() + 1.0);
        assert!(click(&mut view, file).is_none());
        assert_eq!(
            click(&mut view, file),
            Some((child.join("large.bin"), false))
        );
        assert!(!view.open && cancel.load(std::sync::atomic::Ordering::Relaxed));
        view.open(&ctx);
        frame(&mut view, vec![]);
        assert!(view.root.is_none() && view.session.is_none());
    }

    #[test]
    fn deleting_a_nested_directory_reorders_expanded_rows_without_rescanning_siblings() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("project");
        let target = parent.join("cache");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(target.join("sub")).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(target.join("sub/file"), vec![1; 65536]).unwrap();
        std::fs::write(other.join("keep"), vec![2; 8192]).unwrap();
        let ctx = egui::Context::default();
        let mut view = DiskUsage::default();
        view.start(tmp.path().to_owned(), &ctx);
        let wait = |view: &mut DiskUsage| {
            let start = Instant::now();
            loop {
                view.poll(&ctx);
                if !view.tree.branches.is_empty()
                    && view.tree.pending.is_none()
                    && !view.tree.branches.values().any(|b| b.loading)
                {
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(3), "{}", view.warning);
                thread::yield_now();
            }
        };
        wait(&mut view);
        let project = view.tree.branches[&0].rows[0].id.unwrap();
        view.tree.toggle(0, 0, view.session.as_ref().unwrap());
        view.tree.toggle(0, 1, view.session.as_ref().unwrap());
        wait(&mut view);
        view.tree.toggle(project, 0, view.session.as_ref().unwrap());
        wait(&mut view);
        let before = view.tree.branches[&0].rows[1].stats.allocated;
        // A full rescan would incorrectly fold this unrelated edit into the current snapshot.
        std::fs::write(other.join("later"), vec![3; 16384]).unwrap();
        view.tree.pending = Some((project, 0));
        view.deleting = Some(target.clone());
        let identity = crate::files::file_identity(&target).unwrap();
        use crate::files::Operation;
        let result = crate::files::operate(
            Operation::Checked(
                vec![(target.clone(), identity)],
                Box::new(Operation::DiskDelete {
                    path: target.clone(),
                    total: 3,
                }),
            ),
            |message| view.operation_progress(&message),
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(view.operation_finished(&result), Some(target.clone()));
        wait(&mut view);
        assert!(!target.exists());
        assert_eq!(
            (
                view.stats.files,
                view.stats.folders,
                view.stats.allocated,
                view.stats.bytes
            ),
            (1, 2, before, 8192)
        );
        assert_eq!(view.tree.branches[&0].rows[0].path, Path::new("other"));
        assert_eq!(view.tree.branches[&0].expanded[&1], project);
        assert!(view.tree.branches[&project].rows.is_empty());
        assert_eq!(view.tree.count, 3);
        assert_eq!(view.tree.branches.len(), 3);
    }

    #[test]
    fn finishing_an_old_deletion_cannot_prune_a_new_scan() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        std::fs::write(second.join("keep"), vec![1; 8192]).unwrap();
        let ctx = egui::Context::default();
        let mut view = DiskUsage::default();
        view.start(first.clone(), &ctx);
        view.tree.pending = Some((0, 0));
        view.deleting = Some(first.join("keep"));
        view.start(second, &ctx);
        assert_eq!(
            view.operation_finished(&Ok("完成".into())),
            Some(first.join("keep"))
        );
        let start = Instant::now();
        while view.tree.count == 0 {
            view.poll(&ctx);
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::yield_now();
        }
        assert_eq!(view.stats.bytes, 8192);
        assert_eq!(view.tree.branches[&0].rows[0].path, Path::new("keep"));
    }

    #[test]
    fn disk_usage_large_folder_only_paints_visible_rows() {
        let mut view = DiskUsage::default();
        let mut root = Branch::new("C:/".into(), Stats::file(100_000, 100_000));
        root.rows = (0..100_000)
            .map(|i| Entry::file(format!("file-{i}").into(), 1, 1))
            .collect();
        view.tree.branches.insert(0, root);
        view.tree.layout();
        assert_eq!(view.tree.row(99_999), (0, 99_999, 0));
        let ctx = egui::Context::default();
        let frame = |view: &mut DiskUsage| {
            crate::test_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(900., 600.))),
                    ..Default::default()
                },
                |ui| {
                    view.table(ui, 480.0);
                },
            )
        };
        let output = frame(&mut view);
        assert!(output.shapes.len() < 500);
        assert!(
            output
                .shapes
                .iter()
                .any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.job.text == "file-0"))
        );
        let start = Instant::now();
        for _ in 0..20 {
            frame(&mut view);
        }
        println!(
            "disk usage 100k cached entries: warm frame average={:?}",
            start.elapsed() / 20
        );
    }
}
