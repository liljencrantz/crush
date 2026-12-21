use crate::CrushResult;
use crate::lang::errors::data_error;
use crate::util::hex::from_hex;
use std::convert::TryFrom;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

pub fn escape_without_quotes(s: &str) -> String {
    let mut res = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => res += "\\\\",
            '\"' => res += "\\\"",
            '\'' => res += "\\\'",
            '\n' => res += "\\n",
            '\r' => res += "\\r",
            '\t' => res += "\\t",
            '\0' => res += "\\0",
            '\x1b' => res += "\\e",
            _ => {
                if let Some(b) = pua_escape::raw_byte(c) {
                    res.push_str(&format!("\\y{:02x}", b));
                } else if c < '\x20' {
                    res.push_str(&format!("\\x{:02x}", u32::from(c)));
                } else {
                    res.push(c);
                }
            }
        }
    }
    res
}

/// `s` with only its raw bytes (reserved characters, see the `pua-escape` crate)
/// written as `\yXX` escapes: text to put into a line of crush source, e.g. a
/// completed file name, where a reserved character can't appear bare.
pub fn escape_raw_bytes(s: &str) -> std::borrow::Cow<'_, str> {
    if !pua_escape::has_raw_bytes(s) {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut res = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match pua_escape::raw_byte(c) {
            Some(b) => res.push_str(&format!("\\y{:02x}", b)),
            None => res.push(c),
        }
    }
    std::borrow::Cow::Owned(res)
}

pub fn escape(s: &str) -> String {
    let mut res = String::with_capacity(s.len()+2);
    res.push('\"');
    res += &escape_without_quotes(s);
    res.push('\"');
    res
}

#[derive(Eq, PartialEq)]
enum State {
    Normal,
    Backslash,
    Hex(String),
    RawByte(String),
    Unicode2(String),
    Unicode4(String),
}

/// Unescapes a *quoted* string, e.g. `"\n"` (with the surrounding quotes still in
/// `s`, which are stripped here before processing). See `unescape_raw` for the same
/// escape rules applied to text with no quotes to strip, e.g. an unquoted bareword.
pub fn unescape(s: &str) -> CrushResult<String> {
    unescape_raw(&s[1..s.len() - 1])
}

/// Unescapes the same backslash escapes `unescape` does (`\n`, `\xHH`, `\uHHHH`,
/// `\UHHHHHHHH`, `\` + any other character literally, ...), but over the whole of
/// `s` -- no surrounding quotes are assumed or stripped. Used for text that was
/// never quoted in the first place, e.g. an unquoted bareword/glob/file literal
/// that contains a `\ ` (escaped space) or similar.
pub fn unescape_raw(s: &str) -> CrushResult<String> {
    use State::*;

    let mut res = String::with_capacity(s.len());
    let mut state = Normal;
    for c in s.chars() {
        match state {
            Backslash => {
                state = Normal;
                match c {
                    'n' => res += "\n",
                    '0' => res += "\0",
                    'r' => res += "\r",
                    't' => res += "\t",
                    'e' => res += "\x1b",
                    'x' => state = Hex(String::with_capacity(2)),
                    'y' => state = RawByte(String::with_capacity(2)),
                    'u' => state = Unicode2(String::with_capacity(4)),
                    'U' => state = Unicode4(String::with_capacity(8)),
                    _ => res.push(c),
                }
            }

            Normal => {
                if c == '\\' {
                    state = Backslash;
                } else {
                    res.push(c);
                }
            }

            Hex(mut v) => {
                v.push(c);
                if v.len() < 2 {
                    state = Hex(v)
                } else {
                    let bytes = from_hex(&v)?;
                    if bytes[0] >= 0x80 {
                        return data_error(format!(
                            "`\\x{}` is not a character: `\\x` takes 00..7f. Write the character U+00{} as `\\u00{}`, or the raw byte {} as `\\y{}`",
                            v, v, v, v, v
                        ));
                    }
                    res.push(bytes[0] as char);
                    state = Normal
                }
            }

            RawByte(mut v) => {
                v.push(c);
                if v.len() < 2 {
                    state = RawByte(v)
                } else {
                    res.push(pua_escape::raw_char(raw_byte_escape(&v)?).unwrap());
                    state = Normal
                }
            }

            Unicode2(mut v) => {
                v.push(c);
                if v.len() < 4 {
                    state = Unicode2(v)
                } else {
                    let bytes = from_hex(&v)?;
                    let cc = char::try_from((bytes[0] as u32) << 8 | (bytes[1] as u32))?;
                    res.push(not_reserved(cc)?);
                    state = Normal
                }
            }

            Unicode4(mut v) => {
                v.push(c);
                if v.len() < 8 {
                    state = Unicode4(v)
                } else {
                    let bytes = from_hex(&v)?;
                    let cc = char::try_from(
                        (bytes[0] as u32) << 24
                            | (bytes[1] as u32) << 16
                            | (bytes[2] as u32) << 8
                            | (bytes[3] as u32) << 0,
                    )?;
                    res.push(not_reserved(cc)?);
                    state = Normal
                }
            }
        }
    }
    if state != Normal {
        return data_error("Premature end of string");
    }
    Ok(res)
}

