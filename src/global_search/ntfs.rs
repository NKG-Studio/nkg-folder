//! Optional, read-only NTFS acceleration. Unsupported/denied volumes use directory enumeration.
use super::*;
use std::{
    collections::{HashMap, HashSet},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle},
    },
};
use windows::Win32::{
    Foundation::*,
    Storage::FileSystem::*,
    System::{IO::DeviceIoControl, Ioctl::*},
};
use windows::core::PCWSTR;

fn open(root: &Path, read: bool) -> Option<fs::File> {
    let text = root.as_os_str().encode_wide().collect::<Vec<_>>();
    if text.len() != 3 || text[1] != b':' as u16 || ![b'/' as u16, b'\\' as u16].contains(&text[2])
    {
        return None;
    }
    let volume = format!("\\\\.\\{}:", char::from_u32(text[0] as u32)?);
    fs::OpenOptions::new()
        .access_mode(if read { GENERIC_READ.0 } else { 0 })
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
        .open(volume)
        .ok()
}

fn control<T>(
    file: &fs::File,
    code: u32,
    input: &T,
    output: &mut [u8],
) -> windows::core::Result<usize> {
    let mut bytes = 0;
    unsafe {
        DeviceIoControl(
            HANDLE(file.as_raw_handle()),
            code,
            Some(std::ptr::from_ref(input).cast()),
            std::mem::size_of::<T>() as u32,
            Some(output.as_mut_ptr().cast()),
            output.len() as u32,
            Some(&mut bytes),
            None,
        )?;
    }
    Ok(bytes as usize)
}

/// Only share subdirectories of a volume that explicitly reports no seek penalty.
pub(crate) fn parallel(root: &Path) -> bool {
    let Some(file) = open(root, false) else {
        return false;
    };
    let request = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        ..Default::default()
    };
    let mut descriptor = [0u8; size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>()];
    let penalty = std::mem::offset_of!(DEVICE_SEEK_PENALTY_DESCRIPTOR, IncursSeekPenalty);
    control(
        &file,
        IOCTL_STORAGE_QUERY_PROPERTY,
        &request,
        &mut descriptor,
    )
    .is_ok_and(|len| len > penalty && descriptor[penalty] == 0)
}

fn state(root: &Path, file: &fs::File) -> Option<(Checkpoint, i64)> {
    let mut result = [0u8; 80];
    let size = control(file, FSCTL_QUERY_USN_JOURNAL, &[0u8; 0], &mut result).ok()?;
    if size < 56 {
        return None;
    }
    let mut volume = 0;
    let wide: Vec<_> = root.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        GetVolumeInformationW(
            PCWSTR(wide.as_ptr()),
            None,
            Some(&mut volume),
            None,
            None,
            None,
        )
        .ok()?;
    }
    let number = |start| i64::from_le_bytes(result[start..start + 8].try_into().unwrap());
    Some((
        Checkpoint {
            root: root.to_owned(),
            volume,
            journal: u64::from_le_bytes(result[..8].try_into().unwrap()),
            next: number(16),
        },
        number(8).max(number(24)),
    ))
}

pub(super) fn checkpoint(root: &Path) -> Option<Checkpoint> {
    state(root, &open(root, true)?).map(|s| s.0)
}

struct Record {
    id: u64,
    parent: u64,
    reason: u32,
    attributes: u32,
    name: OsString,
}

fn records(bytes: &[u8]) -> Option<Vec<Record>> {
    let mut offset = 0usize;
    let mut records = Vec::new();
    let mut chars = Vec::new();
    while offset < bytes.len() {
        let header = bytes.get(offset..offset.checked_add(60)?)?;
        let length = u32::from_le_bytes(header[..4].try_into().ok()?) as usize;
        let version = u16::from_le_bytes(header[4..6].try_into().ok()?);
        if version != 2 || length < 60 || !length.is_multiple_of(8) {
            return None;
        }
        let record = bytes.get(offset..offset.checked_add(length)?)?;
        let len = u16::from_le_bytes(header[56..58].try_into().ok()?) as usize;
        let start = u16::from_le_bytes(header[58..60].try_into().ok()?) as usize;
        if start < 60 || !len.is_multiple_of(2) || len == 0 || !start.is_multiple_of(2) {
            return None;
        }
        chars.clear();
        chars.extend(
            record
                .get(start..start.checked_add(len)?)?
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]])),
        );
        if chars
            .iter()
            .any(|&c| matches!(c, 0 | 42 | 47 | 58 | 63 | 92))
        {
            return None;
        }
        let name = OsString::from_wide(&chars);
        if name != "."
            && (Path::new(&name).components().count() != 1
                || !matches!(
                    Path::new(&name).components().next(),
                    Some(std::path::Component::Normal(_))
                ))
        {
            return None;
        }
        records.push(Record {
            id: u64::from_le_bytes(header[8..16].try_into().ok()?),
            parent: u64::from_le_bytes(header[16..24].try_into().ok()?),
            reason: u32::from_le_bytes(header[40..44].try_into().ok()?),
            attributes: u32::from_le_bytes(header[52..56].try_into().ok()?),
            name,
        });
        offset += length;
    }
    Some(records)
}

