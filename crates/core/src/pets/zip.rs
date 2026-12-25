use super::inflate::inflate;
use std::sync::LazyLock;

const END: &[u8] = b"PK\x05\x06";
const CENTRAL: &[u8] = b"PK\x01\x02";
const LOCAL: &[u8] = b"PK\x03\x04";
const END_BYTES: usize = 22;
const CENTRAL_BYTES: usize = 46;
const LOCAL_BYTES: usize = 30;
const MAX_COMMENT: usize = 65_535;
const DAMAGED: &str = "the file is not a readable zip";

#[derive(Debug)]
pub(super) struct Entry<'a> {
    pub(super) name: &'a str,
    pub(super) size: usize,
    method: usize,
    crc: u32,
    packed: usize,
    local: usize,
}

pub(super) fn le16(bytes: &[u8], at: usize) -> Option<usize> {
    let raw = bytes.get(at..)?.first_chunk::<2>()?;
    Some(usize::from(u16::from_le_bytes(*raw)))
}

pub(super) fn le32(bytes: &[u8], at: usize) -> Option<u32> {
    bytes.get(at..)?.first_chunk::<4>().map(|raw| u32::from_le_bytes(*raw))
}

pub(super) fn size32(bytes: &[u8], at: usize) -> Option<usize> {
    usize::try_from(le32(bytes, at)?).ok()
}

static CRC_OF_BYTE: LazyLock<Vec<u32>> = LazyLock::new(|| {
    (0..=u32::from(u8::MAX))
        .map(|byte| (0..8).fold(byte, |c, _| (c >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(c & 1))))
        .collect()
});

pub(super) fn crc32(bytes: &[u8]) -> u32 {
    let table = CRC_OF_BYTE.as_slice();
    !bytes.iter().fold(u32::MAX, |crc, byte| {
        let [low, ..] = crc.to_le_bytes();
        (crc >> 8) ^ table.get(usize::from(low ^ byte)).copied().unwrap_or_default()
    })
}

fn end_record(zip: &[u8]) -> Option<usize> {
    let last = zip.len().checked_sub(END_BYTES)?;
    (last.saturating_sub(MAX_COMMENT)..=last).rev().find(|&at| {
        let ends = le16(zip, at + 20).is_some_and(|comment| at + END_BYTES + comment == zip.len());
        ends && zip.get(at..).is_some_and(|rest| rest.starts_with(END))
    })
}

fn central_entry(zip: &[u8], at: usize) -> Option<(Entry<'_>, bool, usize)> {
    let head = zip.get(at..at.checked_add(CENTRAL_BYTES)?)?;
    if !head.starts_with(CENTRAL) {
        return None;
    }
    let name_end = at + CENTRAL_BYTES + le16(head, 28)?;
    let entry = Entry {
        name: std::str::from_utf8(zip.get(at + CENTRAL_BYTES..name_end)?).ok()?,
        size: size32(head, 24)?,
        method: le16(head, 10)?,
        crc: le32(head, 16)?,
        packed: size32(head, 20)?,
        local: size32(head, 42)?,
    };
    let encrypted = le16(head, 8)? & 1 != 0;
    let unix_type = le16(head, 40)? & 0o170_000;
    let plain = !encrypted && matches!(unix_type, 0 | 0o100_000);
    Some((entry, plain, name_end + le16(head, 30)? + le16(head, 32)?))
}

pub(super) fn entries(zip: &[u8], expected: usize) -> Result<Vec<Entry<'_>>, String> {
    let end = end_record(zip).ok_or(DAMAGED)?;
    let count = le16(zip, end + 10).ok_or(DAMAGED)?;
    if count != expected || le16(zip, end + 8) != Some(count) {
        return Err(format!("the zip must hold exactly {expected} files, and holds {count}"));
    }
    let mut at = size32(zip, end + 16).ok_or(DAMAGED)?;
    let mut found = Vec::with_capacity(count);
    for _ in 0..count {
        let (entry, plain, next) = central_entry(zip, at).ok_or(DAMAGED)?;
        if !plain {
            return Err("the zip holds a link, a folder or an encrypted file".into());
        }
        found.push(entry);
        at = next;
    }
    if at != end {
        return Err(DAMAGED.into());
    }
    Ok(found)
}

fn packed_bytes<'a>(zip: &'a [u8], entry: &Entry<'_>) -> Option<&'a [u8]> {
    let head = zip.get(entry.local..entry.local.checked_add(LOCAL_BYTES)?)?;
    let name_at = entry.local + LOCAL_BYTES;
    let name_end = name_at + le16(head, 26)?;
    let same_file = head.starts_with(LOCAL)
        && le16(head, 8)? == entry.method
        && zip.get(name_at..name_end)? == entry.name.as_bytes();
    let data = name_end + le16(head, 28)?;
    zip.get(data..data.checked_add(entry.packed)?).filter(|_| same_file)
}

pub(super) fn unpack(zip: &[u8], entry: &Entry<'_>, max: usize) -> Result<Vec<u8>, String> {
    if entry.size > max {
        return Err(format!("`{}` is larger than {max} bytes unpacked", entry.name));
    }
    let packed = packed_bytes(zip, entry).ok_or(DAMAGED)?;
    let bytes = match entry.method {
        0 => Some(packed.to_vec()),
        8 => inflate(packed, entry.size),
        _ => None,
    };
    bytes
        .filter(|b| b.len() == entry.size && crc32(b) == entry.crc)
        .ok_or_else(|| format!("`{}` does not unpack to its declared size and checksum", entry.name))
}
