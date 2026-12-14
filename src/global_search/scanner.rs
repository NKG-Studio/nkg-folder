//! Bounded depth-first enumeration. Only SSD workers share discovered subtrees.
use super::*;
use std::{collections::VecDeque, io, sync::Condvar};

pub(super) fn minimal_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = roots.iter().map(|p| p.components().collect()).collect();
    minimize(&mut roots);
    roots
}

fn minimize(paths: &mut Vec<PathBuf>) {
    paths.sort_unstable();
    // Path ordering compares components: an ancestor precedes its entire subtree.
    paths.dedup_by(|path, previous| path.starts_with(previous));
}

#[derive(Default)]
struct Errors {
    count: usize,
    first: String,
}

impl Errors {
    fn add(&mut self, path: &Path, error: io::Error) {
        if error.kind() != io::ErrorKind::NotFound {
            self.count += 1;
            if self.first.is_empty() {
                self.first = format!("{}：{error}", path.display());
            }
        }
    }
}

/// Prune the reported spelling even if Windows now opens it under a different name.
/// Only existing, traversable directories require a recursive scan. Single-file updates
/// do no thread setup, no parent listing, and no second metadata lookup.
pub(super) fn update(
    roots: &[PathBuf],
    mut changed: Vec<PathBuf>,
    stop: &AtomicBool,
    mut batch: impl FnMut(Vec<Item>) + Send,
) -> (Vec<PathBuf>, usize, String) {
    changed.retain(|path| roots.iter().any(|root| path.starts_with(root)));
    minimize(&mut changed);
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut errors = Errors::default();
    let mut lookup = Lookup::default();
    let mut aliases = Vec::new();
    for path in &changed {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let root = roots.iter().find(|root| path.starts_with(root)).unwrap();
        if path == root {
            dirs.push(path.clone());
            continue;
        }
        let current = match lookup.find(root, path) {
            Ok(Some(current)) => current,
            Ok(None) => continue,
            Err(error) => {
                errors.add(path, error);
                continue;
            }
        };
        if current.path != *path {
            if changed.binary_search(&current.path).is_ok() {
                continue;
            }
            aliases.push(current.path.clone());
        }
        if current.directory && !current.link {
            dirs.push(current.path);
        } else {
            files.push(Item::new(current.path, current.directory));
            if files.len() == 4096 {
                batch(std::mem::take(&mut files));
            }
        }
    }
    if !files.is_empty() && !stop.load(Ordering::Relaxed) {
        batch(files);
    }
    if !aliases.is_empty() {
        changed.extend(aliases);
        minimize(&mut changed);
    }
    if !dirs.is_empty() && !stop.load(Ordering::Relaxed) {
        let (count, warning) = scan_parallel(&dirs, stop, batch);
        errors.count += count;
        if errors.first.is_empty() {
            errors.first = warning;
        }
    }
    (changed, errors.count, errors.first)
}

struct Current {
    path: PathBuf,
    directory: bool,
    link: bool,
}

#[derive(Default)]
struct Lookup {
    parent: PathBuf,
    #[cfg(windows)]
    wide: Vec<u16>,
}

impl Lookup {
    /// A delayed child event may arrive after a directory became a junction. Check
    /// every component, sharing the last verified parent across adjacent siblings.
    fn find(&mut self, root: &Path, path: &Path) -> io::Result<Option<Current>> {
        let Some(parent) = path.parent() else {
            return Ok(None);
        };
        if self.parent != parent {
            self.parent.clear();
            if !traversable(&fs::symlink_metadata(root)?) {
                return Ok(None);
            }
            let mut current = root.to_owned();
            for component in parent.strip_prefix(root).unwrap().components() {
                let std::path::Component::Normal(name) = component else {
                    return Ok(None);
                };
                current.push(name);
                let found = self.entry(current)?;
                if found.link || !found.directory {
                    return Ok(None);
                }
                current = found.path;
            }
            self.parent = current;
        }
        let Some(name) = path.file_name() else {
            return Ok(None);
        };
        let child = self.parent.join(name);
        self.entry(child).map(Some)
    }

