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
    /// Will be implicitly converted to bytes using utf-8 encoding.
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
                "Invalid type `{}`, expected `one_of $string $binary $binary_input_stream $glob $re`.",
                v.value_type().brief()
            )),
        }
    }
}

/// The strings among a decoder's inputs, kept to explain a parse failure: a string is
/// the data itself, never a file name, so `$json.from ./x.json` parses the text
/// `./x.json`. When that fails and the string does name an existing file, the error
/// says how to read the file instead.
pub struct PathHint {
    decoder: &'static str,
    strings: Vec<ArcStr>,
}

impl PathHint {
    /// `decoder` is the command, as written, e.g. `$json.from`.
    pub fn new(decoder: &'static str, inputs: &[BinaryInput]) -> PathHint {
        PathHint {
            decoder,
            strings: inputs
                .iter()
                .filter_map(|i| match i {
                    BinaryInput::String(s) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
        }
    }

    /// `result`, with the hint added to its error if one of the strings names an
    /// existing file.
    pub fn apply<T>(self, result: CrushResult<T>) -> CrushResult<T> {
        result.map_err(|e| match self.file_name() {
            Some(name) => e.with_message_suffix(&format!(
                " (the string is parsed as data; to read the file, use `$path.read {} | {}`)",
                name, self.decoder
            )),
            None => e,
        })
    }

    fn file_name(&self) -> Option<String> {
        let cwd = cwd().ok()?;
        self.strings
            .iter()
            .find(|s| !s.is_empty() && !s.contains('\n') && cwd.join(pua_escape::to_path_buf(s)).exists())
            .map(|s| {
                if s.chars().all(|c| c.is_alphanumeric() || "./_-~+,:@%^".contains(c)) {
                    s.to_string()
                } else {
                    format!("\"{}\"", crate::util::escape::escape_without_quotes(s))
                }
            })
    }
}

pub trait ToReader {
    fn to_reader(
        self,
        fallback: ValueReceiver,
        command_handle: &CommandHandle,
    ) -> CrushResult<Box<dyn BinaryReader + Send + Sync>>;
}

impl ToReader for Vec<BinaryInput> {
    fn to_reader(
        mut self,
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
                    "Expected `one_of $binary $binary_input_stream $string`, but got `{}`",
                    v.value_type().brief()
                )),
            }
        } else {
            let mut readers: Vec<Box<dyn BinaryReader + Send + Sync>> = Vec::new();
            for i in self.drain(..) {
                match i {
                    BinaryInput::BinaryInputStream(mut s) => {
                        register_control(&mut s, command_handle);
                        readers.push(Box::from(s));
                    }
                    BinaryInput::Binary(b) => readers.push(<dyn BinaryReader>::vec(&b)),
                    BinaryInput::String(s) => readers.push(<dyn BinaryReader>::vec(&pua_escape::encode(&s))),
                    BinaryInput::Glob(g) => {
                        let mut paths = Vec::new();
                        g.glob_files(&cwd()?, &mut paths)?;
                        for path in paths {
                            readers.push(Box::from(crate::lang::data::binary::FileReader::new(
                                File::open(path)?,
                            )));
                        }
                    }
                    BinaryInput::Regex(re) => {
                        let mut paths = Vec::new();
                        re.match_files(&cwd()?, &mut paths)?;
                        for path in paths {
                            readers.push(Box::from(crate::lang::data::binary::FileReader::new(
                                File::open(path)?,
                            )));
                        }
                    }
                }
            }
            Ok(Box::from(crate::lang::data::binary::MultiReader::new(
                VecDeque::from(readers),
            )))
        }
    }
}

pub fn input_reader(
    input: BinaryInput,
    command_handle: &CommandHandle,
) -> CrushResult<Box<dyn BinaryReader + Send + Sync>> {
    let mut readers: Vec<Box<dyn BinaryReader + Send + Sync>> = Vec::new();
    match input {
        BinaryInput::BinaryInputStream(mut s) => {
            register_control(&mut s, command_handle);
            readers.push(Box::from(s));
        }
        BinaryInput::Binary(b) => readers.push(<dyn BinaryReader>::vec(&b)),
        BinaryInput::String(s) => readers.push(<dyn BinaryReader>::vec(&pua_escape::encode(&s))),
        BinaryInput::Glob(g) => {
            let mut paths = Vec::new();
            g.glob_files(&cwd()?, &mut paths)?;
            for path in paths {
                readers.push(Box::from(crate::lang::data::binary::FileReader::new(
                    File::open(path)?,
                )));
            }
        }
        BinaryInput::Regex(re) => {
            let mut paths = Vec::new();
            re.match_files(&cwd()?, &mut paths)?;
            for path in paths {
                readers.push(Box::from(crate::lang::data::binary::FileReader::new(
                    File::open(path)?,
                )));
            }
        }
    }
    Ok(Box::from(crate::lang::data::binary::MultiReader::new(
        VecDeque::from(readers),
    )))
}
