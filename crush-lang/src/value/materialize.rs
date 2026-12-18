//! `Value::materialize`: a copy of a value with every stream in it read, at any depth.
//!
//! Lists, dicts, tables and data structs are copied, with their elements materialized.
//! A data struct's type is its values' types, so a materialized one's stream field is a
//! table field. A class or a mixin is never materialized, wherever it is (user
//! decision): materializing a value that holds one fails. An instance of a class is
//! copied as an instance of the same class holding its materialized field values, as
//! long as every one of them is still accepted by its field's declared type
//! (`ValueTypeExt::stores`): an instance's fields can't change type. A field declared
//! `$any` holding a stream holds a table afterwards, which `$any` accepts; one declared
//! `$table_input_stream` can't hold a table, so an instance with a stream there can't be
//! materialized, and the error lists every such field.
//!
//! A list, dict, struct or instance met more than once is copied once, so sharing is
//! kept; one that (directly or indirectly) contains itself is an error.

use crate::lang::errors::{CrushError, data_error};
use crate::lang::value::Value;
use std::collections::HashMap;

/// Why materializing failed.
pub(crate) enum MaterializeError {
    /// An ordinary error: a stream failed while being read, a cycle, a type that can't be
    /// materialized.
    Failed(CrushError),
    /// A class, a mixin, or an instance whose fields would change type. `path` is where
    /// in the value it was found, innermost segment first, each segment added by the
    /// container the error passes through on its way out (so only a failure pays for it).
    Refused {
        what: String,
        reason: String,
        path: Vec<String>,
    },
}

pub(crate) type MaterializeResult<T> = Result<T, MaterializeError>;

impl From<CrushError> for MaterializeError {
    fn from(e: CrushError) -> Self {
        MaterializeError::Failed(e)
    }
}

impl MaterializeError {
    pub(crate) fn refused(what: String, reason: String) -> MaterializeError {
        MaterializeError::Refused { what, reason, path: Vec::new() }
    }

    /// This error, as found under `segment` (`[3]`, `.name`) of the value being
    /// materialized one level up.
    pub(crate) fn at(self, segment: impl FnOnce() -> String) -> MaterializeError {
        match self {
            MaterializeError::Refused { what, reason, mut path } => {
                path.push(segment());
                MaterializeError::Refused { what, reason, path }
            }
            e => e,
        }
    }
}

impl From<MaterializeError> for CrushError {
    fn from(e: MaterializeError) -> CrushError {
        match e {
            MaterializeError::Failed(e) => e,
            MaterializeError::Refused { what, reason, path } => {
                let message = if path.is_empty() {
                    format!("Can't materialize {}: {}", what, reason)
                } else {
                    let path: String = path.iter().rev().map(|s| s.as_str()).collect();
                    format!("Can't materialize {} at `{}`: {}", what, path, reason)
                };
                data_error::<()>(message).unwrap_err()
            }
        }
    }
}

/// One materialization in progress: the copies made so far.
pub(crate) struct Materializer {
    /// Each list, dict and struct met so far, by id: the original (held so that its
    /// address, which is its id, can't be reused by another value while this lasts) and
    /// its copy, `None` while the copy is being made.
    copies: HashMap<u64, (Value, Option<Value>)>,
}

impl Materializer {
    pub(crate) fn new() -> Materializer {
        Materializer { copies: HashMap::new() }
    }

    /// The copy of `original`, whose id is `id`, made by `copy` the first time it is met
    /// and the same copy every time after. `kind` names it in the error for a value that
    /// contains itself, which is met again while its copy is being made.
    pub(crate) fn shared(
        &mut self,
        id: u64,
        original: &Value,
        kind: &str,
        copy: impl FnOnce(&mut Materializer) -> MaterializeResult<Value>,
    ) -> MaterializeResult<Value> {
        match self.copies.get(&id) {
            Some((_, Some(done))) => return Ok(done.clone()),
            Some((_, None)) => {
                return Err(MaterializeError::Failed(
                    data_error::<()>(format!(
                        "Can't materialize {} that (directly or indirectly) contains itself",
                        kind
                    ))
                    .unwrap_err(),
                ));
            }
            None => {}
        }
        self.copies.insert(id, (original.clone(), None));
        let res = copy(self)?;
        if let Some(entry) = self.copies.get_mut(&id) {
            entry.1 = Some(res.clone());
        }
        Ok(res)
    }
}
