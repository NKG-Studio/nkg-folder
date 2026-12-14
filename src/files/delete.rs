mod native;

use super::{display_path, is_link};
use std::{
    fs::{self, File},
    io,
    ops::Range,
    path::{Component, Path, PathBuf, Prefix},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_millis(150);
const WORKERS: usize = 4;

fn parallel(path: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
        return false;
    };
    crate::global_search::parallel(Path::new(&format!("{}:\\", drive as char)))
}

struct Progress<'a, F> {
    emit: F,
    total: Option<u64>,
    count: &'a AtomicU64,
    start: Instant,
    last: Instant,
}

impl<F: FnMut(String)> Progress<'_, F> {
    fn report(&mut self, finished: bool) {
        let now = Instant::now();
        if !finished && now.duration_since(self.last) < INTERVAL {
            return;
        }
        self.last = now;
        let count = self.count.load(Ordering::Relaxed);
        let speed = count as f64 / now.duration_since(self.start).as_secs_f64().max(0.001);
        let mut text = format!("已永久删除 {count} 项，{speed:.0} 项/秒");
        if let Some(total) = self.total {
            use std::fmt::Write;
            let remaining = if finished {
                0
            } else {
                total.saturating_sub(count)
            };
            let _ = write!(text, "，预计剩余 {remaining} 项");
        }
        (self.emit)(text);
    }
}