/// `c`, unless it is one of the reserved characters that stand for raw bytes
/// (U+10FF80..U+10FFFF): those are written `\yHH`, never as a code point, so a
/// `\u`/`\U` escape can't produce a raw byte by accident.
fn not_reserved(c: char) -> CrushResult<char> {
    match pua_escape::raw_byte(c) {
        Some(b) => data_error(format!(
            "U+{:X} is reserved for the raw byte {:02x}: write the raw byte as `\\y{:02x}`",
            c as u32, b, b
        )),
        None => Ok(c),
    }
}

/// The byte a `\yHH` escape's two hex digits `hex` name: a raw byte, 80..ff. Bytes
/// below 0x80 are ordinary characters, so `\y00`..`\y7f` is an error.
pub fn raw_byte_escape(hex: &str) -> CrushResult<u8> {
    if hex.chars().count() != 2 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return data_error(format!(
            "`\\y{}` is not a raw byte: `\\y` takes exactly two hex digits, 80..ff",
            hex
        ));
    }
    let b = from_hex(hex)?[0];
    if b < 0x80 {
        return data_error(format!(
            "`\\y{}` is not a raw byte: `\\y` takes 80..ff, since bytes 00..7f are ordinary characters. Write it as `\\x{}`",
            hex, hex
        ));
    }
    Ok(b)
}

/// Unescapes a *quoted* file literal, e.g. `'\n'` (with the surrounding quotes
/// still in `s`, stripped here before processing). See `unescape_file_raw` for the
/// same escape rules applied to text with no quotes to strip.
pub fn unescape_file(s: &str) -> CrushResult<PathBuf> {
    unescape_file_raw(&s[1..s.len() - 1])
}

