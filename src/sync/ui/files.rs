mod data;
mod list;
mod tree;

use crate::app::{
    Icon, ROW_HEIGHT, TreeRow, address_field, pane_tools, search_field, sort_button, tool_button,
    tree_row,
};
use crate::model::SortOrder;
use tree::Tree;

use super::*;
use crate::sync::worker::FileOp;
use crate::theme;
pub(crate) use data::Readers;
use data::{Node, Pending, Source, Viewer, matches_filter, relative};
use nkg_client::{Config, browser::Edit, recycle};
use nkg_protocol::Entry;

#[derive(Clone, Copy)]
enum Command {
    Open,
    PreviewOnClick,
    Launch,
    Copy,
    Paste,
    Expand,
    Select,
    History,
    Pin,
    KeePass,
    Rename,
    Trash,
    Availability,
}

#[derive(Default)]
pub(crate) struct Browser {
    offline: Option<Arc<Config>>,
    source: Source,
    dir: String,
    search: String,
    listing: Option<Pending<Vec<Node>>>,
    items: Option<Vec<Node>>,
    error: Option<String>,
    tree: Tree,
    sort: SortOrder,
    selected: Option<usize>,
    preview_at: Option<f64>,
    address: String,
    back: Vec<String>,
    forward: Vec<String>,
    search_open: bool,
    reveal: bool,
    viewer: Option<Viewer>,
    reopen: Option<String>,
    expanded: bool,
    dialog: Option<FileOp>,
    pub(crate) history_preview: Option<Viewer>,
}