pub(super) fn run(
    paths: &[PathBuf],
    total: Option<u64>,
    emit: impl FnMut(String),
) -> Result<String, String> {
    if paths.is_empty() {
        return Err("未选择删除目标".into());
    }
    let start = Instant::now();
    let count = AtomicU64::new(0);
    let mut progress = Progress {
        emit,
        total: total.filter(|&n| n != 0),
        count: &count,
        start,
        last: start,
    };
    // Validate every selected root before the first mutation. Keep the checked handles,
    // including for a single file; deletion never reopens a potentially changed path.
    let mut targets = Vec::with_capacity(paths.len());
    for path in paths {
        if !path.is_absolute() || path.parent().is_none() || path.file_name().is_none() {
            return Err("永久删除要求绝对路径，且不能删除磁盘或共享根目录".into());
        }
        let target = (|| -> io::Result<_> {
            let meta = fs::symlink_metadata(path)?;
            if is_link(&meta) {
                return Err(io::Error::other("不接受符号链接 / 目录联接作为目标"));
            }
            let file = native::target(path, meta.is_dir())?;
            let canonical = if paths.len() == 1 {
                path.clone()
            } else {
                fs::canonicalize(path)?
            };
            if canonical.parent().is_none() || canonical.file_name().is_none() {
                return Err(io::Error::other("不能永久删除磁盘或共享根目录"));
            }
            Ok((canonical, file, meta.is_dir()))
        })()
        .map_err(|err| format!("无法核验删除目标 {}：{err}", display_path(path)))?;
        targets.push(target);
    }
    // Path ordering groups every descendant immediately after its ancestor.
    targets.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    targets.dedup_by(|path, previous| path.0.starts_with(&previous.0));
    let mut targets = targets.into_iter();
    while let Some((path, file, directory)) = targets.next() {
        let result = if directory {
            tree(file, parallel(&path), &mut progress)
        } else {
            native::erase(file).map(|()| {
                progress.count.fetch_add(1, Ordering::Relaxed);
            })
        };
        if let Err(err) = result {
            return Err(format!(
                "已永久删除 {} 项，{} 未全部删除，请刷新检查：{err}",
                progress.count.load(Ordering::Relaxed),
                display_path(&path)
            ));
        }
        match fs::symlink_metadata(&path) {
            Ok(_) => return Err(format!("删除后目标仍存在：{}", display_path(&path))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(format!("无法确认删除结果 {}：{e}", display_path(&path))),
        }
        if targets.len() > 0 {
            progress.report(false);
        }
    }
    progress.report(true);
    Ok(format!(
        "已永久删除 {} 项",
        progress.count.load(Ordering::Relaxed)
    ))
}

// Each slice of a batch and each live child holds its parent open. The last
// successful worker to release a directory deletes it, then releases its parent.
struct Directory {
    file: File,
    parent: Option<Arc<Directory>>,
}

struct Frame {
    dir: Arc<Directory>,
    batch: Arc<native::Batch>,
    entries: Range<usize>,
    enumerate: bool,
}

impl Frame {
    fn new(file: File, parent: Option<Arc<Directory>>, batch: Arc<native::Batch>) -> Self {
        Self {
            dir: Arc::new(Directory { file, parent }),
            batch,
            entries: 0..0,
            enumerate: true,
        }
    }
}

#[derive(Default)]
struct Pending {
    jobs: Vec<Frame>,
    active: usize,
}

#[derive(Default)]
struct Work {
    pending: Mutex<Pending>,
    wake: Condvar,
    stopped: AtomicBool,
}

impl Work {
    fn share(&self, frame: &mut Frame) {
        if frame.entries.len() < 2 {
            return;
        }
        let mut state = self.pending.lock().unwrap();
        // Split large flat batches, but also fan out a few sibling subtrees.
        let chunk = frame.entries.len().div_ceil(WORKERS);
        while frame.entries.len() > chunk && state.jobs.len() < WORKERS * 2 {
            let start = frame.entries.end - chunk;
            state.jobs.push(Frame {
                dir: frame.dir.clone(),
                batch: frame.batch.clone(),
                entries: start..frame.entries.end,
                enumerate: false,
            });
            frame.entries.end = start;
            self.wake.notify_one();
        }
    }

    fn worker(&self, count: &AtomicU64) -> io::Result<()> {
        let mut spare = None;
        let mut stack = Vec::new();
        let mut state = self.pending.lock().unwrap();
        while !self.stopped.load(Ordering::Relaxed) {
            if let Some(job) = state.jobs.pop() {
                state.active += 1;
                drop(state);
                stack.push(job);
                let result = walk(&mut stack, &mut spare, Some(self), count);
                state = self.pending.lock().unwrap();
                state.active -= 1;
                if result.is_err() {
                    self.stopped.store(true, Ordering::Relaxed);
                    self.wake.notify_all();
                    return result;
                }
            } else if state.active == 0 {
                self.wake.notify_all();
                break;
            } else {
                state = self.wake.wait(state).unwrap();
            }
        }
        Ok(())
    }
}

fn walk(
    stack: &mut Vec<Frame>,
    spare: &mut Option<Arc<native::Batch>>,
    work: Option<&Work>,
    count: &AtomicU64,
) -> io::Result<()> {
    while let Some(frame) = stack.last_mut() {
        if work.is_some_and(|w| w.stopped.load(Ordering::Relaxed)) {
            break;
        }
        if let Some(index) = frame.entries.next() {
            let (child, directory) = frame.batch.child(&frame.dir.file, index)?;
            if directory {
                let parent = frame.dir.clone();
                stack.push(Frame::new(
                    child,
                    Some(parent),
                    spare.take().unwrap_or_default(),
                ));
            } else {
                native::erase(child)?;
                count.fetch_add(1, Ordering::Relaxed);
            }
            continue;
        }
        if frame.enumerate {
            if Arc::get_mut(&mut frame.batch).is_none() {
                frame.batch = spare.take().unwrap_or_default();
            }
            let len = Arc::get_mut(&mut frame.batch)
                .unwrap()
                .read(&frame.dir.file)?;
            if len > 0 {
                frame.entries = 0..len;
                if let Some(work) = work {
                    work.share(frame);
                }
                continue;
            }
        }
        let frame = stack.pop().unwrap();
        if Arc::strong_count(&frame.batch) == 1 {
            *spare = Some(frame.batch);
        }
        let mut dir = frame.dir;
        while let Some(node) = Arc::into_inner(dir) {
            native::erase(node.file)?;
            count.fetch_add(1, Ordering::Relaxed);
            let Some(parent) = node.parent else { break };
            dir = parent;
        }
    }
    Ok(())
}

fn tree(
    file: File,
    parallel: bool,
    progress: &mut Progress<'_, impl FnMut(String)>,
) -> io::Result<()> {
    let root = Frame::new(file, None, Arc::default());
    let mut queue = Work::default();
    queue.pending.get_mut().unwrap().jobs.push(root);
    thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let queue = &queue;
        let count = progress.count;
        for _ in 0..if parallel { WORKERS } else { 1 } {
            let tx = tx.clone();
            scope.spawn(move || {
                let result = if parallel {
                    queue.worker(count)
                } else {
                    let mut stack = std::mem::take(&mut queue.pending.lock().unwrap().jobs);
                    walk(&mut stack, &mut None, None, count)
                };
                let _ = tx.send(result);
            });
        }
        drop(tx);
        loop {
            match rx.recv_timeout(INTERVAL) {
                Ok(result) => result?,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                Err(mpsc::RecvTimeoutError::Timeout) => progress.report(false),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::{Operation, file_identity, operate};

    #[test]
    fn deletion_progress_reports_remaining_and_throttles_updates() {
        let mut messages = Vec::new();
        let count = AtomicU64::new(7);
        let start = Instant::now() - Duration::from_secs(1);
        let mut progress = Progress {
            count: &count,
            emit: |msg| messages.push(msg),
            total: Some(10),
            start,
            last: start,
        };
        progress.report(false);
        count.store(9, Ordering::Relaxed);
        progress.last = Instant::now() + INTERVAL;
        progress.report(false);
        progress.report(true);
        assert_eq!(messages.len(), 2);
        assert!(messages[0].contains("已永久删除 7 项") && messages[0].contains("预计剩余 3 项"));
        assert!(messages[1].contains("已永久删除 9 项") && messages[1].contains("预计剩余 0 项"));
    }

    #[test]
    fn disk_delete_counts_nested_entries_and_corrects_stale_total() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("目录");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/one"), "one").unwrap();
        fs::write(dir.join("two"), "two").unwrap();
        let guard = file_identity(&dir).unwrap();
        let op = Operation::DiskDelete {
            path: dir.clone(),
            total: 400,
        };
        let mut last = String::new();
        let result = operate(
            Operation::Checked(vec![(dir.clone(), guard)], Box::new(op)),
            |msg| last = msg,
        )
        .unwrap();
        assert!(!dir.exists());
        assert!(result.contains("4 项"), "{result}");
        assert!(
            last.contains("已永久删除 4 项")
                && last.contains("项/秒")
                && last.contains("预计剩余 0 项"),
            "{last}"
        );
    }

    #[test]
    fn disk_delete_rejects_changed_target_and_invalid_remote_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("stale");
        fs::write(&path, "old").unwrap();
        let identity = file_identity(&path).unwrap();
        fs::write(&path, "replacement").unwrap();
        let op = |path| Operation::DiskDelete { path, total: 1 };
        assert!(
            op(path.ancestors().last().unwrap().to_owned())
                .validate_remote()
                .is_err()
        );
        assert!(op(PathBuf::from("relative")).validate_remote().is_err());
        assert!(
            operate(
                Operation::Checked(vec![(path.clone(), identity)], Box::new(op(path.clone()))),
                |_| {}
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "replacement");
    }

    #[test]
    fn parallel_and_serial_delete_multiple_native_batches() {
        let tmp = tempfile::tempdir().unwrap();
        for parallel in [false, true] {
            let root = tmp.path().join("root");
            fs::create_dir(&root).unwrap();
            // Long names force several batches without needing a large fixture.
            let prefix = "x".repeat(96);
            for i in 0..150 {
                fs::write(root.join(format!("{prefix}{i}")), []).unwrap();
            }
            for i in 0..12 {
                let dir = root.join(format!("d{i}"));
                fs::create_dir(&dir).unwrap();
                fs::write(dir.join("f"), []).unwrap();
            }
            let file = native::target(&root, true).unwrap();
            let count = AtomicU64::new(0);
            let start = Instant::now();
            let mut progress = Progress {
                count: &count,
                emit: |_| {},
                total: None,
                start,
                last: start,
            };
            tree(file, parallel, &mut progress).unwrap();
            assert_eq!(count.load(Ordering::Relaxed), 175);
            assert!(!root.exists());
        }
    }
}
