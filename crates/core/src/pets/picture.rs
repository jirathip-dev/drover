use super::zip::{crc32, le16, size32};

const WIDTH: usize = 1536;
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Png,
    Webp,
}

impl Kind {
    pub(super) fn of_name(name: &str) -> Option<Self> {
        let (stem, ext) = name.rsplit_once('.')?;
        match ext.to_ascii_lowercase().as_str() {
            _ if stem.is_empty() => None,
            "png" => Some(Self::Png),
            "webp" => Some(Self::Webp),
            _ => None,
        }
    }

    pub(super) fn content_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Webp => "image/webp",
        }
    }

    pub(super) fn file_name(self) -> &'static str {
        match self {
            Self::Png => "spritesheet.png",
            Self::Webp => "spritesheet.webp",
        }
    }
}

pub(super) fn rows(bytes: &[u8], kind: Kind) -> Result<u32, String> {
    let (size, label) = match kind {
        Kind::Png => (png_size(bytes), "PNG"),
        Kind::Webp => (webp_size(bytes), "WebP"),
    };
    match size.ok_or_else(|| format!("the picture is not a still {label}"))? {
        (WIDTH, 1872) => Ok(9),
        (WIDTH, 2288) => Ok(11),
        (w, h) => Err(format!(
            "the picture is {w} x {h}, and must be 1536 x 1872 or 1536 x 2288"
        )),
    }
}

fn be32(bytes: &[u8]) -> Option<u32> {
    bytes.first_chunk::<4>().map(|raw| u32::from_be_bytes(*raw))
}

fn png_header(data: &[u8]) -> Option<(usize, usize)> {
    let (sizes, rest) = data.split_at_checked(8)?;
    let known = matches!(
        rest,
        [1 | 2 | 4 | 8 | 16, 0, 0, 0, 0 | 1] | [1 | 2 | 4 | 8, 3, 0, 0, 0 | 1] | [8 | 16, 2 | 4 | 6, 0, 0, 0 | 1]
    );
    let side = |at| usize::try_from(be32(sizes.get(at..)?)?).ok();
    known.then_some((side(0)?, side(4)?))
}

fn png_size(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut rest = bytes.strip_prefix(PNG)?;
    let mut size = None;
    let mut has_pixels = false;
    loop {
        let len = usize::try_from(be32(rest)?).ok()?;
        let (body, after) = rest.get(4..)?.split_at_checked(len.checked_add(4)?)?;
        let (kind, data) = body.split_first_chunk::<4>()?;
        if be32(after)? != crc32(body) {
            return None;
        }
        rest = after.get(4..)?;
        match (kind, size) {
            (b"IHDR", None) => size = Some(png_header(data)?),
            (_, None) | (b"IHDR" | b"acTL", _) => return None,
            (b"IDAT", _) => has_pixels = true,
            (b"IEND", _) => return size.filter(|_| has_pixels && data.is_empty() && rest.is_empty()),
            _ => {}
        }
    }
}

fn webp_size(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut rest = bytes.strip_prefix(b"RIFF")?;
    if size32(rest, 0)? != rest.len().checked_sub(4)? {
        return None;
    }
    rest = rest.get(4..)?.strip_prefix(b"WEBP")?;
    let (mut canvas, mut frame) = (None, None);
    let mut first = true;
    while !rest.is_empty() {
        let (kind, sized) = rest.split_first_chunk::<4>()?;
        let len = size32(sized, 0)?;
        let (data, after) = sized.get(4..)?.split_at_checked(len)?;
        match kind {
            b"VP8X" if first => canvas = Some(canvas_size(data)?),
            b"VP8 " if frame.is_none() && (first || canvas.is_some()) => frame = Some(lossy_size(data)?),
            b"VP8L" if frame.is_none() && (first || canvas.is_some()) => frame = Some(lossless_size(data)?),
            b"VP8X" | b"VP8 " | b"VP8L" | b"ANIM" | b"ANMF" => return None,
            _ if canvas.is_none() => return None,
            _ => {}
        }
        first = false;
        rest = after.get(len % 2..)?;
    }
    frame.filter(|size| canvas.is_none_or(|canvas| canvas == *size))
}

fn canvas_size(data: &[u8]) -> Option<(usize, usize)> {
    let [flags, _, _, _, a, b, c, d, e, f] = *data else {
        return None;
    };
    let side = |low, mid, high| usize::try_from(u32::from_le_bytes([low, mid, high, 0]) + 1).ok();
    (flags & 2 == 0).then_some((side(a, b, c)?, side(d, e, f)?))
}

fn lossy_size(data: &[u8]) -> Option<(usize, usize)> {
    let key_frame = data.first()? & 1 == 0 && data.get(3..6)? == b"\x9d\x01\x2a";
    key_frame.then_some((le16(data, 6)? & 0x3fff, le16(data, 8)? & 0x3fff))
}

fn lossless_size(data: &[u8]) -> Option<(usize, usize)> {
    let packed = size32(data.strip_prefix(b"\x2f")?, 0)?;
    (packed >> 29 == 0).then_some(((packed & 0x3fff) + 1, ((packed >> 14) & 0x3fff) + 1))
}
