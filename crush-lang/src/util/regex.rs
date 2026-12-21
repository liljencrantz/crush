use crate::lang::errors::{CrushError, CrushResult};
use crate::lang::value::Value;
use regex::Regex;
use std::sync::Arc;
use std::fs::read_dir;
use std::path::{Path, PathBuf};

pub trait RegexFileMatcher {
    fn match_files(&self, cwd: &Path, out: &mut Vec<PathBuf>) -> CrushResult<()>;
}

impl RegexFileMatcher for Regex {
    fn match_files(&self, p: &Path, out: &mut Vec<PathBuf>) -> CrushResult<()> {
        for entry in read_dir(p).map_err(CrushError::from)? {
            let entry = entry.map_err(CrushError::from)?;
            // A name that isn't valid UTF-8 is matched with its raw bytes as reserved
            // characters (see the `pua-escape` crate), so `\yXX` can match them.
            let name = entry.file_name();
            if self.is_match(&pua_escape::from_os_str(&name)) {
                out.push(p.join(name));
            }
        }
        Ok(())
    }
}

/// Compiles a crush regex: the `regex` crate's syntax plus `\yXX`, a raw byte
/// (80..ff), which matches the reserved character that stands for that byte in a
/// string (see the `pua-escape` crate). `\yXX` works anywhere, character classes
/// included (`[\y80-\yff]`). An escaped backslash stays one (`\\y` is a backslash
/// followed by `y`), and `\xXX` keeps meaning the Unicode character. Any other `\y`
/// (not followed by two hex digits 80..ff) is left to the regex crate, which rejects
/// it, except inside an `(?x)` comment, where it is just comment text.
pub fn new_regex(pattern: &str) -> CrushResult<Regex> {
    Ok(Regex::new(&translate_raw_bytes(pattern))?)
}

/// A regex value for `pattern`. The pattern is stored with its raw bytes (reserved
/// characters) written as `\yXX` escapes, so that a regex built from a string holding
/// a raw byte and one written as a literal with `\yXX` are equal, and `repr` (which
/// writes the stored pattern) pastes back as an equal regex.
pub fn regex_value(pattern: &str) -> CrushResult<Value> {
    let compiled = new_regex(pattern)?;
    Ok(Value::Regex(Arc::from((
        crate::util::escape::escape_raw_bytes(pattern).into_owned(),
        compiled,
    ))))
}

/// The raw byte a well-formed `\yXX` escape names: `XX` two hex digits, 80..ff.
fn well_formed_raw_byte(hex: &[char]) -> Option<u8> {
    match hex {
        [a, b] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit() => {
            let byte = u8::from_str_radix(&format!("{}{}", a, b), 16).ok()?;
            (byte >= 0x80).then_some(byte)
        }
        _ => None,
    }
}

/// `pattern` with every well-formed `\yXX` escape replaced by `\x{...}` of its
/// reserved character, which the regex crate understands, inside a character class or
/// out. Every other escape, a malformed `\y` included, is passed on unchanged.
pub fn translate_raw_bytes(pattern: &str) -> String {
    if !pattern.contains("\\y") {
        return pattern.to_string();
    }
    let chars: Vec<char> = pattern.chars().collect();
    let mut res = String::with_capacity(pattern.len() + 16);
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '\\' {
            res.push(chars[i]);
            i += 1;
            continue;
        }
        if chars.get(i + 1) == Some(&'y') {
            if let Some(b) = chars.get(i + 2..i + 4).and_then(well_formed_raw_byte) {
                let c = pua_escape::raw_char(b).unwrap();
                res.push_str(&format!("\\x{{{:X}}}", c as u32));
                i += 4;
                continue;
            }
        }
        // Any other escape, kept as the pair it is, so `\\y` stays a backslash
        // followed by `y`.
        res.push('\\');
        if let Some(next) = chars.get(i + 1) {
            res.push(*next);
        }
        i += 2;
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_byte_escapes() {
        let re = new_regex(r"^a\yffb$").unwrap();
        assert!(re.is_match("a\u{10FFFF}b"));
        assert!(!re.is_match("a\u{ff}b"));
        let re = new_regex(r"^[\y80-\yff]+$").unwrap();
        assert!(re.is_match("\u{10FF80}\u{10FFC3}"));
        assert!(!re.is_match("a"));
        // An escaped backslash followed by `y` is not an escape.
        let re = new_regex(r"^\\y80$").unwrap();
        assert!(re.is_match("\\y80"));
        // `\x` keeps meaning the Unicode character.
        let re = new_regex(r"^\xff$").unwrap();
        assert!(re.is_match("\u{ff}"));
        // A malformed `\y` is left to the regex crate: an error in a normal position,
        // just text inside an `(?x)` comment.
        assert!(new_regex(r"\y41").is_err());
        assert!(new_regex(r"\y8").is_err());
        assert!(new_regex(r"\yzz").is_err());
        assert_eq!(translate_raw_bytes(r"\y41"), r"\y41");
        assert!(new_regex("(?x) a # see \\y here\n").is_ok());
        assert!(new_regex("(?x) a # see \\yff here\n").is_ok());
        // A string already holding a reserved character just works.
        let re = new_regex("^\u{10FF90}$").unwrap();
        assert!(re.is_match("\u{10FF90}"));
    }

    #[test]
    fn regex_values_store_raw_bytes_escaped() {
        let from_string = regex_value("a\u{10FFFF}").unwrap();
        let from_literal = regex_value(r"a\yff").unwrap();
        assert!(from_string == from_literal);
        match from_string {
            Value::Regex(r) => assert_eq!(r.0, r"a\yff"),
            _ => panic!(),
        }
    }
}