impl Browser {
    pub(crate) fn read_only(root: std::path::PathBuf) -> Self {
        Self {
            offline: Some(Arc::new(Config {
                root,
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    pub(crate) fn open_cloud(&mut self, path: &str) {
        // Drop the previous catalog and pending reads, including any offline root.
        *self = Self {
            source: Source::Cloud,
            dir: parent(path).to_owned(),
            address: parent(path).to_owned(),
            reopen: Some(path.to_owned()),
            ..Default::default()
        };
    }

    pub(crate) fn clear_badges(&mut self) {
        self.tree.badges.clear();
    }

    pub(crate) fn invalidate(&mut self) {
        self.dialog = None;
        if let Some(viewer) = self.viewer.take() {
            self.reopen = Some(viewer.file.path().to_owned());
        }
        self.listing = None;
        self.items = None;
        self.tree.rows.clear();
        self.clear_badges();
        self.selected = None;
        self.preview_at = None;
        self.error = None;
    }

    fn enter(&mut self, dir: String) {
        if self.dir != dir {
            self.back.push(std::mem::take(&mut self.dir));
            self.forward.clear();
        }
        self.go(dir);
    }

    fn go(&mut self, mut dir: String) {
        if !dir.is_empty()
            && !self
                .items
                .iter()
                .flatten()
                .any(|n| n.folder() && n.path() == dir)
        {
            dir.clear();
        }
        self.address.clone_from(&dir);
        self.dir = dir;
        self.search.clear();
        self.reset_selection();
        self.filter();
    }

    fn reset_selection(&mut self) {
        self.selected = None;
        self.preview_at = None;
        self.reopen = None;
        self.viewer = None;
        self.expanded = false;
        self.reveal = false;
    }

    fn filter(&mut self) {
        if let Some(items) = &self.items {
            self.error = None;
            self.tree.filter(items, &self.dir, &self.search, self.sort);
        }
    }

    fn update(&mut self, ctx: &Context, cfg: &Config, readers: &Readers) {
        if self.items.is_none() && self.listing.is_none() && self.error.is_none() {
            self.listing = Some(readers.catalog(ctx, cfg, self.source));
        }
        let Some(result) = self.listing.as_ref().and_then(Pending::poll) else {
            return;
        };
        self.listing = None;
        match result {
            Ok(items) => {
                if !self.dir.is_empty() && !items.iter().any(|n| n.folder() && n.path() == self.dir)
                {
                    self.dir.clear();
                    self.address.clear();
                }
                self.tree.index(&items, self.sort);
                self.items = Some(items);
                self.filter();
                if let Some(path) = self.reopen.take() {
                    let items = self.items.as_ref().unwrap();
                    self.selected = self
                        .tree
                        .rows
                        .iter()
                        .map(|&(i, _)| i)
                        .find(|&i| !items[i].folder() && items[i].path() == path);
                    self.reveal = self.selected.is_some();
                    self.viewer = self
                        .selected
                        .map(|i| Viewer::open(items[i].clone(), cfg, readers, ctx));
                    if self.viewer.is_none() {
                        self.expanded = false;
                        if self.source == Source::Cloud {
                            self.error = Some(format!("云端未找到文件：{path}"));
                        }
                    }
                }
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    fn tools(
        &mut self,
        ui: &mut Ui,
        ready: bool,
        auto: bool,
        checked: Option<&str>,
        open_request: &mut Option<std::path::PathBuf>,
        cfg: &Config,
    ) -> Option<Job> {
        let mut job = None;
        let keyboard = self.dialog.is_none() && !ui.ctx().egui_wants_keyboard_input();
        ui.horizontal(|ui| {
            if self.offline.is_some() {
                ui.label(muted("本地只读"));
                if ui.add_enabled(ready, Button::new("更换目录")).clicked() {
                    job = Some(Job::PickFolder);
                }
            } else {
                let before = self.source;
                let compact = ui.available_width() < 465.;
                for (source, symbol, label) in [
                    (Source::Local, icon::DESKTOP, "本地"),
                    (Source::Cloud, icon::CLOUD, "云端"),
                    (Source::Trash, icon::TRASH, "云端回收站"),
                ] {
                    let text = if compact {
                        label.to_owned()
                    } else {
                        format!("{symbol} {label}")
                    };
                    ui.selectable_value(&mut self.source, source, text);
                }
                if self.source != before {
                    self.invalidate();
                    self.tree.expanded.clear();
                    self.back.clear();
                    self.forward.clear();
                    self.go(String::new());
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add(Button::new(icon::ARROWS_CLOCKWISE).frame_when_inactive(false))
                    .on_hover_text("刷新文件列表和预览 · F5")
                    .clicked()
                    || keyboard && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F5))
                {
                    self.invalidate();
                }
                if self.offline.is_none() && self.source != Source::Trash {
                    if !auto
                        && ui
                            .add_enabled(ready, Button::new("检查状态"))
                            .on_hover_text(
                                "预览同步变更，不执行同步。读取第三方云盘文件可能触发下载。",
                            )
                            .clicked()
                    {
                        job = Some(Job::Preview);
                    }
                    if let Some(at) = checked
                        && ui.available_width() > 112.
                    {
                        ui.label(muted(format!("上次检查 {at}")));
                    }
                }
            });
        });
        ui.separator();
        let mut focus =
            self.dialog.is_none() && ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::F));
        if focus {
            self.search_open = true;
        }
        ui.horizontal(|ui| {
            let size = pane_tools(ui);
            for (enabled, button, label, key) in [
                (
                    !self.back.is_empty(),
                    Icon::Back,
                    "后退 Alt+←",
                    Key::ArrowLeft,
                ),
                (
                    !self.forward.is_empty(),
                    Icon::Forward,
                    "前进 Alt+→",
                    Key::ArrowRight,
                ),
                (!self.dir.is_empty(), Icon::Up, "上一级 Alt+↑", Key::ArrowUp),
            ] {
                let clicked = ui
                    .add_enabled_ui(enabled, |ui| tool_button(ui, button, label, size))
                    .inner
                    .clicked();
                if enabled
                    && (clicked || keyboard && ui.input_mut(|i| i.consume_key(Modifiers::ALT, key)))
                {
                    match key {
                        Key::ArrowLeft => {
                            self.forward.push(std::mem::take(&mut self.dir));
                            let dir = self.back.pop().unwrap();
                            self.go(dir);
                        }
                        Key::ArrowRight => {
                            self.back.push(std::mem::take(&mut self.dir));
                            let dir = self.forward.pop().unwrap();
                            self.go(dir);
                        }
                        _ => self.enter(parent(&self.dir).to_owned()),
                    }
                }
            }
            if tool_button(ui, Icon::Home, "根目录", size).clicked() {
                self.enter(String::new());
            }
            if self.source == Source::Local
                && tool_button(ui, Icon::OpenFolder, "在资源管理器中打开当前目录", size).clicked()
            {
                *open_request = Some(cfg.root.join(&self.dir));
            }
            if self.offline.is_none()
                && self.source == Source::Local
                && ui
                    .add_enabled_ui(ready && self.items.is_some(), |ui| {
                        tool_button(ui, Icon::NewFolder, "新建本地文件夹", size)
                    })
                    .inner
                    .clicked()
            {
                self.dialog = Some(FileOp::Local(Edit::CreateFolder(String::new())));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if sort_button(ui, &mut self.sort, size)
                    && let Some(items) = &self.items
                {
                    self.tree.sort(items, self.sort);
                    self.filter();
                    self.reveal = self.selected.is_some();
                }
                if tool_button(ui, Icon::Search, "搜索当前目录及子目录 · Ctrl+F", size).clicked()
                {
                    self.search_open = !self.search_open;
                    focus = self.search_open;
                    if !self.search_open && !self.search.is_empty() {
                        self.search.clear();
                        self.reset_selection();
                        self.filter();
                    }
                }
                ui.allocate_ui_with_layout(
                    vec2(ui.available_width(), 28.),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        let r = address_field(ui, &mut self.address)
                            .on_hover_text("输入相对目录，按 Enter 跳转；留空返回根目录");
                        if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                            let dir = self
                                .address
                                .trim()
                                .replace('\\', "/")
                                .trim_matches('/')
                                .to_owned();
                            if dir.is_empty()
                                || self
                                    .items
                                    .iter()
                                    .flatten()
                                    .any(|n| n.folder() && n.path() == dir)
                            {
                                self.enter(dir);
                            } else {
                                self.error =
                                    Some("未找到此目录，请输入同步根目录下的相对路径".into());
                                self.address.clone_from(&self.dir);
                            }
                        }
                    },
                );
            });
        });
        if self.search_open {
            let response = search_field(ui, &mut self.search, focus);
            if response.changed() {
                self.reset_selection();
                self.filter();
            }
        }
        if self.source == Source::Trash && self.items.is_some() {
            ui.horizontal_wrapped(|ui| {
                if self.dir.is_empty() {
                    ui.label(muted("选择文件预览删除前的版本，或进入目录批量恢复。"));
                } else {
                    if ui.add_enabled(ready, Button::new("恢复此目录")).clicked() {
                        let entries = self.items.iter().flatten().filter_map(|node| match node {
                            Node::Cloud { entry, .. } => Some(entry),
                            _ => None,
                        });
                        self.dialog = Some(FileOp::Undelete {
                            path: self.dir.clone(),
                            entries: recycle::selection(entries, &self.dir, true),
                        });
                    }
                    ui.label(muted("包含全部子目录，不受搜索筛选影响。"));
                }
            });
        }
        job
    }

    fn copy_job(
        &self,
        ui: &Ui,
        target: Option<(Rect, Option<usize>)>,
        paste: Option<&str>,
        ready: bool,
    ) -> Result<Option<Job>, String> {
        let dropping = ui.input(|i| !i.raw.dropped_files.is_empty());
        if !dropping && target.is_none() && paste.is_none() {
            return Ok(None);
        }
        if self.source != Source::Local || self.offline.is_some() {
            return Err("请在已配置的「本地」文件列表中复制文件。".into());
        }
        if !ready || self.dialog.is_some() {
            return Err("请在当前操作结束后再复制文件。".into());
        }
        if let Some(dir) = paste {
            let files = crate::clipboard::read()?;
            // A sync import is always a copy, even for an Explorer cut.
            return Ok(Some(Job::Copy {
                sources: files.paths,
                dir: dir.into(),
            }));
        }
        let (rect, index) = target.ok_or("请拖到本地文件列表或文件夹上。")?;
        let dir = index.map_or(self.dir.as_str(), |i| {
            self.items.as_ref().unwrap()[i].path()
        });
        if !dropping {
            let color = ui.visuals().hyperlink_color;
            ui.painter()
                .rect_stroke(rect, 4., Stroke::new(2., color), StrokeKind::Inside);
            if let Some(p) = ui.ctx().pointer_latest_pos() {
                Area::new(Id::new("sync-drop"))
                    .order(Order::Tooltip)
                    .interactable(false)
                    .fixed_pos(p + vec2(12., 12.))
                    .show(ui.ctx(), |ui| {
                        Frame::popup(ui.style()).show(ui, |ui| ui.label(format!("复制到 /{dir}")));
                    });
            }
            return Ok(None);
        }
        let files = ui.input_mut(|i| std::mem::take(&mut i.raw.dropped_files));
        let sources = files
            .into_iter()
            .map(|f| f.path)
            .collect::<Option<Vec<_>>>()
            .ok_or("只能复制磁盘上的文件和文件夹。")?;
        Ok(Some(Job::Copy {
            sources,
            dir: dir.into(),
        }))
    }

    fn edit_dialog(&mut self, ctx: &Context, ready: bool, auto: bool) -> Option<FileOp> {
        let draft = self.dialog.as_mut()?;
        let mut confirmed = false;
        let popup = Modal::new(Id::new("file-edit")).show(ctx, |ui| {
            ui.set_width(350.);
            let mut submit = false;
            let (label, valid) = match draft {
                FileOp::Release(path) => {
                    section(ui, icon::CLOUD, "仅删除本地副本？");
                    ui.label(path.as_str());
                    ui.label(muted("将完整读取云端文件进行校验，确认一致后释放本机空间。云端和其他设备不受影响。"));
                    ui.label(muted("本机不会自动重新下载。需要时在「云端」中取回。"));
                    ("释放本机空间", true)
                }
                FileOp::Fetch(path) => {
                    section(ui, icon::CLOUD_ARROW_DOWN, "取回最新版本？");
                    ui.label(path.as_str());
                    ui.label(muted("下载到原位置，恢复此文件的双向同步。不会覆盖本地文件。"));
                    ("取回本地", true)
                }
                FileOp::Undelete { path, entries } => {
                    section(ui, icon::CLOCK_COUNTER_CLOCKWISE, "恢复到云端？");
                    ui.label(path.as_str());
                    ui.label(muted(format!("共 {} 个文件，将恢复删除前的版本。已有云端文件不会被覆盖。", entries.len())));
                    ui.label(muted(if auto { "恢复后会自动同步，已释放的文件仍可在云端取回。" } else { "下次同步时更新本地，已释放的文件可在云端取回。" }));
                    ("恢复到云端", !entries.is_empty())
                }
                FileOp::Local(Edit::Trash(path)) => {
                    section(ui, icon::TRASH, "删除并同步到其他设备？");
                    ui.label(path.as_str());
                    ui.label(muted("原文件保留在 .nkg-sync/trash 内。若只想节省空间，请改用「仅删除本地副本」。"));
                    ("删除并同步", true)
                }
                FileOp::Local(Edit::Rename { name, .. } | Edit::CreateFolder(name)) => {
                    let response = ui.add(
                        TextEdit::singleline(name)
                            .hint_text("输入名称，不含路径分隔符")
                            .desired_width(f32::INFINITY),
                    );
                    submit = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    let valid = valid_name(name);
                    if !valid && !name.is_empty() {
                        ui.colored_label(ui.visuals().error_fg_color, "请输入有效的单个名称");
                    }
                    ("确定", valid)
                }
            };
            match draft {
                FileOp::Local(Edit::CreateFolder(_)) => {
                    ui.label(muted("新建本地文件夹，空目录不会上传。"));
                }
                FileOp::Local(Edit::Rename { path, .. }) => {
                    ui.label(muted(format!("重命名：{path}")));
                }
                _ => {}
            }
            if matches!(draft, FileOp::Local(Edit::Trash(_) | Edit::Rename { .. })) {
                ui.label(muted(if auto {
                    "已开启自动同步，此操作将传播到其他设备。"
                } else {
                    "下次同步时，此操作会传播到其他设备。"
                }));
            }
            ui.add_space(4.);
            ui.horizontal(|ui| {
                if ui.button("取消").clicked() {
                    ui.close()
                }
                if (ui
                    .add_enabled(ready && valid, theme::primary(ui, label))
                    .clicked()
                    || submit)
                    && ready
                    && valid
                {
                    confirmed = true;
                }
            });
        });
        if confirmed {
            let mut action = self.dialog.take()?;
            if let FileOp::Local(Edit::CreateFolder(name)) = &mut action
                && !self.dir.is_empty()
            {
                *name = format!("{}/{name}", self.dir);
            }
            return Some(action);
        }
        if popup.should_close() {
            self.dialog = None;
        }
        None
    }
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(p, _)| p)
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && !name.contains('/') && nkg_protocol::validate_path(name).is_ok()
}