fn directory_path(file: &fs::File, id: u64, root: &Path, path: &mut [u16]) -> Option<PathBuf> {
    let descriptor = FILE_ID_DESCRIPTOR {
        dwSize: std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: id as i64 },
    };
    let handle = unsafe {
        OpenFileById(
            HANDLE(file.as_raw_handle()),
            &descriptor,
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )
        .ok()?
    };
    let file = unsafe { fs::File::from_raw_handle(handle.0) };
    let len = unsafe {
        GetFinalPathNameByHandleW(
            HANDLE(file.as_raw_handle()),
            path,
            GETFINALPATHNAMEBYHANDLE_FLAGS(0),
        )
    } as usize;
    if len == 0 || len >= path.len() {
        return None;
    }
    let path = &path[..len];
    let path = path.strip_prefix(&[92, 92, 63, 92]).unwrap_or(path);
    let path = PathBuf::from(OsString::from_wide(path));
    path.starts_with(root).then_some(path)
}

/// Keep the two names of a rename separately, including case-only renames. A directory
/// deletion covers all entries below it even after its file ID can no longer be opened.
#[derive(Default)]
struct Changes {
    // None means reconcile this directory instead of tracking every child.
    names: HashMap<u64, Option<HashSet<OsString>>>,
    count: usize,
}

impl Changes {
    fn add(&mut self, record: Record) -> Option<()> {
        // NTFS may report a different link from the one actually added/removed.
        // Only that case (and unknown/malformed data) needs volume reconciliation.
        if record.reason & USN_REASON_HARD_LINK_CHANGE != 0 || record.name == "." {
            return None;
        }
        if record.reason & USN_REASON_FILE_DELETE != 0
            && record.attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0
        {
            // The old spelling in its parent covers this entire subtree. Drop
            // the child set immediately, so the limit counts outstanding paths,
            // not records in the journal. Unknown parents still fail closed.
            if let Some(names) = self.names.remove(&record.id) {
                self.count -= names.map_or(1, |n| n.len());
            }
        }
        let group = self
            .names
            .entry(record.parent)
            .or_insert_with(|| Some(HashSet::new()));
        if let Some(names) = group {
            // A very wide directory may be deleted later in this replay. Don't
            // promote a burst of unrelated changes at the volume root to a scan
            // of the entire drive (the root is a reserved MFT record).
            if names.len() >= 4096
                && record.reason & USN_REASON_FILE_DELETE != 0
                && (record.parent & 0x0000_ffff_ffff_ffff) >= 16
            {
                self.count -= names.len() - 1;
                *group = None;
            } else if names.insert(record.name) {
                self.count += 1;
            }
        }
        (self.count <= 65_536).then_some(())
    }

    fn resolve(
        self,
        stop: &AtomicBool,
        mut directory: impl FnMut(u64) -> Option<PathBuf>,
    ) -> Option<Vec<PathBuf>> {
        let mut paths = Vec::with_capacity(self.count);
        for (parent, names) in self.names {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            let path = directory(parent)?;
            match names {
                Some(names) => paths.extend(names.into_iter().map(|name| path.join(name))),
                None => paths.push(path),
            }
        }
        Some(paths)
    }
}

