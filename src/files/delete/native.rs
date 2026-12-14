//! Keep each deletion relative to an open directory, as in std's Windows remove_dir_all.
//! A queued name must never be resolved by walking a possibly replaced ancestor path.
use super::{File, Path, fs, io, is_link};
use std::{
    mem::{offset_of, size_of_val},
    os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Component, Prefix},
};
use windows::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{
            FILE_DIRECTORY_FILE, FILE_DIRECTORY_INFORMATION, FILE_OPEN_REPARSE_POINT,
            FILE_SYNCHRONOUS_IO_NONALERT, FileDirectoryInformation, NtOpenFile,
            NtQueryDirectoryFile,
        },
    },
    Win32::{
        Foundation::{
            ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, HANDLE, NTSTATUS,
            OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, RtlNtStatusToDosError, STATUS_NO_MORE_FILES,
            UNICODE_STRING,
        },
        Storage::FileSystem::*,
        System::IO::IO_STATUS_BLOCK,
    },
    core::PWSTR,
};

fn handle(file: &File) -> HANDLE {
    HANDLE(file.as_raw_handle())
}

fn error(status: NTSTATUS) -> io::Error {
    io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32)
}

fn open(parent: &File, name: &[u16], directory: bool, target: bool) -> io::Result<File> {
    let length = u16::try_from(size_of_val(name)).map_err(|_| io::ErrorKind::InvalidInput)?;
    let name = UNICODE_STRING {
        Buffer: PWSTR(name.as_ptr().cast_mut()),
        Length: length,
        MaximumLength: length,
    };
    let mut object = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: handle(parent),
        ObjectName: &name,
        Attributes: OBJ_DONT_REPARSE,
        ..Default::default()
    };
    let mut options = FILE_OPEN_REPARSE_POINT;
    let mut access = DELETE.0;
    if directory {
        options |= FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT;
        access |= SYNCHRONIZE.0 | FILE_LIST_DIRECTORY.0 | FILE_READ_ATTRIBUTES.0;
    }
    if target {
        object.Attributes |= OBJ_CASE_INSENSITIVE;
        access |= FILE_READ_ATTRIBUTES.0;
    }
    let mut file = HANDLE::default();
    let mut block = IO_STATUS_BLOCK::default();
    // NtOpenFile consumes the counted name synchronously and returns an owned handle.
    let status = unsafe { NtOpenFile(&mut file, access, &object, &mut block, 7, options.0) };
    if status.0 < 0 {
        return Err(error(status));
    }
    Ok(unsafe { File::from_raw_handle(file.0) })
}

// Anchor the user-supplied spelling at its drive/share. Opening a canonicalized path
// instead would already have resolved any junction above the selected entry.
pub(super) fn target(path: &Path, directory: bool) -> io::Result<File> {
    let path = std::path::absolute(path)?;
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if !matches!(
        prefix.kind(),
        Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(..) | Prefix::VerbatimUNC(..)
    ) || components.next() != Some(Component::RootDir)
        || components.as_path().as_os_str().is_empty()
        || !components
            .clone()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let root = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path.ancestors().last().unwrap())?;
    let name: Vec<u16> = components.as_path().as_os_str().encode_wide().collect();
    let file = open(&root, &name, directory, true)?;
    let metadata = file.metadata()?;
    if is_link(&metadata) || metadata.is_dir() != directory {
        return Err(io::Error::other(
            "目标类型已变化，或目标为符号链接 / 目录联接",
        ));
    }
    Ok(file)
}

