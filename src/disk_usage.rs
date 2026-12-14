//! Directory summaries stay with the scanner. Only expanded directories cross the pipe.
mod scan;
mod view;

use crate::backend::{self, Command};
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

pub(crate) use view::DiskUsage;

#[derive(Default, Clone, Copy, Serialize, Deserialize)]
struct Stats {
    bytes: u64,
    allocated: u64,
    files: u64,
    folders: u64,
    skipped: u64,
    links: u64,
}

impl Stats {
    fn file(bytes: u64, allocated: u64) -> Self {
        Self {
            bytes,
            allocated,
            files: 1,
            ..Default::default()
        }
    }

    fn subtract(&mut self, old: Self) {
        // A folder may have changed between the initial scan and lazy enumeration.
        self.bytes = self.bytes.saturating_sub(old.bytes);
        self.allocated = self.allocated.saturating_sub(old.allocated);
        self.files = self.files.saturating_sub(old.files);
        self.folders = self.folders.saturating_sub(old.folders);
        self.skipped = self.skipped.saturating_sub(old.skipped);
        self.links = self.links.saturating_sub(old.links);
    }

    fn add(&mut self, other: Self) {
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.allocated = self.allocated.saturating_add(other.allocated);
        self.files += other.files;
        self.folders += other.folders;
        self.skipped += other.skipped;
        self.links += other.links;
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Entry {
    #[serde(with = "crate::backend::compact_path")]
    path: PathBuf,
    id: Option<usize>,
    stats: Stats,
}

impl Entry {
    fn order(&self, other: &Self) -> std::cmp::Ordering {
        other
            .stats
            .allocated
            .cmp(&self.stats.allocated)
            .then_with(|| other.stats.bytes.cmp(&self.stats.bytes))
            .then_with(|| self.path.cmp(&other.path))
    }

    fn contribution(&self) -> Stats {
        let mut stats = self.stats;
        stats.folders += u64::from(self.id.is_some());
        stats
    }

    fn file(path: PathBuf, bytes: u64, allocated: u64) -> Self {
        Self {
            path,
            id: None,
            stats: Stats::file(bytes, allocated),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Request {
    List(usize),
    Reconcile {
        parent: usize,
        old: Entry,
        failed: bool,
    },
}

#[derive(Serialize, Deserialize)]
enum Update {
    Changed(Option<Entry>, String),
    Unchanged(String),
    Progress(Stats),
    Method(String),
    Ready(Stats, String),
    Children(usize, Vec<Entry>, bool, String),
}

fn run(
    root: PathBuf,
    stop: &AtomicBool,
    requests: mpsc::Receiver<Request>,
    mut emit: impl FnMut(Update) -> bool,
) -> Result<(), String> {
    let Some(mut tree) = scan::Tree::scan(root, stop, &mut emit)? else {
        return Ok(());
    };
    tree.list(0, stop, &mut emit)?;
    while !stop.load(Ordering::Relaxed) {
        match requests.recv_timeout(Duration::from_millis(100)) {
            Ok(Request::List(id)) => tree.list(id, stop, &mut emit)?,
            Ok(Request::Reconcile {
                parent,
                old,
                failed,
            }) => {
                let update = tree
                    .reconcile(parent, old, failed, stop)
                    .unwrap_or_else(Update::Unchanged);
                if !emit(update) {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

pub(crate) fn serve(
    root: PathBuf,
    sink: &backend::Sink,
    rx: mpsc::Receiver<Request>,
) -> Result<(), String> {
    run(root, &sink.stop, rx, |update| sink.emit(&update, false))
}

struct Session {
    cancel: Arc<AtomicBool>,
    requests: mpsc::Sender<Request>,
    updates: mpsc::Receiver<Result<Update, String>>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Session {
    fn start(root: PathBuf, ctx: egui::Context) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let (tx, updates) = mpsc::sync_channel(4);
        let (requests, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut rows = Vec::new();
            let mut warning = String::new();
            let mut emit = |mut update| {
                // Assemble wire batches off the UI thread. The UI swaps the finished Vec in O(1).
                if let Update::Children(_, batch, done, message) = &mut update {
                    if !message.is_empty() {
                        warning = std::mem::take(message);
                    }
                    if !*done || !rows.is_empty() {
                        rows.append(batch);
                        if !*done {
                            return !stop.load(Ordering::Relaxed);
                        }
                        *batch = std::mem::take(&mut rows);
                    }
                    *message = std::mem::take(&mut warning);
                }
                let sent = tx.send(Ok(update)).is_ok();
                ctx.request_repaint();
                sent
            };
            let result = if let Some(client) = backend::client() {
                (|| -> Result<(), String> {
                    let stream = client.stream(Command::DiskUsage(root))?;
                    while !stop.load(Ordering::Relaxed) {
                        for request in rx.try_iter() {
                            client.send(Command::DiskRequest {
                                session: stream.id,
                                request,
                            });
                        }
                        if let Some((update, done)) =
                            stream.recv_timeout(Duration::from_millis(30))?
                            && (!emit(update) || done)
                        {
                            break;
                        }
                    }
                    Ok(())
                })()
            } else {
                run(root, &stop, rx, emit)
            };
            if let Err(e) = result {
                let _ = tx.send(Err(e));
                ctx.request_repaint();
            }
        });
        Self {
            cancel,
            requests,
            updates,
        }
    }
}

#[cfg(test)]
mod tests;