fn preview_header(ui: &mut Ui, file: &Node) {
    ui.add_space(5.);
    ui.add(Label::new(RichText::new(file.filename()).size(17.).strong()).truncate())
        .on_hover_text(file.path());
    let info = match file {
        Node::Cloud { entry, .. } if entry.hash.is_none() => {
            format!("{} 删除  ·  预览删除前的版本", entry.device)
        }
        Node::Cloud { entry, released } => {
            let location = if *released { "仅云端" } else { "云端" };
            format!(
                "{location} #{}  ·  {}  ·  {}",
                entry.rev,
                entry.device,
                bytes(entry.size)
            )
        }
        _ => format!("本地  ·  {}", bytes(file.size())),
    };
    ui.add(Label::new(muted(info)).truncate());
    rule(ui);
}

impl App {
    pub(super) fn file_manager(&mut self, ui: &mut Ui) {
        let ready = !self.busy();
        let b = &mut self.files;
        if self.profile.is_none() && b.offline.is_none() {
            heading(ui, "文件管理");
            rule(ui);
            ui.label(muted(
                "未配置同步服务。可先在本机只读浏览，不会上传文件或创建同步索引。",
            ));
            ui.add_space(8.);
            if ui
                .add_enabled(
                    ready,
                    theme::primary(ui, &format!("{}  选择本地文件夹", icon::FOLDER_OPEN)),
                )
                .clicked()
            {
                self.submit(Job::PickFolder);
            }
            return;
        }
        let offline = b.offline.clone();
        let cfg = self.profile.as_deref().or(offline.as_deref()).unwrap();
        let narrow = ui.available_width() < 580.;
        let focused = b.viewer.is_some() && (narrow || b.expanded);
        if !focused {
            if let Some(job) = b.tools(
                ui,
                ready,
                self.auto,
                self.latest.as_ref().map(|s| s.at.as_str()),
                &mut self.open_request,
                cfg,
            ) {
                self.submit(job);
                return;
            }
            ui.separator();
        }
        // Reading cloud-only flags shares the directory lock with sync.
        if ready || b.source != Source::Cloud || b.listing.is_some() {
            b.update(ui.ctx(), cfg, &self.readers);
        }
        if let Some(message) = &b.error {
            ui.colored_label(ui.visuals().error_fg_color, message);
            if b.items.is_none() {
                return;
            }
        }
        let Some(items) = &b.items else {
            ui.spinner();
            return;
        };
        b.tree.annotate(
            items,
            b.source,
            b.offline.is_some(),
            self.latest.as_ref().map(|s| &s.states),
        );
        let mut chosen = None;
        let mut drop_target = None;
        if b.viewer.is_none() {
            chosen = b.list(ui, ready, &mut drop_target);
        } else if !narrow && !b.expanded {
            Panel::left("file-list-pane")
                .default_size(ui.available_width() * 0.44)
                .size_range(225.0..=(ui.available_width() - 307.0))
                .resizable(true)
                .frame(Frame::NONE.inner_margin(Margin {
                    right: 10,
                    ..Margin::ZERO
                }))
                .show(ui, |ui| chosen = b.list(ui, ready, &mut drop_target));
        }
        let keyboard =
            b.dialog.is_none() && self.confirm.is_none() && !ui.ctx().egui_wants_keyboard_input();
        let mut paste = None;
        if keyboard {
            if b.source == Source::Local
                && ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::V))
            {
                paste = Some(b.dir.as_str());
            }
            if let Some(i) = b.selected {
                if b.source == Source::Local
                    && ui.input(|input| {
                        input.events.iter().any(|e| matches!(e, egui::Event::Copy))
                            || input.modifiers.command && input.key_pressed(Key::C)
                    })
                {
                    chosen = Some((i, Command::Copy));
                } else if !focused
                    && ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter))
                {
                    chosen = Some((i, Command::Open));
                }
            }
        }
        if let Some((i, Command::Paste)) = chosen {
            paste = Some(b.items.as_ref().unwrap()[i].path());
            chosen = None;
        }
        match b.copy_job(ui, drop_target, paste, ready && self.confirm.is_none()) {
            Ok(Some(job)) => {
                b.preview_at = None;
                self.submit(job);
                return;
            }
            Err(error) => {
                b.error = Some(error);
                ui.ctx().request_repaint();
            }
            Ok(None) => {}
        }
        if chosen.is_some() {
            b.preview_at = None;
        } else if let Some(at) = b.preview_at {
            let remaining = at - ui.input(|i| i.time);
            if remaining <= 0. {
                b.preview_at = None;
                chosen = b.selected.map(|i| (i, Command::Open));
            } else {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_secs_f64(remaining));
            }
        }
        let mut history = None;
        if let Some((index, action)) = chosen {
            let node = &b.items.as_ref().unwrap()[index];
            b.error = None;
            match action {
                Command::PreviewOnClick => {
                    // Opening the preview reshapes (or hides) the list. Keep the
                    // clicked row in place until a second click has been ruled out.
                    b.selected = Some(index);
                    let delay = ui.ctx().options(|o| o.input_options.max_double_click_delay);
                    b.preview_at = Some(ui.input(|i| i.time) + delay);
                }
                Command::Launch => self.open_request = Some(cfg.root.join(node.path())),
                Command::Copy => {
                    if let Err(e) = crate::clipboard::write(&[cfg.root.join(node.path())], false) {
                        b.error = Some(e);
                    }
                }
                Command::Paste => unreachable!("consumed before the preview handler"),
                Command::Open if node.folder() => b.enter(node.path().to_owned()),
                Command::Open => {
                    b.selected = Some(index);
                    b.viewer = Some(Viewer::open(node.clone(), cfg, &self.readers, ui.ctx()));
                    ui.ctx().request_repaint();
                    return;
                }
                Command::Expand => {
                    if !b.tree.expanded.remove(node.path()) {
                        b.tree.expanded.insert(node.path().to_owned());
                    }
                    b.filter();
                    if b.selected
                        .is_some_and(|n| !b.tree.rows.iter().any(|&(i, _)| n == i))
                    {
                        b.reset_selection();
                    }
                }
                Command::Select => {
                    b.selected = Some(index);
                    b.viewer = None;
                }
                Command::History => history = Some(node.path().to_owned()),
                Command::Pin => self.pin_request = Some(node.path().to_owned()),
                Command::KeePass => {
                    if let Err(e) =
                        crate::sync::windows::launch_keepass(Some(&cfg.root.join(node.path())))
                    {
                        b.error = Some(e.to_string());
                    }
                }
                Command::Trash => {
                    b.dialog = Some(FileOp::Local(Edit::Trash(node.path().to_owned())))
                }
                Command::Rename => {
                    b.dialog = Some(FileOp::Local(Edit::Rename {
                        path: node.path().to_owned(),
                        name: node.filename().to_owned(),
                    }))
                }
                Command::Availability => b.dialog = Some(node.availability()),
            }
            ui.ctx().request_repaint();
        }
        if let Some(view) = &mut b.viewer {
            let mut close = false;
            let inset = if focused {
                Margin::ZERO
            } else {
                Margin {
                    left: 18,
                    top: 4,
                    ..Margin::ZERO
                }
            };
            Frame::NONE.inner_margin(inset).show(ui, |ui| {
                ui.horizontal(|ui| {
                    let back = if focused { icon::ARROW_LEFT } else { icon::X };
                    if ui.button(back).on_hover_text("关闭预览 (Esc)").clicked() {
                        close = true;
                    }
                    if !narrow
                        && ui
                            .button(if b.expanded {
                                icon::CORNERS_IN
                            } else {
                                icon::CORNERS_OUT
                            })
                            .on_hover_text("切换宽幅预览")
                            .clicked()
                    {
                        b.expanded = !b.expanded;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Node::Cloud { entry, .. } = &view.file
                            && entry.hash.is_some()
                        {
                            let label = "添加到虚拟工作区";
                            let text = if ui.available_width() < 230. {
                                icon::PLUS
                            } else {
                                label
                            };
                            if ui
                                .add_enabled(ready, Button::new(text))
                                .on_hover_text(label)
                                .clicked()
                            {
                                self.pin_request = Some(entry.path.clone());
                            }
                        }
                        if b.offline.is_none() && b.source == Source::Local {
                            if ui
                                .add_enabled(ready, Button::new(icon::TRASH))
                                .on_hover_text("删除并同步到其他设备")
                                .clicked()
                            {
                                b.dialog =
                                    Some(FileOp::Local(Edit::Trash(view.file.path().into())));
                            }
                            if ui
                                .add_enabled(ready, Button::new(icon::PENCIL_SIMPLE))
                                .on_hover_text("重命名")
                                .clicked()
                            {
                                b.dialog = Some(FileOp::Local(Edit::Rename {
                                    path: view.file.path().into(),
                                    name: view.file.filename().into(),
                                }));
                            }
                        }
                        if b.offline.is_none()
                            && ui
                                .add_enabled(ready, Button::new(icon::CLOCK_COUNTER_CLOCKWISE))
                                .on_hover_text("版本历史")
                                .clicked()
                        {
                            history = Some(view.file.path().to_owned());
                        }
                        if ui
                            .button(icon::COPY)
                            .on_hover_text("复制相对路径")
                            .clicked()
                        {
                            ui.ctx().copy_text(view.file.path().to_owned());
                        }
                    });
                });
                preview_header(ui, &view.file);
                if b.offline.is_none() {
                    if let Some(label) = view.file.availability_label() {
                        if ui.add_enabled(ready, Button::new(label)).clicked() {
                            b.dialog = Some(view.file.availability());
                        }
                        ui.add_space(6.);
                    }
                }
                if view.file.is_database() {
                    if matches!(view.file, Node::Local(_)) {
                        if ui.button("用 KeePass 打开").clicked()
                            && let Err(e) = crate::sync::windows::launch_keepass(Some(
                                &cfg.root.join(view.file.path()),
                            ))
                        {
                            b.error = Some(e.to_string());
                        }
                    }
                    ui.label(muted("加密密码库不在此处预览。请用 KeePass 打开本地副本。"));
                } else {
                    let id = Id::new(("preview", view.file.path()));
                    ui.push_id(id, |ui| view.show(ui));
                }
            });
            if close || (b.dialog.is_none() && ui.input(|i| i.key_pressed(Key::Escape))) {
                b.viewer = None;
                b.expanded = false;
            }
        }
        if let Some(op) = b.edit_dialog(ui.ctx(), ready, self.auto) {
            self.submit(Job::File(op));
        }
        if let Some(path) = history {
            self.page = Page::History;
            self.query = path.clone();
            self.versions = None;
            self.submit(Job::History(path));
        }
    }

    pub(super) fn open_version(&mut self, ctx: &Context, entry: Entry) {
        if let Some(cfg) = self.profile.as_deref() {
            self.files.history_preview = Some(Viewer::open(
                Node::Cloud {
                    entry,
                    released: false,
                },
                cfg,
                &self.readers,
                ctx,
            ));
        }
    }

    pub(super) fn history_content(&mut self, ui: &mut Ui) {
        let view = self.files.history_preview.as_mut().unwrap();
        if ui
            .button(format!("{}  返回版本列表", icon::ARROW_LEFT))
            .clicked()
            || ui.input(|i| i.key_pressed(Key::Escape))
        {
            self.files.history_preview = None;
            return;
        }
        preview_header(ui, &view.file);
        view.show(ui);
    }
}
