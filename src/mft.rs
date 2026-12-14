//! A single read-only MFT walk for drive-wide searches and disk usage.
//! Keep parent references (including sequence numbers) until the graph is complete.
mod record;
mod supplement;
mod volume;

use std::{
    collections::HashMap,
    ffi::OsString,
    fs,
    io::{self, ErrorKind::InvalidData},
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, PathBuf, Prefix},
    sync::{
        Arc, Condvar, LazyLock, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use windows::Win32::{Foundation::HANDLE, Storage::FileSystem::*};
const ROOT: u64 = 5;
const MASK: u64 = 0x0000_ffff_ffff_ffff;
struct Name<'a> {
    parent: u64,
    utf16: &'a [u8],
}
struct Record<'a> {
    id: u64,
    directory: bool,
    link: bool,
    bytes: u64,
    allocated: u64,
    names: smallvec::SmallVec<[Name<'a>; 1]>,
    incomplete: bool,
}

#[derive(Default, Clone, Copy)]
pub(crate) struct Counts {
    pub bytes: u64,
    pub allocated: u64,
    pub files: u64,
    pub links: u64,
    pub folders: u64,
}
#[derive(Default)]
pub(crate) struct Directory {
    pub name: PathBuf,
    pub parent: usize,
    pub direct: Counts,
    // Search only. Store names together by parent, not millions of full paths.
    names: Vec<u16>,
}
#[derive(Default)]
struct Slot {
    node: Directory,
    present: bool,
    blocked: bool,
}
struct Graph {
    ids: HashMap<u64, usize>,
    slots: Vec<Slot>,
    index: bool,
    counts: Counts,
}

fn checked_name(raw: &[u8]) -> io::Result<&[u16]> {
    if raw.is_empty()
        || raw.len() > 510
        || !raw.len().is_multiple_of(2)
        || !raw.as_ptr().cast::<u16>().is_aligned()
    {
        return Err(InvalidData.into());
    }
    // NTFS attributes and FILE_LINK_ENTRY_INFORMATION both align names on a WORD.
    let name = unsafe { std::slice::from_raw_parts(raw.as_ptr().cast::<u16>(), raw.len() / 2) };
    if name == [46] || name == [46, 46] || name.iter().any(|&c| matches!(c, 0 | 47 | 58 | 92)) {
        return Err(InvalidData.into());
    }
    Ok(name)
}
impl Graph {
    fn new(root_id: u64, index: bool) -> Self {
        let root = Slot {
            present: true,
            ..Default::default()
        };
        Self {
            ids: HashMap::from([(root_id, 0)]),
            slots: vec![root],
            index,
            counts: Counts::default(),
        }
    }
    fn slot(&mut self, id: u64) -> usize {
        *self.ids.entry(id).or_insert_with(|| {
            self.slots.push(Slot::default());
            self.slots.len() - 1
        })
    }
    fn push(&mut self, r: &Record<'_>, name: &Name<'_>) -> io::Result<()> {
        let parent = self.slot(name.parent);
        let text = checked_name(name.utf16)?;
        if r.directory {
            let id = self.slot(r.id);
            let slot = &mut self.slots[id];
            if slot.present {
                return Err(InvalidData.into());
            }
            slot.present = true;
            slot.node.name = OsString::from_wide(text).into();
            slot.node.parent = parent;
            slot.blocked = r.link;
        }
        let node = &mut self.slots[parent].node;
        if r.link {
            node.direct.links += 1;
            self.counts.links += 1;
        } else if r.directory {
            node.direct.folders += 1;
            self.counts.folders += 1;
        } else {
            for count in [&mut node.direct, &mut self.counts] {
                count.files += 1;
                count.bytes = count.bytes.checked_add(r.bytes).ok_or(InvalidData)?;
                count.allocated = count
                    .allocated
                    .checked_add(r.allocated)
                    .ok_or(InvalidData)?;
            }
        }
        if self.index && (!r.directory || r.link) {
            node.names
                .push(text.len() as u16 | if r.directory { 0x8000 } else { 0 });
            node.names.extend_from_slice(text);
        }
        Ok(())
    }
    // Resolve out-of-order records once. A parent must precede all its children in
    // the result so consumers can roll up totals or construct paths in one pass.
    fn finish(mut self, stop: &AtomicBool) -> io::Result<Vec<Directory>> {
        const UNKNOWN: usize = usize::MAX;
        const VISITING: usize = UNKNOWN - 1;
        const SKIP: usize = UNKNOWN - 2;
        let mut resolved = vec![UNKNOWN; self.slots.len()];
        resolved[0] = 0;
        for (&key, &id) in &self.ids {
            if id != 0 && key & MASK == ROOT {
                return Err(InvalidData.into());
            }
            if id != 0 && ((key & MASK) < 16 || self.slots[id].blocked) {
                resolved[id] = SKIP;
            }
        }
        drop(self.ids);
        let mut result = Vec::with_capacity(self.slots.len());
        result.push(std::mem::take(&mut self.slots[0].node));
        let mut chain = Vec::new();
        for i in 1..self.slots.len() {
            if stop.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let mut cursor = i;
            while resolved[cursor] == UNKNOWN {
                let slot = &self.slots[cursor];
                if !slot.present {
                    return Err(io::Error::new(InvalidData, "MFT 目录引用已失效"));
                }
                resolved[cursor] = VISITING;
                chain.push(cursor);
                cursor = slot.node.parent;
            }
            let mut parent = resolved[cursor];
            if parent == VISITING {
                return Err(InvalidData.into());
            }
            while let Some(id) = chain.pop() {
                if parent != SKIP {
                    let mut dir = std::mem::take(&mut self.slots[id].node);
                    dir.parent = parent;
                    parent = result.len();
                    result.push(dir);
                }
                resolved[id] = parent;
            }
        }
        Ok(result)
    }
}

