/*!
Which captured variables pup sends along with a closure.

A closure carries the scopes it captured (`env`, and through their `parent`/
`calling`/`uses` links, every scope above them). Sending all of their members would
send every variable visible to the closure, and reading a `table_input_stream` or
`binary_stream` among them to send it consumes it: `$x := $(seq 5); $users.me.do {val
"hi"}; $x | count` used to give 0. So before anything is written, `discover` walks
the whole value once and makes a `CapturePlan`:

1. Every closure reachable anywhere in the value (nested in another closure's
   captured variables, in a struct field, a list or dict element, a table cell, a
   parameter default, a bound method's `this`, ...) contributes every name its body
   could look up (see `Closure::discover`). They all go into **one** set of names for
   the whole value, not one per closure.
2. Every captured scope sends exactly its members whose name is in that set. This is
   coarser than what each closure needs: a name one closure uses is sent from every
   captured scope that has it. That only costs some extra payload, for plain values.
   There are two exceptions: a closure that looks names up at runtime (`$var`,
   `eval`, `source`, `__current_scope__`) makes every captured scope send everything,
   and a scope sent as a value (`Value::Scope`) sends all of its members, and so
   does every scope linked from it.
3. A captured variable that would be sent and holds a stream is an error, whether
   or not the closure it belongs to really uses it. A stream can't be sent as a
   captured variable at all: pipe it in as the closure's input instead. (A stream in
   ordinary data -- a struct field, a list element -- is still drained and sent as
   the table/binary it stands for, see `Value::serialize`. A table stream is drained
   by discovery already, so that closures in its rows are found too -- but only once
   everything else has been walked, so that a write refused for any reason found
   without reading a stream reads none.)

Discovery only ever adds names and members, and each (scope, name) pair is looked
at once, when the later of the two is found -- it is a single pass over the value,
not a repeat-until-nothing-changes loop.

Something running concurrently can change a captured variable between discovery
and the write that follows it. The write therefore checks every scope's members
against what discovery planned (`CapturePlan::members_to_write`), and every closure
and scope value it meets against what discovery saw. Any difference fails the whole
serialization: nothing is retried.
*/

use crate::lang::any_str::AnyStr;
use crate::lang::data::table::{ColumnType, ColumnTypeExt, Table};
use crate::lang::command::Command;
use crate::lang::errors::{CrushResult, data_error};
use crate::lang::pipe::TableInputStream;
use crate::lang::state::scope::{Scope, ScopeData};
use crate::lang::value::Value;
use crate::util::identity_arc::Identity;
use ordered_map::OrderedMap;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

/// What `discover` decided about one value -- see this module's doc comment.
#[derive(Default)]
pub(crate) struct CapturePlan {
    /// Every name any closure in the value may look up.
    names: HashSet<AnyStr>,
    /// Some closure looks names up at runtime: every captured scope sends everything.
    any_name: bool,
    /// Scopes sent as values, and scopes linked from them: they send all of their
    /// members.
    whole: HashSet<u64>,
    /// Every (non-namespace) scope discovery reached, with the members it decided to
    /// send, as they were then.
    members: HashMap<u64, HashMap<AnyStr, Value>>,
    /// Every closure discovery reached.
    closures: HashSet<u64>,
    /// Keeps every command discovery reached alive, so that no other closure can
    /// be allocated at an address in `closures` before the write is done.
    commands: Vec<Command>,
    /// Every `table_input_stream` found in ordinary data, drained so discovery could
    /// look for closures in its rows; the write sends this table in its place.
    drained: HashMap<u64, Arc<Table>>,
}

impl CapturePlan {
    fn wants(&self, scope: u64, name: &str) -> bool {
        self.any_name || self.whole.contains(&scope) || self.names.contains(name)
    }