pub(super) fn erase(file: File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_INFO_EX_FLAGS(
            FILE_DISPOSITION_FLAG_DELETE.0
                | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS.0
                | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE.0,
        ),
    };
    let result = unsafe {
        SetFileInformationByHandle(
            handle(&file),
            FileDispositionInfoEx,
            std::ptr::from_ref(&info).cast(),
            size_of_val(&info) as u32,
        )
    };
    if let Err(err) = result {
        if ![
            ERROR_NOT_SUPPORTED,
            ERROR_INVALID_PARAMETER,
            ERROR_INVALID_FUNCTION,
        ]
        .iter()
        .any(|code| err.code() == code.to_hresult())
        {
            return Err(io::Error::other(err));
        }
        // Filesystems without POSIX disposition still support ordinary delete-on-close.
        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
        unsafe {
            SetFileInformationByHandle(
                handle(&file),
                FileDispositionInfo,
                std::ptr::from_ref(&info).cast(),
                size_of_val(&info) as u32,
            )
        }
        .map_err(io::Error::other)?;
    }
    Ok(())
}

// The index lets workers borrow disjoint slices of a single directory query. Names
// stay in the original UTF-16 buffer, including unpaired surrogates and literal '$'.
#[derive(Default)]
pub(super) struct Batch {
    data: Vec<u64>,
    entries: Vec<(usize, usize, bool)>,
}

impl Batch {
    pub(super) fn read(&mut self, dir: &File) -> io::Result<usize> {
        self.data.resize(4096, 0);
        self.entries.clear();
        while self.entries.is_empty() && self.query(dir)? {}
        Ok(self.entries.len())
    }

    fn query(&mut self, dir: &File) -> io::Result<bool> {
        let bytes = size_of_val(self.data.as_slice());
        let mut block = IO_STATUS_BLOCK::default();
        // Only synchronous, non-alertable directory handles reach this call.
        let status = unsafe {
            NtQueryDirectoryFile(
                handle(dir),
                None,
                None,
                None,
                &mut block,
                self.data.as_mut_ptr().cast(),
                bytes as u32,
                FileDirectoryInformation,
                false,
                None,
                false,
            )
        };
        if status == STATUS_NO_MORE_FILES {
            return Ok(false);
        }
        if status.0 < 0 {
            return Err(error(status));
        }
        let size = block.Information;
        let mut offset = 0;
        loop {
            const HEADER: usize = offset_of!(FILE_DIRECTORY_INFORMATION, FileName);
            if size > bytes
                || offset + HEADER > size
                || !offset.is_multiple_of(8)
                || offset + size_of::<FILE_DIRECTORY_INFORMATION>() > bytes
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            // The backing u64 allocation and the checked offsets are 8-byte aligned.
            let ptr = unsafe { self.data.as_ptr().cast::<u8>().add(offset) };
            let info = unsafe { &*ptr.cast::<FILE_DIRECTORY_INFORMATION>() };
            let start = offset + HEADER;
            let len = info.FileNameLength as usize;
            let next = info.NextEntryOffset as usize;
            if len == 0
                || !len.is_multiple_of(2)
                || len > size - start
                || (next != 0 && (next < HEADER + len || next > size - offset))
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let name = self.name(start, len / 2);
            if name != [46] && name != [46, 46] {
                // Only a single relative basename is allowed, even on a remote volume.
                if name.iter().any(|&ch| matches!(ch, 0 | 47 | 58 | 92)) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let directory = info.FileAttributes
                    & (FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0)
                    == FILE_ATTRIBUTE_DIRECTORY.0;
                self.entries.push((start, len / 2, directory));
            }
            if next == 0 {
                break;
            }
            offset += next;
        }
        Ok(true)
    }

    fn name(&self, start: usize, len: usize) -> &[u16] {
        // Both are derived from a validated header within this immutable batch.
        unsafe {
            std::slice::from_raw_parts(self.data.as_ptr().cast::<u8>().add(start).cast(), len)
        }
    }

    pub(super) fn child(&self, parent: &File, index: usize) -> io::Result<(File, bool)> {
        let (start, length, directory) = self.entries[index];
        let file = open(parent, self.name(start, length), directory, false)?;
        // If a directory became a junction after enumeration, only unlink the junction.
        let descend = directory && !is_link(&file.metadata()?);
        Ok((file, descend))
    }
}
