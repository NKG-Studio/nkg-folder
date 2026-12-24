//! Local filename/path index. Disk I/O and matching never run on the UI thread.
use crate::scroll::Floating;
use eframe::egui;
#[cfg(not(windows))]
use notify::{EventKind, RecursiveMode, Watcher};
use serde::Serialize;
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub(crate) const CACHE_NAME: &str = "file-index-v2.sqlite";
const LIMIT: usize = 500;
mod database;
#[cfg(windows)]
mod ntfs;
mod scanner;
#[cfg(windows)]
mod watch;
use database::{Reader, Writer};

#[cfg(windows)]
pub(crate) use ntfs::parallel;

#[derive(Clone, serde::Serialize, serde::Deserialize, Debug)]
struct Checkpoint {
    root: PathBuf,
    volume: u32,
    journal: u64,
    next: i64,
}

#[derive(Clone)]
struct Item {
    path: PathBuf,
    directory: bool,
}

impl Item {
    fn new(path: PathBuf, directory: bool) -> Self {
        Self { path, directory }
    }
    #[cfg(test)]
    fn path(&self) -> PathBuf {
        self.path.clone()
    }
}

#[derive(Default)]
struct Index {
    count: usize,
    database: Option<Arc<database::Location>>,
    failed: bool,
    revision: u64,
    scanning: bool,
    skipped: usize,
    warning: String,
}

#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct Hit {
    #[serde(with = "crate::backend::compact_path")]
    pub path: PathBuf,
    pub directory: bool,
}

impl Hit {
    fn new(path: PathBuf, directory: bool) -> Self {
        Self { path, directory }
    }
}

#[derive(Default, Clone, Serialize, serde::Deserialize)]
struct Results {
    ticket: u64,
    revision: u64,
    hits: Vec<Hit>,
    total: usize,
    elapsed: Duration,
    complete: bool,
}

// Until the remote session is registered, retain the same scopes a local writer
// would see. Once registered, send directly on the command pipe so begin precedes
// the file operation, without waiting for the query worker's polling interval.
#[derive(Default)]
struct Deletions {
    roots: Arc<[PathBuf]>,
    active: Vec<PathBuf>,
    finished: Vec<PathBuf>,
    remote: Option<(Arc<crate::backend::Client>, u64)>,
}

impl Deletions {
    fn set(&mut self, path: PathBuf, active: bool) {
        if let Some((client, session)) = &self.remote {
            client.send(crate::backend::Command::GlobalDelete {
                session: *session,
                path,
                active,
            });
            return;
        }
        // The panel may supply a canonical \\?\C:\ path; local_roots and the
        // database use C:\. Keep the indexed spelling for a verbatim watch root.
        #[cfg(windows)]
        let path = if !self.roots.is_empty() && !self.roots.iter().any(|r| path.starts_with(r)) {
            use std::path::{Component, Prefix};
            let mut parts = path.components();
            let Some(Component::Prefix(prefix)) = parts.next() else {
                return;
            };
            let Prefix::VerbatimDisk(drive) = prefix.kind() else {
                return;
            };
            let mut normal = PathBuf::from(format!("{}:", drive as char));
            normal.extend(parts);
            if !self.roots.iter().any(|r| normal.starts_with(r)) {
                return;
            }
            normal
        } else {
            path
        };
        if active {
            self.active.push(path);
        } else {
            if let Some(i) = self.active.iter().position(|p| *p == path) {
                self.active.swap_remove(i);
            }
            // A failed delete may have removed only part of the tree. Never
            // assume absence: scanner::update checks the current path and type.
            self.finished.push(path);
        }
    }

    fn connect(&mut self, client: Arc<crate::backend::Client>, session: u64) {
        for (paths, active) in [(&mut self.finished, false), (&mut self.active, true)] {
            for path in paths.drain(..) {
                client.send(crate::backend::Command::GlobalDelete {
                    session,
                    path,
                    active,
                });
            }
        }
        self.remote = Some((client, session));
    }

    fn scopes(&self) -> impl Iterator<Item = &PathBuf> {
        self.active.iter().chain(&self.finished)
    }
}

struct Engine {
    index: Arc<RwLock<Index>>,
    deletions: Arc<Mutex<Deletions>>,
    stop: Arc<AtomicBool>,
    rebuild: Arc<AtomicBool>,
    ticket: Arc<AtomicU64>,
    tx: mpsc::Sender<(u64, String)>,
    rx: mpsc::Receiver<Results>,
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.ticket.fetch_add(1, Ordering::Relaxed);
    }
}

