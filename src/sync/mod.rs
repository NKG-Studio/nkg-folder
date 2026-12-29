mod preview;
mod ui;
#[cfg(windows)]
mod windows;
mod worker;

use chrono::Local;
use egui::{Context, IconData, ViewportCommand};
use nkg_client::{Config, Report, default_config_path};
use nkg_protocol::Entry;
use std::{collections::VecDeque, path::PathBuf, sync::Arc};
use worker::{Event, Job, Worker};

pub(crate) fn show_window(ctx: &Context) {
    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(ViewportCommand::Focus);
}

impl App {
    pub(crate) fn new(
        ctx: &Context,
        icon: &IconData,
        config: Option<PathBuf>,
        background: bool,
    ) -> anyhow::Result<Self> {
        let path = std::path::absolute(match config {
            Some(path) => path,
            None => default_config_path()?,
        })?;
        let readers = ui::files::Readers::new()?;
        let worker = Worker::start(ctx.clone(), path.clone())?;
        let tray = windows::Tray::new(ctx, icon);
        let autostart = windows::autostart(&path);
        Ok(Self {
            path,
            worker,
            readers,
            pin_request: None,
            open_request: None,
            exit_requested: false,
            changed: false,
            pending: Some("正在读取配置"),
            auto_running: false,
            auto: false,
            quitting: false,
            stopped: false,
            page: Page::Settings,
            files: ui::files::Browser::default(),
            profile: None,
            draft: Config::default(),
            root: String::new(),
            reviewed: false,
            latest: None,
            show_preview: false,
            records: VecDeque::new(),
            query: String::new(),
            versions: None,
            confirm: None,
            watch_warning: None,
            error: tray
                .as_ref()
                .err()
                .map(|e| format!("托盘不可用：{e}"))
                .or_else(|| {
                    autostart
                        .as_ref()
                        .err()
                        .map(|e| format!("无法读取启动设置：{e}"))
                }),
            tray: tray.ok(),
            background,
            autostart: autostart.ok(),
        })
    }

    pub(crate) fn root(&self) -> Option<&std::path::Path> {
        self.profile.as_ref().map(|cfg| cfg.root.as_path())
    }

    pub(crate) fn take_pin(&mut self) -> Option<crate::model::CloudFile> {
        let path = self.pin_request.take()?;
        let cfg = self.profile.as_ref()?;
        Some(crate::model::CloudFile {
            server: cfg.server.trim_end_matches('/').to_string(),
            vault: cfg.vault.clone(),
            path,
        })
    }

    pub(crate) fn open_reference(&mut self, file: &crate::model::CloudFile) -> Result<(), String> {
        let cfg = self.profile.as_ref().ok_or("请先配置云同步")?;
        if self.dirty() {
            return Err("请先保存或还原同步设置".into());
        }
        if !file.matches(cfg) {
            return Err("此引用属于其他服务器或同步库，未打开同名文件".into());
        }
        self.files.open_cloud(&file.path);
        self.page = Page::Files;
        Ok(())
    }

    pub(crate) fn open_window(&mut self, ctx: &Context) {
        // A foreground launch can arrive before the initial config read finishes.
        self.background = false;
        show_window(ctx);
    }

    pub(crate) fn can_hide(&self) -> bool {
        self.tray.is_some() && self.profile.is_some() && !self.quitting
    }

    pub(crate) fn take_exit(&mut self) -> bool {
        std::mem::take(&mut self.exit_requested)
    }

