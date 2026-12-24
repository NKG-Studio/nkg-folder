use anyhow::{Context as _, Result, ensure};
use egui::Context;
use nkg_client::{
    AutoSync, Config, FileStatus, Options, Remote, Report,
    browser::{self, Edit},
    recycle, sync_with_status,
};
use nkg_protocol::{Entry, validate_path};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::{
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};

pub enum FileOp {
    Local(Edit),
    Release(String),
    Fetch(String),
    Undelete { path: String, entries: Vec<Entry> },
}

pub enum Job {
    Save(Box<Config>),
    PickFolder,
    Preview,
    Sync,
    ConfirmDeletes(Arc<Report>),
    Auto(bool),
    File(FileOp),
    Copy { sources: Vec<PathBuf>, dir: String },
    History(String),
    Restore { rev: u64, base: u64 },
    Quit,
}

impl Job {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Save(_) => "正在保存并预览",
            Self::PickFolder => "选择文件夹",
            Self::Preview => "正在检查变更",
            Self::Sync => "正在同步",
            Self::ConfirmDeletes(_) => "正在复核并同步",
            Self::Auto(true) => "正在开启自动同步",
            Self::Auto(false) => "正在暂停",
            Self::File(FileOp::Undelete { .. }) => "正在恢复云端文件",
            Self::File(FileOp::Release(_)) => "正在核对并释放空间",
            Self::File(FileOp::Fetch(_)) => "正在取回文件",
            Self::File(FileOp::Local(_)) => "正在更新本地文件",
            Self::Copy { .. } => "正在复制到本地同步目录",
            Self::History(_) => "正在查询版本",
            Self::Restore { .. } => "正在恢复版本",
            Self::Quit => "等待任务结束后退出",
        }
    }
}

pub enum Event {
    Configured(Box<Config>),
    Folder(PathBuf),
    Edited(String),
    RefreshFiles,
    Auto {
        enabled: bool,
        warning: Option<String>,
    },
    AutoRunning(bool),
    Report {
        preview: bool,
        data: Report,
        states: std::collections::BTreeMap<String, FileStatus>,
    },
    Versions(Vec<Entry>),
    Restored(Entry),
    Failed(String),
    Idle,
    Stopped,
}

enum Request {
    User(Job),
    Changed,
}

pub struct Worker {
    tx: Sender<Request>,
    pub events: Receiver<Event>,
}

impl Worker {
    pub fn start(ctx: Context, path: PathBuf) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let (out, events) = mpsc::channel();
        let worker = Self {
            tx: tx.clone(),
            events,
        };
        std::thread::Builder::new()
            .name("nkg-sync".into())
            .spawn(move || {
                let mut state = State {
                    ctx,
                    tx,
                    out,
                    path,
                    config: None,
                    watcher: None,
                    auto: AutoSync::default(),
                    due: None,
                    wake_pending: Arc::default(),
                };
                state.run(rx);
            })?;
        Ok(worker)
    }

    pub fn send(&self, job: Job) -> bool {
        self.tx.send(Request::User(job)).is_ok()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.send(Job::Quit);
    }
}

struct State {
    ctx: Context,
    tx: Sender<Request>,
    out: Sender<Event>,
    path: PathBuf,
    config: Option<Box<Config>>,
    watcher: Option<RecommendedWatcher>,
    auto: AutoSync,
    due: Option<Instant>,
    wake_pending: Arc<AtomicBool>,
}

impl State {
    fn send(&self, event: Event) {
        if self.out.send(event).is_ok() {
            self.ctx.request_repaint();
        }
    }

    fn finish(&self, result: Result<()>) {
        if let Err(error) = result {
            let mut message = format!("{error:#}");
            if let Some(cfg) = &self.config
                && !cfg.token.is_empty()
            {
                message = message.replace(&cfg.token, "[已隐藏]");
            }
            self.send(Event::Failed(message));
        }
    }