impl Engine {
    fn start(roots: Vec<PathBuf>, cache: Option<PathBuf>, ctx: egui::Context) -> Self {
        let roots = scanner::minimal_roots(&roots);
        if let Some(client) = crate::backend::client() {
            return Self::remote(roots, cache, ctx, client.clone());
        }
        let index = Arc::new(RwLock::new(Index {
            scanning: true,
            ..Index::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let rebuild = Arc::new(AtomicBool::new(false));
        let ticket = Arc::new(AtomicU64::new(0));
        let (tx, queries) = mpsc::channel::<(u64, String)>();
        let (results, rx) = mpsc::channel();
        let roots: Arc<[PathBuf]> = roots.into();
        let deletions = Arc::new(Mutex::new(Deletions {
            roots: roots.clone(),
            ..Default::default()
        }));
        let engine = Self {
            index,
            deletions: deletions.clone(),
            stop,
            rebuild,
            ticket,
            tx,
            rx,
        };
        let data = engine.index.clone();
        let stop = engine.stop.clone();
        let rebuild = engine.rebuild.clone();
        let current = engine.ticket.clone();
        thread::spawn(move || {
            let run = || -> Result<(), String> {
                let mut writer = Writer::open(cache, stop.clone())?;
                let state = writer.state()?;
                {
                    let mut index = data.write().unwrap();
                    index.count = state.count;
                    index.revision = state.revision;
                    index.database = Some(writer.location.clone());
                }
                let mut reader = Reader::open(writer.location.clone())?;
                let (query_stop, query_data, repaint) = (stop.clone(), data.clone(), ctx.clone());
                thread::spawn(move || {
                    while !query_stop.load(Ordering::Relaxed) {
                        let Ok(mut query) = queries.recv_timeout(Duration::from_millis(200)) else {
                            continue;
                        };
                        while let Ok(newer) = queries.try_recv() {
                            query = newer;
                        }
                        if current.load(Ordering::Relaxed) != query.0 {
                            continue;
                        }
                        if let Err(error) = reader.find(
                            &query.1,
                            query.0,
                            current.clone(),
                            query_stop.clone(),
                            |result| {
                                let _ = results.send(result);
                                repaint.request_repaint();
                            },
                        ) {
                            fail_index(&query_data, &query_stop, &repaint, error);
                            break;
                        }
                    }
                });
                maintain(
                    data.clone(),
                    &roots,
                    &mut writer,
                    stop.clone(),
                    rebuild,
                    deletions,
                    ctx.clone(),
                )
            };
            if let Err(error) = run() {
                fail_index(&data, &stop, &ctx, error);
            }
        });
        engine
    }
}

#[derive(Serialize, serde::Deserialize)]
enum RemoteEvent {
    Status {
        count: usize,
        revision: u64,
        scanning: bool,
        skipped: usize,
        failed: bool,
        warning: String,
    },
    Result(Results),
}

pub(crate) struct RemoteControl {
    deletions: Arc<Mutex<Deletions>>,
    ticket: Arc<AtomicU64>,
    tx: mpsc::Sender<(u64, String)>,
    rebuild: Arc<AtomicBool>,
}
impl RemoteControl {
    pub fn deletion(&self, path: PathBuf, active: bool) {
        self.deletions.lock().unwrap().set(path, active);
    }

    pub fn query(&self, ticket: u64, query: String) {
        self.ticket.store(ticket, Ordering::Relaxed);
        if !query.trim().is_empty() {
            let _ = self.tx.send((ticket, query));
        }
    }
    pub fn rebuild(&self) {
        self.rebuild.store(true, Ordering::Relaxed);
    }
}

pub(crate) fn serve_remote(
    roots: Vec<PathBuf>,
    cache: Option<PathBuf>,
    sink: &crate::backend::Sink,
    ready: impl FnOnce(RemoteControl),
) {
    let engine = Engine::start(roots, cache, egui::Context::default());
    ready(RemoteControl {
        deletions: engine.deletions.clone(),
        ticket: engine.ticket.clone(),
        tx: engine.tx.clone(),
        rebuild: engine.rebuild.clone(),
    });
    let mut last_status = Instant::now() - Duration::from_secs(1);
    let mut previous = None;
    let mut first_page = None;
    while !sink.stop.load(Ordering::Relaxed) {
        if last_status.elapsed() >= Duration::from_millis(100) {
            let index = engine.index.read().unwrap();
            let status = (
                index.count,
                index.revision,
                index.scanning,
                index.skipped,
                index.failed,
                index.warning.clone(),
            );
            drop(index);
            if previous.as_ref() != Some(&status) {
                let (count, revision, scanning, skipped, failed, ref warning) = status;
                if !sink.emit(
                    &RemoteEvent::Status {
                        count,
                        revision,
                        scanning,
                        skipped,
                        failed,
                        warning: warning.clone(),
                    },
                    false,
                ) {
                    break;
                }
                previous = Some(status);
            }
            last_status = Instant::now();
        }
        match engine.rx.recv_timeout(Duration::from_millis(100)) {
            Ok(mut result) => {
                if result.ticket != engine.ticket.load(Ordering::Relaxed) {
                    continue;
                }
                // The final count refers to the same read snapshot as the first page.
                if result.complete && first_page == Some((result.ticket, result.revision)) {
                    result.hits.clear();
                }
                first_page = (!result.complete).then_some((result.ticket, result.revision));
                if !sink.emit(&RemoteEvent::Result(result), false) {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let index = engine.index.read().unwrap();
                if index.failed {
                    sink.error(index.warning.clone());
                }
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

impl Engine {
    fn remote(
        roots: Vec<PathBuf>,
        cache: Option<PathBuf>,
        ctx: egui::Context,
        client: Arc<crate::backend::Client>,
    ) -> Self {
        let index = Arc::new(RwLock::new(Index {
            scanning: true,
            ..Default::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let rebuild = Arc::new(AtomicBool::new(false));
        let ticket = Arc::new(AtomicU64::new(0));
        let (tx, requests) = mpsc::channel::<(u64, String)>();
        let (results, rx) = mpsc::channel();
        let deletions = Arc::new(Mutex::new(Deletions::default()));
        let engine = Self {
            index: index.clone(),
            deletions: deletions.clone(),
            stop: stop.clone(),
            rebuild: rebuild.clone(),
            ticket: ticket.clone(),
            tx,
            rx,
        };
        thread::spawn(move || {
            let run = || -> Result<(), String> {
                let stream = client.stream(crate::backend::Command::Global { roots, cache })?;
                let session = stream.id;
                // First status acknowledges registration before queries may reference this session.
                let (first, _): (RemoteEvent, bool) = stream.recv()?;
                deletions.lock().unwrap().connect(client.clone(), session);
                let control_stop = stop.clone();
                let control = client.clone();
                thread::spawn(move || {
                    let mut last_ticket = 0;
                    while !control_stop.load(Ordering::Relaxed) {
                        match requests.recv_timeout(Duration::from_millis(10)) {
                            Ok((number, query)) => {
                                last_ticket = number;
                                control.send(crate::backend::Command::Query {
                                    session,
                                    ticket: number,
                                    query,
                                });
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                        }
                        let current = ticket.load(Ordering::Relaxed);
                        if current != last_ticket {
                            last_ticket = current;
                            control.send(crate::backend::Command::Query {
                                session,
                                ticket: current,
                                query: String::new(),
                            });
                        }
                        if rebuild.swap(false, Ordering::Relaxed) {
                            control.send(crate::backend::Command::Rebuild(session));
                        }
                    }
                    control.send(crate::backend::Command::Cancel(session));
                });
                let mut event = first;
                loop {
                    match event {
                        RemoteEvent::Status {
                            count,
                            revision,
                            scanning,
                            skipped,
                            failed,
                            warning,
                        } => {
                            let mut index = index.write().unwrap();
                            index.count = count;
                            index.failed = failed;
                            index.revision = revision;
                            index.scanning = scanning;
                            index.skipped = skipped;
                            index.warning = warning;
                        }
                        RemoteEvent::Result(result) => {
                            if results.send(result).is_err() {
                                break;
                            }
                        }
                    }
                    ctx.request_repaint();
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    event = stream.recv()?.0;
                }
                Ok(())
            };
            if let Err(error) = run() {
                let mut index = index.write().unwrap();
                index.scanning = false;
                index.warning = error;
                index.failed = true;
            }
            stop.store(true, Ordering::Relaxed);
            ctx.request_repaint();
        });
        engine
    }
}

#[cfg(test)]
fn scan(roots: &[PathBuf], stop: &AtomicBool, mut batch: impl FnMut(Vec<Item>)) -> (usize, String) {
    let mut pending: Vec<_> = roots.iter().cloned().map(|path| (path, None)).collect();
    let mut items = Vec::new();
    let mut skipped = 0;
    let mut warning = String::new();
    while let Some((path, cached)) = pending.pop() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let metadata = match cached
            .map(Ok)
            .unwrap_or_else(|| fs::symlink_metadata(&path))
        {
            Ok(metadata) => metadata,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    skipped += 1;
                    if warning.is_empty() {
                        warning = format!("{}：{error}", crate::model::display_path(&path));
                    }
                }
                continue;
            }
        };
        let directory = metadata.is_dir();
        let mut link = metadata.file_type().is_symlink();
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            link |= metadata.file_attributes() & 0x400 != 0;
        }
        items.push(Item::new(path.clone(), directory));
        if directory && !link {
            match fs::read_dir(&path) {
                Ok(entries) => {
                    for entry in entries {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        match entry {
                            // On Windows DirEntry metadata comes from the directory enumeration.
                            Ok(entry) => pending.push((entry.path(), entry.metadata().ok())),
                            Err(error) => {
                                skipped += 1;
                                if warning.is_empty() {
                                    warning = error.to_string();
                                }
                            }
                        }
                    }
                }
                Err(error) => {
                    skipped += 1;
                    if warning.is_empty() {
                        warning = format!("{}：{error}", crate::model::display_path(&path));
                    }
                }
            }
        }
        if items.len() >= 4096 {
            batch(std::mem::take(&mut items));
        }
    }
    if !items.is_empty() {
        batch(items);
    }
    (skipped, warning)
}

fn scan_parallel(
    roots: &[PathBuf],
    stop: &AtomicBool,
    batch: impl FnMut(Vec<Item>) + Send,
) -> (usize, String) {
    scanner::run(roots, stop, batch)
}

fn fail_index(data: &RwLock<Index>, stop: &AtomicBool, ctx: &egui::Context, error: String) {
    let mut index = data.write().unwrap();
    index.failed = true;
    index.scanning = false;
    index.warning = format!("搜索数据库不可用：{error}");
    stop.store(true, Ordering::Relaxed);
    ctx.request_repaint();
}

fn publish(data: &RwLock<Index>, ctx: &egui::Context, state: database::State) {
    let mut index = data.write().unwrap();
    index.count = state.count;
    index.revision = state.revision;
    ctx.request_repaint();
}

fn maintain(
    data: Arc<RwLock<Index>>,
    roots: &[PathBuf],
    writer: &mut Writer,
    stop: Arc<AtomicBool>,
    rebuild: Arc<AtomicBool>,
    deletions: Arc<Mutex<Deletions>>,
    ctx: egui::Context,
) -> Result<(), String> {
    #[cfg(windows)]
    let (watcher, mut watch_warning) = watch::Watches::start(roots, deletions.clone());
    #[cfg(not(windows))]
    let (_watcher, receiver, mut watch_warning) = {
        let (events, receiver) = mpsc::sync_channel(65_536);
        let overflow = rebuild.clone();
        let deleting = deletions.clone();
        let mut watcher = notify::RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| {
                if let Ok(event) = &event
                    && !event.need_rescan()
                    && !matches!(
                        event.kind,
                        EventKind::Create(_)
                            | EventKind::Remove(_)
                            | EventKind::Modify(notify::event::ModifyKind::Name(_))
                            | EventKind::Any
                    )
                {
                    return;
                }
                if let Ok(event) = &event
                    && !event.need_rescan()
                    && !event.paths.is_empty()
                    && {
                        let deleting = deleting.lock().unwrap();
                        event
                            .paths
                            .iter()
                            .all(|path| deleting.scopes().any(|p| path.starts_with(p)))
                    }
                {
                    return;
                }
                if events.try_send(event).is_err() {
                    overflow.store(true, Ordering::Relaxed);
                }
            },
            notify::Config::default().with_follow_symlinks(false),
        );
        let mut watch_warning = String::new();
        match &mut watcher {
            Ok(watcher) => {
                for root in roots {
                    if let Err(error) = watcher.watch(root, RecursiveMode::Recursive) {
                        watch_warning = format!("部分位置无法自动更新，请手动重建：{error}");
                    }
                }
            }
            Err(error) => watch_warning = format!("自动更新不可用，请手动重建：{error}"),
        }
        (watcher, receiver, watch_warning)
    };
    let initial = writer.state()?;
    let mut checkpoints: Vec<Checkpoint> =
        serde_json::from_str(&initial.checkpoints).map_err(|e| e.to_string())?;
    let mut full = initial.dirty || initial.roots != database::roots_key(roots);
    let mut startup = true;
    let mut last_check = Instant::now();
    let mut lost = std::collections::HashSet::<PathBuf>::new();
    let location = writer.location.clone();
    data.write().unwrap().warning.clone_from(&watch_warning);
    while !stop.load(Ordering::Relaxed) {
        full |= rebuild.swap(false, Ordering::Relaxed);
        let mut changed = Vec::new();
        let previous_gaps = lost.len();
        if !startup && !full {
            #[cfg(windows)]
            if let Some(error) = watcher.collect(roots, &mut changed, &mut lost) {
                watch_warning = format!("目录通知失败，已安排核对；后续请手动重建：{error}");
                data.write().unwrap().warning.clone_from(&watch_warning);
            }
            #[cfg(not(windows))]
            {
                let until = Instant::now() + Duration::from_millis(40);
                while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                    match receiver.recv_timeout(until.saturating_duration_since(Instant::now())) {
                        Ok(Ok(event)) if !event.need_rescan() => {
                            changed.extend(event.paths);
                            if changed.len() <= 65_536 {
                                continue;
                            }
                        }
                        Ok(Err(error)) => {
                            watch_warning =
                                format!("目录通知失败，已安排核对；后续请手动重建：{error}");
                            data.write().unwrap().warning.clone_from(&watch_warning);
                        }
                        Ok(Ok(_)) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            thread::sleep(Duration::from_millis(40));
                            break;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => break,
                    }
                    full = true;
                    break;
                }
            }
        }
        let finished = {
            let mut deleting = deletions.lock().unwrap();
            // Events queued just before begin are covered too. Do not suppress
            // ancestors (including a lost buffer) or the other end of a move.
            if !deleting.active.is_empty() {
                changed.retain(|path| !deleting.active.iter().any(|p| path.starts_with(p)));
            }
            std::mem::take(&mut deleting.finished)
        };
        // Take each volume's cursor before enumerating it. Changes during enumeration
        // remain in both the journal and the bounded notification queue for the next pass.
        let mut save_cursor = false;
        let periodic = last_check.elapsed() >= Duration::from_secs(30);
        if startup
            || full
            || periodic
            || previous_gaps != lost.len()
            || (!lost.is_empty() && !finished.is_empty())
        {
            #[cfg(windows)]
            let mut next = Vec::with_capacity(roots.len());
            #[cfg(not(windows))]
            let next = Vec::new();
            for root in roots {
                let old = checkpoints.iter().find(|c| &c.root == root);
                #[cfg(windows)]
                if !startup
                    && !full
                    && ((!periodic && !lost.contains(root))
                        || deletions
                            .lock()
                            .unwrap()
                            .active
                            .iter()
                            .any(|p| p.starts_with(root)))
                {
                    // Never advance the durable cursor past suppressed events.
                    // Collapse repeated overflows during the operation into one
                    // replay (or a root check if the journal is unavailable).
                    if let Some(old) = old {
                        next.push(old.clone());
                    }
                    continue;
                }
                let gap = lost.remove(root);
                #[cfg(windows)]
                if !full
                    && let Some(old) = old
                    && let Some((paths, checkpoint)) = ntfs::changes(old, &stop)
                {
                    save_cursor |= old.next != checkpoint.next;
                    changed.extend(paths);
                    next.push(checkpoint);
                    continue;
                }
                if startup || full || gap || old.is_some() {
                    changed.push(root.clone());
                    #[cfg(windows)]
                    if let Some(checkpoint) = ntfs::checkpoint(root) {
                        next.push(checkpoint);
                    }
                }
            }
            // A volume gaining USN access needs a full baseline before its first cursor.
            // Volumes without a cursor rely on the watcher until restart/manual rebuild.
            checkpoints = next;
            if startup || full || periodic {
                last_check = Instant::now();
            }
        }
        changed.extend(finished);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        changed.retain(|path| !cache_file(path, Some(&location.path)));
        if !changed.is_empty() || full {
            data.write().unwrap().scanning = true;
            ctx.request_repaint();
            let generation = writer.begin_scan(full)?;
            let mut failure = None;
            let (changed, skipped, warning) =
                scanner::update(roots, changed, &stop, |mut batch| {
                    if failure.is_some() || stop.load(Ordering::Relaxed) {
                        return;
                    }
                    batch.retain(|item| !cache_file(&item.path, Some(&location.path)));
                    if batch.is_empty() {
                        return;
                    }
                    match writer.insert(batch, generation) {
                        Ok(state) => publish(&data, &ctx, state),
                        Err(error) => {
                            failure = Some(error);
                            stop.store(true, Ordering::Relaxed);
                        }
                    }
                });
            if let Some(error) = failure {
                return Err(error);
            }
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            writer.prune(&changed, generation, full, |state| {
                publish(&data, &ctx, state)
            })?;
            publish(&data, &ctx, writer.finish(roots, &checkpoints)?);
            let mut index = data.write().unwrap();
            index.scanning = false;
            index.skipped = skipped;
            if !warning.is_empty() {
                index.warning = warning;
            } else if full {
                index.warning.clone_from(&watch_warning);
            }
            ctx.request_repaint();
        } else {
            if save_cursor {
                publish(&data, &ctx, writer.finish(roots, &checkpoints)?);
            }
            if startup {
                data.write().unwrap().scanning = false;
                ctx.request_repaint();
            }
        }
        startup = false;
        full = false;
    }
    Ok(())
}

fn cache_file(path: &Path, cache: Option<&Path>) -> bool {
    let Some(cache) = cache else { return false };
    let parent = cache.parent();
    if let Some(parent) = parent
        && parent
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().starts_with(b".nkg-index-"))
        && path.starts_with(parent)
    {
        return true;
    }
    let Some(name) = path.file_name() else {
        return false;
    };
    let name = name.as_encoded_bytes();
    let base = cache.file_name().unwrap_or_default().as_encoded_bytes();
    let sidecar = name.get(base.len()..).is_some_and(|suffix| {
        (suffix.is_empty()
            || suffix.eq_ignore_ascii_case(b"-wal")
            || suffix.eq_ignore_ascii_case(b"-shm")
            || suffix.eq_ignore_ascii_case(b"-journal"))
            && name[..base.len()].eq_ignore_ascii_case(base)
    });
    (sidecar || name.starts_with(b".nkg-index-"))
        && (path.parent() == parent
            || path.parent().zip(parent).is_some_and(|(actual, expected)| {
                actual
                    .as_os_str()
                    .eq_ignore_ascii_case(expected.as_os_str())
            }))
}

pub fn local_roots() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        use windows::{
            Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives},
            core::PCWSTR,
        };
        let mask = unsafe { GetLogicalDrives() };
        (0..26)
            .filter(|i| mask & (1 << i) != 0)
            .filter_map(|i| {
                let root = format!("{}:\\", (b'A' + i) as char);
                let wide: Vec<_> = root.encode_utf16().chain(Some(0)).collect();
                // Fixed and removable local disks; network/offline locations must not stall local indexing.
                matches!(unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) }, 2 | 3)
                    .then(|| PathBuf::from(root))
            })
            .collect()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(engine: &Engine, mut check: impl FnMut(&Index) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let index = engine.index.read().unwrap();
            assert!(!index.failed, "{}", index.warning);
            if check(&index) {
                return;
            }
            drop(index);
            assert!(Instant::now() < deadline, "index did not converge");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn paths(engine: &Engine) -> Vec<PathBuf> {
        let location = engine.index.read().unwrap().database.clone().unwrap();
        let mut paths = Reader::open(location).unwrap().paths();
        paths.sort();
        paths
    }

    fn shutdown(engine: Engine) {
        engine.stop.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&engine.index) > 1 {
            assert!(Instant::now() < deadline, "index workers did not stop");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn completed_scan(cache: &Path) -> Option<(i64, i64)> {
        crate::backend::user_io(|| {
            let conn = rusqlite::Connection::open_with_flags(
                cache,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .map_err(|e| e.to_string())?;
            conn.query_row(
                "SELECT generation,dirty,(SELECT count(*) FROM files WHERE seen=state.generation) FROM state WHERE id=1",
                [],
                |row| {
                    let dirty = row.get::<_, bool>(1)?;
                    Ok((!dirty).then_some((row.get(0)?, row.get(2)?)))
                },
            )
            .map_err(|e| e.to_string())
        })
        .unwrap()
    }

    #[test]
    fn delete_sync_rechecks_partial_failure_replacement_and_success() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("files");
        let target = root.join("work");
        let gone = target.join("gone");
        let survivor = target.join("survivor");
        let sibling = root.join("work2");
        fs::create_dir_all(&target).unwrap();
        fs::write(&gone, b"").unwrap();
        fs::write(&survivor, b"").unwrap();
        let cache = temp.path().join(CACHE_NAME);
        let mut search = GlobalSearch {
            engine: Some(Engine::start(
                vec![root.clone()],
                Some(cache.clone()),
                egui::Context::default(),
            )),
            ..Default::default()
        };
        let engine = search.engine.as_ref().unwrap();
        wait(engine, |i| !i.scanning && i.count == 4);
        search.begin_delete(&target);
        fs::remove_file(&gone).unwrap();
        fs::write(&sibling, b"").unwrap();
        // A concurrent sibling must be searchable before the operation ends.
        wait(engine, |i| !i.scanning && i.count == 5);
        assert!(paths(engine).contains(&sibling));
        search.finish_delete(&target);
        wait(engine, |i| !i.scanning && i.count == 4);
        let actual = paths(engine);
        assert!(!actual.contains(&gone) && actual.contains(&survivor));
        assert_eq!(completed_scan(&cache).unwrap().1, 2);

        search.begin_delete(&target);
        fs::remove_dir_all(&target).unwrap();
        fs::write(&target, b"replacement").unwrap();
        search.finish_delete(&target);
        wait(engine, |i| !i.scanning && i.count == 3);
        assert!(paths(engine).contains(&target));
        search.begin_delete(&target);
        fs::remove_file(&target).unwrap();
        search.finish_delete(&target);
        wait(engine, |i| !i.scanning && i.count == 2);
        assert_eq!(paths(engine), [root, sibling]);
        shutdown(search.engine.take().unwrap());
    }

    #[test]
    fn renaming_a_file_never_reindexes_its_siblings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("files");
        let unrelated = root.join("unrelated/deep");
        fs::create_dir_all(&unrelated).unwrap();
        for n in 0..256 {
            fs::write(unrelated.join(n.to_string()), b"").unwrap();
        }
        let old = root.join("before.txt");
        let new = root.join("BEFORE.txt");
        fs::write(&old, "a").unwrap();
        let cache = temp.path().join(CACHE_NAME);
        let engine = Engine::start(
            vec![root.clone()],
            Some(cache.clone()),
            egui::Context::default(),
        );
        wait(&engine, |i| !i.scanning && i.count == 260);
        let (before, _) = completed_scan(&cache).unwrap();
        fs::rename(&old, &new).unwrap();
        wait(&engine, |i| {
            !i.scanning
                && completed_scan(&cache).is_some_and(|(generation, seen)| {
                    if generation == before {
                        return false;
                    }
                    // Incremental scans mark every enumerated row, including unchanged rows.
                    // A parent rescan would touch 260 rows despite producing the same results.
                    assert_eq!(seen, 1);
                    true
                })
        });
        let actual = paths(&engine);
        assert!(actual.contains(&new) && !actual.contains(&old));
        shutdown(engine);
    }

    #[test]
    fn sqlite_live_changes_rebuild_restart_and_scope() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("files");
        fs::create_dir_all(root.join("old/deep")).unwrap();
        fs::write(root.join("old/deep/配置 CONFIG.rs"), "data").unwrap();
        let cache = temp.path().join("index.sqlite");
        let engine = Engine::start(
            vec![root.clone()],
            Some(cache.clone()),
            egui::Context::default(),
        );
        wait(&engine, |i| !i.scanning && i.count == 4);
        let ticket = engine.ticket.fetch_add(1, Ordering::Relaxed) + 1;
        engine
            .tx
            .send((ticket, "DEEP 配置 config.RS".into()))
            .unwrap();
        let result = engine.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(result.total, 1);
        assert_eq!(result.hits[0].path, root.join("old/deep/配置 CONFIG.rs"));
        fs::rename(root.join("old"), root.join("OLD")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let actual = paths(&engine);
            if actual.contains(&root.join("OLD/deep/配置 CONFIG.rs"))
                && !actual.contains(&root.join("old/deep/配置 CONFIG.rs"))
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "case-only rename did not converge"
            );
            thread::sleep(Duration::from_millis(20));
        }
        for i in 0..1200 {
            fs::write(root.join(format!("OLD/deep/file-{i}.txt")), "data").unwrap();
        }
        fs::hard_link(root.join("OLD/deep/file-0.txt"), root.join("alias.txt")).unwrap();
        fs::rename(root.join("OLD"), root.join("renamed")).unwrap();
        for i in (0..1200).step_by(3) {
            fs::remove_file(root.join(format!("renamed/deep/file-{i}.txt"))).unwrap();
        }
        let mut expected = Vec::new();
        scan(
            std::slice::from_ref(&root),
            &AtomicBool::new(false),
            |batch| expected.extend(batch.into_iter().map(|i| i.path)),
        );
        expected.sort();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if paths(&engine) == expected && !engine.index.read().unwrap().scanning {
                break;
            }
            assert!(Instant::now() < deadline, "notifications did not converge");
            thread::sleep(Duration::from_millis(40));
        }
        let mut before = 0;
        wait(&engine, |i| {
            if !i.scanning
                && let Some((generation, _)) = completed_scan(&cache)
            {
                before = generation;
                return true;
            }
            false
        });
        engine.rebuild.store(true, Ordering::Relaxed);
        wait(&engine, |i| {
            !i.scanning
                && !engine.rebuild.load(Ordering::Relaxed)
                && completed_scan(&cache).is_some_and(|(generation, _)| generation > before)
        });
        assert_eq!(paths(&engine), expected);
        shutdown(engine);
        fs::write(root.join("offline.txt"), "new while stopped").unwrap();
        fs::remove_file(root.join("alias.txt")).unwrap();
        fs::create_dir(root.join("alias.txt")).unwrap();
        fs::write(root.join("alias.txt/child"), b"").unwrap();
        fs::rename(root.join("renamed/deep"), root.join("renamed/DEEP")).unwrap();
        expected.clear();
        scan(
            std::slice::from_ref(&root),
            &AtomicBool::new(false),
            |batch| expected.extend(batch.into_iter().map(|i| i.path)),
        );
        expected.sort();
        let restarted = Engine::start(
            vec![root.clone()],
            Some(cache.clone()),
            egui::Context::default(),
        );
        wait(&restarted, |i| !i.scanning);
        assert_eq!(paths(&restarted), expected);
        shutdown(restarted);
        let narrowed = root.join("renamed");
        let engine = Engine::start(
            vec![narrowed.clone()],
            Some(cache),
            egui::Context::default(),
        );
        wait(&engine, |i| !i.scanning);
        expected.retain(|p| p.starts_with(&narrowed));
        assert_eq!(paths(&engine), expected);
        shutdown(engine);
    }

    #[test]
    fn sqlite_cache_and_sidecars_are_not_indexed() {
        let temp = tempfile::tempdir().unwrap();
        let mut expected = vec![temp.path().to_owned()];
        for name in [
            "file-index.bin",
            "file-index.json",
            "file-index.sqlite",
            "keep.txt",
        ] {
            let path = temp.path().join(name);
            fs::write(&path, "ordinary file").unwrap();
            expected.push(path);
        }
        expected.sort();
        let cache = temp.path().join(CACHE_NAME);
        let engine = Engine::start(
            vec![temp.path().to_owned()],
            Some(cache.clone()),
            egui::Context::default(),
        );
        wait(&engine, |i| !i.scanning);
        assert_eq!(paths(&engine), expected);
        for base in [CACHE_NAME, "custom.sqlite"] {
            let cache = temp.path().join(base);
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let name = format!("{base}{suffix}");
                assert!(cache_file(&temp.path().join(&name), Some(&cache)));
                assert!(!cache_file(
                    &temp.path().join("nested").join(name),
                    Some(&cache)
                ));
            }
            assert!(!cache_file(
                &temp.path().join(format!("{base}-notes")),
                Some(&cache)
            ));
        }
        shutdown(engine);
        for path in &expected[1..] {
            assert_eq!(fs::read_to_string(path).unwrap(), "ordinary file");
        }
    }

    #[test]
    fn scanner_does_not_follow_junctions() {
        use std::os::windows::process::CommandExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("files");
        let outside = temp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("must-not-be-indexed.txt"), "data").unwrap();
        let link = root.join("junction");
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .creation_flags(0x08000000)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut found = Vec::new();
        scan_parallel(
            std::slice::from_ref(&root),
            &AtomicBool::new(false),
            |batch| found.extend(batch.into_iter().map(|item| item.path())),
        );
        found.sort();
        assert_eq!(found, vec![root.clone(), link.clone()]);
        // A delayed notification for a child must not bypass the ancestor check.
        let child = link.join("must-not-be-indexed.txt");
        let (pruned, skipped, _) = scanner::update(
            &[root],
            vec![child.clone()],
            &AtomicBool::new(false),
            |_| panic!("followed a junction during incremental update"),
        );
        assert_eq!(pruned, vec![child]);
        assert_eq!(skipped, 0);
        fs::remove_dir(link).unwrap();
        assert!(outside.join("must-not-be-indexed.txt").exists());
    }

    #[test]
    fn typing_submits_in_the_same_frame_and_empty_input_cancels() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut search = GlobalSearch {
            open: true,
            focus: true,
            engine: Some(Engine::start(
                vec![temp.path().to_owned()],
                None,
                ctx.clone(),
            )),
            ..GlobalSearch::default()
        };
        let frame = |search: &mut GlobalSearch, events| {
            let _ = crate::test_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 800.0),
                    )),
                    events,
                    ..Default::default()
                },
                |_| {
                    search.show(&ctx);
                },
            );
        };
        frame(&mut search, vec![]);
        frame(&mut search, vec![egui::Event::Text("x".into())]);
        assert_eq!(search.query, "x");
        assert!(
            search.deadline.is_none(),
            "typing must not start a debounce timer"
        );
        assert!(
            search
                .engine
                .as_ref()
                .unwrap()
                .ticket
                .load(Ordering::Relaxed)
                >= 2
        );
        let ticket = search
            .engine
            .as_ref()
            .unwrap()
            .ticket
            .load(Ordering::Relaxed);
        frame(
            &mut search,
            vec![egui::Event::Key {
                key: egui::Key::Backspace,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
        );
        assert!(search.query.is_empty());
        assert!(search.deadline.is_none());
        assert!(search.results.hits.is_empty());
        assert!(
            search
                .engine
                .as_ref()
                .unwrap()
                .ticket
                .load(Ordering::Relaxed)
                > ticket
        );
    }

    #[test]
    fn parallel_scan_matches_serial_and_cancels() {
        let temp = tempfile::tempdir().unwrap();
        let roots: Vec<_> = (0..6)
            .map(|i| temp.path().join(format!("disk-{i}")))
            .collect();
        for root in &roots {
            fs::create_dir_all(root.join("nested/empty")).unwrap();
            for i in 0..40 {
                fs::write(root.join(format!("nested/文件-{i}.txt")), "test").unwrap();
            }
        }
        let stop = AtomicBool::new(false);
        let mut serial = Vec::new();
        let mut parallel = Vec::new();
        let serial_status = scan(&roots, &stop, |items| {
            serial.extend(items.into_iter().map(|item| item.path()))
        });
        let parallel_status = scan_parallel(&roots, &stop, |items| {
            parallel.extend(items.into_iter().map(|item| item.path()))
        });
        serial.sort();
        parallel.sort();
        assert_eq!(serial_status, parallel_status);
        assert_eq!(serial, parallel);
        assert_eq!(parallel.len(), 6 * 43);
        stop.store(true, Ordering::Relaxed);
        assert_eq!(
            scan_parallel(&roots, &stop, |_| panic!(
                "cancelled scan published results"
            )),
            (0, String::new())
        );
    }

    #[test]
    fn compact_hits_round_trip_and_count_keeps_first_page() {
        use std::os::windows::ffi::OsStringExt;
        let paths = [
            PathBuf::from("C:/项目/配置.txt"),
            PathBuf::from(OsString::from_wide(&[0xd800, 46, 97])),
        ];
        let page = Results {
            ticket: 1,
            revision: 7,
            hits: paths.iter().map(|p| Hit::new(p.clone(), false)).collect(),
            total: 2,
            ..Default::default()
        };
        let wire = serde_json::to_vec(&RemoteEvent::Result(page)).unwrap();
        let RemoteEvent::Result(page) = serde_json::from_slice(&wire).unwrap() else {
            panic!()
        };
        let (tx, rx) = mpsc::channel();
        tx.send(page).unwrap();
        tx.send(Results {
            ticket: 1,
            revision: 7,
            total: 850,
            complete: true,
            ..Default::default()
        })
        .unwrap();
        let mut view = GlobalSearch {
            open: true,
            query: "txt".into(),
            engine: Some(Engine {
                index: Default::default(),
                deletions: Default::default(),
                stop: Default::default(),
                rebuild: Default::default(),
                ticket: Arc::new(AtomicU64::new(1)),
                tx: mpsc::channel().0,
                rx,
            }),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let _ = crate::test_frame(&ctx, Default::default(), |_| {
            view.show(&ctx);
        });
        assert_eq!(view.results.total, 850);
        assert_eq!(view.results.hits[0].path, paths[0]);
        assert_eq!(view.results.hits[1].path, paths[1]);
        assert!(!view.pending);
    }

    #[test]
    fn modal_focus_results_enter_and_escape() {
        let ctx = egui::Context::default();
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join(CACHE_NAME);
        let root = temp.path().join("files");
        fs::create_dir(&root).unwrap();
        let file = root.join("config.rs");
        fs::write(&file, b"").unwrap();
        let mut search = GlobalSearch::default();
        search.open(Some(cache.clone()));
        let frame = |search: &mut GlobalSearch, events| {
            let mut action = None;
            let output = crate::test_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 800.0),
                    )),
                    events,
                    ..Default::default()
                },
                |_| {
                    action = search.show_with_roots(&ctx, || vec![root.clone()]);
                },
            );
            (output, action)
        };
        frame(&mut search, vec![]);
        let (output, _) = frame(&mut search, vec![]);
        assert!(ctx.memory(|memory| memory.has_focus(egui::Id::unique("global-search-input"))));
        assert!(output.shapes.iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Text(text) if text.galley.job.text == "索引未启动")));
        frame(&mut search, vec![egui::Event::Text("config".into())]);
        assert!(search.engine.is_none() && search.deadline.is_none() && !cache.exists());
        let key = |key| {
            vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }]
        };
        let (_, action) = frame(&mut search, key(egui::Key::Enter));
        assert!(action.is_none());
        let stop = search.engine.as_ref().unwrap().stop.clone();
        wait(search.engine.as_ref().unwrap(), |i| !i.scanning);
        let deadline = Instant::now() + Duration::from_secs(3);
        while search.results.hits.is_empty() {
            frame(&mut search, vec![]);
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        let (output, _) = frame(&mut search, vec![]);
        assert!(output.shapes.iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Text(text) if text.galley.job.text.contains("config.rs"))));
        let (_, action) = frame(&mut search, key(egui::Key::Enter));
        assert!(matches!(action, Some(Selection::Open(hit)) if hit.path == file));
        assert!(!search.open && stop.load(Ordering::Relaxed));
        search.open(Some(cache));
        frame(&mut search, vec![]);
        assert!(search.engine.is_none() && search.results.hits.is_empty());
        frame(&mut search, key(egui::Key::Escape));
        assert!(!search.open);
    }
}

