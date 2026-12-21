//! Lossless conversion between arbitrary bytes and Rust `String`s, for crush.
//!
//! A shell meets bytes that aren't UTF-8 all the time: file names, environment
//! variables, command line arguments and the output of external commands are all just
//! bytes to the OS. Crush's strings are Rust strings, so they hold Unicode text only.
//! This crate bridges the two the way Python's PEP 383 `surrogateescape` does, except
//! that it uses private-use code points instead of lone surrogates (which a Rust `char`
//! can't hold):
//!
//! - **Reserved characters.** The 128 code points U+10FF80..=U+10FFFF, the last 128 of
//!   Supplementary Private Use Area-B, stand for the bytes 0x80..=0xFF: byte `b` is
//!   U+10FF00 + `b`. (Bytes below 0x80 are always valid UTF-8 on their own, so they
//!   never need one.) The block includes the two noncharacters U+10FFFE and U+10FFFF;
//!   those are still valid `char`s and valid UTF-8, so everything that carries UTF-8
//!   (protobuf `string` fields, the `regex` crate, JSON) accepts them, and using the
//!   block that ends Unicode keeps the mapping a plain addition.
//! - **[`decode`]** (bytes to string): every valid UTF-8 sequence becomes its
//!   character, except a sequence that encodes a reserved character: each of its bytes
//!   becomes its reserved character instead. Every byte that isn't part of a valid
//!   sequence becomes its reserved character.
//! - **[`encode`]** (string to bytes): a reserved character becomes its single byte;
//!   any other character becomes its UTF-8.
//!
//! So `encode(decode(b)) == b` for *every* byte sequence `b`. The other direction holds
//! for every string without reserved characters, and for every string `decode`
//! produced; a string built by hand can differ: `"\u{10FFC3}\u{10FFA9}"` encodes to the
//! bytes `C3 A9`, which decode to `"é"`.
//!
//! A raw byte is one `char`, so a string's length, indexing and slicing count it as one
//! character.

use std::borrow::Cow;

/// The reserved character for byte 0x80; byte `b` (0x80..=0xFF) is `RESERVED_BASE + b`.
pub const RESERVED_BASE: u32 = 0x10FF00;
/// The first reserved character, for byte 0x80.
pub const FIRST_RESERVED: char = '\u{10FF80}';
/// The last reserved character, for byte 0xFF.
pub const LAST_RESERVED: char = '\u{10FFFF}';

/// Whether `c` is a reserved character, one that stands for a raw byte.
#[inline]
pub fn is_raw_byte(c: char) -> bool {
    c >= FIRST_RESERVED
}

/// The raw byte the reserved character `c` stands for, or `None` if `c` is an
/// ordinary character.
#[inline]
pub fn raw_byte(c: char) -> Option<u8> {
    if is_raw_byte(c) {
        Some((c as u32 - RESERVED_BASE) as u8)
    } else {
        None
    }
}

/// The reserved character for byte `b`, or `None` if `b` is below 0x80 (an ASCII
/// byte, which is always a character of its own and needs no reserved one).
#[inline]
pub fn raw_char(b: u8) -> Option<char> {
    if b >= 0x80 {
        char::from_u32(RESERVED_BASE + b as u32)
    } else {
        None
    }
}

/// The character byte `b` decodes to on its own: itself if it is ASCII, otherwise its
/// reserved character.
#[inline]
fn byte_to_char(b: u8) -> char {
    raw_char(b).unwrap_or(b as char)
}

/// Whether `s` holds any reserved character.
pub fn has_raw_bytes(s: &str) -> bool {
    // Every reserved character's UTF-8 starts with 0xF4, so a string without that
    // byte can't hold one; that makes the common case one fast byte scan.
    s.as_bytes().contains(&0xF4) && s.chars().any(is_raw_byte)
}

/// Appends valid UTF-8 text to `out`, splitting any reserved character it holds into
/// one reserved character per byte of its encoding.
fn push_valid(out: &mut String, s: &str) {
    if !has_raw_bytes(s) {
        out.push_str(s);
        return;
    }
    for c in s.chars() {
        if is_raw_byte(c) {
            let mut buf = [0u8; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                out.push(byte_to_char(b));
            }
        } else {
            out.push(c);
        }
    }
}

fn decode_slow(mut bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() + bytes.len() / 2);
    loop {
        match std::str::from_utf8(bytes) {
            Ok(s) => {
                push_valid(&mut out, s);
                return out;
            }
            Err(e) => {
                let (valid, rest) = bytes.split_at(e.valid_up_to());
                // Checked again rather than `from_utf8_unchecked`: `valid_up_to`
                // promises this prefix is valid, so this can't fail.
                push_valid(&mut out, std::str::from_utf8(valid).unwrap_or_default());
                let bad = e.error_len().unwrap_or(rest.len()).max(1).min(rest.len());
                for b in &rest[..bad] {
                    out.push(byte_to_char(*b));
                }
                bytes = &rest[bad..];
            }
        }
    }
}

