//! Name-only Windows notifications. Coalesce both rename halves and repeated writes by
//! native path while the writer is busy; a lost buffer only invalidates its own root.
use super::*;
use std::{
    collections::HashSet,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    sync::Condvar,
};
use windows::Win32::{
    Foundation::*,
    Storage::FileSystem::*,
    System::{IO::*, Threading::*},
};

const MAX_PATHS: usize = 65_536;

#[derive(Default)]
struct Pending {
    paths: HashSet<PathBuf>,
    error: Option<String>,
}

impl Pending {
    fn reconcile(&mut self, root: &Path) {
        self.paths.retain(|p| !p.starts_with(root));
        self.paths.insert(root.to_owned());
    }

    fn push(&mut self, root: &Path, bytes: &[u8], deleting: &Mutex<Deletions>) {
        if self.paths.contains(root) {
            return;
        }
        // Compile relative prefixes once per buffer. Do not allocate, join and
        // hash a PathBuf for every removed file. The writer takes completed
        // scopes under this same lock *before* reading their current contents.
        let covered: Vec<Vec<u16>> = deleting
            .lock()
            .unwrap()
            .scopes()
            .filter_map(|p| p.strip_prefix(root).ok())
            .map(|p| {
                p.as_os_str()
                    .encode_wide()
                    .map(|c| if c == 47 { 92 } else { c })
                    .collect()
            })
            .collect();
        if decode(bytes, root, &mut self.paths, &covered).is_none() {
            self.reconcile(root);
        }
    }
}

#[derive(Default)]
struct Queue {
    pending: Mutex<Pending>,
    wake: Condvar,
    stop: AtomicBool,
}

impl Queue {
    fn update(&self, action: impl FnOnce(&mut Pending)) {
        let mut pending = self.pending.lock().unwrap();
        let wake = pending.paths.is_empty();
        action(&mut pending);
        if wake && !pending.paths.is_empty() {
            self.wake.notify_one();
        }
    }
}

pub(super) struct Watches {
    queue: Arc<Queue>,
    threads: Vec<thread::JoinHandle<()>>,
}

