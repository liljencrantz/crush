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
3. A captured variable that would be sent and holds a stream -- itself, or anywhere
   inside it (a struct field, a list/dict element, a table cell, at any depth) -- is
   an error, whether or not the closure it belongs to really uses it. Sending it
   would consume the caller's stream, and a closure is sent where nothing could
   carry the stream's data after it anyway (`write_pup_command`). Pipe it in as the
   closure's input instead. Telling is immediate -- it is the value's type -- and
   reads nothing from the stream. A stream in *ordinary* data (the value being
   written, outside any captured scope) is fine: it is sent after the value, never
   drained, see `stream_mux`.

Discovery never looks inside a stream: its rows don't exist yet, and may never end.
So a closure reachable only through a stream's rows isn't found here, and the names
it refers to don't join the value's set. That costs nothing a row needs: every row
of a stream is sent as its own frame, with its own discovery
(`stream_mux::serialize_row`), which does find the closures in that row and sends
what they refer to. What is lost is only sharing: a scope such a closure captured
is sent with that row, as its own copy, not as the same scope as elsewhere in the
value -- as was always the case for a top-level stream's rows. It also means
nothing discovery does can consume a stream, so a write refused for any reason
leaves every stream in the value unread.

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
use crate::lang::data::table::Table;
use crate::lang::command::Command;
use crate::lang::errors::{CrushResult, data_error};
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
    /// A value, and the captured variable it was reached through, if any -- see
    /// `Discovery::value`.
    Value(Value, Option<AnyStr>),
    /// A scope a closure captured, or one linked from it.
    Scope(Scope),
    /// A scope sent as a value, or one linked from it.
    Whole(Scope),
}

/// The state of one `discover` walk -- see this module's doc comment.
pub struct Discovery {
    plan: CapturePlan,
    /// Identities of everything already walked as ordinary data...
    seen: HashSet<u64>,
    /// ...and as part of a captured variable. Something reached both ways is walked
    /// both ways (at most twice): only the second walk refuses a stream in it.
    seen_captured: HashSet<u64>,
    /// The captured variable the value being walked was reached through, if any;
    /// what `push` passes on to what it queues.
    current: Option<AnyStr>,
    /// Every scope in `plan.members`, with all of its members as discovery found them.
    scopes: Vec<(u64, OrderedMap<AnyStr, Value>)>,
    /// Where each of them is in `scopes`.
    index: HashMap<u64, usize>,
    queue: VecDeque<Work>,
}

/// Walks `values` (the value being written, or the cells of one table row) and
/// decides which captured variables to send -- see this module's doc comment.
pub(crate) fn discover<'a>(values: impl IntoIterator<Item = &'a Value>) -> CrushResult<CapturePlan> {
    let mut d = Discovery {
        plan: CapturePlan::default(),
        seen: HashSet::new(),
        seen_captured: HashSet::new(),
        current: None,
        scopes: Vec::new(),
        index: HashMap::new(),
        queue: values.into_iter().cloned().map(|v| Work::Value(v, None)).collect(),
    };
    while let Some(work) = d.queue.pop_front() {
        match work {
            Work::Value(v, through) => {
                d.current = through;
                d.value(v)?;
                d.current = None;
            }
            Work::Scope(s) => d.scope(s)?,
            Work::Whole(s) => d.whole(s)?,
        }
    }
    Ok(d.plan)
}