    // The scheduler runs independently of repaints (including when the window is hidden).
    fn run(&mut self, rx: Receiver<Request>) {
        let loaded = self.load();
        self.finish(loaded);
        self.send(Event::Idle);
        loop {
            let request = match self.due {
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(due) => rx.recv_timeout(due.saturating_duration_since(Instant::now())),
            };
            match request {
                Ok(Request::User(Job::Quit)) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(Request::User(job)) => {
                    let result = self.execute(job);
                    self.finish(result);
                    self.send(Event::Idle);
                }
                Ok(Request::Changed) => {
                    self.wake_pending.store(false, Ordering::Relaxed);
                    if let Some(due) = &mut self.due {
                        *due = (*due).min(Instant::now() + Duration::from_secs(1));
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.send(Event::AutoRunning(true));
                    let result = self.auto_sync();
                    self.finish(result);
                    self.send(Event::AutoRunning(false));
                }
            }
        }
        self.send(Event::Stopped);
    }

    fn auto_sync(&mut self) -> Result<()> {
        let cfg = self.config.as_deref().context("尚未配置")?;
        let result = self.auto.sync_with_status(cfg);
        let interval = Duration::from_secs(cfg.interval_secs);
        self.due = Some(Instant::now() + self.auto.next_delay(interval));
        let (data, states) = result?;
        self.send(Event::Report {
            preview: false,
            data,
            states,
        });
        Ok(())
    }

    fn configure(&mut self, cfg: Box<Config>) {
        self.send(Event::Configured(cfg.clone()));
        self.config = Some(cfg);
    }

    fn load(&mut self) -> Result<()> {
        if self.path.try_exists()? {
            self.configure(Box::new(Config::load(&self.path)?));
            let cfg = self.config.as_deref().unwrap();
            if let Some(saved) = read_consent(&self.path)?
                && saved == consent(cfg)?
            {
                self.schedule(true);
            }
        }
        Ok(())
    }

    fn schedule(&mut self, enabled: bool) {
        self.watcher = None;
        self.auto = AutoSync::default();
        self.due = enabled.then(Instant::now);
        let mut warning = None;
        if enabled {
            match self.watch() {
                Ok(watcher) => self.watcher = Some(watcher),
                Err(err) => warning = Some(format!("无法监听文件变动，仍会定时检查：{err}")),
            }
        }
        self.send(Event::Auto { enabled, warning });
    }

    fn watch(&self) -> Result<RecommendedWatcher> {
        let root = &self.config.as_ref().unwrap().root;
        let metadata = root.join(".nkg-sync");
        let tx = self.tx.clone();
        let pending = self.wake_pending.clone();
        let mut watcher = RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| {
                if let Ok(event) = event
                    && (matches!(event.kind, EventKind::Access(_))
                        || (!event.paths.is_empty()
                            && event.paths.iter().all(|path| path.starts_with(&metadata))))
                {
                    return;
                }
                // Coalesce bursts, even while the worker is transferring a large file.
                if !pending.swap(true, Ordering::Relaxed) {
                    let _ = tx.send(Request::Changed);
                }
            },
            notify::Config::default().with_follow_symlinks(false),
        )?;
        watcher.watch(root, RecursiveMode::Recursive)?;
        Ok(watcher)
    }

