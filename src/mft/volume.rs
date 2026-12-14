//! Ask NTFS for the mapping of the unnamed $MFT stream. The file handle only
//! queries metadata; all reads use the read-only volume handle.
use super::{ROOT, drive, record};
use std::{
    fs::{File, OpenOptions},
    io::{
        self,
        ErrorKind::{Interrupted, InvalidData, UnexpectedEof, Unsupported},
    },
    mem::offset_of,
    os::windows::{
        fs::{FileExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::Path,
    ptr::{from_mut, from_ref},
    sync::atomic::{AtomicBool, Ordering},
};
use windows::Win32::{
    Foundation::{ERROR_MORE_DATA, HANDLE},
    Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS,
    System::{
        IO::DeviceIoControl,
        Ioctl::{
            FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_GET_RETRIEVAL_POINTERS, NTFS_EXTENDED_VOLUME_DATA,
            NTFS_VOLUME_DATA_BUFFER, RETRIEVAL_POINTERS_BUFFER_0 as Extent,
        },
    },
};

const BLOCK: usize = 1024 * 1024;

fn check(stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Relaxed) {
        Err(Interrupted.into())
    } else {
        Ok(())
    }
}

#[repr(C)]
#[derive(Default)]
struct VolumeData {
    data: NTFS_VOLUME_DATA_BUFFER,
    extra: NTFS_EXTENDED_VOLUME_DATA,
}

#[derive(PartialEq)]
struct Layout {
    serial: i64,
    cluster: u64,
    clusters: u64,
    start: u64,
    length: u64,
    record: usize,
    alignment: usize,
}

impl Layout {
    fn query(volume: &File) -> io::Result<Self> {
        let mut info = VolumeData::default();
        let mut bytes = 0;
        // Both structures are fixed-size C records of integer fields. The
        // synchronous request cannot outlive either output pointer.
        unsafe {
            DeviceIoControl(
                HANDLE(volume.as_raw_handle()),
                FSCTL_GET_NTFS_VOLUME_DATA,
                None,
                0,
                Some(from_mut(&mut info).cast()),
                size_of::<VolumeData>() as u32,
                Some(&mut bytes),
                None,
            )?;
        }
        let VolumeData { data, extra } = info;
        let extended = (bytes as usize).saturating_sub(offset_of!(VolumeData, extra));
        if extended < 8 || extra.ByteCount < 8 || extra.MajorVersion != 3 || extra.MinorVersion > 1
        {
            return Err(Unsupported.into());
        }
        let sector = data.BytesPerSector;
        let physical = if extended >= 12 && extra.ByteCount >= 12 {
            extra.BytesPerPhysicalSector
        } else {
            0
        };
        let alignment = physical.max(sector).max(4096);
        let cluster = data.BytesPerCluster;
        let record = data.BytesPerFileRecordSegment;
        if !sector.is_power_of_two()
            || sector < 512
            || !alignment.is_power_of_two()
            || alignment > 65536
            || !cluster.is_power_of_two()
            || cluster < sector
            || !record.is_power_of_two()
            || record < sector
            || record > 65536
            || data.TotalClusters <= 0
            || data.TotalClusters > i64::MAX / i64::from(cluster)
            || data.MftStartLcn <= 0
            || data.MftStartLcn >= data.TotalClusters
            || data.MftValidDataLength < 16 * i64::from(record)
            || data.MftValidDataLength % i64::from(record) != 0
            || data.MftValidDataLength > data.TotalClusters * i64::from(cluster)
        {
            return Err(InvalidData.into());
        }
        Ok(Self {
            serial: data.VolumeSerialNumber,
            cluster: u64::from(cluster),
            clusters: data.TotalClusters as u64,
            start: data.MftStartLcn as u64,
            length: data.MftValidDataLength as u64,
            record: record as usize,
            alignment: alignment as usize,
        })
    }
}

// RETRIEVAL_POINTERS_BUFFER with room for a page of extents. NTFS follows
// attribute-list continuations itself, including those outside record zero.
#[repr(C)]
struct Page {
    count: u32,
    start: i64,
    extents: [Extent; 256],
}

impl Page {
    fn query(&mut self, mft: &File, vcn: u64) -> io::Result<bool> {
        let mut bytes = 0;
        // STARTING_VCN_INPUT_BUFFER contains only a LARGE_INTEGER. On
        // ERROR_MORE_DATA the returned prefix is valid, including ExtentCount.
        let result = unsafe {
            DeviceIoControl(
                HANDLE(mft.as_raw_handle()),
                FSCTL_GET_RETRIEVAL_POINTERS,
                Some(from_ref(&vcn).cast()),
                size_of::<u64>() as u32,
                Some(from_mut(self).cast()),
                size_of::<Self>() as u32,
                Some(&mut bytes),
                None,
            )
        };
        let more = match result {
            Ok(()) => false,
            Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => true,
            Err(e) => return Err(e.into()),
        };
        if self.count == 0
            || self.count as usize > self.extents.len()
            || (bytes as usize)
                < offset_of!(Self, extents) + self.count as usize * size_of::<Extent>()
            || self.start != vcn as i64
        {
            return Err(InvalidData.into());
        }
        Ok(more)
    }
}

#[derive(Debug, PartialEq)]
struct Run {
    offset: u64,
    bytes: u64,
}

fn run(layout: &Layout, vcn: u64, extent: Extent) -> io::Result<Run> {
    let next = u64::try_from(extent.NextVcn).map_err(|_| InvalidData)?;
    // Never interpret a sparse/compressed run (-1) as a physical address.
    let lcn = u64::try_from(extent.Lcn).map_err(|_| InvalidData)?;
    if next <= vcn
        || next > layout.clusters
        || lcn == 0
        || (vcn == 0 && lcn != layout.start)
        || lcn > layout.clusters - (next - vcn)
        || vcn * layout.cluster >= layout.length
    {
        return Err(InvalidData.into());
    }
    // The allocated final extent can extend beyond MftValidDataLength.
    Ok(Run {
        offset: lcn * layout.cluster,
        bytes: (next * layout.cluster).min(layout.length) - vcn * layout.cluster,
    })
}

fn mapping(
    mft: &File,
    layout: &Layout,
    stop: &AtomicBool,
    mut accept: impl FnMut(Run) -> io::Result<()>,
) -> io::Result<()> {
    let mut page = Page {
        count: 0,
        start: 0,
        extents: [Extent::default(); 256],
    };
    let mut vcn = 0;
    loop {
        check(stop)?;
        let more = page.query(mft, vcn)?;
        for &extent in &page.extents[..page.count as usize] {
            accept(run(layout, vcn, extent)?)?;
            vcn = extent.NextVcn as u64;
            if vcn * layout.cluster >= layout.length {
                return Ok(());
            }
        }
        if !more {
            return Err(UnexpectedEof.into());
        }
    }
}

// Keep the logical ordering for the scan. Only fragmented files need a
// separate ordering to rule out duplicate or overlapping physical ranges.
fn distinct(runs: &[Run]) -> io::Result<()> {
    if runs
        .windows(2)
        .all(|w| w[0].offset + w[0].bytes <= w[1].offset)
    {
        return Ok(());
    }
    let mut physical: Vec<_> = runs.iter().collect();
    physical.sort_unstable_by_key(|r| r.offset);
    if physical
        .windows(2)
        .any(|w| w[0].offset + w[0].bytes > w[1].offset)
    {
        return Err(InvalidData.into());
    }
    Ok(())
}

// Some NTFS versions deny opening the protected $MFT by name even to an
// administrator. Read its first FILE at the volume's advertised start instead.
// Accept this mapping only if it covers the *entire* valid stream.
fn bootstrap(volume: &File, layout: &Layout) -> io::Result<Vec<Run>> {
    let mut buf = vec![0u8; layout.record + layout.alignment];
    let start = buf.as_ptr().align_offset(layout.alignment);
    let file = &mut buf[start..start + layout.record];
    if volume.seek_read(file, layout.start * layout.cluster)? != layout.record {
        return Err(UnexpectedEof.into());
    }
    record::fixup(file)?;
    let mut attrs = file
        .get(
            u16::from_le_bytes(file[20..22].try_into().unwrap()) as usize
                ..u32::from_le_bytes(file[24..28].try_into().unwrap()) as usize,
        )
        .ok_or(InvalidData)?;
    while attrs.len() >= 16 {
        let len = u32::from_le_bytes(attrs[4..8].try_into().unwrap()) as usize;
        if len < 16 || len > attrs.len() {
            return Err(InvalidData.into());
        }
        let (attr, next) = attrs.split_at(len);
        if attr[..4] == [0x80, 0, 0, 0]
            && attr[8] == 1
            && attr[9] == 0
            && len >= 64
            && attr[16..24] == [0; 8]
        {
            let offset = u16::from_le_bytes(attr[32..34].try_into().unwrap()) as usize;
            if offset < 64 {
                return Err(InvalidData.into());
            }
            return decode_runs(layout, attr.get(offset..).ok_or(InvalidData)?);
        }
        attrs = next;
    }
    Err(Unsupported.into())
}

fn decode_runs(layout: &Layout, mut bytes: &[u8]) -> io::Result<Vec<Run>> {
    let mut runs = Vec::new();
    let (mut vcn, mut lcn) = (0u64, 0i64);
    while let Some((&tag, rest)) = bytes.split_first() {
        if tag == 0 {
            break;
        }
        let n = (tag & 15) as usize;
        let m = (tag >> 4) as usize;
        if !(1..=8).contains(&n) || !(1..=8).contains(&m) || rest.len() < n + m {
            return Err(InvalidData.into());
        }
        let mut length = [0; 8];
        length[..n].copy_from_slice(&rest[..n]);
        let next = vcn
            .checked_add(u64::from_le_bytes(length))
            .ok_or(InvalidData)?;
        let mut delta = [if rest[n + m - 1] & 0x80 != 0 { 255 } else { 0 }; 8];
        delta[..m].copy_from_slice(&rest[n..n + m]);
        lcn = lcn
            .checked_add(i64::from_le_bytes(delta))
            .ok_or(InvalidData)?;
        runs.push(run(
            layout,
            vcn,
            Extent {
                NextVcn: next.try_into().map_err(|_| InvalidData)?,
                Lcn: lcn,
            },
        )?);
        vcn = next;
        if vcn * layout.cluster >= layout.length {
            return Ok(runs);
        }
        bytes = &rest[n + m..];
    }
    Err(UnexpectedEof.into())
}

pub(super) fn read(
    root: &Path,
    stop: &AtomicBool,
    mut visit: impl FnMut(u64, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    check(stop)?;
    let letter = char::from(b'A' + drive(root).ok_or(Unsupported)? as u8);
    let volume = File::open(format!(r"\\.\{letter}:"))?;
    let layout = Layout::query(&volume)?;
    let mft = OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(format!(r"\\.\{letter}:\$MFT"));
    let extents = || -> io::Result<Vec<Run>> {
        if let Ok(file) = &mft {
            let mut runs = Vec::new();
            if mapping(file, &layout, stop, |run| {
                runs.push(run);
                Ok(())
            })
            .is_ok()
            {
                return Ok(runs);
            }
        }
        check(stop)?;
        bootstrap(&volume, &layout)
    };
    let runs = extents()?;
    distinct(&runs)?;

    // Keep the start of every volume read aligned even if an extent boundary
    // bisects a FILE record (clusters smaller than records). Only that tail
    // needs to be copied, into the space immediately before the next read.
    let mut buf = vec![0u8; BLOCK + layout.record + layout.alignment - 1];
    let start = layout.record + buf[layout.record..].as_ptr().align_offset(layout.alignment);
    let mut tail = 0;
    let mut index = 0;
    for run in &runs {
        let mut consumed = 0;
        while consumed < run.bytes {
            check(stop)?;
            let n = (run.bytes - consumed).min(BLOCK as u64) as usize;
            let end = start + n;
            if volume.seek_read(&mut buf[start..end], run.offset + consumed)? != n {
                return Err(UnexpectedEof.into());
            }
            consumed += n as u64;
            for slot in buf[start - tail..end].chunks_exact_mut(layout.record) {
                check(stop)?;
                if slot[0] == 0 && slot.iter().all(|&b| b == 0) {
                    if index == 0 || index == ROOT {
                        return Err(InvalidData.into());
                    }
                } else {
                    record::fixup(slot)?;
                    if slot[22] & 1 != 0 {
                        visit(index, slot)?;
                    } else if index == 0 || index == ROOT {
                        return Err(InvalidData.into());
                    }
                }
                index += 1;
            }
            tail = (tail + n) % layout.record;
            if tail != 0 {
                buf.copy_within(end - tail..end, start - tail);
            }
        }
    }
    check(stop)?;
    // A live volume can grow or be defragmented while the graph is built.
    // Discard it if the bytes read no longer describe the same MFT mapping.
    if Layout::query(&volume)? != layout {
        return Err(InvalidData.into());
    }
    if extents()? != runs {
        return Err(InvalidData.into());
    }
    check(stop)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAYOUT: Layout = Layout {
        serial: 1,
        cluster: 4096,
        clusters: 100,
        start: 50,
        length: 5 * 4096 + 1024,
        record: 1024,
        alignment: 4096,
    };

    #[test]
    fn bootstrap_requires_complete_non_sparse_mapping() {
        let runs = decode_runs(&LAYOUT, &[0x11, 3, 50, 0x11, 5, 216, 0]).unwrap();
        assert_eq!(
            runs[1],
            Run {
                offset: 10 * 4096,
                bytes: 2 * 4096 + 1024
            }
        );
        for invalid in [&[0x11, 3, 50, 0][..], &[0x11, 6], &[1, 6], &[0x11, 0, 50]] {
            assert!(decode_runs(&LAYOUT, invalid).is_err());
        }
    }

    #[test]
    fn fragmented_mapping_can_move_backwards_and_stops_at_valid_data() {
        let first = run(
            &LAYOUT,
            0,
            Extent {
                NextVcn: 3,
                Lcn: 50,
            },
        )
        .unwrap();
        let last = run(
            &LAYOUT,
            3,
            Extent {
                NextVcn: 8,
                Lcn: 10,
            },
        )
        .unwrap();
        assert_eq!(
            first,
            Run {
                offset: 50 * 4096,
                bytes: 3 * 4096
            }
        );
        assert_eq!(
            last,
            Run {
                offset: 10 * 4096,
                bytes: 2 * 4096 + 1024
            }
        );
        distinct(&[first, last]).unwrap();
    }

    #[test]
    fn rejects_overlaps_even_across_an_intervening_fragment() {
        let first = run(
            &LAYOUT,
            0,
            Extent {
                NextVcn: 3,
                Lcn: 50,
            },
        )
        .unwrap();
        let second = run(
            &LAYOUT,
            3,
            Extent {
                NextVcn: 4,
                Lcn: 10,
            },
        )
        .unwrap();
        let last = run(
            &LAYOUT,
            4,
            Extent {
                NextVcn: 6,
                Lcn: 49,
            },
        )
        .unwrap();
        assert!(distinct(&[first, second, last]).is_err());
    }

    #[test]
    fn refuses_wrong_stream_holes_nonprogress_and_out_of_volume_reads() {
        for (vcn, next, lcn) in [
            (0, 3, 51),
            (3, 4, -1),
            (3, 3, 10),
            (3, 2, 10),
            (3, -1, 10),
            (3, 6, 98),
            (3, i64::MAX, 10),
            (3, 4, i64::MAX),
            (6, 7, 10),
        ] {
            assert!(
                run(
                    &LAYOUT,
                    vcn,
                    Extent {
                        NextVcn: next,
                        Lcn: lcn
                    }
                )
                .is_err()
            );
        }
    }
}