impl Discovery {
    /// Queues `value` to be walked, as part of whatever the value being walked now
    /// is part of.
    pub(crate) fn push(&mut self, value: Value) {
        self.queue.push_back(Work::Value(value, self.current.clone()));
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

    /// Whether the value `id` still needs walking: as ordinary data, unless it was
    /// already walked either way; as part of a captured variable, unless it was
    /// already walked that way.
    fn first_visit(&mut self, id: u64) -> bool {
        if self.current.is_some() {
            self.seen_captured.insert(id)
        } else {
            !self.seen_captured.contains(&id) && self.seen.insert(id)
        }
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
                    for (_, v) in s.local_elements().into_iter().chain(s.field_defaults()) {
                        self.push(v);
                    }
                    if let Some(c) = s.class() {
                        self.push(Value::Struct(c));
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
            // Never read from: its rows don't exist yet and may never end. In
            // ordinary data it's sent after the value (see `stream_mux`), its rows
            // getting a discovery of their own then; inside a captured variable it
            // can't be sent at all -- which its type alone says, without reading it.
            Value::TableInputStream(_) | Value::BinaryInputStream(_) => {
                if let Some(name) = self.current.clone() {
                    return data_error(format!(
                        "Can't send variable `${}`: it holds a stream (`{}`) inside it, and a \
                         closure can't capture a stream from its environment, not even inside a \
                         struct, list, dict or table. It is captured because {}. To pass a stream \
                         to a closure that runs elsewhere, pipe it in as the closure's input \
                         instead, e.g. `${} | $users.me.do {{...}}`.",
                        name,
                        value.value_type().brief(),
                        self.why(&name),
                        name,
                    ));
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Why the captured variable `name` is sent, for an error refusing it.
    fn why(&self, name: &str) -> String {
        if self.plan.names.contains(name) {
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
        }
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
            let why = self.why(name);
            return data_error(format!(
                "Can't send variable `${}`: it holds a stream (`{}`), and a closure can't capture \
                 a stream from its environment. It is captured because {}. To pass a stream to a \
                 closure that runs elsewhere, pipe it in as the closure's input instead, e.g. \
                 `${} | $users.me.do {{...}}`.",
                name,
                value.value_type().brief(),
                why,
                name,
            ));
        }
        planned.insert(name.clone(), value.clone());
        let value = value.clone();
        self.queue.push_back(Work::Value(value, Some(name.clone())));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::serialization::{Serializable, new_serialization_state};
    use crate::lang::state::scope::ScopeType;

    /// A captured variable reassigned between discovery and the write fails the write.
    /// (A script can't hit that window reliably any more: discovery used to drain a
    /// stream in the value, which a test could make slow. It reads none now.)
    #[test]
    fn a_variable_changed_between_discovery_and_the_write_fails_it() {
        let root = Scope::create_root();
        let s = root.create_child(&root, ScopeType::Block);
        s.declare("v", Value::from(1i128)).unwrap();
        let value = Value::Scope(s.clone());
        let plan = discover([&value]).unwrap();
        s.set("v", Value::from(2i128)).unwrap();
        let mut state = new_serialization_state(plan);
        let mut elements = Vec::new();
        let Err(e) = value.serialize(&mut elements, &mut state) else {
            panic!("the write should have failed");
        };
        assert!(e.message().contains("captured variable `$v` was reassigned"), "{}", e.message());
    }

    /// Discovery never reads a stream: neither one in ordinary data nor a captured
    /// one it refuses.
    #[test]
    fn discovery_reads_no_stream() {
        use crate::lang::data::table::{ColumnType, Row};
        use crate::lang::pipe::streams;
        use crate::lang::value::ValueType;
        let (output, input) = streams(vec![ColumnType::new("value", ValueType::Integer, "")]).unwrap();
        output.send(Row::new(vec![Value::from(1i128)])).unwrap();
        let stream = Value::TableInputStream(Arc::new(input.clone()));
        let root = Scope::create_root();
        let s = root.create_child(&root, ScopeType::Block);
        s.declare("held", Value::Struct(crate::lang::data::r#struct::Struct::new(vec![("t", stream.clone())], None))).unwrap();
        // Ordinary data: fine.
        assert!(discover([&stream]).is_ok());
        // Nested in a captured variable: refused.
        let Err(e) = discover([&Value::Scope(s)]) else {
            panic!("a stream nested in a captured variable should be refused");
        };
        assert!(e.message().starts_with("Can't send variable `$held`: it holds a stream"), "{}", e.message());
        // And the stream's one row is still there.
        assert!(input.recv_timeout(chrono::Duration::milliseconds(100)).is_ok());
    }
}