/// Bytes to a string, losslessly: see the crate documentation. Borrows when `bytes`
/// is valid UTF-8 without reserved characters.
pub fn decode(bytes: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(s) if !has_raw_bytes(s) => Cow::Borrowed(s),
        _ => Cow::Owned(decode_slow(bytes)),
    }
}

/// Like [`decode`], but takes ownership, so valid UTF-8 needs no copy.
pub fn decode_vec(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(s) if !has_raw_bytes(&s) => s,
        Ok(s) => decode_slow(s.as_bytes()),
        Err(e) => decode_slow(e.as_bytes()),
    }
}

/// A string to bytes: each reserved character becomes its byte, every other character
/// its UTF-8. Borrows when `s` holds no reserved character.
pub fn encode(s: &str) -> Cow<'_, [u8]> {
    if !has_raw_bytes(s) {
        return Cow::Borrowed(s.as_bytes());
    }
    let mut out = Vec::with_capacity(s.len());
    let mut buf = [0u8; 4];
    for c in s.chars() {
        match raw_byte(c) {
            Some(b) => out.push(b),
            None => out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes()),
        }
    }
    Cow::Owned(out)
}

/// Like [`encode`], but always returns an owned vector.
pub fn encode_vec(s: &str) -> Vec<u8> {
    encode(s).into_owned()
}

#[cfg(unix)]
mod os {
    use super::{decode, decode_vec, encode, encode_vec};
    use std::borrow::Cow;
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};

    /// An OS string (a file name, an argument, an environment variable) as a string.
    pub fn from_os_str(s: &OsStr) -> Cow<'_, str> {
        decode(s.as_bytes())
    }

    /// Like [`from_os_str`], but takes ownership.
    pub fn from_os_string(s: OsString) -> String {
        decode_vec(s.into_vec())
    }

    /// A path as a string.
    pub fn from_path(p: &Path) -> Cow<'_, str> {
        from_os_str(p.as_os_str())
    }

    /// Like [`from_path`], but takes ownership.
    pub fn from_path_buf(p: PathBuf) -> String {
        from_os_string(p.into_os_string())
    }

    /// A string as an OS string, its reserved characters back to their raw bytes.
    pub fn to_os_string(s: &str) -> OsString {
        OsString::from_vec(encode_vec(s))
    }

    /// A string as an OS string, borrowed when it holds no reserved character.
    pub fn to_os_str(s: &str) -> Cow<'_, OsStr> {
        match encode(s) {
            Cow::Borrowed(b) => Cow::Borrowed(OsStr::from_bytes(b)),
            Cow::Owned(v) => Cow::Owned(OsString::from_vec(v)),
        }
    }

    /// A string as a path, its reserved characters back to their raw bytes.
    pub fn to_path_buf(s: &str) -> PathBuf {
        PathBuf::from(to_os_string(s))
    }
}

#[cfg(unix)]
pub use os::*;

#[cfg(test)]
mod tests {
    use super::*;

