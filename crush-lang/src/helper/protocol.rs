//! Wire codec for the helper protocol: requests crush sends to a helper and the
//! replies it gets back. See "Protocol" in
//! `docs/superpowers/specs/2026-12-15-native-command-helpers-design.md`. Nothing here
//! does any I/O beyond encoding and decoding.

use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::PipeInputType;
use crate::lang::data::list::List;
use crate::lang::data::r#struct::Struct;
use crate::lang::errors::{CrushResult, data_error};
use crate::lang::serialization::{
    deserialize_reader_sync, read_response_outcome_strict, serialize_writer_sync,
    write_native_response,
};
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueType};
use std::io::{Read, Write};
use std::sync::Arc;

/// What crush tells a helper about one argument.
#[derive(Clone)]
pub enum Knowledge {
    Value(Value),
    Type(ValueType),
    Unknown,
}

#[derive(Clone)]
pub struct HelperArgument {
    pub name: Option<String>,
    pub knowledge: Knowledge,
}

#[derive(Clone)]
pub enum PipeInput {
    None,
    Unknown,
    Type(ValueType),
}

#[derive(Clone)]
pub enum HelperRequestKind {
    Output {
        input: PipeInput,
        receiver: Option<HelperArgument>,
    },
    Complete {
        parameter: Option<String>,
        prefix: String,
    },
}

#[derive(Clone)]
pub struct HelperRequest {
    pub id: u64,
    pub command: String,
    pub arguments: Vec<HelperArgument>,
    pub kind: HelperRequestKind,
}

fn opt_string(s: &Option<String>) -> Value {
    match s {
        Some(s) => Value::from(s.as_str()),
        None => Value::Empty,
    }
}

fn type_value(t: &ValueType) -> Value {
    Value::Type(Arc::new(t.clone()))
}

impl HelperArgument {
    fn to_value(&self) -> Value {
        let (known, value, ty) = match &self.knowledge {
            Knowledge::Value(v) => ("value", v.clone(), Value::Empty),
            Knowledge::Type(t) => ("type", Value::Empty, type_value(t)),
            Knowledge::Unknown => ("unknown", Value::Empty, Value::Empty),
        };
        Value::Struct(Struct::new(
            vec![
                ("name", opt_string(&self.name)),
                ("known", Value::from(known)),
                ("value", value),
                ("type", ty),
            ],
            None,
        ))
    }

    fn from_value(v: Value) -> CrushResult<HelperArgument> {
        let s = as_struct(v, "argument")?;
        let name = field_opt_string(&s, "name")?;
        let knowledge = match field_string(&s, "known")?.as_str() {
            "value" => Knowledge::Value(field(&s, "value")?),
            "type" => Knowledge::Type(field_type(&s, "type")?),
            "unknown" => Knowledge::Unknown,
            other => return data_error(format!("Unknown argument knowledge `{}`", other)),
        };
        Ok(HelperArgument { name, knowledge })
    }
}

fn as_struct(v: Value, what: &str) -> CrushResult<Struct> {
    match v {
        Value::Struct(s) => Ok(s),
        _ => data_error(format!("Expected a struct for {}", what)),
    }
}

fn field(s: &Struct, name: &str) -> CrushResult<Value> {
    match s.get(name) {
        Some(v) => Ok(v),
        None => data_error(format!("Missing field `{}`", name)),
    }
}

fn field_string(s: &Struct, name: &str) -> CrushResult<String> {
    match field(s, name)? {
        Value::String(v) => Ok(v.to_string()),
        _ => data_error(format!("Field `{}` must be a string", name)),
    }
}

fn field_opt_string(s: &Struct, name: &str) -> CrushResult<Option<String>> {
    match field(s, name)? {
        Value::Empty => Ok(None),
        Value::String(v) => Ok(Some(v.to_string())),
        _ => data_error(format!("Field `{}` must be a string or empty", name)),
    }
}

fn field_type(s: &Struct, name: &str) -> CrushResult<ValueType> {
    match field(s, name)? {
        Value::Type(t) => Ok((*t).clone()),
        _ => data_error(format!("Field `{}` must be a type", name)),
    }
}

