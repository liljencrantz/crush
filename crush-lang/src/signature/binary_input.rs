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
use std::path::Path;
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
    File(Arc<Path>),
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
            Value::File(v) => Ok(BinaryInput::File(v)),
            Value::Glob(v) => Ok(BinaryInput::Glob((*v).clone())),
            Value::Regex(v) => Ok(BinaryInput::Regex(v.1.clone())),
            v => command_error(format!(
                "Invalid type `{}`, expected `one_of $file $string $binary $binary_input_string $glob $regex`.",
                v.value_type().brief()
            )),
        }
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
                    BinaryInput::File(p) => readers.push(Box::from(
                        crate::lang::data::binary::FileReader::new(File::open(p)?),
                    )),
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
        BinaryInput::File(p) => readers.push(Box::from(
            crate::lang::data::binary::FileReader::new(File::open(p)?),
        )),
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
