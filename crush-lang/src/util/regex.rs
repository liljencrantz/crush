use crate::lang::errors::{CrushError, CrushResult, data_error};
use crate::util::escape::raw_byte_escape;
use regex::Regex;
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
/// followed by `y`), and `\xXX` keeps meaning the Unicode character. The regex crate
/// rejects `\y`, so this changes the meaning of no pattern it accepts.
pub fn new_regex(pattern: &str) -> CrushResult<Regex> {
    Ok(Regex::new(&translate_raw_bytes(pattern)?)?)
}

/// `pattern` with every `\yXX` escape replaced by `\x{...}` of its reserved
/// character, which the regex crate understands, inside a character class or out.
pub fn translate_raw_bytes(pattern: &str) -> CrushResult<String> {
    if !pattern.contains("\\y") {
        return Ok(pattern.to_string());
    }
    let mut res = String::with_capacity(pattern.len() + 16);
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            res.push(c);
            continue;
        }
        match chars.next() {
            Some('y') => {
                let hex: String = chars.by_ref().take(2).collect();
                if hex.chars().count() != 2 {
                    return data_error("A `\\y` escape in a regex needs two hex digits, 80..ff");
                }
                let b = raw_byte_escape(&hex)?;
                let c = pua_escape::raw_char(b).unwrap();
                res.push_str(&format!("\\x{{{:X}}}", c as u32));
            }
            Some(other) => {
                res.push('\\');
                res.push(other);
            }
            None => res.push('\\'),
        }
    }
    Ok(res)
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
        assert!(new_regex(r"\y41").is_err());
        assert!(new_regex(r"\y8").is_err());
        assert!(new_regex(r"\yzz").is_err());
        // A string already holding a reserved character just works.
        let re = new_regex("^\u{10FF90}$").unwrap();
        assert!(re.is_match("\u{10FF90}"));
    }
}