    /// The members of the scope `scope` to write, given its members now. Errors if
    /// they no longer match what discovery planned.
    pub(crate) fn members_to_write(
        &self,
        scope: u64,
        mapping: &OrderedMap<AnyStr, Value>,
    ) -> CrushResult<Vec<(AnyStr, Value)>> {
        let Some(planned) = self.members.get(&scope) else {
            return changed("a scope that wasn't there when pup examined the value was reached");
        };
        let mut res = Vec::with_capacity(planned.len());
        for (name, value) in mapping.iter() {
            if !self.wants(scope, name) {
                continue;
            }
            match planned.get(name) {
                Some(p) if same_value(p, value) => res.push((name.clone(), value.clone())),
                Some(_) => return changed(&format!("captured variable `${}` was reassigned", name)),
                None => return changed(&format!("captured variable `${}` was declared", name)),
            }
        }
        if res.len() != planned.len() {
            let name = planned.keys().find(|n| !mapping.contains_key(n.as_ref())).unwrap_or(&AnyStr::Borrowed("?"));
            return changed(&format!("captured variable `${}` was removed", name));
        }
        Ok(res)
    }

    /// Errors unless discovery saw the closure `closure`.
    pub(crate) fn check_closure(&self, closure: u64) -> CrushResult<()> {
        if self.closures.contains(&closure) {
            Ok(())
        } else {
            changed("a closure that wasn't there when pup examined the value was reached")
        }
    }

    /// Errors unless discovery saw the scope `scope` as a value.
    pub(crate) fn check_scope_value(&self, scope: &Scope) -> CrushResult<()> {
        // Every scope value discovery reaches is in `whole`, namespaces included.
        if self.whole.contains(&scope.id()) {
            Ok(())
        } else {
            changed("a scope value that wasn't there when pup examined the value was reached")
        }
    }

    /// The table a `table_input_stream` was drained into by discovery, if it was.
    pub(crate) fn drained(&self, stream: u64) -> Option<Arc<Table>> {
        self.drained.get(&stream).cloned()
    }
}

fn changed<T>(what: &str) -> CrushResult<T> {
    data_error(format!(
        "Can't serialize value: {} while it was being sent -- most likely by something \
         running concurrently, otherwise because of a bug in pup's own bookkeeping. What \
         pup would write no longer matches what it checked before starting, so the value \
         was not written.",
        what
    ))
}

/// Whether `a` and `b` are the same value, for `members_to_write`: by identity for
/// anything mutable or shared, by value otherwise. Never touches the filesystem.
fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Command(a), Value::Command(b)) => std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b)),
        (Value::Struct(a), Value::Struct(b)) => a.id() == b.id(),
        (Value::List(a), Value::List(b)) => Arc::ptr_eq(a, b),
        (Value::Dict(a), Value::Dict(b)) => Arc::ptr_eq(a, b),
        (Value::Table(a), Value::Table(b)) => Arc::ptr_eq(a, b),
        (Value::Scope(a), Value::Scope(b)) => a.id() == b.id(),
        (Value::File(a), Value::File(b)) => a == b,
        (Value::Float(a), Value::Float(b)) => a.to_bits() == b.to_bits(),
        (Value::Binary(a), Value::Binary(b)) => a == b,
        (Value::Type(a), Value::Type(b)) => a == b,
        (Value::String(_), Value::String(_))
        | (Value::Integer(_), Value::Integer(_))
        | (Value::Time(_), Value::Time(_))
        | (Value::Duration(_), Value::Duration(_))
        | (Value::Glob(_), Value::Glob(_))
        | (Value::Regex(_), Value::Regex(_))
        | (Value::Bool(_), Value::Bool(_))
        | (Value::Empty, Value::Empty) => a == b,
        // Streams are never planned (see `Discovery::include`).
        _ => false,
    }
}

enum Work {
    Value(Value),
    /// A scope a closure captured, or one linked from it.
    Scope(Scope),
    /// A scope sent as a value, or one linked from it.
    Whole(Scope),
}

