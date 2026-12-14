use super::{Entry, Stats, Update};
use crate::model::display_path;
use std::{
    ffi::OsString,
    fs, io,
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{ERROR_NO_MORE_FILES, HANDLE},
    Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO, FILE_LIST_DIRECTORY,
        FileFullDirectoryInfo, GetFileInformationByHandleEx,
    },
};

// A single directory query returns both sizes, without opening individual files.
// Read the variable-length tail from the buffer, not the binding's [u16; 1].
fn enumerate(
    path: &Path,
    buffer: &mut [u64],
    stop: &AtomicBool,
    mut visit: impl FnMut(&[u16], u32, u64, u64),
) -> io::Result<()> {
    let file = fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY.0)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let size = std::mem::size_of_val(buffer);
    while !stop.load(Ordering::Relaxed) {
        let result = unsafe {
            GetFileInformationByHandleEx(
                HANDLE(file.as_raw_handle()),
                FileFullDirectoryInfo,
                buffer.as_mut_ptr().cast(),
                size as u32,
            )
        };
        if let Err(e) = result {
            return if e.code() == ERROR_NO_MORE_FILES.to_hresult() {
                Ok(())
            } else {
                Err(io::Error::other(e))
            };
        }
        let mut offset = 0;
        loop {
            if offset + size_of::<FILE_FULL_DIR_INFO>() > size || !offset.is_multiple_of(8) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            // The initialized u64 buffer and each Windows record are 8-byte aligned.
            let ptr = unsafe { buffer.as_ptr().cast::<u8>().add(offset) };
            let info = unsafe { &*ptr.cast::<FILE_FULL_DIR_INFO>() };
            let start = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);
            let len = info.FileNameLength as usize;
            let next = info.NextEntryOffset as usize;
            if !len.is_multiple_of(2)
                || offset + start + len > size
                || (next != 0 && next < start + len)
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let name = unsafe { std::slice::from_raw_parts(ptr.add(start).cast(), len / 2) };
            if name != [46] && name != [46, 46] {
                visit(
                    name,
                    info.FileAttributes,
                    info.EndOfFile.max(0) as u64,
                    info.AllocationSize.max(0) as u64,
                );
            }
            if next == 0 || stop.load(Ordering::Relaxed) {
                break;
            }
            offset += next;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Directory {
    name: PathBuf,
    parent: usize,
    children: Vec<usize>,
    direct_files: u64,
    stats: Stats,
}

pub(super) struct Tree {
    dirs: Vec<Directory>,
    buffer: Vec<u64>,
}

impl From<crate::mft::Counts> for Stats {
    fn from(value: crate::mft::Counts) -> Self {
        Self {
            bytes: value.bytes,
            allocated: value.allocated,
            files: value.files,
            folders: value.folders,
            links: value.links,
            skipped: 0,
        }
    }
}

impl Tree {
    fn from_snapshot(
        root: PathBuf,
        snapshot: &crate::mft::Snapshot,
        stop: &AtomicBool,
    ) -> Option<Self> {
        let mut dirs = Vec::<Directory>::with_capacity(snapshot.dirs.len());
        for (id, dir) in snapshot.dirs.iter().enumerate() {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            if id != 0 {
                dirs[dir.parent].children.push(id);
            }
            dirs.push(Directory {
                name: dir.name.clone(),
                parent: dir.parent,
                direct_files: dir.direct.files,
                stats: dir.direct.into(),
                children: Vec::new(),
            });
        }
        dirs[0].name = root;
        for id in (1..dirs.len()).rev() {
            let parent = dirs[id].parent;
            let stats = dirs[id].stats;
            dirs[parent].stats.add(stats);
        }
        Some(Self {
            dirs,
            buffer: vec![0; 8192],
        })
    }

    pub(super) fn scan(
        root: PathBuf,
        stop: &AtomicBool,
        emit: &mut impl FnMut(Update) -> bool,
    ) -> Result<Option<Self>, String> {
        use std::os::windows::fs::MetadataExt;
        if !root.is_absolute() {
            return Err("请选择绝对路径".into());
        }
        let metadata = fs::symlink_metadata(&root).map_err(|e| e.to_string())?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err("请选择真实目录，跳过符号链接和目录联接".into());
        }
        if root.parent().is_none() {
            if !emit(Update::Method("MFT".into())) {
                return Ok(None);
            }
            match crate::mft::snapshot(&root, false, stop, |counts| {
                emit(Update::Progress(counts.into()));
            }) {
                Ok(Some(snapshot)) => {
                    let Some(tree) = Self::from_snapshot(root, &snapshot, stop) else {
                        return Ok(None);
                    };
                    if !emit(Update::Ready(tree.dirs[0].stats, String::new())) {
                        return Ok(None);
                    }
                    return Ok(Some(tree));
                }
                _ if stop.load(Ordering::Relaxed) => return Ok(None),
                Err(error) => {
                    if !emit(Update::Method(format!("目录枚举 · MFT 不可用：{error}"))) {
                        return Ok(None);
                    }
                }
                Ok(None) => {
                    if !emit(Update::Method("目录枚举".into())) {
                        return Ok(None);
                    }
                }
            }
        }
        let mut path = root.clone();
        let mut dirs = vec![Directory {
            name: root,
            ..Default::default()
        }];
        let mut buffer = vec![0u64; 8192];
        let mut total = Stats::default();
        let mut warning = String::new();
        let mut last = Instant::now();
        // Enumerate on entry, roll up on exit. Only the active path and directory
        // basenames survive; even a flat million-file folder needs no file list here.
        let mut stack = vec![(0usize, false)];
        while let Some((id, exiting)) = stack.pop() {
            if stop.load(Ordering::Relaxed) {
                return Ok(None);
            }
            if exiting {
                if id != 0 {
                    let stats = dirs[id].stats;
                    let parent = dirs[id].parent;
                    dirs[parent].stats.add(stats);
                    path.pop();
                }
                continue;
            }
            if id != 0 {
                path.push(&dirs[id].name);
            }
            let mut direct = Stats::default();
            let mut tick = 0u64;
            let result = enumerate(&path, &mut buffer, stop, |name, attrs, bytes, allocated| {
                if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                    direct.links += 1;
                } else if attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
                    let child = dirs.len();
                    dirs.push(Directory {
                        name: OsString::from_wide(name).into(),
                        parent: id,
                        ..Default::default()
                    });
                    dirs[id].children.push(child);
                    direct.folders += 1;
                } else {
                    direct.add(Stats::file(bytes, allocated));
                }
                tick += 1;
                if tick.is_multiple_of(2048) && last.elapsed() >= Duration::from_millis(150) {
                    let mut progress = total;
                    progress.add(direct);
                    emit(Update::Progress(progress));
                    last = Instant::now();
                }
            });
            if let Err(e) = result {
                if id == 0 {
                    return Err(format!("{}：{e}", display_path(&path)));
                }
                direct.skipped += 1;
                if warning.is_empty() {
                    warning = format!("{}：{e}", display_path(&path));
                }
            }
            total.add(direct);
            if last.elapsed() >= Duration::from_millis(150) {
                if !emit(Update::Progress(total)) {
                    return Ok(None);
                }
                last = Instant::now();
            }
            dirs[id].direct_files = direct.files;
            dirs[id].stats = direct;
            stack.push((id, true));
            stack.extend(dirs[id].children.iter().rev().map(|&child| (child, false)));
        }
        if !emit(Update::Ready(total, warning)) {
            return Ok(None);
        }
        Ok(Some(Self { dirs, buffer }))
    }

    fn path(&self, mut id: usize) -> PathBuf {
        let mut names = Vec::new();
        while id != 0 {
            names.push(&self.dirs[id].name);
            id = self.dirs[id].parent;
        }
        let mut path = self.dirs[0].name.clone();
        path.extend(names.into_iter().rev());
        path
    }

    // Preserve all unrelated IDs: the UI may still have outstanding list requests.
    fn retire(&mut self, id: usize) {
        let mut stack = vec![id];
        while let Some(next) = stack.pop() {
            stack.extend(std::mem::take(&mut self.dirs[next]).children);
        }
    }

    pub(super) fn reconcile(
        &mut self,
        parent: usize,
        old: Entry,
        failed: bool,
        stop: &AtomicBool,
    ) -> Result<Update, String> {
        let dir = self.dirs.get(parent).ok_or("目录已失效")?;
        if dir.name.as_os_str().is_empty()
            || old.path.file_name() != Some(old.path.as_os_str())
            || old.path.as_os_str().is_empty()
            || old
                .id
                .is_some_and(|id| !dir.children.contains(&id) || self.dirs[id].name != old.path)
        {
            return Err("目录已变化，请按 F5 重新扫描".into());
        }
        let mut warning = String::new();
        // Only a failed operation may have left part of the target behind.
        let replacement = if failed {
            let path = self.path(parent).join(&old.path);
            match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(format!("无法核对删除结果：{e}，请按 F5 重扫")),
                Ok(meta) => {
                    use std::os::windows::fs::MetadataExt;
                    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                        warning = "目标已变为重解析点，已跳过".into();
                        None
                    } else if meta.is_dir() {
                        let subtree = Self::scan(path, stop, &mut |update| {
                            if let Update::Ready(_, message) = update {
                                warning = message;
                            }
                            true
                        })?
                        .ok_or("已停止")?;
                        let id = self.dirs.len();
                        let stats = subtree.dirs[0].stats;
                        self.dirs.extend(subtree.dirs.into_iter().enumerate().map(
                            |(i, mut node)| {
                                if i == 0 {
                                    node.name.clone_from(&old.path);
                                    node.parent = parent;
                                } else {
                                    node.parent += id;
                                }
                                for child in &mut node.children {
                                    *child += id;
                                }
                                node
                            },
                        ));
                        Some(Entry {
                            path: old.path.clone(),
                            id: Some(id),
                            stats,
                        })
                    } else {
                        use windows::Win32::Storage::FileSystem::{
                            FILE_STANDARD_INFO, FileStandardInfo,
                        };
                        let file = fs::OpenOptions::new()
                            .access_mode(0)
                            .share_mode(7)
                            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
                            .open(path)
                            .map_err(|e| e.to_string())?;
                        let mut info = FILE_STANDARD_INFO::default();
                        unsafe {
                            GetFileInformationByHandleEx(
                                HANDLE(file.as_raw_handle()),
                                FileStandardInfo,
                                (&mut info as *mut FILE_STANDARD_INFO).cast(),
                                size_of::<FILE_STANDARD_INFO>() as u32,
                            )
                        }
                        .map_err(|e| e.to_string())?;
                        Some(Entry::file(
                            old.path.clone(),
                            info.EndOfFile.max(0) as u64,
                            info.AllocationSize.max(0) as u64,
                        ))
                    }
                }
            }
        } else {
            None
        };
        if let Some(id) = old.id {
            self.dirs[parent].children.retain(|&child| child != id);
            self.retire(id);
        } else {
            self.dirs[parent].direct_files = self.dirs[parent].direct_files.saturating_sub(1);
        }
        if let Some(new) = &replacement {
            if let Some(id) = new.id {
                self.dirs[parent].children.push(id);
            } else {
                self.dirs[parent].direct_files += 1;
            }
        }
        let mut cursor = parent;
        loop {
            let dir = &mut self.dirs[cursor];
            dir.stats.subtract(old.contribution());
            if let Some(new) = &replacement {
                dir.stats.add(new.contribution());
            }
            if cursor == 0 {
                break;
            }
            cursor = dir.parent;
        }
        Ok(Update::Changed(replacement, warning))
    }

    pub(super) fn list(
        &mut self,
        id: usize,
        stop: &AtomicBool,
        emit: &mut impl FnMut(Update) -> bool,
    ) -> Result<(), String> {
        let dir = self.dirs.get(id).ok_or("目录已失效，请重新扫描")?;
        // An earlier branch request can still be queued when its ancestor is removed.
        if dir.name.as_os_str().is_empty() {
            return Ok(());
        }
        let mut rows: Vec<_> = dir
            .children
            .iter()
            .map(|&child| {
                let sub = &self.dirs[child];
                Entry {
                    path: sub.name.clone(),
                    id: Some(child),
                    stats: sub.stats,
                }
            })
            .collect();
        let mut warning = String::new();
        if dir.direct_files != 0 {
            let path = self.path(id);
            let mut current = Stats::default();
            let result = enumerate(
                &path,
                &mut self.buffer,
                stop,
                |name, attrs, bytes, allocated| {
                    if attrs & (FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                        current.add(Stats::file(bytes, allocated));
                        rows.push(Entry::file(
                            OsString::from_wide(name).into(),
                            bytes,
                            allocated,
                        ));
                    }
                },
            );
            if let Err(e) = result {
                warning = format!("无法读取文件明细：{e}");
            } else {
                for &child in &dir.children {
                    current.add(self.dirs[child].stats);
                }
                if (current.files, current.allocated, current.bytes)
                    != (dir.stats.files, dir.stats.allocated, dir.stats.bytes)
                {
                    warning = "扫描后目录内容有变化，请重新扫描".into();
                }
            }
        }
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        rows.sort_unstable_by(Entry::order);
        // Bound JSON frames even for directories containing hundreds of thousands of files.
        let mut iter = rows.into_iter();
        loop {
            let batch: Vec<_> = iter.by_ref().take(512).collect();
            let done = iter.len() == 0;
            if stop.load(Ordering::Relaxed)
                || !emit(Update::Children(
                    id,
                    batch,
                    done,
                    std::mem::take(&mut warning),
                ))
                || done
            {
                break;
            }
        }
        Ok(())
    }
}