impl Drop for Watches {
    fn drop(&mut self) {
        self.queue.stop.store(true, Ordering::Relaxed);
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Watches {
    pub fn start(roots: &[PathBuf], deleting: Arc<Mutex<Deletions>>) -> (Self, String) {
        let mut watches = Self {
            queue: Arc::default(),
            threads: Vec::new(),
        };
        let mut warning = String::new();
        for root in roots {
            match Self::open(root) {
                Ok((file, event)) => {
                    let (root, queue) = (root.clone(), watches.queue.clone());
                    let (ready, started) = mpsc::channel();
                    let deleting = deleting.clone();
                    watches.threads.push(thread::spawn(move || {
                        Self::run(root, file, event, queue, ready, deleting)
                    }));
                    if let Ok(Err(error)) = started.recv() {
                        warning = error;
                    }
                }
                Err(error) => {
                    warning = format!(
                        "部分位置无法自动更新，请手动重建：{}：{error}",
                        root.display()
                    )
                }
            }
        }
        (watches, warning)
    }

    pub fn collect(
        &self,
        roots: &[PathBuf],
        changed: &mut Vec<PathBuf>,
        lost: &mut HashSet<PathBuf>,
    ) -> Option<String> {
        let pending = self.queue.pending.lock().unwrap();
        let (pending, _) = self
            .queue
            .wake
            .wait_timeout_while(pending, Duration::from_millis(40), |p| p.paths.is_empty())
            .unwrap();
        if pending.paths.is_empty() {
            return None;
        }
        // A fixed window groups split rename pairs and bursts without starving a busy volume.
        let (mut pending, _) = self
            .queue
            .wake
            .wait_timeout(pending, Duration::from_millis(10))
            .unwrap();
        let mut batch = std::mem::take(&mut *pending);
        drop(pending);
        for root in roots {
            if let Some(root) = batch.paths.take(root) {
                lost.insert(root);
            }
        }
        changed.extend(batch.paths);
        batch.error
    }

    fn open(root: &Path) -> Result<(fs::File, OwnedHandle), String> {
        let file = fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY.0 | FILE_READ_ATTRIBUTES.0)
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
            .custom_flags(
                FILE_FLAG_BACKUP_SEMANTICS.0
                    | FILE_FLAG_OPEN_REPARSE_POINT.0
                    | FILE_FLAG_OVERLAPPED.0,
            )
            .open(root)
            .map_err(|e| e.to_string())?;
        if !scanner::traversable(&file.metadata().map_err(|e| e.to_string())?) {
            return Err("跳过联接或符号链接".into());
        }
        let event = unsafe { CreateEventW(None, true, false, None) }.map_err(|e| e.to_string())?;
        // This OwnedHandle is the sole owner, retained until all pending I/O completes.
        Ok((file, unsafe { OwnedHandle::from_raw_handle(event.0) }))
    }

    fn run(
        root: PathBuf,
        file: fs::File,
        event: OwnedHandle,
        queue: Arc<Queue>,
        ready: mpsc::Sender<Result<(), String>>,
        deleting: Arc<Mutex<Deletions>>,
    ) {
        let handle = HANDLE(file.as_raw_handle());
        let event = HANDLE(event.as_raw_handle());
        let mut buffer = vec![0u32; 16 * 1024];
        let failed = |error: String| {
            queue.update(|pending| {
                pending.reconcile(&root);
                pending.error = Some(format!("{}：{error}", root.display()));
            })
        };
        let mut ready = Some(ready);
        while !queue.stop.load(Ordering::Relaxed) {
            let mut overlapped = OVERLAPPED {
                hEvent: event,
                ..Default::default()
            };
            unsafe {
                let _ = ResetEvent(event);
            }
            let started = unsafe {
                ReadDirectoryChangesW(
                    handle,
                    buffer.as_mut_ptr().cast(),
                    (buffer.len() * 4) as u32,
                    true,
                    FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME,
                    None,
                    Some(&mut overlapped),
                    None,
                )
            };
            if let Err(error) = started {
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Err(error.to_string()));
                }
                failed(error.to_string());
                break;
            }
            if let Some(ready) = ready.take() {
                let _ = ready.send(Ok(()));
            }
            let mut bytes = 0;
            loop {
                let stopping = queue.stop.load(Ordering::Relaxed);
                if !stopping {
                    match unsafe { WaitForSingleObject(event, 100) } {
                        WAIT_OBJECT_0 => break,
                        WAIT_TIMEOUT => continue,
                        _ => {}
                    }
                }
                unsafe {
                    let _ = CancelIoEx(handle, Some(&overlapped));
                    // Cancel is asynchronous: wait before freeing the buffer/OVERLAPPED.
                    let _ = GetOverlappedResult(handle, &overlapped, &mut bytes, true);
                }
                if !stopping {
                    failed("等待目录通知失败".into());
                }
                return;
            }
            let result = unsafe { GetOverlappedResult(handle, &overlapped, &mut bytes, false) };
            if result.is_err() || bytes == 0 || bytes as usize > buffer.len() * 4 {
                queue.update(|pending| pending.reconcile(&root));
                continue;
            }
            let bytes =
                unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), bytes as usize) };
            queue.update(|pending| pending.push(&root, bytes, &deleting));
        }
    }
}

