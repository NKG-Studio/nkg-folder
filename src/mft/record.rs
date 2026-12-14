use super::{MASK, Name, ROOT, Record};
use std::io::{self, ErrorKind::InvalidData};

// Each caller bounds the enclosing header before reading its fixed-width fields.
fn word(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(buf[at..at + 2].try_into().unwrap())
}

fn dword(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(buf[at..at + 4].try_into().unwrap())
}

fn qword(buf: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(buf[at..at + 8].try_into().unwrap())
}

/// Verify every update sequence number before restoring any sector tails.
pub(super) fn fixup(buf: &mut [u8]) -> io::Result<()> {
    const STRIDE: usize = 512;
    if !buf.starts_with(b"FILE") || !buf.len().is_multiple_of(STRIDE) {
        return Err(InvalidData.into());
    }
    let start = word(buf, 4) as usize;
    let count = word(buf, 6) as usize;
    let end = start + count * 2;
    if count != buf.len() / STRIDE + 1
        || start < 42
        || !start.is_multiple_of(2)
        || end > STRIDE - 2
        || end > word(buf, 20) as usize
    {
        return Err(InvalidData.into());
    }
    let sequence = word(buf, start);
    if buf
        .chunks_exact(STRIDE)
        .any(|chunk| word(chunk, STRIDE - 2) != sequence)
    {
        return Err(InvalidData.into());
    }
    for i in 1..count {
        let offset = start + i * 2;
        buf.copy_within(offset..offset + 2, i * STRIDE - 2);
    }
    Ok(())
}

const STANDARD_INFORMATION: u32 = 0x10;
const ATTRIBUTE_LIST: u32 = 0x20;
const FILE_NAME: u32 = 0x30;
const DATA: u32 = 0x80;
const REPARSE_POINT: u32 = 0xc0;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

fn add_name<'a>(record: &mut Record<'a>, value: &'a [u8]) -> io::Result<()> {
    if value.len() < 66 || value[64] == 0 || value[65] > 3 {
        return Err(InvalidData.into());
    }
    let utf16 = value
        .get(66..66 + 2 * value[64] as usize)
        .ok_or(InvalidData)?;
    let parent = qword(value, 0);
    if value[65] == 2 {
        return Ok(()); // DOS-only alias. Namespace 3 is both Win32 and DOS.
    }
    if utf16
        .chunks_exact(2)
        .any(|c| matches!(c, [0 | b'/' | b'\\', 0]))
        || utf16 == b".\0.\0"
        || (utf16 == b".\0" && record.id & MASK != ROOT)
    {
        return Err(InvalidData.into());
    }
    if !record
        .names
        .iter()
        .any(|n| n.parent == parent && n.utf16 == utf16)
    {
        record.names.push(Name { parent, utf16 });
    }
    Ok(())
}

// Only the first extent carries the stream sizes. Sparse/compressed streams
// store their actual cluster usage after the three ordinary size fields.
fn stream_sizes(attr: &[u8], extended: bool) -> io::Result<(u64, u64)> {
    let capacity = qword(attr, 40);
    let bytes = qword(attr, 48);
    let initialized = qword(attr, 56);
    let allocated = if extended { qword(attr, 64) } else { capacity };
    if capacity > i64::MAX as u64 || bytes > capacity || initialized > bytes || allocated > capacity
    {
        return Err(InvalidData.into());
    }
    Ok((bytes, allocated))
}