impl HelperRequest {
    pub fn to_value(&self) -> Value {
        let mut fields = vec![
            ("id", Value::Integer(self.id as i128)),
            ("command", Value::from(self.command.as_str())),
            (
                "arguments",
                Value::List(Arc::new(List::new(
                    ValueType::Any,
                    self.arguments.iter().map(|a| a.to_value()).collect::<Vec<_>>(),
                ))),
            ),
        ];
        match &self.kind {
            HelperRequestKind::Output { input, receiver } => {
                let (known, ty) = match input {
                    PipeInput::None => ("none", Value::Empty),
                    PipeInput::Unknown => ("unknown", Value::Empty),
                    PipeInput::Type(t) => ("type", type_value(t)),
                };
                fields.push(("kind", Value::from("output")));
                fields.push((
                    "input",
                    Value::Struct(Struct::new(
                        vec![("known", Value::from(known)), ("type", ty)],
                        None,
                    )),
                ));
                fields.push((
                    "receiver",
                    receiver.as_ref().map(|r| r.to_value()).unwrap_or(Value::Empty),
                ));
            }
            HelperRequestKind::Complete { parameter, prefix } => {
                fields.push(("kind", Value::from("complete")));
                fields.push(("parameter", opt_string(parameter)));
                fields.push(("prefix", Value::from(prefix.as_str())));
            }
        }
        Value::Struct(Struct::new(fields, None))
    }

    pub fn from_value(v: Value) -> CrushResult<HelperRequest> {
        let s = as_struct(v, "request")?;
        let id = match field(&s, "id")? {
            Value::Integer(i) => match u64::try_from(i) {
                Ok(i) => i,
                Err(_) => return data_error("Request id out of range"),
            },
            _ => return data_error("Request id must be an integer"),
        };
        let command = field_string(&s, "command")?;
        let arguments = match field(&s, "arguments")? {
            Value::List(l) => l
                .iter()
                .map(HelperArgument::from_value)
                .collect::<CrushResult<Vec<_>>>()?,
            _ => return data_error("Request arguments must be a list"),
        };
        let kind = match field_string(&s, "kind")?.as_str() {
            "output" => {
                let input_struct = as_struct(field(&s, "input")?, "input")?;
                let input = match field_string(&input_struct, "known")?.as_str() {
                    "none" => PipeInput::None,
                    "unknown" => PipeInput::Unknown,
                    "type" => PipeInput::Type(field_type(&input_struct, "type")?),
                    other => return data_error(format!("Unknown input knowledge `{}`", other)),
                };
                let receiver = match field(&s, "receiver")? {
                    Value::Empty => None,
                    v => Some(HelperArgument::from_value(v)?),
                };
                HelperRequestKind::Output { input, receiver }
            }
            "complete" => HelperRequestKind::Complete {
                parameter: field_opt_string(&s, "parameter")?,
                prefix: field_string(&s, "prefix")?,
            },
            other => return data_error(format!("Unknown request kind `{}`", other)),
        };
        Ok(HelperRequest { id, command, arguments, kind })
    }

    /// Identifies the request's content, ignoring its id: the pup bytes of `to_value()`
    /// with the id set to 0. `None` means the request couldn't be serialized and so
    /// can't be cached.
    pub fn key(&self) -> Option<Vec<u8>> {
        let mut copy = self.clone();
        copy.id = 0;
        let mut buf = Vec::new();
        serialize_writer_sync(copy.to_value(), &mut buf).ok()?;
        Some(buf)
    }
}

const MAX_DEPTH: usize = 64;

/// Whether `v` consists only of data that's safe to hand a helper: scalars, types, and
/// containers of those. Closures, scopes, streams and the like are not.
pub fn is_plain_data(v: &Value) -> bool {
    plain(v, 0)
}

fn plain(v: &Value, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    match v {
        Value::String(_)
        | Value::Integer(_)
        | Value::Float(_)
        | Value::Bool(_)
        | Value::Empty
        | Value::Duration(_)
        | Value::Time(_)
        | Value::File(_)
        | Value::Glob(_)
        | Value::Regex(_)
        | Value::Binary(_)
        | Value::Type(_) => true,
        Value::List(l) => l.iter().all(|e| plain(&e, depth + 1)),
        Value::Dict(d) => d
            .elements()
            .iter()
            .all(|(k, e)| plain(k, depth + 1) && plain(e, depth + 1)),
        Value::Struct(s) => {
            // A struct's class is part of what gets serialized, so its members,
            // including ones the instance shadows, must be plain too. A class has no
            // class of its own, so this is at most two levels.
            s.local_elements().iter().all(|(_, e)| plain(e, depth + 1))
                && s.class().map_or(true, |c| {
                    c.local_elements().iter().all(|(_, e)| plain(e, depth + 1))
                })
        }
        Value::Table(t) => t
            .iter()
            .all(|row| row.cells().iter().all(|c| plain(c, depth + 1))),
        _ => false,
    }
}

