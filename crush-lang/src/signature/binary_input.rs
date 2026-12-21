use crate::lang::data::binary::BinaryReader;
use crate::lang::errors::{CrushError, CrushResult, command_error};
use crate::lang::job_control::ChannelBasedController;
use crate::lang::pipe::ValueReceiver;
use crate::lang::state::handles::CommandHandle;
use crate::lang::value::{BinaryInputStream, Value};
use crate::util::file::cwd;
use crate::util::glob::Glob;
use crate::util::regex::RegexFileMatcher;
use arcstr::ArcStr;
use crossbeam::channel::unbounded;
use regex::Regex;
use std::collections::VecDeque;
use std::fs::File;
use std::sync::Arc;

/// Registers a fresh job-control channel with `command_handle` and wires it into
/// `reader`, so a blocked read on it (only meaningful for a channel-backed reader --
/// see `BinaryReader::register_control`'s own doc comment, everything else ignores this)
/// can be interrupted by `pause`/`terminate` instead of hanging forever on a
/// producer that never sends anything. Mirrors `CommandContext::input_stream`'s
/// identical wiring for table streams (`TableInputStream::interruptible`).
fn register_control(reader: &mut Box<dyn BinaryReader + Send + Sync>, command_handle: &CommandHandle) {
    let (control_sender, control_receiver) = unbounded();
    command_handle.register(Arc::from(ChannelBasedController::new(control_sender)));
    reader.register_control(control_receiver);
}

/// A type representing a value with a binary representation. It is used in the signature of builtin commands that
/// accept any type of binary value as arguments.
pub enum BinaryInput {
    BinaryInputStream(BinaryInputStream),
    Binary(Arc<[u8]>),
    /// A path (see `StringArgument`): the file it names is read. For a reader that takes
    /// a string as content instead, its UTF-8 bytes, a raw byte as the byte it stands for.
    String(ArcStr),
    Glob(Glob),
    Regex(Regex),
}

impl TryFrom<Value> for BinaryInput {
    type Error = CrushError;

    fn try_from(value: Value) -> CrushResult<Self> {
        match value {
            Value::Binary(v) => Ok(BinaryInput::Binary(v)),
            Value::BinaryInputStream(v) => Ok(BinaryInput::BinaryInputStream(v)),
            Value::String(v) => Ok(BinaryInput::String(v)),
            Value::Glob(v) => Ok(BinaryInput::Glob((*v).clone())),
            Value::Regex(v) => Ok(BinaryInput::Regex(v.1.clone())),
            v => command_error(format!(
                "Invalid type `{}`, expected `one_of $string $binary $binary_stream $glob $re`.",
                v.value_type().brief()
            )),
        }
    }
}

/// Opens the file at `path` for reading, with an error naming it if that fails.
fn open_file(path: &std::path::Path) -> CrushResult<Box<dyn BinaryReader + Send + Sync>> {
    open_file_named(path, path)
}

/// `open_file`, naming the file in an error as `name` (the path as it was written, not
/// as it was resolved against the current directory).
fn open_file_named(
    path: &std::path::Path,
    name: &std::path::Path,
) -> CrushResult<Box<dyn BinaryReader + Send + Sync>> {
    let name = pua_escape::from_path(name);
    // A directory opens fine but fails on the first read, with an error that doesn't
    // say which path it was.
    if path.is_dir() {
        return command_error(format!("Could not read file `{}`: it is a directory", name));
    }
    match File::open(path) {
        Ok(file) => Ok(Box::from(crate::lang::data::binary::FileReader::new(file))),
        Err(e) => command_error(format!("Could not read file `{}`: {}", name, e)),
    }
}

/// What a string argument means to a reader: the path of a file to read (a decoder's
/// `$json.from ./x.json`), or the bytes to use (`$pty` `write "ls\n"`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StringArgument {
    Path,
    Content,
}