    #[cfg(windows)]
    fn entry(&mut self, mut path: PathBuf) -> io::Result<Current> {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows::{Win32::Storage::FileSystem::*, core::PCWSTR};
        let name = path.file_name().unwrap();
        if name
            .as_encoded_bytes()
            .iter()
            .any(|b| matches!(*b, 0 | b'?' | b'*' | b':'))
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // Exact FindFirstFileW returns the actual spelling (and long name) in one
        // lookup even if the old spelling still opens after a case-only rename.
        let wide = &mut self.wide;
        wide.clear();
        if matches!(path.components().next(), Some(std::path::Component::Prefix(p))
            if matches!(p.kind(), std::path::Prefix::Disk(_)))
            && path.is_absolute()
        {
            wide.extend([92, 92, 63, 92]);
        }
        wide.extend(
            path.as_os_str()
                .encode_wide()
                .map(|c| if c == 47 { 92 } else { c }),
        );
        wide.push(0);
        let mut data = WIN32_FIND_DATAW::default();
        unsafe {
            let handle = FindFirstFileW(PCWSTR(wide.as_ptr()), &mut data)
                .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xffff))?;
            let _ = FindClose(handle);
        }
        let len = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        let actual = &data.cFileName[..len];
        if !name.encode_wide().eq(actual.iter().copied()) {
            path.set_file_name(OsString::from_wide(actual));
        }
        Ok(Current {
            path,
            directory: data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0,
            link: data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0,
        })
    }

    #[cfg(not(windows))]
    fn entry(&mut self, path: PathBuf) -> io::Result<Current> {
        let metadata = fs::symlink_metadata(&path)?;
        Ok(Current {
            path,
            directory: metadata.is_dir(),
            link: metadata.file_type().is_symlink(),
        })
    }
}

pub(super) fn traversable(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.is_dir() && metadata.file_attributes() & 0x400 == 0
    }
    #[cfg(not(windows))]
    {
        metadata.is_dir() && !metadata.file_type().is_symlink()
    }
}

struct Job {
    path: PathBuf,
    shared: bool,
}

#[derive(Default)]
struct Pending {
    jobs: VecDeque<Job>,
    active: usize,
}

#[derive(Default)]
struct Work {
    pending: Mutex<Pending>,
    wake: Condvar,
}

impl Work {
    fn next(&self, stop: &AtomicBool) -> Option<Job> {
        let mut state = self.pending.lock().unwrap();
        while !stop.load(Ordering::Relaxed) {
            if let Some(job) = state.jobs.pop_front() {
                state.active += 1;
                return Some(job);
            }
            if state.active == 0 {
                break;
            }
            state = self.wake.wait(state).unwrap();
        }
        None
    }

    fn finish(&self) {
        let mut state = self.pending.lock().unwrap();
        state.active -= 1;
        if state.active == 0 {
            self.wake.notify_all();
        }
    }

    fn share(&self, path: PathBuf) -> Option<PathBuf> {
        let mut state = self.pending.lock().unwrap();
        if state.jobs.len() >= 32 {
            return Some(path);
        }
        state.jobs.push_back(Job { path, shared: true });
        self.wake.notify_one();
        None
    }
}