/// The state of one `discover` walk -- see this module's doc comment.
pub struct Discovery {
    plan: CapturePlan,
    /// Identities of everything already walked.
    seen: HashSet<u64>,
    /// Every scope in `plan.members`, with all of its members as discovery found them.
    scopes: Vec<(u64, OrderedMap<AnyStr, Value>)>,
    /// Where each of them is in `scopes`.
    index: HashMap<u64, usize>,
    queue: VecDeque<Work>,
    /// Table streams found in ordinary data, drained once `queue` is empty.
    streams: VecDeque<Arc<TableInputStream>>,
}

/// Walks `values` (the value being written, or the cells of one table row) and
/// decides which captured variables to send -- see this module's doc comment.
pub(crate) fn discover<'a>(values: impl IntoIterator<Item = &'a Value>) -> CrushResult<CapturePlan> {
    let mut d = Discovery {
        plan: CapturePlan::default(),
        seen: HashSet::new(),
        scopes: Vec::new(),
        index: HashMap::new(),
        queue: values.into_iter().cloned().map(Work::Value).collect(),
        streams: VecDeque::new(),
    };
    loop {
        while let Some(work) = d.queue.pop_front() {
            match work {
                Work::Value(v) => d.value(v)?,
                Work::Scope(s) => d.scope(s)?,
                Work::Whole(s) => d.whole(s)?,
            }
        }
        match d.streams.pop_front() {
            Some(stream) => d.drain(stream)?,
            None => return Ok(d.plan),
        }
    }
}

impl Discovery {
    /// Queues `value` to be walked.
    pub(crate) fn push(&mut self, value: Value) {
        self.queue.push_back(Work::Value(value));
    }

    /// Records the closure `id`, which captured `env` and may look up `names` in it
    /// (any name at all if `dynamic`).
    pub(crate) fn closure(
        &mut self,
        id: u64,
        env: &Scope,
        names: HashSet<AnyStr>,
        dynamic: bool,
    ) -> CrushResult<()> {
        self.plan.closures.insert(id);
        if dynamic && !self.plan.any_name {
            self.plan.any_name = true;
            for i in 0..self.scopes.len() {
                self.include_all(i)?;
            }
        }
        for name in names {
            if self.plan.names.insert(name.clone()) {
                for i in 0..self.scopes.len() {
                    self.include(i, &name)?;
                }
            }
        }
        self.queue.push_back(Work::Scope(env.clone()));
        Ok(())
    }

    fn first_visit(&mut self, id: u64) -> bool {
        self.seen.insert(id)
    }

    fn value(&mut self, value: Value) -> CrushResult<()> {
        match value {
            Value::Command(c) => {
                if self.first_visit(Arc::as_ptr(&c) as *const () as u64) {
                    c.discover(self)?;
                    self.plan.commands.push(c);
                }
            }
            Value::Struct(s) => {
                if self.first_visit(s.id()) {
                    for (_, v) in s.local_elements() {
                        self.push(v);
                    }
                    if let Some(p) = s.parent() {
                        self.push(Value::Struct(p));
                    }
                }
            }
            Value::List(l) => {
                if self.first_visit(l.id()) {
                    for v in l.iter() {
                        self.push(v);
                    }
                }
            }
            Value::Dict(d) => {
                if self.first_visit(d.id()) {
                    for (k, v) in d.elements() {
                        self.push(k);
                        self.push(v);
                    }
                }
            }
            Value::Table(t) => self.table(&t),
            Value::Scope(s) => self.whole(s)?,
            // Drained by discovery rather than when it is written, so its rows can
            // be searched for closures too -- last, see `discover`.
            Value::TableInputStream(stream) => {
                if self.first_visit(stream.id()) {
                    self.streams.push_back(stream);
                }
            }
            // Bytes hold no closures; drained when written.
            _ => {}
        }
        Ok(())
    }

    fn drain(&mut self, stream: Arc<TableInputStream>) -> CrushResult<()> {
        let mut rows = Vec::new();
        loop {
            match stream.recv() {
                Ok(row) => rows.push(row),
                Err(e) if e.is_disconnected() => break,
                Err(e) => return Err(e),
            }
        }
        let table = Arc::new(Table::from((ColumnType::materialize(stream.types())?, rows)));
        self.table(&table);
        self.plan.drained.insert(stream.id(), table);
        Ok(())
    }