    fn execute(&mut self, job: Job) -> Result<()> {
        match job {
            Job::PickFolder => {
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("选择本地同步文件夹")
                    .pick_folder()
                {
                    self.send(Event::Folder(path));
                }
                return Ok(());
            }
            Job::Save(mut cfg) => {
                ensure!(self.due.is_none(), "请先暂停自动同步");
                ensure!(cfg.root.is_absolute(), "请选择本地文件夹或填写绝对路径");
                ensure!(!cfg.server.is_empty(), "请填写服务器地址");
                if cfg.device.is_empty() {
                    cfg.device = nkg_client::default_device_name();
                }
                ensure!(
                    cfg.token.len() >= 32,
                    "请输入完整的访问令牌（至少 32 个字符）"
                );
                // Reusing an old profile must not revive an earlier opt-in.
                set_consent(&self.path, None)?;
                cfg.save(&self.path)?;
                self.configure(cfg);
                return self.execute(Job::Preview);
            }
            Job::Auto(enabled) => {
                let cfg = self.config.as_deref().context("尚未配置")?;
                set_consent(&self.path, enabled.then(|| consent(cfg)).transpose()?)?;
                self.schedule(enabled);
                return Ok(());
            }
            Job::Preview if self.due.is_some() => self.execute(Job::Auto(false))?,
            _ => {}
        }
        let cfg = self.config.as_deref().context("尚未配置")?;
        match job {
            Job::Copy { sources, dir } => {
                let result = browser::copy_into(cfg, &dir, sources, |sources, destination| {
                    crate::files::operate(
                        crate::files::Operation::Copy {
                            sources,
                            destination: destination.to_owned(),
                            moving: false,
                        },
                        |_| {},
                    )
                    .map_err(anyhow::Error::msg)
                });
                if result.is_err() {
                    // A batch can fail after some files have been created.
                    self.send(Event::RefreshFiles);
                }
                self.send(Event::Edited(format!("{}  ·  /{dir}", result?)));
                if self.due.is_some() {
                    self.due = Some(Instant::now());
                }
            }
            Job::File(op) => {
                let description = match op {
                    FileOp::Local(edit) => {
                        let description = match &edit {
                            Edit::CreateFolder(path) => format!("新建本地文件夹  ·  {path}"),
                            Edit::Rename { path, name } => {
                                format!("本地重命名  ·  {path} → {name}")
                            }
                            Edit::Trash(path) => format!("移至本地回收站  ·  {path}"),
                        };
                        browser::edit(cfg, edit)?;
                        description
                    }
                    FileOp::Release(path) => {
                        browser::release(cfg, &path)?;
                        format!("已释放本机空间  ·  {path}")
                    }
                    FileOp::Fetch(path) => {
                        browser::fetch(cfg, &path)?;
                        format!("已取回本地副本  ·  {path}")
                    }
                    FileOp::Undelete { path, entries } => {
                        let count = recycle::restore(cfg, &entries);
                        if count.is_err() {
                            // A directory restore can have a committed prefix.
                            self.send(Event::RefreshFiles);
                        }
                        format!("云端已恢复 {} 个文件  ·  {path}", count?)
                    }
                };
                self.send(Event::Edited(description));
                if self.due.is_some() {
                    self.due = Some(Instant::now());
                }
            }
            Job::History(path) => {
                validate_path(&path)?;
                self.send(Event::Versions(Remote::new(cfg)?.history(&path)?));
            }
            Job::Restore { rev, base } => {
                self.send(Event::Restored(Remote::new(cfg)?.restore(rev, base)?));
                if self.due.is_some() {
                    self.due = Some(Instant::now());
                }
            }
            Job::Preview | Job::Sync | Job::ConfirmDeletes(_) => {
                let preview = matches!(job, Job::Preview);
                let allow_mass_delete = matches!(job, Job::ConfirmDeletes(_));
                if let Job::ConfirmDeletes(approved) = job {
                    let (current, states) = sync_with_status(
                        cfg,
                        Options {
                            dry_run: true,
                            allow_mass_delete: false,
                        },
                    )?;
                    if !current.mass_delete_blocked()
                        || current.deleted != approved.deleted
                        || current.events != approved.events
                    {
                        self.send(Event::Report {
                            preview: true,
                            data: current,
                            states,
                        });
                        anyhow::bail!("待同步的文件发生了变化，已取消操作。请重新核对预览。");
                    }
                }
                let result = sync_with_status(
                    cfg,
                    Options {
                        dry_run: preview,
                        allow_mass_delete,
                    },
                );
                if self.due.is_some() {
                    if result.is_ok() {
                        self.auto = AutoSync::default();
                    }
                    let interval = Duration::from_secs(cfg.interval_secs);
                    self.due = Some(Instant::now() + self.auto.next_delay(interval));
                }
                let (data, states) = result?;
                self.send(Event::Report {
                    preview,
                    data,
                    states,
                });
            }
            _ => unreachable!(),
        }
        Ok(())
    }
}

// Opt-in is local to this profile. Never copy the token to a second file, and never
// resume automatically after the CLI or another process changes the configuration.
fn consent(cfg: &Config) -> Result<String> {
    let mut digest = blake3::Hasher::new();
    serde_json::to_writer(&mut digest, cfg)?;
    digest.update(cfg.root.canonicalize()?.as_os_str().as_encoded_bytes());
    Ok(format!("nkg-sync:auto:{}", digest.finalize()))
}

fn consent_path(config: &Path) -> PathBuf {
    let mut name = config.as_os_str().to_owned();
    name.push(".desktop");
    PathBuf::from(name)
}

fn read_consent(config: &Path) -> Result<Option<String>> {
    let path = consent_path(config);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(m) => ensure!(
            m.is_file() && m.len() < 128,
            "桌面状态路径被占用：{}",
            path.display()
        ),
    }
    let value = fs::read_to_string(&path)?;
    ensure!(
        value.starts_with("nkg-sync:auto:"),
        "桌面状态路径被占用：{}",
        path.display()
    );
    Ok(Some(value))
}

fn set_consent(config: &Path, value: Option<String>) -> Result<()> {
    let path = consent_path(config);
    if read_consent(config)?.is_some() {
        fs::remove_file(&path)?;
    }
    if let Some(value) = value {
        File::create_new(path)?.write_all(value.as_bytes())?;
    }
    Ok(())
}