    pub(crate) fn poll(&mut self, ctx: &Context) -> bool {
        while let Ok(event) = self.worker.events.try_recv() {
            self.receive(event);
        }
        self.process_tray(ctx);
        if self.stopped {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        std::mem::take(&mut self.changed)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Overview,
    Files,
    History,
    Settings,
}

enum Confirm {
    Delete { report: Arc<Report>, typed: String },
    Restore { rev: u64, base: u64 },
}

struct Snapshot {
    at: String,
    preview: bool,
    data: Arc<Report>,
    states: std::collections::BTreeMap<String, nkg_client::FileStatus>,
}

pub(crate) struct App {
    pin_request: Option<String>,
    pub(crate) open_request: Option<PathBuf>,
    exit_requested: bool,
    changed: bool,
    path: PathBuf,
    worker: Worker,
    pending: Option<&'static str>,
    auto_running: bool,
    auto: bool,
    quitting: bool,
    pub(crate) stopped: bool,
    page: Page,
    files: ui::files::Browser,
    readers: ui::files::Readers,
    profile: Option<Box<Config>>,
    draft: Config,
    root: String,
    reviewed: bool,
    latest: Option<Snapshot>,
    show_preview: bool,
    records: VecDeque<(String, String)>,
    query: String,
    versions: Option<Vec<Entry>>,
    confirm: Option<Confirm>,
    error: Option<String>,
    watch_warning: Option<String>,
    #[cfg(windows)]
    tray: Option<windows::Tray>,
    #[cfg(windows)]
    background: bool,
    #[cfg(windows)]
    autostart: Option<bool>,
}

impl App {
    fn busy(&self) -> bool {
        self.pending.is_some() || self.auto_running || self.quitting
    }

    fn dirty(&self) -> bool {
        self.profile.as_deref().is_some_and(|cfg| {
            cfg.root.to_string_lossy() != self.root
                || cfg.vault != self.draft.vault
                || cfg.device != self.draft.device
                || cfg.server != self.draft.server
                || cfg.token != self.draft.token
                || cfg.interval_secs != self.draft.interval_secs
        })
    }

    fn protected(&self) -> bool {
        self.latest
            .as_ref()
            .is_some_and(|s| s.preview && s.data.mass_delete_blocked())
    }

    fn can_sync(&self) -> bool {
        self.reviewed
            && !self.busy()
            && !self.dirty()
            && !self.protected()
            && self.confirm.is_none()
    }

    pub(crate) fn status(&self) -> &'static str {
        if self.quitting {
            "正在退出"
        } else if let Some(label) = self.pending {
            label
        } else if self.auto_running {
            "正在同步"
        } else if self.error.is_some() {
            "需要处理"
        } else if self.profile.is_none() {
            "待配置"
        } else if self.protected() {
            "批量删除保护"
        } else if self.auto {
            "自动同步中"
        } else if self.reviewed {
            "自动同步已暂停"
        } else {
            "等待预览同步变更"
        }
    }

    fn submit(&mut self, job: Job) {
        if matches!(job, Job::Preview) {
            self.reviewed = false;
            self.latest = None;
            self.files.clear_badges();
            self.show_preview = false;
        }
        self.pending = Some(job.label());
        self.error = None;
        if !self.worker.send(job) {
            self.pending = None;
            self.error = Some("同步线程已停止，请退出后重启。".into());
        }
    }

    fn quit(&mut self) {
        self.exit_requested = true;
    }

    pub(crate) fn stop(&mut self) {
        if !self.quitting {
            self.quitting = true;
            if !self.worker.send(Job::Quit) {
                self.stopped = true;
            }
        }
    }

    fn reset_draft(&mut self) {
        if let Some(profile) = &self.profile {
            self.draft.clone_from(profile);
            self.root = profile.root.to_string_lossy().into_owned();
        }
    }

    fn record(&mut self, text: String) {
        let at = Local::now().format("%H:%M:%S").to_string();
        self.records.push_front((at, text));
        self.records.truncate(500);
    }

    fn receive(&mut self, event: Event) {
        match event {
            Event::Configured(cfg) => {
                self.files = ui::files::Browser::default();
                self.profile = Some(cfg);
                self.reset_draft();
                self.reviewed = false;
                self.latest = None;
                self.show_preview = false;
                self.versions = None;
                self.records.clear();
                self.query.clear();
                self.page = Page::Overview;
            }
            Event::Folder(path) => {
                if self.page == Page::Files && self.profile.is_none() {
                    self.files = ui::files::Browser::read_only(path);
                } else {
                    self.root = path.to_string_lossy().into_owned();
                }
            }
            Event::Edited(_) | Event::RefreshFiles => {
                self.changed = true;
                self.files.invalidate();
                self.versions = None;
                self.files.history_preview = None;
                if let Event::Edited(description) = event {
                    self.record(description);
                }
                self.reviewed = self.auto;
                self.latest = None;
                self.show_preview = false;
            }
            Event::Auto { enabled, warning } => {
                self.auto = enabled;
                self.reviewed |= enabled;
                self.watch_warning = warning;
                self.record(
                    if enabled {
                        "已开启自动同步"
                    } else {
                        "已暂停自动同步"
                    }
                    .into(),
                );
            }
            Event::AutoRunning(running) => self.auto_running = running,
            Event::Report {
                preview,
                mut data,
                states,
            } => {
                self.files.clear_badges();
                if preview {
                    self.files.invalidate();
                }
                self.reviewed = true;
                self.error = None;
                self.show_preview = preview;
                if !preview {
                    let at = Local::now().format("%H:%M:%S").to_string();
                    let events = std::mem::take(&mut data.events);
                    self.changed |=
                        data.downloaded != 0 || data.deleted != 0 || data.conflicts != 0;
                    if !self.auto_running || !events.is_empty() {
                        self.files.invalidate();
                        for text in events.into_iter().take(499).rev() {
                            self.records.push_front((at.clone(), text));
                        }
                        self.record(format!(
                            "同步完成  ·  上传 {}  下载 {}  删除 {}  冲突 {}",
                            data.uploaded, data.downloaded, data.deleted, data.conflicts
                        ));
                    }
                }
                self.latest = Some(Snapshot {
                    at: Local::now().format("%H:%M:%S").to_string(),
                    preview,
                    data: Arc::new(data),
                    states,
                });
            }
            Event::Versions(entries) => self.versions = Some(entries),
            Event::Restored(entry) => {
                self.files.invalidate();
                self.record(format!(
                    "云端已恢复为新版本 #{}  ·  {}",
                    entry.rev, entry.path
                ));
                if let Some(versions) = &mut self.versions {
                    versions.insert(0, entry);
                }
                self.reviewed = self.auto;
                self.latest = None;
                self.show_preview = false;
            }
            Event::Failed(message) => {
                self.record(format!("操作失败  ·  {message}"));
                self.error = Some(message);
            }
            Event::Idle => self.pending = None,
            Event::Stopped => self.stopped = true,
        }
    }

    #[cfg(windows)]
    fn process_tray(&mut self, ctx: &Context) {
        use windows::Action;
        if self.background && self.pending.is_none() {
            self.background = false;
            if self.profile.is_some() && self.tray.is_some() && self.error.is_none() {
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            }
        }
        while let Some(action) = self.tray.as_ref().and_then(|t| t.actions.try_recv().ok()) {
            match action {
                Action::Open => self.open_window(ctx),
                Action::Sync if self.can_sync() => self.submit(Job::Sync),
                Action::Pause if self.auto && self.pending.is_none() => {
                    self.submit(Job::Auto(false))
                }
                Action::Quit => self.quit(),
                _ => {}
            }
        }
        let status = self.status();
        let sync = self.can_sync();
        if let Some(tray) = &mut self.tray {
            tray.update(
                status,
                sync,
                self.auto && self.pending.is_none() && !self.quitting,
            );
        }
    }
}
