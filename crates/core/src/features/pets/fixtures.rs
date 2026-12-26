use super::zip::crc32;

pub struct ZipFile<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
    pub method: u16,
    pub size: u32,
    pub crc: u32,
    pub unix_mode: u16,
}

impl<'a> ZipFile<'a> {
    #[must_use]
    pub fn stored(name: &'a str, data: &'a [u8]) -> Self {
        Self {
            name,
            data,
            method: 0,
            size: u32::try_from(data.len()).unwrap_or(u32::MAX),
            crc: crc32(data),
            unix_mode: 0o100_644,
        }
    }
}

fn len16(bytes: &[u8]) -> [u8; 2] {
    u16::try_from(bytes.len()).unwrap_or(u16::MAX).to_le_bytes()
}

pub(super) fn len32(bytes: &[u8]) -> [u8; 4] {
    u32::try_from(bytes.len()).unwrap_or(u32::MAX).to_le_bytes()
}

#[must_use]
pub fn zip(files: &[ZipFile<'_>]) -> Vec<u8> {
    let (mut body, mut central) = (Vec::new(), Vec::new());
    for file in files {
        let shared = [
            &[20, 0, 0, 0][..],
            &file.method.to_le_bytes(),
            &[0; 4],
            &file.crc.to_le_bytes(),
            &len32(file.data),
            &file.size.to_le_bytes(),
            &len16(file.name.as_bytes()),
            &[0; 2],
        ]
        .concat();
        let mode = file.unix_mode.to_le_bytes();
        let at = len32(&body);
        central.extend(
            [
                b"PK\x01\x02\x14\x03",
                &shared[..],
                &[0; 8],
                &mode,
                &at,
                file.name.as_bytes(),
            ]
            .concat(),
        );
        body.extend([b"PK\x03\x04", &shared[..], file.name.as_bytes(), file.data].concat());
    }
    let count = u16::try_from(files.len()).unwrap_or(u16::MAX).to_le_bytes();
    let end = [
        b"PK\x05\x06\0\0\0\0",
        &count[..],
        &count,
        &len32(&central),
        &len32(&body),
        &[0; 2],
    ]
    .concat();
    [body, central, end].concat()
}

fn chunk(kind: &[u8], data: &[u8]) -> Vec<u8> {
    let body = [kind, data].concat();
    let len = u32::try_from(data.len()).unwrap_or(u32::MAX).to_be_bytes();
    [&len[..], &body, &crc32(&body).to_be_bytes()].concat()
}

#[must_use]
pub fn png(width: u32, height: u32, extra: &[(&[u8], &[u8])]) -> Vec<u8> {
    let header = [&width.to_be_bytes()[..], &height.to_be_bytes(), &[8, 6, 0, 0, 0]].concat();
    let extras: Vec<u8> = extra.iter().flat_map(|(kind, data)| chunk(kind, data)).collect();
    [
        b"\x89PNG\r\n\x1a\n",
        &chunk(b"IHDR", &header)[..],
        &extras,
        &chunk(b"IDAT", b"pixels"),
        &chunk(b"IEND", b""),
    ]
    .concat()
}

#[must_use]
pub fn pet_zip(manifest: &str, picture_name: &str, picture: &[u8]) -> Vec<u8> {
    zip(&[
        ZipFile::stored("pet.json", manifest.as_bytes()),
        ZipFile::stored(picture_name, picture),
    ])
}