pub(super) fn run(
    roots: &[PathBuf],
    stop: &AtomicBool,
    mut batch: impl FnMut(Vec<Item>) + Send,
) -> (usize, String) {
    if stop.load(Ordering::Relaxed) {
        return (0, String::new());
    }
    let mut work = Work::default();
    let mut workers = 0;
    for path in minimal_roots(roots) {
        #[cfg(windows)]
        let shared = path.parent().is_none() && parallel(&path);
        #[cfg(not(windows))]
        let shared = false;
        workers = if shared { 4 } else { (workers + 1).min(4) };
        work.pending
            .get_mut()
            .unwrap()
            .jobs
            .push_back(Job { path, shared });
    }
    // One name arena at a time. The SQLite writer is serial, and keeping a
    // separate in-memory catalog for each drive would multiply peak memory.
    #[cfg(windows)]
    let catalog = Mutex::new(());
    let (sender, receiver) = mpsc::sync_channel::<Vec<Item>>(8);
    thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let (sender, work) = (sender.clone(), &work);
                #[cfg(windows)]
                let catalog = &catalog;
                scope.spawn(move || {
                    let mut errors = Errors::default();
                    let mut items = Vec::with_capacity(4096);
                    let mut stack = Vec::<fs::ReadDir>::new();
                    let mut last_flush = Instant::now();
                    while let Some(Job { path: root, shared }) = work.next(stop) {
                        #[cfg(windows)]
                        if root.parent().is_none() {
                            let _guard = catalog.lock().unwrap();
                            if let Ok(Some(snapshot)) =
                                crate::mft::snapshot(&root, true, stop, |_| {})
                            {
                                snapshot.visit(&root, stop, |path, directory| {
                                    items.push(Item::new(path, directory));
                                    if items.len() < 4096 {
                                        return true;
                                    }
                                    sender
                                        .send(std::mem::replace(
                                            &mut items,
                                            Vec::with_capacity(4096),
                                        ))
                                        .is_ok()
                                });
                                if !items.is_empty() && !stop.load(Ordering::Relaxed) {
                                    let _ = sender.send(std::mem::replace(
                                        &mut items,
                                        Vec::with_capacity(4096),
                                    ));
                                }
                                work.finish();
                                continue;
                            }
                            if stop.load(Ordering::Relaxed) {
                                work.finish();
                                break;
                            }
                        }
                        let metadata = fs::symlink_metadata(&root);
                        let mut next = Some((root, metadata));
                        while let Some((path, metadata)) = next.take() {
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                            match metadata {
                                Err(e) => errors.add(&path, e),
                                Ok(metadata) => {
                                    if traversable(&metadata) {
                                        // A shared subtree, including the directory row, moves
                                        // to another worker. When the queue is full, continue DFS.
                                        let local = if shared && !stack.is_empty() {
                                            work.share(path)
                                        } else {
                                            Some(path)
                                        };
                                        if let Some(path) = local {
                                            match fs::read_dir(&path) {
                                                Ok(entries) => stack.push(entries),
                                                Err(e) => errors.add(&path, e),
                                            }
                                            items.push(Item::new(path, true));
                                        }
                                    } else {
                                        items.push(Item::new(path, metadata.is_dir()));
                                    }
                                }
                            }
                            if items.len() >= 4096
                                || (!items.is_empty()
                                    && items.len().is_multiple_of(64)
                                    && last_flush.elapsed() >= Duration::from_millis(100))
                            {
                                if sender.send(std::mem::take(&mut items)).is_err() {
                                    work.finish();
                                    return errors;
                                }
                                items = Vec::with_capacity(4096);
                                last_flush = Instant::now();
                            }
                            while let Some(entries) = stack.last_mut() {
                                match entries.next() {
                                    // Windows supplies attributes with the directory entry.
                                    Some(Ok(entry)) => {
                                        next = Some((entry.path(), entry.metadata()));
                                        break;
                                    }
                                    Some(Err(e)) => {
                                        errors.count += 1;
                                        if errors.first.is_empty() {
                                            errors.first = e.to_string();
                                        }
                                        if stop.load(Ordering::Relaxed) {
                                            break;
                                        }
                                    }
                                    None => {
                                        stack.pop();
                                    }
                                }
                            }
                        }
                        work.finish();
                    }
                    if !items.is_empty() && !stop.load(Ordering::Relaxed) {
                        let _ = sender.send(items);
                    }
                    errors
                })
            })
            .collect();
        drop(sender);
        while let Ok(items) = receiver.recv() {
            if !stop.load(Ordering::Relaxed) {
                batch(items);
            }
        }
        let mut skipped = 0;
        let mut warning = String::new();
        for handle in handles {
            let errors = handle.join().expect("directory scanner panicked");
            skipped += errors.count;
            if warning.is_empty() {
                warning = errors.first;
            }
        }
        (skipped, warning)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_rechecks_removed_paths_and_collapses_descendants() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let target = root.join("reused");
        let gone = target.join("gone");
        fs::create_dir(&target).unwrap();
        fs::write(&gone, b"").unwrap();
        fs::remove_dir_all(&target).unwrap();
        fs::write(&target, b"now a file").unwrap();
        let check = |expected: Vec<(PathBuf, bool)>| {
            let mut files = Vec::new();
            let (prune, skipped, _) = update(
                &[root.to_owned()],
                vec![gone.clone(), target.clone(), target.clone()],
                &AtomicBool::new(false),
                |batch| files.extend(batch.into_iter().map(|item| (item.path, item.directory))),
            );
            assert_eq!(skipped, 0);
            assert_eq!(prune, std::slice::from_ref(&target));
            assert_eq!(files, expected);
        };
        check(vec![(target.clone(), false)]);
        fs::remove_file(&target).unwrap();
        check(Vec::new());
        fs::create_dir(&target).unwrap();
        let child = target.join("current");
        fs::write(&child, b"").unwrap();
        check(vec![(target.clone(), true), (child, false)]);
    }

    #[cfg(windows)]
    #[test]
    fn split_case_rename_looks_up_current_spelling_without_listing_siblings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let old = root.join("old");
        let new = root.join("OLD");
        fs::create_dir_all(root.join("unrelated/deep")).unwrap();
        fs::create_dir(&old).unwrap();
        fs::write(old.join("current"), b"").unwrap();
        fs::rename(&old, &new).unwrap();
        let mut files = Vec::new();
        let (mut prune, skipped, _) = update(
            &[root.to_owned()],
            vec![old.clone()],
            &AtomicBool::new(false),
            |batch| files.extend(batch.into_iter().map(|item| item.path)),
        );
        assert_eq!(skipped, 0);
        prune.sort();
        assert_eq!(prune, [new.clone(), old]);
        assert_eq!(files, [new.clone(), new.join("current")]);
    }
}