fn decode(
    bytes: &[u8],
    root: &Path,
    paths: &mut HashSet<PathBuf>,
    covered: &[Vec<u16>],
) -> Option<()> {
    let mut offset = 0usize;
    let mut name = Vec::new();
    loop {
        let header = bytes.get(offset..offset.checked_add(12)?)?;
        let number =
            |start| u32::from_le_bytes(header[start..start + 4].try_into().unwrap()) as usize;
        let (next, action, len) = (number(0), number(4), number(8));
        if len == 0
            || !len.is_multiple_of(2)
            || !matches!(
                FILE_ACTION(action as u32),
                FILE_ACTION_ADDED
                    | FILE_ACTION_REMOVED
                    | FILE_ACTION_RENAMED_OLD_NAME
                    | FILE_ACTION_RENAMED_NEW_NAME
            )
        {
            return None;
        }
        let end = offset.checked_add(12)?.checked_add(len)?;
        name.clear();
        name.extend(
            bytes
                .get(offset + 12..end)?
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]])),
        );
        // Validate even skipped records: a malformed buffer might also hide
        // changes outside the target. Match only whole path components.
        if name.iter().any(|&c| matches!(c, 0 | 42 | 58 | 63))
            || name
                .split(|c| matches!(c, 47 | 92))
                .any(|c| matches!(c, [] | [46] | [46, 46]))
        {
            return None;
        }
        if !covered.iter().any(|prefix| {
            prefix.is_empty()
                || (name.starts_with(prefix)
                    && matches!(name.get(prefix.len()), None | Some(92 | 47)))
        }) {
            paths.insert(root.join(OsString::from_wide(&name)));
            if paths.len() > MAX_PATHS {
                return None;
            }
        }
        if next == 0 {
            return Some(());
        }
        if !next.is_multiple_of(4) || next < 12 + len {
            return None;
        }
        offset = offset.checked_add(next)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(FILE_ACTION_ADDED.0.to_le_bytes());
        bytes.extend(((name.encode_utf16().count() * 2) as u32).to_le_bytes());
        for c in name.encode_utf16() {
            bytes.extend(c.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn full_application_queue_requests_reconciliation() {
        let root = Path::new("C:/test");
        let other = PathBuf::from("D:/elsewhere/keep");
        let mut pending = Pending::default();
        pending.paths.insert(other.clone());
        let deleting = Mutex::default();
        let duplicate = record("same");
        for _ in 0..1000 {
            pending.push(root, &duplicate, &deleting);
        }
        assert_eq!(pending.paths.len(), 2);
        pending
            .paths
            .extend((2..MAX_PATHS).map(|i| root.join(i.to_string())));
        pending.push(root, &record("overflow"), &deleting);
        pending.push(root, &record("later"), &deleting);
        assert_eq!(pending.paths, HashSet::from([other, root.to_owned()]));
    }

    #[test]
    fn delete_scope_preserves_siblings_and_late_recreation() {
        let root = Path::new("C:/test");
        let deleting = Mutex::new(Deletions {
            roots: Arc::from([root.to_owned()]),
            ..Default::default()
        });
        let target = root.join("目录");
        deleting
            .lock()
            .unwrap()
            .set(r"\\?\C:\test\目录".into(), true);
        let mut pending = Pending::default();
        let mut burst = record("目录\\deep\\file");
        burst[4..8].copy_from_slice(&FILE_ACTION_REMOVED.0.to_le_bytes());
        let next = burst.len().next_multiple_of(4);
        burst.resize(next, 0);
        burst[..4].copy_from_slice(&(next as u32).to_le_bytes());
        burst.extend(record("目录2\\sibling"));
        pending.push(root, &burst, &deleting);
        pending.push(root, &record("目录"), &deleting);
        deleting.lock().unwrap().set(target.clone(), false);
        pending.push(root, &record("目录\\late"), &deleting);
        assert_eq!(pending.paths, HashSet::from([root.join("目录2\\sibling")]));
        assert_eq!(
            deleting.lock().unwrap().finished.pop(),
            Some(target.clone())
        );
        pending.push(root, &record("目录\\new"), &deleting);
        assert!(pending.paths.contains(&target.join("new")));
        deleting.lock().unwrap().set(target, true);
        pending.push(root, &record("目录\\..\\escape"), &deleting);
        assert_eq!(pending.paths, HashSet::from([root.to_owned()]));
    }

    #[test]
    fn notification_parser_rejects_truncation_and_escape() {
        let root = Path::new("C:/test");
        let good = record("目录\\a.txt");
        let mut paths = HashSet::new();
        decode(&good, root, &mut paths, &[]).unwrap();
        assert_eq!(paths, HashSet::from([root.join("目录\\a.txt")]));
        for length in 0..good.len() {
            assert!(decode(&good[..length], root, &mut paths, &[]).is_none());
        }
        for invalid in ["..\\outside", "C:\\outside", "nested\\D:\\x", "a\0b", "*"] {
            assert!(decode(&record(invalid), root, &mut paths, &[]).is_none());
        }
        let mut bad = good;
        bad[0..4].copy_from_slice(&4u32.to_le_bytes());
        assert!(decode(&bad, root, &mut paths, &[]).is_none());
        let mut pending = Pending::default();
        pending.push(root, &bad, &Mutex::default());
        assert_eq!(pending.paths, HashSet::from([root.to_owned()]));
    }
}