/// The readers for one input. A binary is its exact content, a stream is read as it
/// is, a glob or regex reads every file it matches, and a string is either a path or
/// content, as `strings` says.
fn push_readers(
    input: BinaryInput,
    strings: StringArgument,
    command_handle: &CommandHandle,
    readers: &mut Vec<Box<dyn BinaryReader + Send + Sync>>,
) -> CrushResult<()> {
    match input {
        BinaryInput::BinaryInputStream(mut s) => {
            register_control(&mut s, command_handle);
            readers.push(Box::from(s));
        }
        BinaryInput::Binary(b) => readers.push(<dyn BinaryReader>::vec(&b)),
        BinaryInput::String(s) => match strings {
            StringArgument::Path => {
                let path = pua_escape::to_path_buf(&s);
                readers.push(open_file_named(&cwd()?.join(&path), &path)?)
            }
            StringArgument::Content => readers.push(<dyn BinaryReader>::vec(&pua_escape::encode(&s))),
        },
        BinaryInput::Glob(g) => {
            let mut paths = Vec::new();
            g.glob_files(&cwd()?, &mut paths)?;
            for path in paths {
                readers.push(open_file(&path)?);
            }
        }
        BinaryInput::Regex(re) => {
            let mut paths = Vec::new();
            re.match_files(&cwd()?, &mut paths)?;
            for path in paths {
                readers.push(open_file(&path)?);
            }
        }
    }
    Ok(())
}

pub trait ToReader {
    /// One reader over all of `self` in turn, or, if `self` is empty, over the value
    /// piped in (`fallback`), which is always content: a binary, a binary stream or a
    /// string. A string argument is the path of a file to read.
    fn to_reader(
        self,
        fallback: ValueReceiver,
        command_handle: &CommandHandle,
    ) -> CrushResult<Box<dyn BinaryReader + Send + Sync>>
    where
        Self: Sized,
    {
        self.to_reader_with(StringArgument::Path, fallback, command_handle)
    }

    /// `to_reader`, but with what a string argument means given by `strings`.
    fn to_reader_with(
        self,
        strings: StringArgument,
        fallback: ValueReceiver,
        command_handle: &CommandHandle,
    ) -> CrushResult<Box<dyn BinaryReader + Send + Sync>>;
}

impl ToReader for Vec<BinaryInput> {
    fn to_reader_with(
        mut self,
        strings: StringArgument,
        fallback: ValueReceiver,
        command_handle: &CommandHandle,
    ) -> CrushResult<Box<dyn BinaryReader + Send + Sync>> {
        if self.is_empty() {
            match fallback.recv()? {
                Value::BinaryInputStream(mut b) => {
                    register_control(&mut b, command_handle);
                    Ok(b)
                }
                Value::Binary(b) => Ok(<dyn BinaryReader>::vec(&b)),
                Value::String(s) => Ok(<dyn BinaryReader>::vec(&pua_escape::encode(&s))),
                v => command_error(format!(
                    "Expected `one_of $binary $binary_stream $string`, but got `{}`",
                    v.value_type().brief()
                )),
            }
        } else {
            let mut readers: Vec<Box<dyn BinaryReader + Send + Sync>> = Vec::new();
            for i in self.drain(..) {
                push_readers(i, strings, command_handle, &mut readers)?;
            }
            Ok(Box::from(crate::lang::data::binary::MultiReader::new(
                VecDeque::from(readers),
            )))
        }
    }
}

/// A reader over one input, where a string is content, not a path (`$http`'s `form`).
pub fn input_reader(
    input: BinaryInput,
    command_handle: &CommandHandle,
) -> CrushResult<Box<dyn BinaryReader + Send + Sync>> {
    let mut readers: Vec<Box<dyn BinaryReader + Send + Sync>> = Vec::new();
    push_readers(input, StringArgument::Content, command_handle, &mut readers)?;
    Ok(Box::from(crate::lang::data::binary::MultiReader::new(
        VecDeque::from(readers),
    )))
}