/// What a helper is told about `value`: a value only if it's plain data, otherwise just
/// its type.
pub fn knowledge(value: &ArgumentValue) -> Knowledge {
    match value {
        ArgumentValue::Unknown => Knowledge::Unknown,
        ArgumentValue::Type(t) => Knowledge::Type(t.clone()),
        ArgumentValue::Value(v) if is_plain_data(v) => Knowledge::Value(v.clone()),
        ArgumentValue::Value(v) => Knowledge::Type(v.value_type()),
    }
}

pub fn helper_argument(arg: &ValidationArgument) -> HelperArgument {
    HelperArgument { name: arg.argument_type.clone(), knowledge: knowledge(&arg.value) }
}

/// A method call's receiver, as sent to a helper: unnamed.
pub fn helper_receiver(receiver: &ArgumentValue) -> HelperArgument {
    HelperArgument { name: None, knowledge: knowledge(receiver) }
}

pub fn pipe_input(p: &PipeInputType) -> PipeInput {
    match p {
        PipeInputType::None => PipeInput::None,
        PipeInputType::Unknown => PipeInput::Unknown,
        PipeInputType::Known(t) => PipeInput::Type(t.clone()),
    }
}

/// Writes one reply: the id, the outcome frame, and (only on success) the value.
pub fn write_reply(dest: &mut dyn Write, id: u64, reply: CrushResult<Value>) -> CrushResult<()> {
    // The value is serialized into a buffer first: if that fails, an error reply goes out
    // instead, so the peer never sees an `ok` outcome with no value following it.
    let reply = match reply {
        Ok(v) => {
            let mut buf = Vec::new();
            match serialize_writer_sync(v, &mut buf) {
                Ok(()) => Ok(buf),
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    };
    serialize_writer_sync(Value::Integer(id as i128), dest)?;
    match reply {
        Ok(bytes) => {
            write_native_response(Ok(Value::Empty), dest)?;
            dest.write_all(&bytes)?;
            Ok(())
        }
        Err(e) => write_native_response(Err(e), dest),
    }
}

/// Reads one reply. The outer `Err` means the stream is broken (a protocol error); the
/// inner `Err` is the helper's own error reply.
pub fn read_reply(
    src: &mut dyn Read,
    env: &Scope,
) -> CrushResult<(u64, CrushResult<Value>)> {
    let id = match deserialize_reader_sync(src, env)? {
        Value::Integer(i) => match u64::try_from(i) {
            Ok(i) => i,
            Err(_) => return data_error("Helper reply id out of range"),
        },
        _ => return data_error("Helper reply id must be an integer"),
    };
    match read_response_outcome_strict(src)? {
        Ok(()) => Ok((id, Ok(deserialize_reader_sync(src, env)?))),
        Err(e) => Ok((id, Err(e))),
    }
}

pub enum OutputAnswer {
    Type(ValueType),
    Fallback,
}

pub fn output_answer(v: Value) -> CrushResult<OutputAnswer> {
    match v {
        Value::Type(t) => Ok(OutputAnswer::Type((*t).clone())),
        Value::Empty => Ok(OutputAnswer::Fallback),
        _ => data_error("Helper's output answer must be a type or empty"),
    }
}

#[derive(Clone)]
pub struct Candidate {
    pub value: Value,
    pub description: Option<String>,
}

pub fn complete_answer(v: Value) -> CrushResult<Option<Vec<Candidate>>> {
    match v {
        Value::Empty => Ok(None),
        Value::List(l) => {
            let mut res = Vec::new();
            for e in l.iter() {
                let s = as_struct(e, "completion candidate")?;
                let value = field(&s, "value")?;
                if !is_plain_data(&value) {
                    return data_error("Helper's completion candidate must be plain data");
                }
                res.push(Candidate {
                    value,
                    description: field_opt_string(&s, "description")?,
                });
            }
            Ok(Some(res))
        }
        _ => data_error("Helper's completion answer must be a list or empty"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::argument::SwitchStyle;
    use crate::lang::ast::source::{Source, SourceType};
    use crate::lang::errors::command_error;
    use crate::lang::serialization::write_response_log;
    use crate::lang::state::warning::Warning;
    use std::io::Cursor;

    fn arg(name: Option<&str>, k: Knowledge) -> HelperArgument {
        HelperArgument { name: name.map(|s| s.to_string()), knowledge: k }
    }

    fn output_request() -> HelperRequest {
        HelperRequest {
            id: 5,
            command: "query".to_string(),
            arguments: vec![
                arg(None, Knowledge::Value(Value::from("a"))),
                arg(Some("n"), Knowledge::Type(ValueType::Integer)),
                arg(Some("u"), Knowledge::Unknown),
            ],
            kind: HelperRequestKind::Output {
                input: PipeInput::Type(ValueType::String),
                receiver: Some(arg(None, Knowledge::Unknown)),
            },
        }
    }

    #[test]
    fn requests_round_trip() {
        let r = HelperRequest::from_value(output_request().to_value()).unwrap();
        assert_eq!(r.id, 5);
        assert_eq!(r.command, "query");
        assert_eq!(r.arguments.len(), 3);
        assert!(matches!(&r.arguments[0].knowledge, Knowledge::Value(Value::String(s)) if &**s == "a"));
        assert_eq!(r.arguments[1].name.as_deref(), Some("n"));
        assert!(matches!(&r.arguments[1].knowledge, Knowledge::Type(ValueType::Integer)));
        assert!(matches!(&r.arguments[2].knowledge, Knowledge::Unknown));
        match r.kind {
            HelperRequestKind::Output { input, receiver } => {
                assert!(matches!(input, PipeInput::Type(ValueType::String)));
                assert!(matches!(receiver.unwrap().knowledge, Knowledge::Unknown));
            }
            _ => panic!(),
        }

        let c = HelperRequest {
            id: 9,
            command: "query".to_string(),
            arguments: vec![],
            kind: HelperRequestKind::Complete {
                parameter: Some("record_type".to_string()),
                prefix: "M".to_string(),
            },
        };
        let r = HelperRequest::from_value(c.to_value()).unwrap();
        assert_eq!(r.id, 9);
        match r.kind {
            HelperRequestKind::Complete { parameter, prefix } => {
                assert_eq!(parameter.as_deref(), Some("record_type"));
                assert_eq!(prefix, "M");
            }
            _ => panic!(),
        }
        assert!(output_request().key().is_some());
        assert_eq!(output_request().key(), {
            let mut o = output_request();
            o.id = 77;
            o.key()
        });
    }

    #[test]
    fn request_struct_uses_the_spec_field_names() {
        let Value::Struct(s) = output_request().to_value() else { panic!() };
        assert!(matches!(s.get("kind"), Some(Value::String(k)) if &*k == "output"));
        let Some(Value::List(args)) = s.get("arguments") else { panic!() };
        let Value::Struct(first) = args.iter().next().unwrap() else { panic!() };
        assert!(matches!(first.get("known"), Some(Value::String(k)) if &*k == "value"));
        assert!(s.get("input").is_some() && s.get("receiver").is_some());
    }

    fn vargument(v: Value) -> ValidationArgument {
        ValidationArgument {
            argument_type: None,
            switch_style: SwitchStyle::None,
            value: ArgumentValue::Value(v),
            source: Source::new(SourceType::Input, ""),
        }
    }

    #[test]
    fn closures_and_scopes_are_sent_as_types() {
        let scope = Value::Scope(Scope::create_root());
        assert!(matches!(helper_argument(&vargument(scope.clone())).knowledge, Knowledge::Type(_)));
        let ints = Value::List(Arc::new(List::new(ValueType::Integer, vec![Value::Integer(1)])));
        assert!(matches!(helper_argument(&vargument(ints)).knowledge, Knowledge::Value(_)));
        let mixed = Value::List(Arc::new(List::new(ValueType::Any, vec![scope])));
        assert!(matches!(helper_argument(&vargument(mixed)).knowledge, Knowledge::Type(_)));
    }

    #[test]
    fn replies_round_trip() {
        let mut buf = Vec::new();
        write_reply(&mut buf, 7, Ok(Value::Type(Arc::new(ValueType::Integer)))).unwrap();
        write_reply(&mut buf, 8, command_error("bad")).unwrap();
        let env = Scope::create_root();
        let mut c = Cursor::new(buf);
        let (id, r) = read_reply(&mut c, &env).unwrap();
        assert_eq!(id, 7);
        assert!(matches!(r.unwrap(), Value::Type(t) if *t == ValueType::Integer));
        let (id, r) = read_reply(&mut c, &env).unwrap();
        assert_eq!(id, 8);
        assert_eq!(match r { Err(e) => e.message(), Ok(_) => panic!() }, "bad");
    }

    #[test]
    fn a_log_frame_in_a_reply_is_a_protocol_error() {
        let mut buf = Vec::new();
        serialize_writer_sync(Value::Integer(1), &mut buf).unwrap();
        write_response_log(&mut buf, &Warning::new("hi", None, None)).unwrap();
        assert!(read_reply(&mut Cursor::new(buf), &Scope::create_root()).is_err());
    }

    #[test]
    fn garbage_is_a_protocol_error() {
        let bytes: Vec<u8> = (0..200u32).map(|i| (i * 37 + 11) as u8).collect();
        assert!(read_reply(&mut Cursor::new(bytes), &Scope::create_root()).is_err());
        assert!(read_reply(&mut Cursor::new(Vec::new()), &Scope::create_root()).is_err());
    }

    #[test]
    fn answers_are_interpreted() {
        assert!(matches!(output_answer(Value::Empty).unwrap(), OutputAnswer::Fallback));
        assert!(output_answer(Value::from("x")).is_err());
        let cand = |v: &str, d: Value| {
            Value::Struct(Struct::new(vec![("value", Value::from(v)), ("description", d)], None))
        };
        let list = Value::List(Arc::new(List::new(
            ValueType::Any,
            vec![cand("MX", Value::from("mail")), cand("A", Value::Empty)],
        )));
        let c = complete_answer(list).unwrap().unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].description.as_deref(), Some("mail"));
        assert!(c[1].description.is_none());
        assert!(complete_answer(Value::Empty).unwrap().is_none());
        assert!(complete_answer(Value::from("x")).is_err());
    }

    #[test]
    fn plainness_of_containers() {
        let scope = Value::Scope(Scope::create_root());
        let plain_s = Struct::new(vec![("a", Value::Integer(1))], None);
        assert!(is_plain_data(&Value::Struct(plain_s.clone())));
        let bad_s = Struct::new(vec![("a", scope.clone())], None);
        assert!(!is_plain_data(&Value::Struct(bad_s.clone())));
        // A class counts, though the instance's own fields are plain.
        let bad_class = Struct::new_class(vec![("a", scope.clone())], vec![crate::lang::data::table::ColumnType::new("b", ValueType::Any, "")], std::sync::Arc::new(types::struct_type::StructType::empty())).unwrap();
        let child = Struct::new(vec![("b", Value::Integer(2))], Some(bad_class));
        assert!(!is_plain_data(&Value::Struct(child)));
        let plain_class = Struct::new_class(vec![("a", Value::Integer(1))], vec![crate::lang::data::table::ColumnType::new("b", ValueType::Any, "")], std::sync::Arc::new(types::struct_type::StructType::empty())).unwrap();
        let ok_child = Struct::new(vec![("b", Value::Integer(2))], Some(plain_class));
        assert!(is_plain_data(&Value::Struct(ok_child)));

        let dict = |k: Value, v: Value| {
            let d = crate::lang::data::dict::Dict::new(ValueType::Any, ValueType::Any).unwrap();
            d.insert(k, v).unwrap();
            Value::Dict(Arc::new(d))
        };
        assert!(is_plain_data(&dict(Value::from("k"), Value::Integer(1))));
        assert!(!is_plain_data(&dict(Value::from("k"), scope)));
    }

    #[test]
    fn a_non_plain_completion_candidate_is_rejected() {
        let cand = Value::Struct(Struct::new(
            vec![
                ("value", Value::Scope(Scope::create_root())),
                ("description", Value::Empty),
            ],
            None,
        ));
        let list = Value::List(Arc::new(List::new(ValueType::Any, vec![cand])));
        assert!(complete_answer(list).is_err());
    }
}