#[derive(Default)]
pub struct GlobalSearch {
    pub open: bool,
    focus: bool,
    query: String,
    cache: Option<PathBuf>,
    engine: Option<Engine>,
    results: Results,
    pending: bool,
    revision: u64,
    deadline: Option<Instant>,
    selected: usize,
    count: usize,
    scanning: bool,
    failure: String,
}

pub enum Selection {
    Open(Hit),
    Locate(Hit),
}

impl GlobalSearch {
    pub fn begin_delete(&self, path: &Path) {
        if let Some(engine) = &self.engine {
            engine.deletions.lock().unwrap().set(path.to_owned(), true);
        }
    }

    pub fn finish_delete(&self, path: &Path) {
        if let Some(engine) = &self.engine {
            engine.deletions.lock().unwrap().set(path.to_owned(), false);
        }
    }

    pub fn open(&mut self, cache: Option<PathBuf>) {
        self.open = true;
        self.focus = true;
        self.cache = cache;
    }

    pub fn close(&mut self) {
        // Dropping the engine cancels both indexing and the live filesystem watches.
        *self = Self {
            query: std::mem::take(&mut self.query),
            ..Self::default()
        };
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Option<Selection> {
        self.show_with_roots(ctx, local_roots)
    }

    fn show_with_roots(
        &mut self,
        ctx: &egui::Context,
        roots: impl FnOnce() -> Vec<PathBuf>,
    ) -> Option<Selection> {
        if !self.open {
            return None;
        }
        let mut action = None;
        if let Some(engine) = &self.engine {
            while let Ok(mut results) = engine.rx.try_recv() {
                if results.ticket == engine.ticket.load(Ordering::Relaxed) {
                    if results.complete
                        && results.hits.is_empty()
                        && results.total != 0
                        && self.results.ticket == results.ticket
                        && self.results.revision == results.revision
                    {
                        results.hits = std::mem::take(&mut self.results.hits);
                    }
                    self.revision = results.revision;
                    self.pending = !results.complete;
                    self.results = results;
                    self.selected = self.selected.min(self.results.hits.len().saturating_sub(1));
                }
            }
            if let Ok(index) = engine.index.try_read() {
                self.count = index.count;
                self.scanning = index.scanning;
                self.failure.clear();
                if index.failed {
                    self.failure.push_str(&index.warning);
                    self.pending = false;
                    self.deadline = None;
                }
                if !index.failed
                    && index.revision > self.revision
                    && !self.pending
                    && !self.query.trim().is_empty()
                {
                    // Coalesce commits while building. Keystrokes still submit in this frame.
                    if index.scanning {
                        self.deadline
                            .get_or_insert_with(|| Instant::now() + Duration::from_millis(400));
                    } else {
                        self.deadline = Some(Instant::now());
                    }
                }
            }
        }
        let response = egui::Modal::new(egui::Id::unique("global-file-search")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 64.0).clamp(280.0, 940.0));
            let mut start = false;
            ui.horizontal(|ui| {
                ui.heading("全电脑搜索");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("关闭  Esc").clicked() {
                        self.open = false;
                    }
                    if let Some(engine) = &self.engine {
                        if ui
                            .add_enabled(!self.scanning, egui::Button::new("重建索引"))
                            .clicked()
                        {
                            engine.rebuild.store(true, Ordering::Relaxed);
                            self.scanning = true;
                        }
                    } else {
                        start = ui.button("启动索引").clicked();
                    }
                });
            });
            ui.add_space(3.0);
            let input = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .id(egui::Id::unique("global-search-input"))
                    .margin(egui::Margin::symmetric(7, 5))
                    .hint_text("搜索文件或文件夹…")
                    .desired_width(f32::INFINITY),
            );
            if std::mem::take(&mut self.focus) {
                input.request_focus();
            }
            if input.changed() {
                if let Some(engine) = &self.engine {
                    engine.ticket.fetch_add(1, Ordering::Relaxed);
                }
                self.results = Results::default();
                self.pending = false;
                self.selected = 0;
                self.deadline =
                    (self.engine.is_some() && !self.query.trim().is_empty()).then(Instant::now);
            }
            if self.engine.is_none()
                && self.open
                && (start
                    || (input.lost_focus()
                        && !self.query.trim().is_empty()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter))))
            {
                self.engine = Some(Engine::start(roots(), self.cache.take(), ctx.clone()));
                self.scanning = true;
                self.deadline = (!self.query.trim().is_empty()).then(Instant::now);
                input.request_focus();
            }
            if !self.failure.is_empty() {
                ui.colored_label(ui.visuals().error_fg_color, &self.failure);
            }
            ui.separator();
            let height = (ctx.content_rect().height() - 180.0).clamp(100.0, 480.0);
            if self.engine.is_none() {
                ui.allocate_ui(egui::vec2(ui.available_width(), height), |ui| {
                    ui.centered_and_justified(|ui| {
                        ui.weak("输入名称后按 Enter，或点击「启动索引」开始搜索");
                    });
                });
            } else if self.query.trim().is_empty() {
                ui.allocate_ui(egui::vec2(ui.available_width(), height), |ui| {
                    ui.centered_and_justified(|ui| {
                        ui.weak("输入名称搜索本机文件 · ↑ ↓ 选择 · Enter 打开");
                    });
                });
            } else if self.results.hits.is_empty() {
                ui.allocate_ui(egui::vec2(ui.available_width(), height), |ui| {
                    ui.centered_and_justified(|ui| {
                        ui.weak(if self.pending || self.deadline.is_some() {
                            "正在搜索…"
                        } else {
                            "无匹配"
                        });
                    });
                });
            } else {
                let up = ui.input(|i| i.key_pressed(egui::Key::ArrowUp));
                let down = ui.input(|i| i.key_pressed(egui::Key::ArrowDown));
                if up {
                    self.selected = self.selected.saturating_sub(1);
                }
                if down {
                    self.selected = (self.selected + 1).min(self.results.hits.len() - 1);
                }
                ui.scope(|ui| {
                    ui.set_min_height(height);
                    let mut scroll = egui::ScrollArea::vertical()
                        .id_salt("global-results")
                        .max_height(height)
                        .min_scrolled_height(height);
                    if up || down {
                        scroll = scroll.vertical_scroll_offset(
                            (self.selected as f32 * (46.0 + ui.spacing().item_spacing.y)
                                - height / 2.0)
                                .max(0.0),
                        );
                    }
                    scroll
                        .overlay(ui)
                        .show_rows(46.0, self.results.hits.len(), |ui, rows| {
                            for row in rows {
                                let hit = &self.results.hits[row];
                                let title = format!(
                                    "{}  {}",
                                    if hit.directory { "文件夹" } else { "文件" },
                                    crate::model::path_name(&hit.path)
                                );
                                let path = crate::model::display_path(&hit.path);
                                let (rect, response) = ui.allocate_exact_size(
                                    egui::vec2(ui.available_width(), 46.0),
                                    egui::Sense::click(),
                                );
                                if self.selected == row || response.hovered() {
                                    ui.painter().rect_filled(
                                        rect,
                                        crate::theme::RADIUS,
                                        if self.selected == row {
                                            ui.visuals().selection.bg_fill
                                        } else {
                                            ui.visuals().widgets.hovered.weak_bg_fill
                                        },
                                    );
                                }
                                response.widget_info(|| {
                                    egui::WidgetInfo::selected(
                                        egui::Role::Button,
                                        ui.is_enabled(),
                                        self.selected == row,
                                        format!("{title} {path}"),
                                    )
                                });
                                if self.selected == row {
                                    ui.painter().vline(
                                        rect.left() + 2.0,
                                        rect.shrink(6.0).y_range(),
                                        egui::Stroke::new(2.0, ui.visuals().hyperlink_color),
                                    );
                                }
                                let mut labels = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(rect.shrink2(egui::vec2(8.0, 4.0)))
                                        .layout(egui::Layout::top_down(egui::Align::Min)),
                                );
                                labels.spacing_mut().item_spacing.y = 2.0;
                                labels.add(
                                    egui::Label::new(egui::RichText::new(title).strong())
                                        .truncate(),
                                );
                                labels.add(
                                    egui::Label::new(egui::RichText::new(&path).small().weak())
                                        .truncate(),
                                );
                                let response = response.on_hover_text(path);
                                if response.clicked() {
                                    self.selected = row;
                                }
                                if response.double_clicked() {
                                    action = Some(Selection::Open(hit.clone()));
                                }
                                response.context_menu(|ui| {
                                    if ui.button("打开").clicked() {
                                        action = Some(Selection::Open(hit.clone()));
                                        ui.close();
                                    }
                                    if ui.button("在面板中定位").clicked() {
                                        action = Some(Selection::Locate(hit.clone()));
                                        ui.close();
                                    }
                                    if ui.button("复制路径").clicked() {
                                        ui.ctx().copy_text(crate::model::display_path(&hit.path));
                                        ui.close();
                                    }
                                });
                            }
                        });
                });
                if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    action = Some(Selection::Open(self.results.hits[self.selected].clone()));
                }
            }
            ui.separator();
            ui.horizontal(|ui| {
                if self.scanning {
                    ui.spinner();
                }
                if self.engine.is_none() {
                    ui.weak("索引未启动");
                } else {
                    ui.weak(format!("已索引 {} 项", self.count));
                }
                if self.engine.is_some() && !self.query.trim().is_empty() {
                    ui.weak(format!(
                        "· {}{} 个匹配 · {:.1} ms",
                        if self.pending { "≥" } else { "" },
                        self.results.total,
                        self.results.elapsed.as_secs_f64() * 1000.0
                    ));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            !self.results.hits.is_empty(),
                            crate::theme::primary(ui, "在面板中定位"),
                        )
                        .clicked()
                    {
                        action = Some(Selection::Locate(self.results.hits[self.selected].clone()));
                    }
                });
            });
        });
        if response.should_close() || action.is_some() || !self.open {
            self.close();
            return action;
        }
        if let Some(deadline) = self.deadline {
            if Instant::now() >= deadline {
                if let Some(engine) = &self.engine {
                    let ticket = engine.ticket.fetch_add(1, Ordering::Relaxed) + 1;
                    self.pending = engine.tx.send((ticket, self.query.clone())).is_ok();
                }
                self.deadline = None;
            } else {
                ctx.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
            }
        }
        action
    }
}