pub(crate) struct Snapshot {
    pub dirs: Vec<Directory>,
}
impl Snapshot {
    pub fn visit(
        &self,
        root: &Path,
        stop: &AtomicBool,
        mut emit: impl FnMut(PathBuf, bool) -> bool,
    ) {
        let mut paths = Vec::<PathBuf>::with_capacity(self.dirs.len());
        for (id, dir) in self.dirs.iter().enumerate() {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let path = if id == 0 {
                root.to_owned()
            } else {
                paths[dir.parent].join(&dir.name)
            };
            if !emit(path.clone(), true) {
                return;
            }
            let mut names = dir.names.as_slice();
            while let Some((&tag, rest)) = names.split_first() {
                let (name, next) = rest.split_at((tag & 0x7fff) as usize);
                if stop.load(Ordering::Relaxed)
                    || !emit(path.join(OsString::from_wide(name)), tag & 0x8000 != 0)
                {
                    return;
                }
                names = next;
            }
            paths.push(path);
        }
    }
}

fn build(
    root: &Path,
    index: bool,
    stop: &AtomicBool,
    progress: &mut impl FnMut(Counts),
) -> io::Result<Snapshot> {
    let handle = fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(root)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe {
        GetFileInformationByHandle(HANDLE(handle.as_raw_handle()), &mut info)?;
    }
    let root_id = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if root_id & MASK != ROOT {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let mut graph = Graph::new(root_id, index);
    let mut last = Instant::now();
    let mut scratch = Vec::new();
    volume::read(root, stop, |slot, fixed| {
        if slot < 16 {
            return Ok(());
        }
        if let Some(mut r) = record::parse(slot, fixed)? {
            if r.incomplete {
                supplement::complete(&handle, &mut r, &mut scratch, |r, name| graph.push(r, name))?;
            } else {
                for name in &r.names {
                    graph.push(&r, name)?;
                }
            }
        }
        if slot.is_multiple_of(2048) && last.elapsed() >= Duration::from_millis(150) {
            progress(graph.counts);
            last = Instant::now();
        }
        Ok(())
    })?;
    Ok(Snapshot {
        dirs: graph.finish(stop)?,
    })
}

#[derive(Default)]
struct Flight {
    loading: bool,
    counts: Counts,
    result: Weak<Snapshot>,
}
#[derive(Default)]
struct Drive {
    state: Mutex<Flight>,
    wake: Condvar,
}
fn drive(root: &Path) -> Option<usize> {
    if !root.is_absolute() || root.parent().is_some() {
        return None;
    }
    let Component::Prefix(p) = root.components().next()? else {
        return None;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = p.kind() else {
        return None;
    };
    let id = letter.to_ascii_uppercase().checked_sub(b'A')? as usize;
    (id < 26).then_some(id)
}

// Only a simultaneous disk view can borrow the indexer's live snapshot. Never
// reuse an earlier scan for a new index generation or a user-requested refresh.
pub(crate) fn snapshot(
    root: &Path,
    index: bool,
    stop: &AtomicBool,
    mut progress: impl FnMut(Counts),
) -> io::Result<Option<Arc<Snapshot>>> {
    static DRIVES: LazyLock<[Drive; 26]> =
        LazyLock::new(|| std::array::from_fn(|_| Drive::default()));
    let Some(letter) = drive(root) else {
        return Ok(None);
    };
    let drive = &DRIVES[letter];
    let mut state = drive.state.lock().unwrap();
    let joined = state.loading;
    while state.loading {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let counts = state.counts;
        drop(state);
        progress(counts);
        state = drive.state.lock().unwrap();
        if state.loading {
            state = drive
                .wake
                .wait_timeout(state, Duration::from_millis(150))
                .unwrap()
                .0;
        }
    }
    if joined
        && !index
        && let Some(shared) = state.result.upgrade()
    {
        return Ok(Some(shared));
    }
    if stop.load(Ordering::Relaxed) {
        return Ok(None);
    }
    state.loading = true;
    state.counts = Counts::default();
    state.result = Weak::new();
    drop(state);
    let result = build(root, index, stop, &mut |counts| {
        drive.state.lock().unwrap().counts = counts;
        progress(counts);
    })
    .map(Arc::new);
    let mut state = drive.state.lock().unwrap();
    state.loading = false;
    if let Ok(snapshot) = &result {
        state.result = Arc::downgrade(snapshot);
    }
    drive.wake.notify_all();
    result.map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn add(g: &mut Graph, id: u64, parent: u64, name: &str, directory: bool, link: bool) {
        let text: Vec<_> = name.encode_utf16().collect();
        let utf16 = unsafe { std::slice::from_raw_parts(text.as_ptr().cast(), text.len() * 2) };
        let r = Record {
            id,
            directory,
            link,
            bytes: 71,
            allocated: 4096,
            names: Default::default(),
            incomplete: false,
        };
        g.push(&r, &Name { parent, utf16 }).unwrap();
    }
    #[test]
    fn out_of_order_links_and_reserved_subtrees() {
        let mut g = Graph::new(ROOT, true);
        add(&mut g, 23, 20, "文档", false, false);
        add(&mut g, 23, ROOT, "alias", false, false);
        add(&mut g, 20, 19, "child", true, false);
        add(&mut g, 19, ROOT, "parent", true, false);
        add(&mut g, 27, ROOT, "junction", true, true);
        add(&mut g, 28, 27, "outside", false, false);
        add(&mut g, 29, 11, "reserved", true, false);
        add(&mut g, 30, 29, "internal", false, false);
        let stop = AtomicBool::new(false);
        let s = Snapshot {
            dirs: g.finish(&stop).unwrap(),
        };
        let root = Path::new("C:/");
        let mut paths = Vec::new();
        s.visit(root, &stop, |p, d| {
            paths.push((p, d));
            true
        });
        assert_eq!(
            paths,
            [
                (root.to_owned(), true),
                (root.join("alias"), false),
                (root.join("junction"), true),
                (root.join("parent"), true),
                (root.join("parent/child"), true),
                (root.join("parent/child/文档"), false)
            ]
        );
        assert_eq!(s.dirs[0].direct.links, 1);
        assert_eq!(s.dirs[0].direct.folders, 1);
        assert_eq!(s.dirs[2].direct.allocated, 4096);
        assert_eq!(s.dirs[0].direct.bytes, 71);
    }
    #[test]
    fn stale_parents_cycles_and_cancel_never_publish_partial_results() {
        for parent in [42, ROOT + (1 << 48), 20] {
            let mut g = Graph::new(ROOT, false);
            add(&mut g, 20, parent, "oops", true, false);
            assert!(g.finish(&AtomicBool::new(false)).is_err());
        }
        let mut g = Graph::new(ROOT, false);
        add(&mut g, 20, ROOT, "ok", true, false);
        assert!(g.finish(&AtomicBool::new(true)).is_err());
        assert!(drive(Path::new("C:/folder")).is_none());
        assert_eq!(drive(Path::new(r"\\?\E:\")), Some(4));
        assert!(
            snapshot(Path::new("C:/"), true, &AtomicBool::new(true), |_| panic!())
                .unwrap()
                .is_none()
        );
    }
}
