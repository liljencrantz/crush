/*!
Which members of each scope pup writes.

A closure is written with its captured scope (`Closure::parent_scope`) and every
scope linked from it, but only with the members its body can look up there (see
`Closure`'s `referenced_names`), not everything declared in them: writing a member
also drains it if it's a stream, so an unrelated variable visible to the closure
would otherwise be consumed just by sending the closure.

Which members a scope needs is only known once every closure that captures it has
been found, and one may be found anywhere in the value, even after the scope itself
was written -- a helper closure stored in an inner scope can use a variable of an
outer one that was already written without it. `serialize_graph` (in `mod.rs`)
therefore first walks the value with dry runs, which write nothing anywhere and never
drain a stream, collecting what every closure asks for, until a run asks for nothing
that run had already left out; only then is the value written for real, with that
final selection.

A scope with nothing asked of it gets no members at all: a scope is only reached
through another scope's links (its `parent`, `uses` or `calling` scope), by a closure,
or as a scope value. A scope value (`Value::Scope`) is written whole, as are the
scopes it can look names up in, since anything with the value can read any of them.
*/

use crate::lang::any_str::AnyStr;
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueType};
use crate::util::identity_arc::Identity;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(crate) struct ScopeMembers {
    /// By scope id: the members asked for so far, `None` meaning all of them.
    wanted: HashMap<u64, Option<HashSet<AnyStr>>>,
    /// By scope id, for every scope whose members this run already wrote: the members
    /// it has that were left out.
    omitted: HashMap<u64, HashSet<AnyStr>>,
    /// Whether this run asked for a member its scope was already written without --
    /// what it wrote is incomplete, see `serialize_graph`.
    pub(crate) stale: bool,
    /// Set by a dry run that met a stream that may hold a closure or a scope: dry runs
    /// can't see inside a stream without draining it, so the real run writes every
    /// member of every scope, as pup did before it selected any.
    pub(crate) unfiltered: bool,
}

impl ScopeMembers {
    /// Starts another run with everything asked for so far.
    pub(crate) fn restart(&mut self) {
        self.omitted.clear();
        self.stale = false;
    }

    /// Asks for members `names` of every scope a closure captured with `env` looks
    /// names up in -- in all of them rather than only where each name resolves, which
    /// is never too few, and never more than needed but for a name shadowed by another
    /// scope.
    pub(crate) fn want_names(&mut self, env: &Scope, names: &HashSet<AnyStr>) {
        for scope in written_scopes(env, false) {
            let wanted = self.wanted.entry(scope.id()).or_insert_with(|| Some(HashSet::new()));
            let Some(wanted) = wanted else { continue };
            let omitted = self.omitted.get(&scope.id());
            for name in names {
                if wanted.insert(name.clone()) && omitted.is_some_and(|o| o.contains(name)) {
                    self.stale = true;
                }
            }
        }
    }

    /// Asks for every member of `scope` and of every scope it is linked to.
    pub(crate) fn want_all(&mut self, scope: &Scope) {
        for scope in written_scopes(scope, true) {
            let was_all = matches!(self.wanted.insert(scope.id(), None), Some(None));
            if !was_all && self.omitted.get(&scope.id()).is_some_and(|o| !o.is_empty()) {
                self.stale = true;
            }
        }
    }

    /// The members of scope `id` to write, out of all of its `members`.
    pub(crate) fn select(&mut self, id: u64, members: Vec<(AnyStr, Value)>) -> Vec<(AnyStr, Value)> {
        if self.unfiltered {
            return members;
        }
        let wanted = self.wanted.get(&id);
        let (keep, omit): (Vec<_>, Vec<_>) = members.into_iter().partition(|(name, _)| match wanted {
            Some(None) => true,
            Some(Some(names)) => names.contains(name),
            None => false,
        });
        self.omitted.insert(id, omit.into_iter().map(|(name, _)| name).collect());
        keep
    }
}

/// `scope` and every scope reached from it through `uses` and `parent` links (and
/// `calling` ones, if `with_calling`) -- the ones `Scope::get` looks names up in --
/// whose members pup writes: not one it writes as just its path (see
/// `Scope::serialize`), whose members are the reading side's own.
fn written_scopes(scope: &Scope, with_calling: bool) -> Vec<Scope> {
    let mut seen = HashSet::new();
    let mut todo = vec![scope.clone()];
    let mut res = Vec::new();
    while let Some(scope) = todo.pop() {
        if !seen.insert(scope.id()) || scope.full_path().is_ok() {
            continue;
        }
        let Ok(data) = scope.export() else { continue };
        todo.extend(data.uses);
        todo.extend(data.parent_scope);
        if with_calling {
            todo.extend(data.calling_scope);
        }
        res.push(scope);
    }
    res
}

/// Whether a value of type `t` may hold a closure or a scope value anywhere inside it
/// -- i.e. whether which scope members pup writes can matter for it at all.
pub(crate) fn may_hold_scopes(t: &ValueType) -> bool {
    match t {
        ValueType::Command | ValueType::Struct | ValueType::Scope | ValueType::Any => true,
        ValueType::List(element) => may_hold_scopes(element),
        ValueType::Dict(key, value) => may_hold_scopes(key) || may_hold_scopes(value),
        ValueType::Table(columns)
        | ValueType::TableInputStream(columns)
        | ValueType::TableOutputStream(columns) => columns.iter().any(|c| may_hold_scopes(&c.cell_type)),
        ValueType::OneOf(types) => types.iter().any(may_hold_scopes),
        ValueType::String
        | ValueType::Integer
        | ValueType::Time
        | ValueType::Duration
        | ValueType::Glob
        | ValueType::Regex
        | ValueType::File
        | ValueType::Bool
        | ValueType::Float
        | ValueType::Empty
        | ValueType::BinaryInputStream
        | ValueType::Binary
        | ValueType::Type => false,
    }
}