/// Resolve current parent paths once per ID, before committing the pre-scan cursor.
pub(super) fn changes(old: &Checkpoint, stop: &AtomicBool) -> Option<(Vec<PathBuf>, Checkpoint)> {
    let file = open(&old.root, true)?;
    let (now, first) = state(&old.root, &file)?;
    if !compatible(old, &now, first) {
        return None;
    }
    if old.next == now.next {
        return Some((Vec::new(), now));
    }
    let mask = USN_REASON_FILE_CREATE
        | USN_REASON_FILE_DELETE
        | USN_REASON_RENAME_OLD_NAME
        | USN_REASON_RENAME_NEW_NAME
        | USN_REASON_HARD_LINK_CHANGE
        | USN_REASON_REPARSE_POINT_CHANGE
        | USN_REASON_SECURITY_CHANGE;
    let mut request = READ_USN_JOURNAL_DATA_V0 {
        StartUsn: old.next,
        ReasonMask: mask,
        UsnJournalID: old.journal,
        ..Default::default()
    };
    let mut buffer = vec![0; 1024 * 1024];
    let mut changes = Changes::default();
    while request.StartUsn < now.next {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let len = control(&file, FSCTL_READ_USN_JOURNAL, &request, &mut buffer).ok()?;
        if len < 8 || len > buffer.len() {
            return None;
        }
        let next = i64::from_le_bytes(buffer[..8].try_into().ok()?);
        if next <= request.StartUsn {
            return None;
        }
        for record in records(&buffer[8..len])? {
            if changes.add(record).is_none() {
                return Some((vec![old.root.clone()], now));
            }
        }
        request.StartUsn = next;
    }
    let mut path = [0u16; 32768];
    let paths = changes
        .resolve(stop, |id| directory_path(&file, id, &old.root, &mut path))
        .unwrap_or_else(|| vec![old.root.clone()]);
    Some((paths, now))
}

