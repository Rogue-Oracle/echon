//! Keeps bulky text small inside Echon's database: lyrics and artist bios are stored compressed
//! (zlib, about 3 times smaller for lyrics) and unpacked when they are shown.
//!
//! A packed value starts with two marker bytes: `Z1` + zlib data, or `Z0` + the plain bytes
//! (used when compressing would not make it smaller).

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use std::io::{Read, Write};

/// Largest text `unpack` will produce (protects against a damaged database).
const MAX_UNPACKED: u64 = 16 * 1024 * 1024;

pub fn pack(data: &[u8]) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
    if enc.write_all(data).is_ok() {
        if let Ok(z) = enc.finish() {
            if z.len() < data.len() {
                let mut out = Vec::with_capacity(z.len() + 2);
                out.extend_from_slice(b"Z1");
                out.extend_from_slice(&z);
                return out;
            }
        }
    }
    let mut out = Vec::with_capacity(data.len() + 2);
    out.extend_from_slice(b"Z0");
    out.extend_from_slice(data);
    out
}

/// The original bytes of a value made by `pack`; `None` when it is not one.
pub fn unpack(blob: &[u8]) -> Option<Vec<u8>> {
    if blob.starts_with(b"Z0") {
        return Some(blob[2..].to_vec());
    }
    if blob.starts_with(b"Z1") {
        let mut out = Vec::new();
        ZlibDecoder::new(&blob[2..]).take(MAX_UNPACKED).read_to_end(&mut out).ok()?;
        return Some(out);
    }
    None
}

pub fn pack_str(s: &str) -> Vec<u8> {
    pack(s.as_bytes())
}

pub fn unpack_str(blob: &[u8]) -> Option<String> {
    unpack(blob).map(|b| String::from_utf8_lossy(&b).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_shrinks_repetitive_text() {
        let lyrics = "[00:12.00] la la la la la\n".repeat(80);
        let p = pack_str(&lyrics);
        assert!(p.len() * 3 < lyrics.len(), "{} vs {}", p.len(), lyrics.len());
        assert_eq!(unpack_str(&p).unwrap(), lyrics);
    }

    #[test]
    fn tiny_and_unusual_values_survive() {
        for s in ["", "a", "Z1 looks like a marker", "Z0", "héllo wörld ♪"] {
            assert_eq!(unpack_str(&pack_str(s)).unwrap(), s);
        }
        assert!(unpack(b"plain text, never packed").is_none());
        assert!(unpack(b"Z1 not really zlib").is_none());
    }
}
