//! Attribute-list continuations may carry additional hard links or the first
//! data extent. Ask NTFS only for those records, without re-opening by name.
use super::{Name, Record};
use std::{
    fs::File,
    io::{self, ErrorKind::InvalidData},
    os::windows::io::{AsRawHandle, FromRawHandle},
};
use windows::{
    Wdk::Storage::FileSystem::{FileHardLinkInformation, NtQueryInformationFile},
    Win32::{Foundation::HANDLE, Storage::FileSystem::*, System::IO::IO_STATUS_BLOCK},
};

pub(super) fn complete(
    volume: &File,
    record: &mut Record<'_>,
    scratch: &mut Vec<u64>,
    mut emit: impl FnMut(&Record<'_>, &Name<'_>) -> io::Result<()>,
) -> io::Result<()> {
    let descriptor = FILE_ID_DESCRIPTOR {
        dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 {
            FileId: record.id as i64,
        },
    };
    let handle = unsafe {
        OpenFileById(
            HANDLE(volume.as_raw_handle()),
            &descriptor,
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )?
    };
    let _file = unsafe { File::from_raw_handle(handle.0) };
    let mut info = FILE_STANDARD_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileStandardInfo,
            (&mut info as *mut FILE_STANDARD_INFO).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )?;
    }
    if info.Directory != record.directory || info.DeletePending || info.NumberOfLinks == 0 {
        return Err(InvalidData.into());
    }
    if !record.directory && !record.link {
        record.bytes = info.EndOfFile.try_into().map_err(|_| InvalidData)?;
        record.allocated = info.AllocationSize.try_into().map_err(|_| InvalidData)?;
    }
    if info.NumberOfLinks as usize == record.names.len() {
        for name in &record.names {
            emit(record, name)?;
        }
        return Ok(());
    }
    let mut status = IO_STATUS_BLOCK::default();
    let capacity = 8 + 544 * usize::min(info.NumberOfLinks as usize, 1024);
    scratch.resize(capacity / 8, 0);
    unsafe {
        NtQueryInformationFile(
            handle,
            &mut status,
            scratch.as_mut_ptr().cast(),
            capacity as u32,
            FileHardLinkInformation,
        )
        .ok()?;
    }
    if status.Information > capacity || status.Information < 8 {
        return Err(InvalidData.into());
    }
    let bytes =
        unsafe { std::slice::from_raw_parts(scratch.as_ptr().cast::<u8>(), status.Information) };
    let count = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if count != info.NumberOfLinks {
        return Err(InvalidData.into());
    }
    let mut rest = &bytes[8..];
    for i in 0..count {
        let header = rest.get(..20).ok_or(InvalidData)?;
        let next = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
        let parent = u64::from_le_bytes(header[8..16].try_into().unwrap());
        let length = u32::from_le_bytes(header[16..20].try_into().unwrap()) as usize;
        let utf16 = rest.get(20..20 + length * 2).ok_or(InvalidData)?;
        emit(record, &Name { parent, utf16 })?;
        if i + 1 < count {
            if next < 20 + length * 2 || !next.is_multiple_of(8) {
                return Err(InvalidData.into());
            }
            rest = rest.get(next..).ok_or(InvalidData)?;
        }
    }
    Ok(())
}
