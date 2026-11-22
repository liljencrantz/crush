use crate::lang::errors::CrushResult;
use arcstr::ArcStr;
use std::os::unix::ffi::OsStrExt;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/**
A type representing a value with a textual representation. It is used in the signature of builtin commands that
accept any type of text value as arguments, e.g. the string matching functions in globs and regexes.
*/
pub enum Text {
    File(Arc<Path>),
    String(ArcStr),
    Binary(Arc<[u8]>),
}

impl Text {
    pub fn as_string(&self) -> CrushResult<String> {
        match self {
            Text::File(p) => Ok(p.to_str().ok_or("Invalid file name")?.to_string()),
            Text::Binary(b) => Ok(String::from_utf8(b.to_vec())?),
            Text::String(s) => Ok(s.to_string()),
        }
    }

    pub fn as_path(&self) -> PathBuf {
        match self {
            Text::File(p) => p.to_path_buf(),
            Text::Binary(b) => PathBuf::from(OsStr::from_bytes(b)),
            Text::String(s) => PathBuf::from(s.to_string()),
        }
    }
}
