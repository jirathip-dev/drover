//! Lenient base64 decoding shared by HAR body scrubbing and drover's Web Push keys.

use anyhow::{bail, Result};

/// Decodes base64url or standard base64, padded or not.
pub fn b64url_decode(s: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for c in s.trim().trim_end_matches('=').bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => bail!("invalid base64 character {:?}", char::from(c)),
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((acc >> bits) & 0xff).unwrap_or(0));
        }
    }
    if bits >= 6 {
        bail!("truncated base64");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::b64url_decode;
    use anyhow::Result;

    #[test]
    fn decodes_url_safe_and_standard_alphabets_padded_or_not() -> Result<()> {
        assert_eq!(b64url_decode("aGk")?, b"hi");
        assert_eq!(b64url_decode("aGk=")?, b"hi");
        assert_eq!(b64url_decode("-_8")?, b64url_decode("+/8")?);
        assert!(b64url_decode("a").is_err(), "a lone sextet is truncated");
        assert!(b64url_decode("a*").is_err());
        Ok(())
    }
}