#[cfg(test)]
pub(crate) fn verify_remote_client(client: &Arc<crate::backend::Client>, root: &Path) {
    let cache = root.join("remote-index.sqlite");
    let stream = client
        .stream(crate::backend::Command::Global {
            roots: vec![root.to_owned()],
            cache: Some(cache.clone()),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(Instant::now() < deadline, "remote indexing timeout");
        if let Some((
            RemoteEvent::Status {
                scanning: false,
                count,
                ..
            },
            _,
        )) = stream.recv_timeout(Duration::from_secs(1)).unwrap()
        {
            assert!(count >= 1);
            break;
        }
    }
    client.send(crate::backend::Command::Query {
        session: stream.id,
        ticket: 42,
        query: "renamed".into(),
    });
    loop {
        assert!(Instant::now() < deadline, "remote query timeout");
        if let Some((RemoteEvent::Result(result), _)) =
            stream.recv_timeout(Duration::from_secs(1)).unwrap()
            && result.ticket == 42
            && result.complete
        {
            assert_eq!(result.total, 1);
            assert_eq!(result.hits[0].path, root.join("renamed.txt"));
            break;
        }
    }
    while !cache.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(cache.exists(), "cache persistence failed");
    let location = Arc::new(database::Location::persistent(cache));
    assert!(!Reader::open(location).unwrap().paths().is_empty());
}