fn compatible(old: &Checkpoint, now: &Checkpoint, first: i64) -> bool {
    now.volume == old.volume
        && now.journal == old.journal
        && old.next >= first
        && old.next <= now.next
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires an NTFS volume with MFT/USN read access; creates only temporary fixtures"]
    fn ntfs_live_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().ancestors().last().unwrap();
        let before = checkpoint(root).expect("NTFS live acceptance requires MFT/USN volume read access; the ordinary search fallback remains available");
        let directory = temp.path().join("visible");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("source.txt"), "fixture").unwrap();
        let stop = AtomicBool::new(false);
        let snapshot = crate::mft::snapshot(root, true, &stop, |_| {})
            .unwrap()
            .expect("MFT read unavailable");
        let mut discovered = false;
        let source = directory.join("source.txt");
        snapshot.visit(root, &stop, |path, is_dir| {
            discovered = !is_dir && path == source;
            !discovered
        });
        assert!(discovered, "MFT omitted the test file");
        let (paths, checkpoint) =
            changes(&before, &AtomicBool::new(false)).expect("USN replay unavailable");
        assert!(
            paths.iter().any(|path| directory.starts_with(path)),
            "USN replay did not cover the created directory"
        );
        let renamed = temp.path().join("renamed");
        fs::rename(directory, &renamed).unwrap();
        fs::hard_link(renamed.join("source.txt"), temp.path().join("alias.txt")).unwrap();
        let (paths, _) = changes(&checkpoint, &AtomicBool::new(false))
            .expect("USN replay after rename unavailable");
        assert!(
            paths.iter().any(|path| temp.path().starts_with(path)),
            "USN replay did not cover rename/hard-link changes"
        );
    }

    #[test]
    fn replay_scopes_names_and_ignores_unopenable_deleted_parents() {
        let root = Path::new("C:/test");
        let mut changes = Changes::default();
        let record = |id, parent, name: &str, reason| Record {
            id,
            parent,
            name: name.into(),
            reason,
            attributes: if id == 23 {
                FILE_ATTRIBUTE_DIRECTORY.0
            } else {
                0
            },
        };
        for r in [
            record(20, 5, "item", USN_REASON_RENAME_OLD_NAME),
            record(20, 5, "ITEM", USN_REASON_RENAME_NEW_NAME),
            record(20, 5, "ITEM", USN_REASON_SECURITY_CHANGE),
            record(21, 5, "link", USN_REASON_REPARSE_POINT_CHANGE),
            record(22, 23, "gone", USN_REASON_FILE_DELETE),
            record(23, 5, "deleted", USN_REASON_FILE_DELETE),
        ] {
            changes.add(r).unwrap();
        }
        let stop = AtomicBool::new(false);
        let paths = changes
            .resolve(&stop, |id| (id == 5).then(|| root.to_owned()))
            .unwrap();
        assert_eq!(
            paths.into_iter().collect::<HashSet<_>>(),
            HashSet::from(["item", "ITEM", "link", "deleted"].map(|name| root.join(name)))
        );
        let mut changes = Changes::default();
        changes
            .add(record(20, 99, "unknown", USN_REASON_FILE_CREATE))
            .unwrap();
        assert!(changes.resolve(&stop, |_| None).is_none());
        assert!(
            Changes::default()
                .add(record(20, 5, "alias", USN_REASON_HARD_LINK_CHANGE))
                .is_none()
        );
    }

    #[test]
    fn journal_bulk_delete_counts_only_surviving_scopes() {
        let root = Path::new("C:/");
        let mut changes = Changes::default();
        let removed = |id, parent, name: OsString, directory| Record {
            id,
            parent,
            name,
            reason: USN_REASON_FILE_DELETE,
            attributes: if directory {
                FILE_ATTRIBUTE_DIRECTORY.0
            } else {
                0
            },
        };
        for n in 0..=65_536 {
            changes
                .add(removed(100 + n, 22, n.to_string().into(), false))
                .unwrap();
        }
        changes.add(removed(22, 5, "gone".into(), true)).unwrap();
        changes.add(removed(24, 5, "other".into(), false)).unwrap();
        for n in 0..=4096 {
            changes
                .add(removed(100_000 + n, 23, n.to_string().into(), false))
                .unwrap();
        }
        let paths = changes
            .resolve(&AtomicBool::new(false), |id| match id {
                5 => Some(root.to_owned()),
                23 => Some(root.join("partial")),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            paths.into_iter().collect::<HashSet<_>>(),
            HashSet::from(["gone", "other", "partial"].map(|p| root.join(p)))
        );
    }

    #[test]
    fn journal_reset_invalidates_checkpoint() {
        let old = Checkpoint {
            root: PathBuf::from("C:/"),
            volume: 10,
            journal: 20,
            next: 30,
        };
        let mut now = old.clone();
        now.next = 40;
        assert!(compatible(&old, &now, 30));
        assert!(!compatible(&old, &now, 31));
        now.next = 29;
        assert!(!compatible(&old, &now, 0));
        now.next = 40;
        now.journal += 1;
        assert!(!compatible(&old, &now, 0));
        now.journal -= 1;
        now.volume += 1;
        assert!(!compatible(&old, &now, 0));
    }
    #[test]
    fn record_validation_and_normal_privilege_fallback() {
        let mut record = vec![0u8; 72];
        record[..4].copy_from_slice(&72u32.to_le_bytes());
        record[4..6].copy_from_slice(&2u16.to_le_bytes());
        record[56..58].copy_from_slice(&2u16.to_le_bytes());
        record[58..60].copy_from_slice(&60u16.to_le_bytes());
        record[60..62].copy_from_slice(&(b'x' as u16).to_le_bytes());
        assert_eq!(records(&record).unwrap()[0].name, "x");
        for cut in 1..record.len() {
            assert!(records(&record[..cut]).is_none());
        }
        record[4] = 3;
        assert!(records(&record).is_none());
        record[4] = 2;
        record[58] = 70;
        record[56] = 8;
        assert!(records(&record).is_none());
        let temp = tempfile::tempdir().unwrap();
        assert!(checkpoint(temp.path()).is_none());
        assert!(
            crate::mft::snapshot(temp.path(), false, &AtomicBool::new(false), |_| {})
                .unwrap()
                .is_none()
        );
        for root in local_roots() {
            if let Some(file) = open(&root, false) {
                let mut output = vec![0u8; 1024 * 1024];
                let request = MFT_ENUM_DATA_V0 {
                    HighUsn: i64::MAX,
                    ..Default::default()
                };
                println!(
                    "{} least-access probe: journal={}, MFT={:?}",
                    root.display(),
                    state(&root, &file).is_some(),
                    control(&file, FSCTL_ENUM_USN_DATA, &request, &mut output)
                        .map_err(|e| e.code())
                );
            }
            println!(
                "{}: USN available={}",
                root.display(),
                checkpoint(&root).is_some()
            );
        }
    }
}