/// Unescapes the same backslash escapes `unescape_file` does, but over the whole
/// of `s` -- no surrounding quotes are assumed or stripped. Used for an unquoted
/// file literal that contains a `\ ` (escaped space) or similar. Unlike
/// `unescape_raw`, the result doesn't have to be valid UTF-8 (a file path doesn't
/// either), so `\x`/`\u`/`\U` write raw bytes instead of going through `char`.
pub fn unescape_file_raw(s: &str) -> CrushResult<PathBuf> {
    use State::*;
    let mut res = Vec::with_capacity(s.len());
    let mut state = Normal;

    for c in s.chars() {
        match state {
            Backslash => {
                state = Normal;
                match c {
                    'n' => res.push('\n' as u8),
                    'r' => res.push('\r' as u8),
                    't' => res.push('\t' as u8),
                    'e' => res.push('\x1b' as u8),
                    'x' => state = Hex(String::with_capacity(2)),
                    'y' => state = RawByte(String::with_capacity(2)),
                    'u' => state = Unicode2(String::with_capacity(4)),
                    'U' => state = Unicode4(String::with_capacity(8)),
                    _ => res.extend_from_slice(&pua_escape::encode(c.encode_utf8(&mut [0; 4]))),
                }
            }

            Normal => {
                if c == '\\' {
                    state = Backslash;
                } else if let Some(b) = pua_escape::raw_byte(c) {
                    res.push(b);
                } else {
                    let mut b = [0; 4];
                    let len = c.encode_utf8(&mut b).len();
                    res.extend_from_slice(&b[0..len]);
                }
            }

            Hex(mut v) => {
                v.push(c);
                if v.len() < 2 {
                    state = Hex(v)
                } else {
                    let bytes = from_hex(&v)?;
                    res.extend_from_slice(&bytes);
                    state = Normal
                }
            }

            RawByte(mut v) => {
                v.push(c);
                if v.len() < 2 {
                    state = RawByte(v)
                } else {
                    res.push(raw_byte_escape(&v)?);
                    state = Normal
                }
            }

            Unicode2(mut v) => {
                v.push(c);
                if v.len() < 4 {
                    state = Unicode2(v)
                } else {
                    let bytes = from_hex(&v)?;
                    res.extend_from_slice(&bytes);
                    state = Normal
                }
            }

            Unicode4(mut v) => {
                v.push(c);
                if v.len() < 8 {
                    state = Unicode4(v)
                } else {
                    let bytes = from_hex(&v)?;
                    res.extend_from_slice(&bytes);
                    state = Normal
                }
            }
        }
    }
    if state != Normal {
        return data_error("Premature end of string");
    }
    Ok(OsString::from_vec(res).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_check() {
        assert_eq!(escape_without_quotes(""), "");
        assert_eq!(escape_without_quotes("a"), "a");
        assert_eq!(escape_without_quotes(r#"""#), r#"\""#);
        assert_eq!(escape_without_quotes("'"), r#"\'"#);
        assert_eq!(escape_without_quotes("\\"), r#"\\"#);
        assert_eq!(escape_without_quotes("\r"), r#"\r"#);
        assert_eq!(escape_without_quotes("\x07"), r#"\x07"#);
        assert_eq!(escape_without_quotes("\x19"), r#"\x19"#);
    }

    #[test]
    fn unescape_check() {
        assert_eq!(unescape(r#""""#).unwrap(), "");
        assert_eq!(unescape(r#""\n\r\t\e""#).unwrap(), "\n\r\t\x1b");
        assert_eq!(unescape(r#""\x01""#).unwrap(), "\x01");
        assert_eq!(unescape(r#""\x0A""#).unwrap(), "\x0a");
        assert_eq!(unescape(r#""\x0a""#).unwrap(), "\x0a");
        assert_eq!(unescape(r#""\x0g""#).is_err(), true);
        assert_eq!(unescape(r#""\x0""#).is_err(), true);
        assert_eq!(unescape(r#""\u72D0""#).unwrap(), "狐");
        assert_eq!(unescape(r#""\U0001F98A""#).unwrap(), "🦊");
        assert!(unescape(r#""\xff""#).is_err());
    }

    #[test]
    fn raw_byte_escapes() {
        assert_eq!(unescape(r#""a\yffb""#).unwrap(), "a\u{10FFFF}b");
        assert_eq!(unescape(r#""\y80\yAB""#).unwrap(), "\u{10FF80}\u{10FFAB}");
        assert_eq!(unescape(r#""\y80""#).unwrap().chars().count(), 1);
        assert!(unescape(r#""\y7f""#).is_err());
        assert!(unescape(r#""\y00""#).is_err());
        assert!(unescape(r#""\yg0""#).is_err());
        assert!(unescape(r#""\yf""#).is_err());
        assert!(unescape(r#""\yzz""#).unwrap_err().message().contains("exactly two hex digits"));
        assert!(unescape(r#""\U0010FFFF""#).unwrap_err().message().contains("\\yff"));
        assert!(unescape(r#""\U0010FF80""#).is_err());
        assert_eq!(unescape(r#""\U0010FF7F""#).unwrap(), "\u{10FF7F}");
        assert_eq!(unescape(r#""\\yff""#).unwrap(), "\\yff");
        assert_eq!(unescape_raw(r"a\yff*").unwrap(), "a\u{10FFFF}*");
        assert_eq!(escape("a\u{10FFFF}\u{10FF80}"), r#""a\yff\y80""#);
        let s = "x\u{10FFC3}\n";
        assert_eq!(unescape(&escape(s)).unwrap(), s);
    }

    #[test]
    fn raw_byte_escapes_in_files() {
        use std::os::unix::ffi::OsStrExt;
        let p = unescape_file_raw(r"a\yffb").unwrap();
        assert_eq!(p.as_os_str().as_bytes(), b"a\xffb");
        let p = unescape_file_raw("a\u{10FFFE}").unwrap();
        assert_eq!(p.as_os_str().as_bytes(), b"a\xfe");
        assert!(unescape_file_raw(r"\y41").is_err());
    }
}