    fn table(&mut self, table: &Arc<Table>) {
        if self.first_visit(table.id()) {
            for i in 0..table.len() {
                if let Ok(row) = table.row(i) {
                    for v in row.into_cells() {
                        self.push(v);
                    }
                }
            }
        }
    }

    /// The scopes `parent`, `calling` and `uses` link `data` to.
    fn links(data: ScopeData) -> impl Iterator<Item = Scope> {
        data.parent_scope.into_iter().chain(data.calling_scope).chain(data.uses)
    }

    /// `scope` is sent as a value: it and every scope linked from it send all of
    /// their members, since looking a name up in a scope value consults its links too.
    fn whole(&mut self, scope: Scope) -> CrushResult<()> {
        // A namespace is written as its path, without links or members.
        if !self.plan.whole.insert(scope.id()) || scope.full_path().is_ok() {
            return Ok(());
        }
        self.queue.extend(Self::links(scope.export()?).map(Work::Whole));
        match self.index.get(&scope.id()) {
            Some(&i) => self.include_all(i),
            None => {
                self.queue.push_back(Work::Scope(scope));
                Ok(())
            }
        }
    }

    fn scope(&mut self, scope: Scope) -> CrushResult<()> {
        let id = scope.id();
        if self.index.contains_key(&id) || scope.full_path().is_ok() {
            return Ok(());
        }
        let mut data = scope.export()?;
        // Not a captured variable: ordinary data.
        if let Some(v) = data.return_value.take() {
            self.push(v);
        }
        let mapping = std::mem::take(&mut data.mapping);
        self.queue.extend(Self::links(data).map(Work::Scope));
        self.plan.members.insert(id, HashMap::new());
        let i = self.scopes.len();
        self.scopes.push((id, mapping));
        self.index.insert(id, i);
        if self.plan.any_name || self.plan.whole.contains(&id) {
            self.include_all(i)
        } else {
            let names: Vec<AnyStr> = self.scopes[i].1.keys().filter(|n| self.plan.names.contains(n.as_ref())).cloned().collect();
            for name in names {
                self.include(i, &name)?;
            }
            Ok(())
        }
    }

    fn include_all(&mut self, i: usize) -> CrushResult<()> {
        let names: Vec<AnyStr> = self.scopes[i].1.keys().cloned().collect();
        for name in names {
            self.include(i, &name)?;
        }
        Ok(())
    }

    /// Plans to send member `name` of `self.scopes[i]`, if it has one.
    fn include(&mut self, i: usize, name: &AnyStr) -> CrushResult<()> {
        let (id, mapping) = &self.scopes[i];
        let Some(value) = mapping.get(name.as_ref()) else {
            return Ok(());
        };
        let planned = self.plan.members.get_mut(id).expect("every scope in `scopes` is planned");
        if planned.contains_key(name) {
            return Ok(());
        }
        if let Value::TableInputStream(_) | Value::BinaryInputStream(_) = value {
            let why = if self.plan.names.contains(name) {
                format!(
                    "a closure being sent uses the name `{}` (pup doesn't tell a closure's own \
                     parameters and local variables apart from the variables it captures)",
                    name
                )
            } else if self.plan.any_name {
                "a closure being sent looks variables up by name at runtime ($var, eval, source \
                 or __current_scope__), so every variable it can see is sent"
                    .to_string()
            } else {
                "it is in a scope value being sent (or in a scope linked from one), all of whose \
                 variables are sent"
                    .to_string()
            };
            return data_error(format!(
                "Can't send variable `${}`: it holds a stream (`{}`), and a closure can't capture \
                 a stream from its environment. It is captured because {}. To pass a stream to a \
                 closure that runs elsewhere, pipe it in as the closure's input instead, e.g. \
                 `${} | $users.me.do {{...}}`.",
                name,
                value.value_type(),
                why,
                name,
            ));
        }
        planned.insert(name.clone(), value.clone());
        self.push(value.clone());
        Ok(())
    }
}