    /// A small deterministic xorshift generator, so the property tests need no
    /// dependency and fail reproducibly.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn round_trips(bytes: &[u8]) {
        let s = decode(bytes);
        assert_eq!(&*encode(&s), bytes, "round trip of {:x?} via {:?}", bytes, s);
        // decode is idempotent through encode: decoding the bytes of a decoded string
        // gives the same string.
        assert_eq!(decode(&encode(&s)), s);
        assert_eq!(decode_vec(bytes.to_vec()), s);
    }

    #[test]
    fn reserved_block() {
        assert_eq!(raw_char(0x80), Some(FIRST_RESERVED));
        assert_eq!(raw_char(0xFF), Some(LAST_RESERVED));
        assert_eq!(raw_char(0x7F), None);
        assert_eq!(raw_byte('\u{10FFAB}'), Some(0xAB));
        assert_eq!(raw_byte('\u{10FF7F}'), None);
        assert_eq!(raw_byte('a'), None);
        for b in 0x80..=0xFFu8 {
            assert_eq!(raw_byte(raw_char(b).unwrap()), Some(b));
        }
    }

    #[test]
    fn valid_utf8_is_unchanged() {
        assert!(matches!(decode(b"hello"), Cow::Borrowed("hello")));
        assert_eq!(decode("räksmörgås 🦊".as_bytes()), "räksmörgås 🦊");
        assert!(matches!(encode("räksmörgås"), Cow::Borrowed(_)));
    }

    #[test]
    fn invalid_bytes_become_reserved_chars() {
        assert_eq!(decode(b"a\xffb"), "a\u{10FFFF}b");
        assert_eq!(decode(b"a\xffb").chars().count(), 3);
        // A truncated sequence at the end.
        assert_eq!(decode(b"x\xc3"), "x\u{10FFC3}");
        // A lone continuation byte.
        assert_eq!(decode(b"\x80"), "\u{10FF80}");
        // An overlong encoding of '/' is not a '/'.
        assert_eq!(decode(b"\xc0\xaf"), "\u{10FFC0}\u{10FFAF}");
        // An encoded surrogate.
        assert_eq!(decode(b"\xed\xa0\x80"), "\u{10FFED}\u{10FFA0}\u{10FF80}");
        assert_eq!(encode("a\u{10FFFF}b").as_ref(), b"a\xffb");
    }

    #[test]
    fn encoded_reserved_chars_decode_bytewise() {
        let reserved = "\u{10FF80}".as_bytes().to_vec();
        assert_eq!(reserved, vec![0xF4, 0x8F, 0xBE, 0x80]);
        assert_eq!(
            decode(&reserved),
            "\u{10FFF4}\u{10FF8F}\u{10FFBE}\u{10FF80}"
        );
        round_trips(&reserved);
        // The character just below the block is an ordinary character.
        assert_eq!(decode("\u{10FF7F}".as_bytes()), "\u{10FF7F}");
    }

    #[test]
    fn has_raw_bytes_check() {
        assert!(!has_raw_bytes("abc"));
        assert!(!has_raw_bytes("\u{10FF7F}"));
        assert!(has_raw_bytes("a\u{10FF80}"));
    }

    #[test]
    fn hand_built_strings_encode_bytewise() {
        // Two raw bytes that happen to form valid UTF-8 encode to that UTF-8.
        assert_eq!(encode("\u{10FFC3}\u{10FFA9}").as_ref(), "é".as_bytes());
    }

    #[test]
    fn all_short_inputs_round_trip() {
        // Every one- and two-byte input, and every three-byte input over an
        // interesting alphabet.
        for a in 0..=255u8 {
            round_trips(&[a]);
            for b in 0..=255u8 {
                round_trips(&[a, b]);
            }
        }
        let alphabet = [
            0x00, 0x2F, 0x41, 0x7F, 0x80, 0x8F, 0xA9, 0xBE, 0xBF, 0xC0, 0xC3, 0xE2, 0xED,
            0xEF, 0xF0, 0xF4, 0xF5, 0xFF,
        ];
        for a in alphabet {
            for b in alphabet {
                for c in alphabet {
                    for d in alphabet {
                        round_trips(&[a, b, c, d]);
                    }
                }
            }
        }
    }

    #[test]
    fn random_inputs_round_trip() {
        let mut rng = Rng(0x9E3779B97F4A7C15);
        for _ in 0..20_000 {
            let len = (rng.next() % 40) as usize;
            let mut v: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            // Mix in valid multi-byte text and encoded reserved characters, so those
            // paths get exercised, not just random garbage.
            if rng.next() % 2 == 0 {
                let pos = (rng.next() as usize) % (v.len() + 1);
                let insert = match rng.next() % 3 {
                    0 => "é🦊".as_bytes(),
                    1 => "\u{10FFFF}".as_bytes(),
                    _ => "\u{10FF7F}x".as_bytes(),
                };
                v.splice(pos..pos, insert.iter().copied());
            }
            round_trips(&v);
        }
    }

    #[test]
    fn decoded_strings_are_fixed_points() {
        // A string decode produced encodes and decodes back to itself.
        let mut rng = Rng(12345);
        for _ in 0..5_000 {
            let len = (rng.next() % 20) as usize;
            let v: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            let s = decode(&v).into_owned();
            assert_eq!(decode(&encode(&s)), s);
        }
    }

    #[cfg(unix)]
    #[test]
    fn os_helpers() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let os = OsStr::from_bytes(b"dir/\xffname");
        let s = from_os_str(os);
        assert_eq!(s, "dir/\u{10FFFF}name");
        assert_eq!(to_os_string(&s), os);
        assert_eq!(to_os_str(&s), os);
        let p = to_path_buf(&s);
        assert_eq!(p.as_os_str().as_bytes(), b"dir/\xffname");
        assert_eq!(from_path(&p), s);
        assert_eq!(from_path_buf(p.clone()), s);
        assert_eq!(from_os_string(p.into_os_string()), s);
    }
}