pub(super) fn parse(index: u64, fixed: &[u8]) -> io::Result<Option<Record<'_>>> {
    if index > MASK || fixed.len() < 42 || !fixed.starts_with(b"FILE") {
        return Err(InvalidData.into());
    }
    let flags = word(fixed, 22);
    if flags & 1 == 0 || qword(fixed, 32) != 0 {
        return Ok(None); // Free slot or extension of a base record.
    }
    let start = word(fixed, 20) as usize;
    let used = dword(fixed, 24) as usize;
    if start < 42 || !start.is_multiple_of(8) || dword(fixed, 28) as usize != fixed.len() {
        return Err(InvalidData.into());
    }
    let mut attrs = fixed.get(start..used).ok_or(InvalidData)?;
    let mut record = Record {
        id: index | (u64::from(word(fixed, 16)) << 48),
        directory: flags & 2 != 0,
        link: false,
        bytes: 0,
        allocated: 0,
        names: Default::default(),
        incomplete: false,
    };
    let mut sizes = None;
    let mut standard_flags = None;
    let mut name_flags = 0;
    let mut attribute_list = false;
    let mut short_names = 0;
    loop {
        if attrs.len() < 4 {
            return Err(InvalidData.into());
        }
        let kind = dword(attrs, 0);
        if kind == u32::MAX {
            break;
        }
        if kind == 0 || attrs.len() < 16 {
            return Err(InvalidData.into());
        }
        let len = dword(attrs, 4) as usize;
        if len < 24 || !len.is_multiple_of(8) || len > attrs.len() {
            return Err(InvalidData.into());
        }
        let (attr, rest) = attrs.split_at(len);
        attrs = rest;
        let named = attr[9] != 0;
        let data = kind == DATA && !named;
        attribute_list |= kind == ATTRIBUTE_LIST;
        record.link |= kind == REPARSE_POINT;

        let extended = word(attr, 12) & 0x80ff != 0; // Sparse or compressed.
        let (header, offset) = match attr[8] {
            0 => (24, word(attr, 20) as usize),
            1 if len >= 64 && !matches!(kind, STANDARD_INFORMATION | FILE_NAME) => {
                (if extended { 72 } else { 64 }, word(attr, 32) as usize)
            }
            _ => return Err(InvalidData.into()),
        };
        if offset < header || offset > len {
            return Err(InvalidData.into());
        }
        if named {
            let name = word(attr, 10) as usize;
            if name < header || name + 2 * attr[9] as usize > offset {
                return Err(InvalidData.into());
            }
        }
        if attr[8] == 0 {
            let size = dword(attr, 16) as usize;
            let value = attr[offset..].get(..size).ok_or(InvalidData)?;
            match kind {
                STANDARD_INFORMATION => {
                    if size < 36 {
                        return Err(InvalidData.into());
                    }
                    standard_flags = Some(dword(value, 32));
                }
                FILE_NAME => {
                    add_name(&mut record, value)?;
                    short_names += usize::from(value[65] == 2);
                    name_flags |= dword(value, 56);
                }
                _ => {}
            }
        }
        if data && (attr[8] == 0 || qword(attr, 16) == 0) {
            if sizes.is_some() {
                return Err(InvalidData.into());
            }
            sizes = Some(if attr[8] == 0 {
                // Resident data occupies the MFT slot, not separately allocated clusters.
                (u64::from(dword(attr, 16)), 0)
            } else {
                stream_sizes(attr, extended)?
            });
        }
    }
    // FILE_NAME contains cached metadata which can lag STANDARD_INFORMATION.
    record.link |= standard_flags.unwrap_or(name_flags) & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    // An ATTRIBUTE_LIST can point only to unrelated streams or later extents.
    // Supplement the base record only when a name or the file size is missing.
    // A DOS alias may count towards the header's link count. Never let it
    // mask a missing real name when an extension can contain more names.
    let links = word(fixed, 18) as usize;
    let found = record.names.len() + if attribute_list { 0 } else { short_names };
    // $Extend (record 11) owns internal indexes and the USN journal. They
    // have no user-visible unnamed stream and cannot be opened by file ID.
    // Keep directories for graph pruning and never discard an unknown alias.
    if !record.directory
        && found >= links
        && !record.names.is_empty()
        && record.names.iter().all(|name| name.parent & MASK == 11)
    {
        return Ok(None);
    }
    record.incomplete = record.names.is_empty()
        || found < links
        || (!record.directory && !record.link && sizes.is_none());
    if let Some((bytes, allocated)) = sizes {
        record.bytes = bytes;
        record.allocated = allocated;
    }
    Ok(Some(record))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file() -> Vec<u8> {
        let mut buf = vec![0; 56];
        buf[..4].copy_from_slice(b"FILE");
        buf[4] = 48;
        buf[6] = 3;
        buf[16] = 7;
        buf[18] = 1;
        buf[20] = 56;
        buf[22] = 1;
        buf[28..32].copy_from_slice(&1024u32.to_le_bytes());
        buf
    }

    fn finish(mut buf: Vec<u8>) -> Vec<u8> {
        buf.extend_from_slice(&u64::MAX.to_le_bytes());
        let used = buf.len() as u32;
        buf[24..28].copy_from_slice(&used.to_le_bytes());
        buf.resize(1024, 0);
        buf
    }

    fn attribute(buf: &mut Vec<u8>, kind: u32, len: usize) -> &mut [u8] {
        let start = buf.len();
        let len = len.next_multiple_of(8);
        buf.resize(start + len, 0);
        let attr = &mut buf[start..];
        attr[..4].copy_from_slice(&kind.to_le_bytes());
        attr[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        attr
    }

    fn resident(buf: &mut Vec<u8>, kind: u32, size: usize) -> &mut [u8] {
        let attr = attribute(buf, kind, 24 + size);
        attr[16..20].copy_from_slice(&(size as u32).to_le_bytes());
        attr[20] = 24;
        &mut attr[24..24 + size]
    }

    fn name(buf: &mut Vec<u8>, parent: u64, namespace: u8, text: &str) {
        let bytes: Vec<_> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let value = resident(buf, FILE_NAME, 66 + bytes.len());
        value[..8].copy_from_slice(&parent.to_le_bytes());
        value[64] = (bytes.len() / 2) as u8;
        value[65] = namespace;
        value[66..].copy_from_slice(&bytes);
    }

    #[test]
    fn torn_sector_rejects_the_whole_record_before_restoring_tails() {
        let mut buf = finish(file());
        buf[48..54].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        buf[510..512].copy_from_slice(&[1, 2]);
        assert!(fixup(&mut buf).is_err());
        assert_eq!(&buf[510..512], &[1, 2]);
        buf[1022..].copy_from_slice(&[1, 2]);
        fixup(&mut buf).unwrap();
        assert_eq!(&buf[510..512], &[3, 4]);
        assert_eq!(&buf[1022..], &[5, 6]);
    }

    #[test]
    fn keeps_distinct_hard_links_and_unicode_but_not_short_aliases_or_ads() {
        let mut buf = file();
        let parent = 0x1234_0000_0000_0011;
        buf[18] = 3;
        name(&mut buf, parent, 1, "书𠀋.txt");
        name(&mut buf, parent, 2, "BOOK~1.TXT");
        name(&mut buf, parent, 0, "书𠀋.txt");
        name(&mut buf, parent + 1, 1, "书𠀋.txt");
        name(&mut buf, parent, 3, "A.TXT");
        resident(&mut buf, ATTRIBUTE_LIST, 32);
        resident(&mut buf, DATA, 19);
        let ads = attribute(&mut buf, DATA, 40);
        ads[9] = 1;
        ads[10] = 24;
        ads[16] = 8;
        ads[20] = 32;
        ads[24] = b'x';
        let fixed = finish(buf);
        let r = parse(42, &fixed).unwrap().unwrap();
        assert_eq!(r.id, 0x0007_0000_0000_002a);
        assert!(!r.incomplete);
        assert_eq!(r.names.len(), 3);
        assert_eq!(r.names[0].parent, parent);
        assert_eq!(r.names[1].parent, parent + 1);
        assert_eq!(
            r.names[0].utf16,
            &[
                0x66, 0x4e, 0x40, 0xd8, 0x0b, 0xdc, 46, 0, 116, 0, 120, 0, 116, 0
            ]
        );
        assert_eq!(r.names[2].utf16, b"A\0.\0T\0X\0T\0");
        assert_eq!((r.bytes, r.allocated), (19, 0));
    }

    #[test]
    fn extend_indexes_do_not_require_a_file_handle() {
        let mut buf = file();
        buf[22] = 13;
        name(&mut buf, (7 << 48) | 11, 3, "$Quota");
        assert!(parse(24, &finish(buf.clone())).unwrap().is_none());
        buf[18] = 2;
        assert!(parse(24, &finish(buf)).unwrap().unwrap().incomplete);
    }

    #[test]
    fn short_alias_does_not_hide_a_missing_name_in_an_extension() {
        let mut buf = file();
        buf[18] = 2;
        name(&mut buf, 5, 1, "long file.txt");
        name(&mut buf, 5, 2, "LONGFI~1.TXT");
        resident(&mut buf, DATA, 0);
        assert!(!parse(42, &finish(buf.clone())).unwrap().unwrap().incomplete);
        resident(&mut buf, ATTRIBUTE_LIST, 32);
        assert!(parse(42, &finish(buf)).unwrap().unwrap().incomplete);
    }

    #[test]
    fn sparse_and_compressed_data_use_physical_size() {
        for flags in [0u16, 1, 0x8000] {
            let mut buf = file();
            name(&mut buf, 5, 1, "file");
            let attr = attribute(&mut buf, DATA, 80);
            attr[8] = 1;
            attr[12..14].copy_from_slice(&flags.to_le_bytes());
            attr[32] = if flags == 0 { 64 } else { 72 };
            attr[40..48].copy_from_slice(&65536u64.to_le_bytes());
            attr[48..56].copy_from_slice(&48000u64.to_le_bytes());
            if flags != 0 {
                attr[64..72].copy_from_slice(&4096u64.to_le_bytes());
            }
            let fixed = finish(buf);
            let r = parse(22, &fixed).unwrap().unwrap();
            assert_eq!(r.bytes, 48000);
            assert_eq!(r.allocated, if flags == 0 { 65536 } else { 4096 });
        }
    }

    #[test]
    fn incomplete_records_retain_available_names_and_reparse_state() {
        let mut buf = file();
        name(&mut buf, 5, 1, "junction");
        assert!(parse(25, &finish(buf.clone())).unwrap().unwrap().incomplete);
        buf[22] = 3;
        resident(&mut buf, STANDARD_INFORMATION, 72)[32..36]
            .copy_from_slice(&FILE_ATTRIBUTE_REPARSE_POINT.to_le_bytes());
        resident(&mut buf, ATTRIBUTE_LIST, 32);
        let mut fixed = finish(buf);
        assert!(!parse(25, &fixed).unwrap().unwrap().incomplete);
        fixed[18] = 2; // The other link lives in an extension.
        let r = parse(25, &fixed).unwrap().unwrap();
        assert!(r.directory && r.link && r.incomplete);
        assert_eq!(r.names[0].parent, 5);
        drop(r);
        fixed[32] = 17;
        assert!(parse(25, &fixed).unwrap().is_none());
        fixed[32] = 0;
        fixed[22] = 0;
        assert!(parse(25, &fixed).unwrap().is_none());
    }

    #[test]
    fn rejects_overruns_and_invalid_stream_sizes() {
        let mut buf = file();
        name(&mut buf, 5, 1, "file");
        let start = buf.len();
        let attr = attribute(&mut buf, DATA, 72);
        attr[8] = 1;
        attr[32] = 64;
        attr[48] = 1; // Logical size exceeds virtual allocation.
        let mut fixed = finish(buf);
        assert!(parse(33, &fixed).is_err());
        fixed[start + 48] = 0;
        fixed[start + 12] = 1; // Mapping pairs overlap compressed size.
        assert!(parse(33, &fixed).is_err());
        fixed[start + 12] = 0;
        fixed[56 + 24 + 64] = 255; // Name runs past its resident value.
        assert!(parse(33, &fixed).is_err());
        fixed[56 + 24 + 64] = 4;
        fixed[start + 4..start + 8].fill(0xff);
        assert!(parse(33, &fixed).is_err());
    }
}
