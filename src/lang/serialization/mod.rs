use arcstr::ArcStr;
use crate::lang::any_str::AnyStr;
use crate::lang::data::dict::Dict;
use crate::lang::data::list::List;
use crate::lang::data::r#struct::Struct;
use crate::lang::errors::{CrushResult, data_error};
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueType};
use model::Element;
use model::SerializedValue;
use prost::Message;
use std::collections::HashMap;
use std::io::{Cursor, Read, Write};
use std::sync::Arc;

mod dict_serializer;
mod integer_serializer;
mod list_serializer;
mod scope_serializer;
mod string_serializer;
mod struct_serializer;
mod table_serializer;
mod tracked_string_serializer;
mod value_serializer;
mod value_type_serializer;

pub mod model {
    include!(concat!(env!("OUT_DIR"), "/model.rs"));
}

pub struct SerializationState {
    pub with_id: HashMap<u64, usize>,
    pub values: HashMap<Value, usize>,
}

pub struct DeserializationState {
    pub env: Scope,
    pub values: HashMap<usize, Value>,
    pub lists: HashMap<usize, Arc<List>>,
    pub types: HashMap<usize, ValueType>,
    pub dicts: HashMap<usize, Arc<Dict>>,
    pub structs: HashMap<usize, Struct>,
    pub scopes: HashMap<usize, Scope>,
}

pub fn serialize(value: &Value, buf: &mut Vec<u8>) -> CrushResult<()> {
    let mut res = SerializedValue::default();
    let mut state = SerializationState {
        with_id: HashMap::new(),
        values: HashMap::new(),
    };
    res.root = value
        .clone()
        .materialize()?
        .serialize(&mut res.elements, &mut state)? as u64;

    buf.reserve(res.encoded_len());
    res.encode(buf).unwrap();
    Ok(())
}

pub fn serialize_writer(value: &Value, destination: &mut dyn Write) -> CrushResult<()> {
    let mut buf = Vec::new();
    serialize(value, &mut buf)?;
    let mut pos = 0;
    while pos < buf.len() {
        let bytes_written = destination.write(&buf[pos..])?;
        pos += bytes_written;
    }
    Ok(())
}

pub fn deserialize_reader(source: &mut dyn Read, env: &Scope) -> CrushResult<Value> {
    let mut buf = Vec::new();
    source.read_to_end(&mut buf)?;
    deserialize(&buf, env)
}

pub fn deserialize(buf: &Vec<u8>, env: &Scope) -> CrushResult<Value> {
    let mut state = DeserializationState {
        values: HashMap::new(),
        types: HashMap::new(),
        lists: HashMap::new(),
        dicts: HashMap::new(),
        structs: HashMap::new(),
        scopes: HashMap::new(),
        env: env.clone(),
    };

    let res = SerializedValue::decode(&mut Cursor::new(buf)).unwrap();

    Ok(Value::deserialize(
        res.root as usize,
        &res.elements,
        &mut state,
    )?)
}

pub trait Serializable<T> {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<T>;
    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize>;
}

impl Serializable<AnyStr> for AnyStr {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<AnyStr> {
        Ok(AnyStr::Owned(ArcStr::deserialize(id, elements, state)?))
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        ArcStr::from(self.as_str()).serialize(elements, state)
    }
}

impl Serializable<ArcStr> for ArcStr {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<ArcStr> {
        match Value::deserialize(id, elements, state)? {
            Value::String(s) => Ok(s),
            _ => data_error("Expected string"),
        }
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        Value::String(self.clone()).serialize(elements, state)
    }
}

impl Serializable<Arc<str>> for Arc<str> {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<Arc<str>> {
        match Value::deserialize(id, elements, state)? {
            Value::String(s) => Ok(Arc::from(s)),
            _ => data_error("Expected string"),
        }
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        Value::String(arcstr::ArcStr::from(self.clone())).serialize(elements, state)
    }
}
