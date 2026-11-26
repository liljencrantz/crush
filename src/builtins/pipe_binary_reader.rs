/*!
A local newtype around `os_pipe::PipeReader`, so it can implement `BinaryReader`
(from `crush-lang`'s `lang::data::binary`).

Before the `lang`/`builtins` crate split, `impl BinaryReader for os_pipe::PipeReader`
lived directly in `builtins::control` and worked fine: both it and `BinaryReader`
were part of the same crate, so Rust's orphan rules were satisfied by the trait being
local. Now that `BinaryReader` lives in `crush-lang` and `os_pipe::PipeReader` lives
in a crate `crush-lang` deliberately doesn't depend on (`os_pipe` is used only by a
handful of `builtins` commands that shell out or stream a pipe's output as binary
data), neither side of that impl is local to `crush` any more, so the impl itself is
no longer legal to write directly. A local newtype wrapping the foreign type is the
standard way around that: the wrapper type itself *is* local, so implementing the
(still foreign) `BinaryReader` trait for it is allowed.
*/

use crate::lang::data::binary::BinaryReader;
use crate::lang::pipe::StreamId;
use std::fmt::{Debug, Formatter};
use std::io::Read;

/// The id is shared by every clone: a clone dups the fd, reading the same pipe, so
/// they are one stream -- see `BinaryReader::id`.
pub struct PipeBinaryReader(os_pipe::PipeReader, StreamId);

impl From<os_pipe::PipeReader> for PipeBinaryReader {
    fn from(inner: os_pipe::PipeReader) -> Self {
        PipeBinaryReader(inner, StreamId::new())
    }
}

impl Debug for PipeBinaryReader {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("PipeBinaryReader")
    }
}

impl Read for PipeBinaryReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl BinaryReader for PipeBinaryReader {
    fn clone(&self) -> Box<dyn BinaryReader + Send + Sync> {
        Box::new(PipeBinaryReader(self.0.try_clone().unwrap(), self.1))
    }

    fn id(&self) -> StreamId {
        self.1
    }
}
