use arcstr::ArcStr;
use crate::lang::any_str::AnyStr;
use crate::lang::data::binary::{BinaryReader, binary_channel};
use crate::lang::data::dict::Dict;
use crate::lang::data::list::List;
use crate::lang::data::r#struct::{Struct, StructKind};
use crate::lang::data::table::{ColumnType, Row};
use crate::lang::ast::source::Source;
use crate::lang::errors::{
    CrushError, CrushErrorType, CrushResult, crush_error_type_from_code, data_error, error,
};
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::warning::{LogLevel, Warning};
use crate::lang::pipe::streams;
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueType};
use crossbeam::channel::{Receiver, Sender};
use model::Element;
use model::SerializedValue;
use prost::Message;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

pub mod capture;
mod dict_serializer;
mod integer_serializer;
mod list_serializer;
mod scope_serializer;
pub(crate) mod stream_mux;
mod string_serializer;
mod struct_serializer;
mod table_serializer;
mod tracked_string_serializer;
mod value_serializer;
mod value_type_serializer;

#[cfg(test)]
mod proto_roundtrip_tests;

#[cfg(test)]
mod hostile_element_graph_tests;

#[cfg(test)]
mod writer_reader_symmetry_tests;

#[cfg(test)]
mod stream_mux_tests;

#[cfg(test)]
mod stream_control_tests;

pub mod model {
    include!(concat!(env!("OUT_DIR"), "/model.rs"));
}

/// A simple value as a key of `SerializationState::values`, the elements already written
/// for each distinct simple value. Stricter than `Value`'s own equality, which calls an
/// integer and a float equal when they are numerically (`1 == 1.0`), and `-0.0` equal to
/// `0.0`: two values are one key only if they are the same kind of value and equal, and
/// two floats only if their bits are. Otherwise the second would be written as a
/// reference to the first, and read back as it. (Equal bits make equal `Value`s, which
/// hash alike.)
pub struct PupValueKey(pub Value);

impl PartialEq for PupValueKey {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Value::Float(a), Value::Float(b)) => a.to_bits() == b.to_bits(),
            (a, b) => std::mem::discriminant(a) == std::mem::discriminant(b) && a == b,
        }
    }
}

impl Eq for PupValueKey {}

impl std::hash::Hash for PupValueKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::mem::discriminant(&self.0).hash(state);
        self.0.hash(state);
    }
}

pub struct SerializationState {
    pub with_id: HashMap<u64, usize>,
    pub values: HashMap<PupValueKey, usize>,
    /// How many `nested` calls are currently on the stack -- see `nested`.
    depth: usize,
    /// The writing-side mirrors of `DeserializationState`'s `linking`,
    /// `link_depth` and `deferred` (keyed by the element index each struct/scope
    /// is written at, which is the id the reader will know it by) -- see
    /// `MAX_SERIALIZATION_DEPTH`.
    linking: HashSet<usize>,
    link_depth: HashMap<usize, usize>,
    deferred: Vec<DeferredWrite>,
    /// The writing-side mirror of `DeserializationState::building`.
    pub(crate) building: HashSet<usize>,
    /// Test-only instrumentation, see `Trace`.
    trace: Option<Trace>,
    /// Which captured variables to write, see `capture`.
    pub(crate) capture: capture::CapturePlan,
    /// Streams found in the value, to be sent out of band after it -- `None` if
    /// this value can't carry any, see `stream_mux::StreamCollector`.
    pub(crate) streams: Option<stream_mux::StreamCollector>,
    /// Struct types already written, by the address of their shared `Arc`, with the
    /// element index each was written at -- see `value_type_serializer`. Holds the
    /// `Arc` itself too, so the address can't be freed and reused while writing.
    pub(crate) struct_types: HashMap<usize, (std::sync::Arc<types::StructType>, usize)>,
}

/// A mutable value (with the element index it is written at) whose links, if any, are
/// written but whose contents aren't yet -- the writing-side counterpart of
/// `DeferredFill`, see `SerializationState::write_or_defer`. Carries the
/// contents as they were snapshotted when the node was first reached.
pub(crate) enum DeferredWrite {
    Struct {
        idx: usize,
        members: Vec<(AnyStr, Value)>,
    },
    List {
        idx: usize,
        values: Vec<Value>,
    },
    Dict {
        idx: usize,
        pairs: Vec<(Value, Value)>,
    },
    Scope {
        idx: usize,
        return_value: Option<Value>,
        /// Each variable, with its declared type where it has one that may differ from
        /// its value's (`ScopeData::declared_types`).
        members: Vec<(AnyStr, Value, Option<ValueType>)>,
    },
}

/// Records, in order, every struct/scope/list/dict element first reached (its
/// element index, and the nesting depth it was reached at), and the deepest
/// nesting reached at all. Collected identically by the writer and the reader
/// when enabled (only by tests): for "whatever pup writes it can read back" to
/// hold *structurally*, the two traces of any value must be identical -- see
/// `MAX_SERIALIZATION_DEPTH`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Trace {
    pub(crate) first_visits: Vec<(usize, usize)>,
    pub(crate) max_depth: usize,
}

/// Why one link of the struct-parent / scope-link graph is rejected -- see
/// `check_link`, which both the writer and the reader run, on the same links in
/// the same order.
enum LinkViolation {
    Cycle,
    TooLong,
}

/// Records the link `from -> to` (element ids) in `link_depth` and checks it --
/// see `DeserializationState::check_link` for what is checked and why. Shared by
/// both sides so they accept exactly the same link graphs.
fn check_link(
    linking: &HashSet<usize>,
    link_depth: &mut HashMap<usize, usize>,
    from: usize,
    to: usize,
) -> Result<(), LinkViolation> {
    if linking.contains(&to) {
        return Err(LinkViolation::Cycle);
    }
    let to_depth = link_depth.get(&to).copied().unwrap_or(0);
    let entry = link_depth.entry(from).or_insert(0);
    *entry = (*entry).max(to_depth + 1);
    if *entry > MAX_LINK_DEPTH {
        return Err(LinkViolation::TooLong);
    }
    Ok(())
}

impl SerializationState {
    /// Records that the struct/scope/list/dict written at `idx` was just reached
    /// for the first time -- see `Trace`.
    pub(crate) fn trace_first_visit(&mut self, idx: usize) {
        if let Some(t) = &mut self.trace {
            t.first_visits.push((idx, self.depth));
        }
    }

    pub(crate) fn deferred_mark(&self) -> usize {
        self.deferred.len()
    }

    /// Marks the struct/scope written at `idx` as resolving its links -- see
    /// `DeserializationState::linking`. Paired with `end_linking`.
    pub(crate) fn begin_linking(&mut self, idx: usize) {
        self.linking.insert(idx);
    }

    pub(crate) fn end_linking(&mut self, idx: usize) {
        self.linking.remove(&idx);
    }

    /// The writing-side `DeserializationState::check_link`: the same check, on the
    /// same links, in the same order -- so pup refuses to write any link graph
    /// the reader would refuse to read (rather than only discovering that on the
    /// far side).
    pub(crate) fn check_link(&mut self, from: usize, to: usize) -> CrushResult<()> {
        match check_link(&self.linking, &mut self.link_depth, from, to) {
            Ok(()) => Ok(()),
            Err(LinkViolation::Cycle) => {
                data_error("Value has a cyclic struct parent or scope link, which pup can't serialize")
            }
            Err(LinkViolation::TooLong) => data_error(format!(
                "Value has a struct parent or scope chain longer than {} links, too long to serialize with pup",
                MAX_LINK_DEPTH
            )),
        }
    }

    /// The writing-side `DeserializationState::fill_or_defer`, called by
    /// `Struct`/`Scope::serialize` once a node's links are written, with the
    /// `deferred_mark` it took on entry: if some node is still writing its links,
    /// queues this node's members; otherwise writes every member queued since
    /// `mark`, in queue order, then truncates the queue back to `mark`. Exactly
    /// what the reader does when reading them, for exactly the same reasons --
    /// see `MAX_SERIALIZATION_DEPTH`.
    pub(crate) fn write_or_defer(
        &mut self,
        mark: usize,
        write: DeferredWrite,
        elements: &mut Vec<Element>,
    ) -> CrushResult<()> {
        self.deferred.push(write);
        self.write_deferred(mark, elements)
    }

    /// Whether contents are being queued rather than written: while any node is
    /// writing its links, or any class or mixin is being written -- see
    /// `DeserializationState::deferring`.
    fn deferring(&self) -> bool {
        !self.linking.is_empty() || !self.building.is_empty()
    }

    /// Unless contents are still being queued, writes every entry queued since `mark`,
    /// in queue order, then truncates the queue back to `mark` -- the drain half of
    /// `write_or_defer`, also run by a class or mixin once it is written, which queues
    /// nothing of its own.
    pub(crate) fn write_deferred(&mut self, mark: usize, elements: &mut Vec<Element>) -> CrushResult<()> {
        if self.deferring() {
            return Ok(());
        }
        let mut next = mark;
        while next < self.deferred.len() {
            // Every nested drain truncates back to its own mark before returning,
            // so this entry is still ours; take its members out of it rather than
            // cloning them.
            let write = std::mem::replace(
                &mut self.deferred[next],
                DeferredWrite::Struct { idx: usize::MAX, members: Vec::new() },
            );
            next += 1;
            match write {
                DeferredWrite::Struct { idx, members } => {
                    struct_serializer::write_struct_members(idx, members, elements, self)?
                }
                DeferredWrite::Scope { idx, return_value, members } => {
                    scope_serializer::write_scope_members(idx, return_value, members, elements, self)?
                }
                DeferredWrite::List { idx, values } => {
                    list_serializer::write_list_elements(idx, values, elements, self)?
                }
                DeferredWrite::Dict { idx, pairs } => {
                    dict_serializer::write_dict_elements(idx, pairs, elements, self)?
                }
            }
        }
        self.deferred.truncate(mark);
        Ok(())
    }

    /// Runs `f` one level deeper, failing cleanly once `MAX_SERIALIZATION_DEPTH`
    /// levels are already on the stack -- the writing-side counterpart to
    /// `DeserializationState::nested`, guarding the same edges, so that pup never
    /// writes a value too deep for it to read back.
    pub(crate) fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> CrushResult<T>) -> CrushResult<T> {
        self.enter()?;
        let res = f(self);
        self.leave();
        res
    }

    /// `nested`'s two halves, for `ClosureSerializer` -- see
    /// `DeserializationState::enter`.
    pub(crate) fn enter(&mut self) -> CrushResult<()> {
        if self.depth >= MAX_SERIALIZATION_DEPTH {
            return data_error(format!(
                "Value is nested more than {} levels deep, too deep to serialize with pup",
                MAX_SERIALIZATION_DEPTH
            ));
        }
        self.depth += 1;
        if let Some(t) = &mut self.trace {
            t.max_depth = t.max_depth.max(self.depth);
        }
        Ok(())
    }

    pub(crate) fn leave(&mut self) {
        self.depth -= 1;
    }
}

pub struct DeserializationState {
    pub env: Scope,
    pub values: HashMap<usize, Value>,
    pub lists: HashMap<usize, Arc<List>>,
    /// Memoized `ValueType`s by element id, with their size in type nodes -- see
    /// `value_type_serializer::deserialize_value_type_sized`.
    pub types: HashMap<usize, (ValueType, usize)>,
    /// Same, for `ColumnType`s.
    pub(crate) column_types: HashMap<usize, (ColumnType, usize)>,
    /// Memoized commands by element id.
    pub(crate) commands: HashMap<usize, crate::lang::command::Command>,
    /// Type nodes built so far, and the most this deserialization may build --
    /// see `charge_type_nodes`.
    type_nodes: usize,
    type_node_budget: usize,
    pub dicts: HashMap<usize, Arc<Dict>>,
    pub structs: HashMap<usize, Struct>,
    pub scopes: HashMap<usize, Scope>,
    /// How many `nested` calls are currently on the stack -- see `nested`.
    depth: usize,
    /// Structs/scopes whose own links (a struct's `parent`; a scope's `parent`,
    /// `calling` and `uses`) are being resolved right now -- see `check_link`.
    pub(crate) linking: HashSet<usize>,
    /// For each already-linked struct/scope: the longest link chain hanging off
    /// it -- see `check_link`.
    pub(crate) link_depth: HashMap<usize, usize>,
    /// Structs/scopes/lists/dicts whose contents are still to be filled in -- see
    /// `fill_or_defer`.
    deferred: Vec<DeferredFill>,
    /// Classes and mixins being read, and instances whose class is being read: nodes
    /// that don't exist yet, since they are immutable (an instance's class is), so
    /// nothing may refer to them -- see `struct_serializer::deserialize_frozen`.
    pub(crate) building: HashSet<usize>,
    /// Every class, mixin and instance read, each once, in the order created: what
    /// `validate` checks the types of once the whole value is read.
    pub(crate) typed_structs: Vec<Struct>,
    /// Test-only instrumentation, see `Trace`.
    trace: Option<Trace>,
    /// Streams declared by the value, whose data follows it out of band -- `None`
    /// if this value can't hold any, see `stream_mux::SinkCollector`.
    pub(crate) streams: Option<stream_mux::SinkCollector>,
}

/// A mutable value -- a data struct, instance, scope, list or dict -- (with its element
/// id) whose links, if any, are final but whose contents haven't been deserialized yet --
/// see `DeserializationState::fill_or_defer`.
#[derive(Clone)]
pub(crate) enum DeferredFill {
    Struct(usize, Struct),
    Scope(usize, Scope),
    List(usize, Arc<List>),
    Dict(usize, Arc<Dict>),
}

/// How deeply nested a value `$pup.to` & co. will serialize. Counted the same way
/// as `MAX_DESERIALIZATION_DEPTH` (one level per nested value or type, struct
/// parent, scope link, bound command or closure-syntax level).
///
/// "Anything pup writes it can read back" holds because the writer runs *the
/// reader's own traversal algorithm*, not merely one that happens to agree with
/// it on the shapes tried so far. The reader is not plain recursion: a
/// struct/scope's links are resolved first, as member-less skeletons (recursing
/// through links only), and members are filled afterwards through a mark-bounded
/// queue (`DeserializationState::fill_or_defer`). A writer that simply recursed
/// into everything as it went disagreed with that on any value where a link
/// target's members share elements with something reached later -- one shape at a
/// time (struct parents, then the re-entrant drain, then scopes with several
/// links), each fixed by aligning one more ordering. Instead, the writer now does
/// exactly what the reader will:
///
/// - The same memoization: a struct/scope/list/dict is cached before anything it
///   refers to is visited, on both sides (`with_id` / `structs`, `scopes`, ...),
///   and every element the writer refers to twice is one the reader memoizes (or
///   a leaf: strings, sources). Elements the reader memoizes but the writer
///   doesn't (commands, types) are written afresh each time, so never shared.
/// - The same child order everywhere, and nesting guards on the same edges (the
///   writer's `Value` guard also counts cache hits, which only makes it deeper).
/// - The same two phases for links: `Struct`/`Scope::serialize` take a mark,
///   write the links (parent; scope parent, calling, uses) with the node marked
///   as linking (`begin_linking`), and queue members while any node is linking
///   (`write_or_defer`); once no node is, they write every member queued since
///   their own mark, in queue order. Both sides' queues therefore hold the same
///   nodes in the same order at every step, so each drain writes exactly what the
///   reader's corresponding drain will read, at the same depth.
/// - The same link checks (`check_link`), on the same links in the same order,
///   so the writer refuses any link graph the reader would.
///
/// By induction over the traversal, each element is then first reached at the
/// same point, at the same depth (or, for the writer, deeper), on both sides: the
/// reader never nests deeper than the writer did, whatever the shape.
/// `writer_reader_symmetry_tests` checks exactly that with a `Trace` of both
/// sides (identical first-visit order and depth), on random value graphs as well
/// as the shapes that used to break. The reading cap is still twice this, as
/// margin. Serialization runs on a `PUP_STACK_SIZE` thread (`on_pup_stack`), so
/// this is a limit on what pup supports, not on stack.
pub(crate) const MAX_SERIALIZATION_DEPTH: usize = 1000;

/// How deep the pup deserializer may recurse through element references. Every
/// element index in a `SerializedValue` comes straight off the wire, so without a
/// cap a self-referential element (a list type whose element type is itself, a
/// bound command bound to itself) recurses until the stack overflows -- and so
/// does a merely absurdly deep, acyclic one. Deserialization runs on a
/// `PUP_STACK_SIZE` thread, which this many levels of the most stack-hungry shape
/// fit in comfortably even in an unoptimized build -- see `PUP_STACK_SIZE`.
pub(crate) const MAX_DESERIALIZATION_DEPTH: usize = 2 * MAX_SERIALIZATION_DEPTH;

/// The stack every pup (de)serialization of a single value runs on
/// (`on_pup_stack`), and every table-stream reader/writer thread. Both recurse
/// once per nesting level, and an unoptimized build spends up to ~30 KiB of stack
/// per level, so the 2 MiB a Rust thread gets by default would overflow long
/// before `MAX_DESERIALIZATION_DEPTH`. Measured: every hostile shape in
/// `hostile_element_graph_tests` hits the cap without overflowing on 64 MiB, and
/// overflows on 32 MiB, so this leaves 4x headroom. The memory is only reserved,
/// not committed: a shallow value touches no more of it than of a normal stack.
///
/// Not compatible with `crate::native_hardening::harden_resource_limits`: on
/// Linux that caps `RLIMIT_AS` at 128 MiB, less than this one stack's
/// reservation, so a process that did both would fail to spawn any pup thread.
/// Nothing does both today -- the native commands that harden themselves use
/// `crush-restricted-lang`'s own wire reader, not this module -- but whoever
/// combines them needs to shrink this (or exempt it from that limit) first.
pub(crate) const PUP_STACK_SIZE: usize = 256 << 20;

/// The longest struct-parent / scope-link chain a deserialized value may contain.
/// Separate from (and lower than) the recursion cap: these chains are walked
/// recursively at *runtime* (`Struct::get`, `Scope::get`, `do_break`, ...) on
/// whatever ordinary thread uses the value, not on a pup thread.
pub(crate) const MAX_LINK_DEPTH: usize = 256;

/// Runs `f` -- one value's (de)serialization -- on a fresh thread with a
/// `PUP_STACK_SIZE` stack, see that constant. Blocks until it's done.
pub(crate) fn on_pup_stack<T: Send>(f: impl FnOnce() -> CrushResult<T> + Send) -> CrushResult<T> {
    thread::scope(|scope| {
        let handle = thread::Builder::new()
            .name("pup".to_string())
            .stack_size(PUP_STACK_SIZE)
            .spawn_scoped(scope, f)?;
        match handle.join() {
            Ok(res) => res,
            Err(_) => error("pup: (de)serialization thread panicked"),
        }
    })
}

/// The type-node budget of a deserialization: this many per element on the wire,
/// but never less than `MIN_TYPE_NODE_BUDGET` -- see
/// `DeserializationState::charge_type_nodes`.
const TYPE_NODES_PER_ELEMENT: usize = 16;
const MIN_TYPE_NODE_BUDGET: usize = 1 << 16;

impl DeserializationState {
    /// Runs `f` one level deeper, failing cleanly instead once
    /// `MAX_DESERIALIZATION_DEPTH` levels are already on the stack. Every
    /// deserializer that can recurse back into itself through another element --
    /// directly or via another type's deserializer -- wraps its body in this, so
    /// every cycle in the element graph passes through at least one of them.
    pub(crate) fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> CrushResult<T>) -> CrushResult<T> {
        self.enter()?;
        let res = f(self);
        self.leave();
        res
    }

    /// `nested`'s two halves, for a caller whose recursion can't be expressed as
    /// a closure over the state alone (`ClosureDeserializer`, which holds the
    /// state behind its own `&mut`). Every successful `enter` must be paired with
    /// exactly one `leave`.
    pub(crate) fn enter(&mut self) -> CrushResult<()> {
        if self.depth >= MAX_DESERIALIZATION_DEPTH {
            return data_error(format!(
                "pup value is nested more than {} levels deep (or refers to itself)",
                MAX_DESERIALIZATION_DEPTH
            ));
        }
        self.depth += 1;
        if let Some(t) = &mut self.trace {
            t.max_depth = t.max_depth.max(self.depth);
        }
        Ok(())
    }

    pub(crate) fn leave(&mut self) {
        self.depth -= 1;
    }

    /// Records that the struct/scope/list/dict element `id` was just reached for
    /// the first time -- see `Trace`.
    pub(crate) fn trace_first_visit(&mut self, id: usize) {
        if let Some(t) = &mut self.trace {
            t.first_visits.push((id, self.depth));
        }
    }

    /// Checks one link (`from` -> `to`, element ids) of the struct-parent or
    /// scope-parent/calling/uses graph, both of which the runtime walks
    /// recursively (`Struct::get`, `Scope::get`, `do_break`, ...) on the
    /// assumption that they are acyclic and shallow. At runtime those links only
    /// ever point at scopes/structs that already existed (a new child's parent, a
    /// caller); only deserialization can point them at arbitrary targets, so this
    /// is where that assumption has to be enforced.
    ///
    /// Both deserializers cache a struct/scope *before* resolving its links (so
    /// legitimate back-references elsewhere in the value resolve to it), which is
    /// exactly what lets a crafted link point back at it. A link is only ever
    /// rejected for targeting a node whose own links are still being resolved
    /// (`linking`): every accepted link then points at a node whose links were
    /// already final, so the graph stays acyclic by construction. `link_depth`
    /// additionally caps chain length, which nested deserialization alone can't --
    /// each element of a long chain may already be cached, and so cheap to reach,
    /// by the time the next one links to it.
    ///
    /// A scope can have several links (`parent`, `calling`, every `uses` entry),
    /// so an acyclic scope graph can still be a DAG with exponentially many paths
    /// through it, which `Scope::get`/`Scope::do_exit` (no memoization of their
    /// own) walk one path at a time. That is deliberately *not* capped here: the
    /// runtime builds exactly such graphs by itself (a closure created a few calls
    /// deep into an ordinary recursion -- each call's calling scope is the caller's
    /// block, whose parent and calling scope are both the caller's call scope), so a
    /// cap on paths refused honest values, while the same cost stayed reachable
    /// without pup at all. That is a runtime-walk problem, to fix in those walks.
    ///
    /// For "targets a node still resolving its links" to mean "closes a cycle"
    /// -- rather than also rejecting honest back-references, like a closure
    /// stored in an outer scope whose own env is a child of the scope being
    /// linked -- nothing but *link targets* may be deserialized while any node is
    /// linking. That is what `fill_or_defer` guarantees, by postponing every
    /// member (the only other place a struct/scope can be referenced from) until
    /// no node is linking.
    ///
    /// The writer runs the very same check (`SerializationState::check_link`) on
    /// the same links in the same order, so it refuses to write anything this
    /// would reject.
    pub(crate) fn check_link(&mut self, from: usize, to: usize) -> CrushResult<()> {
        match check_link(&self.linking, &mut self.link_depth, from, to) {
            Ok(()) => Ok(()),
            Err(LinkViolation::Cycle) => data_error("Corrupt pup value: cyclic struct parent or scope link"),
            Err(LinkViolation::TooLong) => data_error(format!(
                "pup value has a struct parent or scope chain longer than {} links",
                MAX_LINK_DEPTH
            )),
        }
    }

    /// Charges `nodes` freshly built (or cloned out of the memo) type nodes
    /// against this deserialization's budget. Type elements are memoized, so the
    /// *work* is linear, but a `ValueType` is an owned tree: a few bytes of
    /// shared-reference DAG still unshare into exponentially many nodes. The
    /// budget is linear in the number of elements on the wire (honest values
    /// write a separate type element for every type they contain, so never come
    /// near it), which bounds the memory a payload can make this allocate to a
    /// constant factor of its own size.
    pub(crate) fn charge_type_nodes(&mut self, nodes: usize) -> CrushResult<()> {
        self.type_nodes = self.type_nodes.saturating_add(nodes);
        if self.type_nodes > self.type_node_budget {
            return data_error(format!(
                "Corrupt pup value: its types expand to more than {} type nodes",
                self.type_node_budget
            ));
        }
        Ok(())
    }

    /// Where the deferred-member queue currently ends. `Struct`/`Scope::deserialize`
    /// take this mark on entry, before their own link window opens, and hand it to
    /// `fill_or_defer` once their links are set -- see there.
    pub(crate) fn deferred_mark(&self) -> usize {
        self.deferred.len()
    }

    /// Called by `Struct`/`Scope::deserialize` once a node's own links are set,
    /// with the `deferred_mark` it took on entry. If some node is still resolving
    /// its links, queues this node's members for later; otherwise fills in every
    /// member queued since `mark` -- this node's own, and those of the link
    /// targets (ancestors) queued during its link window -- in queue order, then
    /// truncates the queue back to `mark`.
    ///
    /// Members -- arbitrary values, which may well refer back to a node whose
    /// links aren't final yet -- are thereby never deserialized inside a link
    /// window; see `check_link` for why that matters.
    ///
    /// Only entries since `mark` are this call's to fill. Entries before it belong
    /// to an enclosing call still part-way through filling its own -- most
    /// importantly an outer drain that has just started on one ancestor's members,
    /// with the rest of its ancestors still queued behind it. Draining *those* from
    /// in here (the whole queue, as this once did) would fill the next ancestor's
    /// members at the bottom of this one's, the one after that at the bottom of
    /// that, and so on: read depth growing with the number of ancestors, far past
    /// what the writer -- which serializes each ancestor's members in turn, not
    /// nested inside each other -- ever reached. Every nested drain truncates the
    /// queue back to its own mark before returning, so the outer loop's
    /// `self.deferred.len()` is back to its own segment's end after each fill.
    pub(crate) fn fill_or_defer(
        &mut self,
        mark: usize,
        fill: DeferredFill,
        elements: &[Element],
    ) -> CrushResult<()> {
        self.deferred.push(fill);
        self.fill_deferred(mark, elements)
    }

    /// Whether contents are being queued rather than filled in: while any node is
    /// resolving its links (see `check_link`), or any class or mixin is being read
    /// (`building`). A class or mixin is immutable, so it is read whole, members
    /// included, before it is created; everything mutable it holds is queued until it
    /// exists, so that whatever refers back to it -- a method's `$self`, in a scope --
    /// finds it.
    fn deferring(&self) -> bool {
        !self.linking.is_empty() || !self.building.is_empty()
    }

    /// Unless contents are still being queued, fills in every entry queued since
    /// `mark`, in queue order, then truncates the queue back to `mark` -- the drain half
    /// of `fill_or_defer`, also run by a class or mixin once it is created, which queues
    /// nothing of its own.
    /// The validation pass, run once a whole value has been read (every deferred fill
    /// done): checks that every class's members are of the types its pattern gives
    /// them, every instance's fields of the types its class declares, and every class's
    /// and mixin's defaults of their fields' types (`Struct::type_mismatch`). Everything
    /// downstream trusts these -- an instance's type is its class's pattern, and two
    /// instances of one class are taken to have the same type without looking at their
    /// values -- so a file that breaks them is corrupt.
    ///
    /// A loop over `typed_structs`, which holds each struct once, so each is checked
    /// once; all of it in one `with_is_memo`, so a struct, list or dict that several
    /// values share is checked against a given type once, however many paths reach it.
    /// Checking a value against a type recurses one level into the type at a time, so
    /// never deeper than the deepest type read. One struct lock at a time, never held
    /// while checking.
    pub(crate) fn validate(&self) -> CrushResult<()> {
        crate::lang::value::value_type::with_is_memo(|| {
            for s in &self.typed_structs {
                if let Some(reason) = s.type_mismatch() {
                    return data_error(format!("Corrupt pup value: {}", reason));
                }
            }
            Ok(())
        })
    }

    pub(crate) fn fill_deferred(&mut self, mark: usize, elements: &[Element]) -> CrushResult<()> {
        if self.deferring() {
            return Ok(());
        }
        let mut next = mark;
        while next < self.deferred.len() {
            let fill = self.deferred[next].clone();
            next += 1;
            match fill {
                DeferredFill::Struct(id, s) => struct_serializer::fill_struct_members(id, &s, elements, self)?,
                DeferredFill::Scope(id, s) => scope_serializer::fill_scope_members(id, &s, elements, self)?,
                DeferredFill::List(id, l) => list_serializer::fill_list_elements(id, &l, elements, self)?,
                DeferredFill::Dict(id, d) => dict_serializer::fill_dict_elements(id, &d, elements, self)?,
            }
        }
        self.deferred.truncate(mark);
        Ok(())
    }
}

/// Reads the whole value (or row) whose root is element `root`, then runs the
/// validation pass over it (`DeserializationState::validate`). Every reader of a
/// top-level value goes through this, never `T::deserialize` directly.
pub(crate) fn deserialize_root<T: Serializable<T>>(
    root: usize,
    elements: &[Element],
    state: &mut DeserializationState,
) -> CrushResult<T> {
    let res = T::deserialize(root, elements, state)?;
    if !state.deferred.is_empty() {
        return error("Pup value read with contents still to be filled in");
    }
    state.validate()?;
    Ok(res)
}

/// Looks up element `id`, failing cleanly -- never panicking -- if it's past the
/// end of `elements` or has no content at all. Every element index the
/// deserializers follow comes straight off the wire.
pub(crate) fn element_at(id: usize, elements: &[Element]) -> CrushResult<&model::element::Element> {
    match elements.get(id) {
        Some(Element { element: Some(e) }) => Ok(e),
        Some(Element { element: None }) => data_error(format!("Corrupt pup value: element {} is empty", id)),
        None => data_error(format!(
            "Corrupt pup value: element index {} out of range ({} elements)",
            id,
            elements.len()
        )),
    }
}

fn new_serialization_state(capture: capture::CapturePlan) -> SerializationState {
    SerializationState {
        capture,
        with_id: HashMap::new(),
        values: HashMap::new(),
        depth: 0,
        linking: HashSet::new(),
        link_depth: HashMap::new(),
        deferred: Vec::new(),
        building: HashSet::new(),
        trace: None,
        streams: None,
        struct_types: HashMap::new(),
    }
}

/// A fresh state for deserializing one `SerializedValue`/`TableStreamHeader`
/// whose flat element array has `element_count` entries.
fn new_deserialization_state(env: &Scope, element_count: usize) -> DeserializationState {
    DeserializationState {
        values: HashMap::new(),
        types: HashMap::new(),
        column_types: HashMap::new(),
        commands: HashMap::new(),
        type_nodes: 0,
        type_node_budget: MIN_TYPE_NODE_BUDGET.max(element_count.saturating_mul(TYPE_NODES_PER_ELEMENT)),
        lists: HashMap::new(),
        dicts: HashMap::new(),
        structs: HashMap::new(),
        scopes: HashMap::new(),
        env: env.clone(),
        depth: 0,
        linking: HashSet::new(),
        link_depth: HashMap::new(),
        deferred: Vec::new(),
        building: HashSet::new(),
        typed_structs: Vec::new(),
        trace: None,
        streams: None,
    }
}

/// Serializes `value`, which must not hold a stream anywhere: for a caller that
/// can't send anything after it (see `stream_mux::StreamCollector`).
fn build_serialized_value(value: Value) -> CrushResult<SerializedValue> {
    Ok(build_serialized_value_with_streams(value, None)?.0)
}

/// Serializes `value`. With an `exchange`, every stream anywhere in it is written
/// as a `StreamRef` placeholder and returned, to be sent after the value by
/// `stream_mux::run_mux`; without one, a stream in it is an error.
fn build_serialized_value_with_streams(
    value: Value,
    exchange: Option<Arc<stream_mux::Exchange>>,
) -> CrushResult<(SerializedValue, Vec<(u64, stream_mux::PendingStream)>)> {
    on_pup_stack(move || {
        let mut res = SerializedValue::default();
        let mut state = new_serialization_state(capture::discover([&value])?);
        state.streams = exchange.map(stream_mux::StreamCollector::new);
        // Not `value.materialize()` first: that copies every struct/list/dict in the
        // value, so two references to one struct would be written as two unrelated
        // structs (and a shared DAG exponentially large) -- the writer's own
        // identity dedup (`with_id`) keeps them one -- and it drains every stream in
        // it, which may never end. A stream nested anywhere inside is written as a
        // placeholder instead, see `stream_mux`.
        res.root = value.serialize(&mut res.elements, &mut state)? as u64;
        let declared = state.streams.take().map(|c| c.declared).unwrap_or_default();
        Ok((res, declared))
    })
}

/// Test-only: serializes `value` exactly as `build_serialized_value` does, then
/// deserializes the result exactly as `deserialize_serialized_value` does, each
/// with a `Trace` enabled, and returns both traces (the reading one, or the
/// reading error). See `Trace`.
#[cfg(test)]
pub(crate) fn trace_round_trip(value: Value, env: &Scope) -> CrushResult<(Trace, CrushResult<Trace>)> {
    let env = env.clone();
    on_pup_stack(move || {
        let mut sv = SerializedValue::default();
        let mut w = new_serialization_state(capture::discover([&value])?);
        w.trace = Some(Trace::default());
        sv.root = value.serialize(&mut sv.elements, &mut w)? as u64;
        let mut r = new_deserialization_state(&env, sv.elements.len());
        r.trace = Some(Trace::default());
        let read = deserialize_root::<Value>(sv.root as usize, &sv.elements, &mut r).map(|_| r.trace.take().unwrap());
        Ok((w.trace.take().unwrap(), read))
    })
}

/// Writes `msg` to `dest` with a protobuf-style varint length prefix --
/// `M::encode_length_delimited` already builds exactly this, this just adds
/// writing the result. The counterpart to `read_length_delimited` below: every
/// frame of the incremental pup wire format (see this module's own doc comment,
/// `StreamHeader`/`TableStreamFrame`/`BinaryStreamFrame` in `crush.proto`) is one
/// of these, one after another, with no frame-level wrapper beyond the length
/// prefix itself.
pub(crate) fn write_length_delimited(dest: &mut dyn Write, msg: &impl Message) -> CrushResult<()> {
    Ok(dest.write_all(&msg.encode_length_delimited_to_vec())?)
}

/// Reads one length-prefixed frame from `src`, or `Ok(None)` for a clean,
/// expected end of the frame sequence -- no bytes at all where a length prefix
/// was about to be read. An EOF *after* that point (mid length-prefix, or with
/// fewer payload bytes than the prefix promised) is a real error -- a truncated
/// stream, not a graceful end -- and is reported as one.
///
/// `prost::Message::decode_length_delimited` can't be reused directly for this:
/// it takes an in-memory `Buf` it already has the whole frame in, not a `Read`
/// it would need to pull an unknown number of bytes from first. The length
/// prefix itself is read one byte at a time for the same reason
/// `prost::encoding::decode_varint` can't be reused either (same `Buf`
/// requirement) -- varints are self-delimiting (the top bit of each byte says
/// whether another follows), so this is a direct, small reimplementation of
/// that, not a guess at the format.
///
/// `max_len`, when `Some`, is checked against the decoded length prefix
/// *before* any of the payload is read or buffered -- rejecting
/// immediately, with no allocation at all, if the caller-supplied length
/// claims more than that. This exists for `read_native_request_restricted`'s
/// sake: without it, a hostile length prefix (a handful of varint bytes
/// claiming a multi-gigabyte frame) would force a huge allocation attempt
/// long before any byte-counting `Read` wrapper around `src` ever gets a
/// chance to object to the *read* -- defeating a read-side byte cap entirely
/// for exactly the attack it exists to stop. Every other, non-restricted
/// caller passes `None` here: no length cap, but (since the payload buffer
/// only grows as bytes actually arrive) no up-front allocation of whatever
/// size the prefix claims either.
///
/// The varint itself is capped at 10 bytes / 64 bits -- the most a `u64`
/// varint can ever need -- and rejected with a clean error past that.
pub(crate) fn read_length_delimited<M: Message + Default>(
    src: &mut dyn Read,
    max_len: Option<usize>,
) -> CrushResult<Option<M>> {
    let Some(buf) = read_length_delimited_bytes(src, max_len)? else {
        return Ok(None);
    };
    M::decode(&buf[..]).map_err(|e| data_error::<()>(format!("Corrupt pup frame: {}", e)).unwrap_err())
        .map(Some)
}

/// `read_length_delimited`'s framing half on its own: reads one
/// length-prefixed frame off `src` and returns its raw payload bytes,
/// undecoded (`None` on a clean EOF before the frame's first byte). Split
/// out for the one caller that needs to decode the same frame two different
/// ways -- `read_protocol_selected`, see its own doc comment.
fn read_length_delimited_bytes(src: &mut dyn Read, max_len: Option<usize>) -> CrushResult<Option<Vec<u8>>> {
    let mut len: u64 = 0;
    let mut shift = 0;
    let mut first_byte = [0u8; 1];
    loop {
        let n = src.read(&mut first_byte)?;
        if n == 0 {
            if shift == 0 {
                return Ok(None);
            }
            return data_error("Truncated pup stream: expected more of a frame length");
        }
        let payload = (first_byte[0] & 0x7f) as u64;
        // A u64 varint is at most 10 bytes, and the 10th (shift 63) carries only
        // bit 63. Reject anything longer or wider explicitly, rather than letting
        // the shift panic (debug) or silently drop high bits (release).
        if shift == 63 && payload > 1 {
            return data_error("Corrupt pup stream: frame length varint overflows 64 bits");
        }
        len |= payload << shift;
        if first_byte[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 63 {
            return data_error("Corrupt pup stream: frame length varint longer than 10 bytes");
        }
    }
    if let Some(max) = max_len {
        if len > max as u64 {
            return data_error(format!(
                "pup frame length {} exceeds the {}-byte restricted-deserialization limit",
                len, max
            ));
        }
    }
    // `take`+`read_to_end`, not `vec![0; len]`+`read_exact`: the buffer only
    // grows as bytes actually arrive, so for the `max_len: None` callers a
    // lying length prefix costs at most what the peer really sends, instead of
    // an up-front allocation of `len` bytes that aborts the whole process.
    let mut buf = Vec::new();
    (&mut *src).take(len).read_to_end(&mut buf)?;
    if (buf.len() as u64) < len {
        return data_error("Truncated pup stream: frame shorter than its length prefix");
    }
    Ok(Some(buf))
}

/// The file-preamble version this binary writes/accepts for `$pup.to`/
/// `$pup.from` and any other one-shot pup file/stream with no live reader to
/// negotiate with -- see `write_file_preamble`/`read_file_preamble`. Unlike
/// `PUP_SUPPORTED_LIVE_VERSIONS` below, there is only ever one: a file this
/// binary writes is always read back by exactly this same binary's own
/// format, with no negotiation -- so reading checks this with an exact
/// match, never a supported range.
pub const PUP_FILE_FORMAT_VERSION: u32 = 3;

/// The `(start_inclusive, end_exclusive)` ranges of live-handshake pup
/// protocol version this binary supports -- see `write_protocol_supported`,
/// `pick_shared_version`. A list, not a single value, because a future
/// version bump adds a second entry here rather than changing an existing
/// one, so a binary that still understands an old version can keep
/// negotiating it with an older peer while also offering the new one.
pub const PUP_SUPPORTED_LIVE_VERSIONS: &[(u32, u32)] = &[(3, 4)];

/// Writes the permanent, 4-(or-8-)byte preamble every pup file (or other
/// one-shot stream with no live reader to negotiate with -- see
/// `read_file_preamble`'s own doc comment) starts with: the 3 ASCII bytes
/// `p`, `u`, `p`, then `version` itself -- directly, as a single byte, for
/// `0`..=`254`; as the escape byte `255` followed by `version` as a 4-byte
/// big-endian `u32`, for anything higher. This encoding is itself permanent
/// (see the design doc), so it never needs to change again, however large
/// `version` eventually grows.
pub fn write_file_preamble(dest: &mut dyn Write, version: u32) -> CrushResult<()> {
    dest.write_all(b"pup")?;
    if version < 255 {
        dest.write_all(&[version as u8])?;
    } else {
        dest.write_all(&[255u8])?;
        dest.write_all(&version.to_be_bytes())?;
    }
    Ok(())
}

/// Reads and validates the preamble `write_file_preamble` writes. Two
/// distinct clean failure modes, checked in order:
///
/// - Fewer than 4 bytes available at all (including a completely empty
///   stream), or the first 3 bytes aren't `pup`: a "not a pup stream" error
///   -- there was never a valid preamble to begin with, so this is reported
///   as that, not as a truncation/EOF error.
/// - The decoded version isn't `PUP_FILE_FORMAT_VERSION`: an "unsupported
///   pup version" error, naming both the stream's version and this binary's
///   own. Unlike the live handshake's `pick_shared_version`, this is always
///   an exact-match check -- there is only ever one file version a given
///   binary writes/reads, never a supported range.
pub fn read_file_preamble(src: &mut dyn Read) -> CrushResult<u32> {
    let mut head = [0u8; 4];
    let mut read = 0usize;
    while read < head.len() {
        let n = src.read(&mut head[read..])?;
        if n == 0 {
            break;
        }
        read += n;
    }
    if read < head.len() || &head[0..3] != b"pup" {
        return data_error("Not a pup stream: missing or invalid magic bytes");
    }
    let version = if head[3] == 255 {
        let mut escaped = [0u8; 4];
        src.read_exact(&mut escaped)?;
        u32::from_be_bytes(escaped)
    } else {
        head[3] as u32
    };
    if version != PUP_FILE_FORMAT_VERSION {
        return data_error(format!(
            "Unsupported pup file version {} (this binary only supports version {})",
            version, PUP_FILE_FORMAT_VERSION
        ));
    }
    Ok(version)
}

/// The outcome of a live pup handshake's responder side -- see
/// `write_protocol_selected`/`read_protocol_selected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolOutcome {
    /// The version chosen from the overlap of both sides' supported ranges.
    Selected(u32),
    /// No shared version exists; the exchange ends in a clean, specific
    /// error on both sides.
    Refused,
}

/// Writes a length-delimited `ProtocolSupported` message built from
/// `ranges` -- the first thing the initiating side of a live pup handshake
/// (`do`, `$remote.exec`, a native command's parent) sends on the wire. See
/// `read_protocol_supported` for the responder's side, `pick_shared_version`
/// for how the responder is expected to use what it reads.
pub fn write_protocol_supported(dest: &mut dyn Write, ranges: &[(u32, u32)]) -> CrushResult<()> {
    let msg = model::ProtocolSupported {
        versions: ranges
            .iter()
            .map(|&(start_inclusive, end_exclusive)| model::protocol_supported::VersionRange {
                start_inclusive,
                end_exclusive,
            })
            .collect(),
    };
    write_length_delimited(dest, &msg)
}

/// Reads one `ProtocolSupported` message, as written by
/// `write_protocol_supported`. A clean "bad handshake" error if the frame is
/// missing (a clean EOF where the handshake was expected), malformed, or
/// parses to zero ranges -- an empty `ProtocolSupported` can never overlap
/// with anything, so it's rejected up front rather than deferred to
/// `pick_shared_version` finding no overlap.
pub fn read_protocol_supported(src: &mut dyn Read) -> CrushResult<Vec<(u32, u32)>> {
    let Some(msg) = read_length_delimited::<model::ProtocolSupported>(src, None)? else {
        return data_error("Bad pup handshake: missing ProtocolSupported frame");
    };
    if msg.versions.is_empty() {
        return data_error("Bad pup handshake: ProtocolSupported names no versions");
    }
    Ok(msg
        .versions
        .into_iter()
        .map(|v| (v.start_inclusive, v.end_exclusive))
        .collect())
}

/// Writes a length-delimited `ProtocolNegotiationResult` message for
/// `outcome` -- the responder side's reply to `write_protocol_supported`.
/// See `read_protocol_selected` for the initiator's side.
pub fn write_protocol_selected(dest: &mut dyn Write, outcome: ProtocolOutcome) -> CrushResult<()> {
    let result = match outcome {
        ProtocolOutcome::Selected(version) => {
            model::protocol_negotiation_result::Result::SelectedVersion(version)
        }
        ProtocolOutcome::Refused => model::protocol_negotiation_result::Result::Refused(
            model::protocol_negotiation_result::Refused {},
        ),
    };
    let msg = model::ProtocolNegotiationResult {
        result: Some(result),
    };
    write_length_delimited(dest, &msg)
}

/// Reads one `ProtocolNegotiationResult` message, as written by
/// `write_protocol_selected`. A clean "bad handshake" error if the frame is
/// missing or malformed, including one with neither the `selected_version`
/// nor `refused` variant set.
///
/// One more case, specific to a native command's child process: a responder
/// that fails *before it can negotiate at all* -- `native-procs`/
/// `native-threads`/`native-ping`'s own `report_hardening_failure`, which must
/// run before anything reads stdin -- writes its ordinary structured error
/// response (`NativeCommandResponse{error}`) in place of this reply. That
/// frame's `error` is field 2, length-delimited -- exactly the same field
/// number and wire type as this message's own `refused`, so a plain decode
/// misreads it as a refusal (prost doesn't validate a nested message's unknown
/// fields). The two are still unambiguous: `Refused` is part of the frozen
/// handshake encoding and has no fields, so a genuine refusal is always an
/// *empty* field-2 payload, while a real `Error` always carries a non-empty
/// code. A non-empty "refusal" is therefore decoded again as the error
/// response it really is, and returned as that peer's own reconstructed
/// error (the same one `read_response_outcome` would have produced) rather
/// than as a misleading "no shared protocol version".
pub fn read_protocol_selected(src: &mut dyn Read) -> CrushResult<ProtocolOutcome> {
    read_protocol_selected_reporting(src, None)
}

/// `read_protocol_selected`, additionally marking `context`'s
/// structured-error flag when the frame turns out to be a peer's own `Error`
/// response (see `read_protocol_selected`'s own doc comment) -- so a caller
/// running the exit-status backstop on a handshake failure
/// (`NativeCommand::eval`) lets that structured error win, exactly as it does
/// for one read in the ordinary response phase.
fn read_protocol_selected_reporting(
    src: &mut dyn Read,
    context: Option<&ResponseContext>,
) -> CrushResult<ProtocolOutcome> {
    let Some(buf) = read_length_delimited_bytes(src, None)? else {
        return data_error("Bad pup handshake: missing ProtocolNegotiationResult frame");
    };
    let msg = model::ProtocolNegotiationResult::decode(&buf[..])
        .map_err(|e| data_error::<()>(format!("Corrupt pup frame: {}", e)).unwrap_err())?;
    match msg.result {
        Some(model::protocol_negotiation_result::Result::SelectedVersion(version)) => {
            Ok(ProtocolOutcome::Selected(version))
        }
        Some(model::protocol_negotiation_result::Result::Refused(_)) => {
            if let Ok(model::NativeCommandResponse {
                outcome: Some(model::native_command_response::Outcome::Error(e)),
            }) = model::NativeCommandResponse::decode(&buf[..])
            {
                if e != model::Error::default() {
                    let err = error_from_wire(e);
                    if let Some(context) = context {
                        context.mark_structured_error();
                    }
                    return Err(err);
                }
            }
            Ok(ProtocolOutcome::Refused)
        }
        None => data_error(
            "Bad pup handshake: ProtocolNegotiationResult names neither a version nor a refusal",
        ),
    }
}

/// The highest version covered by both `offered` and `supported` -- each a
/// list of `(start_inclusive, end_exclusive)` ranges, as sent/received by
/// `write_protocol_supported`/`read_protocol_supported` -- or `None` if no
/// version is covered by both. Pure, no I/O: the responder side of a live
/// handshake calls this on what it read and what it itself supports
/// (`PUP_SUPPORTED_LIVE_VERSIONS`) to decide what to send back via
/// `write_protocol_selected`.
pub fn pick_shared_version(offered: &[(u32, u32)], supported: &[(u32, u32)]) -> Option<u32> {
    let mut best: Option<u32> = None;
    for &(o_start, o_end) in offered {
        for &(s_start, s_end) in supported {
            let start = o_start.max(s_start);
            let end = o_end.min(s_end);
            if start < end {
                let highest = end - 1;
                best = Some(best.map_or(highest, |b| b.max(highest)));
            }
        }
    }
    best
}

/// Runs the initiator's side of a full live pup version handshake over
/// `write`/`read` -- a connected pair this binary is the *initiating* end
/// of (`do`, `$remote.exec`, a native command's parent process talking to
/// its child). Writes a `ProtocolSupported` frame naming this binary's own
/// `PUP_SUPPORTED_LIVE_VERSIONS`, flushes (so a half-duplex transport that
/// only delivers on a flush still gets the frame to the other side before
/// this call blocks waiting on a reply), then blocks reading the other
/// side's `ProtocolNegotiationResult` reply.
///
/// Returns the agreed version on `ProtocolOutcome::Selected`, or a clean
/// "no shared version" error naming this side's own supported ranges on
/// `ProtocolOutcome::Refused` -- matching what `negotiate_as_responder`
/// reports on the other side of the same exchange. A `Selected` naming a
/// version this side never offered is a bad handshake too, never trusted.
///
/// Once a version is agreed, also writes (and flushes) that version's
/// `FormatHeader` -- always `compression: NONE`, since no live exchange ever
/// compresses (see the design doc's "Why `$pup.to` compresses and nothing
/// else does") -- the step every live exchange's responder
/// (`negotiate_as_responder`, `crush-restricted-lang`'s
/// `negotiate_restricted_protocol_version`) reads right after its own reply.
/// The two together are this binary's whole opening of a live exchange: once
/// this returns `Ok`, the caller's next write is the real request.
///
/// Write failures on the `ProtocolSupported` frame don't end the exchange
/// early: the reply is still read first, since a peer that died before
/// reading anything (a native command's hardening failure, see
/// `read_protocol_selected`) may well have left its own explanation in the
/// pipe -- a far better error than this side's own "broken pipe". Only if
/// that read yields nothing better is the write error reported.
///
/// `context`, if given, has its structured-error flag set when the peer's
/// reply is such an error response -- see `read_protocol_selected_reporting`.
pub fn negotiate_as_initiator(
    write: &mut dyn Write,
    read: &mut dyn Read,
    context: Option<&ResponseContext>,
) -> CrushResult<u32> {
    let write_result = write_protocol_supported(write, PUP_SUPPORTED_LIVE_VERSIONS)
        .and_then(|()| write.flush().map_err(CrushError::from));
    let outcome = read_protocol_selected_reporting(read, context);
    let version = match (outcome, write_result) {
        (Ok(ProtocolOutcome::Selected(_)), Err(write_err)) => return Err(write_err),
        (Ok(ProtocolOutcome::Selected(version)), Ok(())) => version,
        (Ok(ProtocolOutcome::Refused), _) => {
            return data_error(format!(
                "Bad pup handshake: no shared protocol version (this binary supports {:?})",
                PUP_SUPPORTED_LIVE_VERSIONS
            ));
        }
        (Err(read_err), _) => return Err(read_err),
    };
    if pick_shared_version(&[(version, version.saturating_add(1))], PUP_SUPPORTED_LIVE_VERSIONS) != Some(version) {
        return data_error(format!(
            "Bad pup handshake: peer selected version {} (this binary supports {:?})",
            version, PUP_SUPPORTED_LIVE_VERSIONS
        ));
    }
    write_format_header(write, model::format_header::Compression::None)?;
    write.flush()?;
    Ok(version)
}

/// Runs the responder's side of a full live pup version handshake over
/// `read`/`write` -- the counterpart to `negotiate_as_initiator`, run by
/// whichever end didn't initiate (`do`'s child, `$remote.exec`'s remote
/// side, a native command itself). Blocks reading the initiator's
/// `ProtocolSupported` frame, computes `pick_shared_version(offered,
/// supported)`, then writes back a `ProtocolNegotiationResult` (`Selected`
/// or `Refused`) and flushes.
///
/// `supported` is passed in rather than always being
/// `PUP_SUPPORTED_LIVE_VERSIONS` so a caller that itself only supports a
/// narrower range for this particular exchange can say so; ordinary callers
/// pass `PUP_SUPPORTED_LIVE_VERSIONS`.
///
/// Returns the agreed version on success, or a clean "no shared version"
/// error naming this side's own `supported` ranges when there's no overlap
/// -- matching what `negotiate_as_initiator` reports on the other side of
/// the same exchange.
///
/// On success, also reads the `FormatHeader` the initiator writes right
/// after receiving the reply (see `negotiate_as_initiator`) and refuses
/// cleanly unless it names `NONE`: no live exchange ever compresses, so this
/// side never wraps the rest of `read` in a decompressor -- a compressed
/// stream here could only be a corrupt or hostile one.
pub fn negotiate_as_responder(
    read: &mut dyn Read,
    write: &mut dyn Write,
    supported: &[(u32, u32)],
) -> CrushResult<u32> {
    let offered = read_protocol_supported(read)?;
    match pick_shared_version(&offered, supported) {
        Some(version) => {
            write_protocol_selected(write, ProtocolOutcome::Selected(version))?;
            write.flush()?;
            match read_format_header(read)? {
                model::format_header::Compression::None => Ok(version),
                other => data_error(format!(
                    "Bad pup handshake: a live pup exchange is never compressed, but the peer's FormatHeader names {:?}",
                    other
                )),
            }
        }
        None => {
            write_protocol_selected(write, ProtocolOutcome::Refused)?;
            write.flush()?;
            data_error(format!(
                "Bad pup handshake: no shared protocol version (this binary supports {:?})",
                supported
            ))
        }
    }
}

/// Writes the length-delimited `FormatHeader` message that immediately
/// follows a pup file's preamble (`write_file_preamble`) or a live
/// handshake's `ProtocolNegotiationResult` -- the version-specific part of
/// "how the following bytes reach the reader" (see the design doc's
/// "Compression" section): `compression` names the whole-stream compression
/// (if any) every frame after this one is wrapped in.
pub fn write_format_header(
    dest: &mut dyn Write,
    compression: model::format_header::Compression,
) -> CrushResult<()> {
    let msg = model::FormatHeader {
        compression: compression as i32,
    };
    write_length_delimited(dest, &msg)
}

/// Reads one `FormatHeader` message, as written by `write_format_header`. A
/// clean "bad handshake" error if the frame is missing, malformed, or names
/// a `compression` value this binary doesn't recognize (an enum id with no
/// corresponding Rust variant -- always a corrupt or hostile stream, never a
/// legitimate future addition, since `Compression` is itself part of the
/// permanent, versioned handshake and never gains a case without a version
/// bump).
pub fn read_format_header(src: &mut dyn Read) -> CrushResult<model::format_header::Compression> {
    let Some(msg) = read_length_delimited::<model::FormatHeader>(src, None)? else {
        return data_error("Bad pup handshake: missing FormatHeader frame");
    };
    model::format_header::Compression::try_from(msg.compression).map_err(|_| {
        data_error::<()>(format!(
            "Bad pup handshake: unrecognized compression id {}",
            msg.compression
        ))
        .unwrap_err()
    })
}

/// Wraps a pup destination (after its preamble/`FormatHeader` have already
/// been written to it -- see `src/builtins/io/pup.rs`'s `to()`) so every byte
/// written afterward goes through `compression`: `NONE` passes writes straight
/// through to `dest`; `Zstd` runs them through a streaming
/// `zstd::stream::write::Encoder` (compression level `0`, which asks zstd for
/// its own current default rather than this binary pinning a specific
/// number), with zstd's own content checksum enabled, so a corrupted file is
/// detected by design (the decoder verifies it) rather than only when the
/// corruption happens to also break pup's own framing.
///
/// Returns the writer to hand to `serialize_writer` *and* a
/// `CompressedWriterFinisher` the caller must call once that write is
/// complete (after `CompletionHandle::join`, for a backgrounded stream
/// write). The writer is only a shared handle onto the real encoder, so
/// `serialize_writer` moving it into a background thread and dropping it
/// there doesn't take the encoder with it: the finisher still reaches it,
/// writes the zstd frame's trailer explicitly, and flushes `dest` -- surfacing
/// any error from either (a full disk, a closed downstream pipe) as the
/// caller's own failure. Relying on `Drop` instead (`auto_finish()`, as this
/// once did) silently discards exactly those errors -- and since a typical
/// value's compressed bytes sit entirely in the encoder's buffer until that
/// point, that meant a "successful" `$pup.to` with a truncated file.
///
/// Takes/returns `Box<dyn Write + Send>` rather than a bare `Box<dyn Write>`:
/// the caller needs the result to satisfy `serialize_writer`'s own `impl
/// Write + Send + 'static` bound. `files::writer`'s `Box<dyn BinaryWriter>`
/// (`BinaryWriter: Write + Send`) coerces into this directly via
/// trait-upcasting.
pub fn wrap_compressed_writer(
    dest: Box<dyn Write + Send>,
    compression: model::format_header::Compression,
) -> CrushResult<(Box<dyn Write + Send>, CompressedWriterFinisher)> {
    let inner = match compression {
        model::format_header::Compression::None => CompressedWriterInner::Plain(dest),
        model::format_header::Compression::Zstd => {
            let mut encoder = zstd::stream::write::Encoder::new(dest, 0)?;
            encoder.include_checksum(true)?;
            CompressedWriterInner::Zstd(encoder)
        }
    };
    let shared = Arc::new(std::sync::Mutex::new(Some(inner)));
    Ok((
        Box::new(SharedCompressedWriter(shared.clone())),
        CompressedWriterFinisher(shared),
    ))
}

enum CompressedWriterInner {
    Plain(Box<dyn Write + Send>),
    Zstd(zstd::stream::write::Encoder<'static, Box<dyn Write + Send>>),
}

impl CompressedWriterInner {
    fn writer(&mut self) -> &mut dyn Write {
        match self {
            CompressedWriterInner::Plain(w) => w,
            CompressedWriterInner::Zstd(e) => e,
        }
    }
}

type SharedCompressedWriterState = Arc<std::sync::Mutex<Option<CompressedWriterInner>>>;

/// The writer half of `wrap_compressed_writer`'s result: forwards to the
/// shared encoder until `CompressedWriterFinisher::finish` takes it, and
/// fails every write after that (nothing may follow the zstd trailer).
struct SharedCompressedWriter(SharedCompressedWriterState);

impl SharedCompressedWriter {
    fn with<T>(&self, f: impl FnOnce(&mut dyn Write) -> std::io::Result<T>) -> std::io::Result<T> {
        let mut guard = self
            .0
            .lock()
            .map_err(|_| std::io::Error::other("pup: compressed writer poisoned by a panicking writer thread"))?;
        match guard.as_mut() {
            Some(inner) => f(inner.writer()),
            None => Err(std::io::Error::other("pup: write after the compressed stream was already finished")),
        }
    }
}

impl Write for SharedCompressedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.with(|w| w.write(buf))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.with(|w| w.flush())
    }
}

/// The finishing half of `wrap_compressed_writer`'s result -- see that
/// function's own doc comment.
pub struct CompressedWriterFinisher(SharedCompressedWriterState);

impl CompressedWriterFinisher {
    /// Writes the compressed stream's trailer (if any) and flushes the
    /// underlying destination, reporting any error from either. Call exactly
    /// once, after everything has been written through the writer half.
    pub fn finish(self) -> CrushResult<()> {
        let inner = self
            .0
            .lock()
            .map_err(|_| std::io::Error::other("pup: compressed writer poisoned by a panicking writer thread"))?
            .take();
        match inner {
            None => error("pup: compressed stream was already finished"),
            Some(CompressedWriterInner::Plain(mut dest)) => Ok(dest.flush()?),
            Some(CompressedWriterInner::Zstd(encoder)) => {
                let mut dest = encoder.finish()?;
                Ok(dest.flush()?)
            }
        }
    }
}

/// The read-side counterpart of `wrap_compressed_writer`, applied to a pup
/// source right after its preamble/`FormatHeader` have already been read off
/// it (see `src/builtins/io/pup.rs`'s `from()`): `NONE` returns `src`
/// unchanged; `Zstd` wraps it in a streaming `zstd::stream::read::Decoder`.
///
/// Unlike the writer side, this returns a `CrushResult`: `Decoder::new` itself
/// can fail on a stream that doesn't even start with a valid zstd frame, and
/// every `read()` call on the decoder afterward can likewise fail on a stream
/// that's truncated or corrupted partway through -- both already surface as
/// an ordinary `io::Result::Err`, converted to a `CrushError` by this crate's
/// own `From<std::io::Error>` impl via `?`, exactly like every other fallible
/// read in this module. Nothing panics: a malformed/corrupt compressed stream
/// is zstd's own, well-exercised error path, not undefined behavior.
///
/// Same `+ Send` adjustment as `wrap_compressed_writer`, for the same reason:
/// `deserialize_reader` requires `impl Read + Send + 'static`, which a bare
/// `Box<dyn Read>` doesn't satisfy. The signature/binary.rs callers' own
/// `Box<dyn BinaryReader + Send + Sync>` coerces into this directly via
/// trait-upcasting.
pub fn wrap_compressed_reader(
    src: Box<dyn Read + Send>,
    compression: model::format_header::Compression,
) -> CrushResult<Box<dyn Read + Send>> {
    match compression {
        model::format_header::Compression::None => Ok(src),
        model::format_header::Compression::Zstd => {
            let decoder = zstd::stream::read::Decoder::new(src)?;
            Ok(Box::new(decoder))
        }
    }
}

/// A handle for `serialize_writer`'s own background write, if one was spawned
/// (only for a value that is or holds a `table_input_stream`/`binary_stream` --
/// see that function's own doc comment). `join` is a no-op returning `Ok(())`
/// immediately for every other value, since nothing was ever spawned for it.
pub struct CompletionHandle(Option<thread::JoinHandle<CrushResult<()>>>);

impl CompletionHandle {
    fn done() -> Self {
        CompletionHandle(None)
    }

    fn spawned(handle: thread::JoinHandle<CrushResult<()>>) -> Self {
        CompletionHandle(Some(handle))
    }

    /// Blocks until the background write this handle stands for (if any) has
    /// finished, surfacing any error it hit.
    pub fn join(self) -> CrushResult<()> {
        match self.0 {
            None => Ok(()),
            Some(handle) => match handle.join() {
                Ok(res) => res,
                Err(_) => error("pup: background writer thread panicked"),
            },
        }
    }
}

/// Writes `value` to `destination`, returning a `CompletionHandle` to block on
/// for the real end of that write.
///
/// For an ordinary value, this writes a `StreamHeader{value: true}` frame
/// followed by one `SerializedValue` frame, synchronously. If the value holds
/// no stream anywhere, that's all, and the returned handle is already `done`.
/// A stream nested anywhere in it (a struct field, a list/dict element, a table
/// cell, at any depth) is never drained into the value: it's written as a
/// placeholder, and its data follows as multiplexed `StreamFrame`s written by a
/// newly spawned thread, as it actually arrives -- see `stream_mux`.
///
/// For a bare, top-level `table_input_stream`/`binary_stream`, writing happens
/// on a newly spawned thread too: a `StreamHeader{table: ...}`/
/// `StreamHeader{binary: true}` frame, then one `TableStreamFrame`/
/// `BinaryStreamFrame` per row/chunk as they actually arrive from `value`'s own
/// producer, however long that legitimately takes (see `crush::builtins::
/// control::schedule`'s own doc comment for a producer that deliberately paces
/// its output over real time) -- plus, multiplexed among them, the frames of any
/// stream nested in its rows. The returned handle is how a caller learns when
/// that's actually finished and whether it succeeded, without having to block
/// its own thread on it immediately. A reader that goes away before a stream
/// ends (a broken pipe) ends the write early, but isn't an error.
pub fn serialize_writer(
    value: Value,
    destination: impl Write + Send + 'static,
) -> CrushResult<CompletionHandle> {
    serialize_writer_boxed(value, Box::new(destination))
}

/// Writes a native command's own *response* value to `destination` -- the
/// counterpart to `read_native_response`'s value half, written after
/// `write_native_response`'s `Ok` outcome frame. Identical to `serialize_writer`
/// for a top-level table/binary stream; an atomic value, though, is written as
/// `StreamHeader{value}` then a `TableStreamFrame{row}` holding it -- "an atomic
/// value is a one-row response", the same shape `crush-restricted-lang`'s
/// `serialize_writer_minimal` writes, so `Log`/`Error` frames can precede it the way
/// they can precede a real stream's rows.
///
/// Deliberately a separate entry point rather than a change to `serialize_writer`
/// itself: that one also writes values the *request* direction reads as a bare
/// `SerializedValue` (a native command's forwarded input, read by
/// `crush-restricted-lang`'s own minimal request reader) and pup's own values
/// (including `$pup.to`'s files on disk), none of which this shape applies to.
pub fn serialize_native_response_value(
    value: Value,
    destination: impl Write + Send + 'static,
) -> CrushResult<CompletionHandle> {
    match value {
        Value::TableInputStream(_) | Value::BinaryInputStream(_) => serialize_writer(value, destination),
        other => {
            let mut destination = destination;
            write_length_delimited(
                &mut destination,
                &model::StreamHeader {
                    kind: Some(model::stream_header::Kind::Value(true)),
                },
            )?;
            let sv = build_serialized_value(other)?;
            write_length_delimited(
                &mut destination,
                &model::TableStreamFrame {
                    body: Some(model::table_stream_frame::Body::Row(sv)),
                },
            )?;
            Ok(CompletionHandle::done())
        }
    }
}

fn serialize_writer_boxed(
    value: Value,
    mut destination: Box<dyn Write + Send>,
) -> CrushResult<CompletionHandle> {
    match value {
        Value::TableInputStream(stream) => {
            let exchange = stream_mux::Exchange::new();
            // A row holding the top-level stream itself is refused, not sent as a
            // second reader of the same rows.
            exchange.reserve(stream.id());
            let handle = thread::Builder::new()
                .name("pup-stream-writer".to_string())
                .spawn(move || {
                    write_table_stream_header(destination.as_mut(), stream.types())?;
                    stream_mux::run_mux(
                        destination,
                        exchange,
                        stream_mux::Mode::TopTable,
                        stream_mux::Top::Table(stream),
                        Vec::new(),
                        false,
                        None,
                    )
                })?;
            Ok(CompletionHandle::spawned(handle))
        }
        Value::BinaryInputStream(reader) => {
            let handle = thread::Builder::new()
                .name("pup-stream-writer".to_string())
                .spawn(move || write_binary_stream(reader, destination))?;
            Ok(CompletionHandle::spawned(handle))
        }
        other => {
            let exchange = stream_mux::Exchange::new();
            // Built before anything is written, so a value that fails to serialize
            // writes nothing at all.
            let (sv, declared) = build_serialized_value_with_streams(other, Some(exchange.clone()))?;
            write_value_frames(destination.as_mut(), &sv)?;
            if declared.is_empty() {
                return Ok(CompletionHandle::done());
            }
            let handle = thread::Builder::new()
                .name("pup-stream-writer".to_string())
                .spawn(move || {
                    stream_mux::run_mux(destination, exchange, stream_mux::Mode::Value, stream_mux::Top::None, declared, false, None)
                })?;
            Ok(CompletionHandle::spawned(handle))
        }
    }
}

/// The `StreamHeader{value}` + `SerializedValue` frame pair of an ordinary value.
fn write_value_frames(destination: &mut dyn Write, sv: &SerializedValue) -> CrushResult<()> {
    let header = model::StreamHeader {
        kind: Some(model::stream_header::Kind::Value(true)),
    };
    write_length_delimited(destination, &header)?;
    write_length_delimited(destination, sv)
}

/// Writes the leading marker byte every `crush --pup` child process's own
/// stdin starts with (see `execute::pup`'s own doc comment), saying whether a
/// second, forwarded pipeline-input value follows the command -- then the
/// command itself. Every caller that spawns such a child (`users.rs`'s own
/// `do`, `remote.rs`'s own `exec`/`pexec`) writes exactly this before
/// anything else; `remote.rs` always passes `has_input: false`, since SSH
/// remote exec doesn't forward pipeline input (a separate feature, not yet
/// built). `has_input: true` callers still owe `destination` the actual
/// input value afterward, via `serialize_writer` -- this call never writes
/// it itself.
pub fn write_pup_command(
    command: Value,
    has_input: bool,
    destination: &mut dyn Write,
) -> CrushResult<()> {
    destination.write_all(&[if has_input { 1 } else { 0 }])?;
    serialize_writer_sync(command, destination)
}

/// Writes a single *ordinary* value (never a stream, at the top level or nested
/// anywhere inside it; errors on one of those instead of silently materializing
/// it -- there is nowhere to send its data after the value) to
/// `destination`, synchronously, without taking ownership of it -- for a
/// caller writing more than one pup value to the same destination in
/// sequence, e.g. `users.rs`'s own `do`, writing the closure to run and then
/// optionally its own input value. `serialize_writer` is the one to use for
/// the final value written to a given destination (the only one allowed to
/// actually be a stream, since a background thread may end up owning the
/// destination to keep writing more after this returns).
pub fn serialize_writer_sync(value: Value, destination: &mut dyn Write) -> CrushResult<()> {
    match &value {
        Value::TableInputStream(_) | Value::BinaryInputStream(_) => {
            return data_error("Can't synchronously serialize a stream -- use serialize_writer");
        }
        _ => {}
    }
    // Built before anything is written, so a value that fails to serialize writes
    // nothing at all.
    let sv = build_serialized_value(value)?;
    write_value_frames(destination, &sv)
}

/// Writes the `StreamHeader{table: ...}` frame a table stream starts with --
/// `column_types` are known upfront, before any row. `pub(crate)` (rather than
/// private to `stream_mux::run_mux`) so `execute::native_fixture` can hand-build
/// a frame sequence `run_mux` itself never produces (a mid-stream
/// `Log` frame, a stream cut off without any terminal frame at all) to
/// exercise the reading side's handling of those end to end.
pub(crate) fn write_table_stream_header(
    destination: &mut dyn Write,
    column_types: &[ColumnType],
) -> CrushResult<()> {
    let mut header_state = new_serialization_state(capture::CapturePlan::default());
    let mut header = model::TableStreamHeader::default();
    for column_type in column_types {
        let idx = column_type.serialize(&mut header.elements, &mut header_state)?;
        header.column_types.push(idx as u64);
    }
    let stream_header = model::StreamHeader {
        kind: Some(model::stream_header::Kind::Table(header)),
    };
    write_length_delimited(destination, &stream_header)
}

/// Writes one `TableStreamFrame{row: ...}` frame for `row` -- see
/// `write_table_stream_header` for why this is `pub(crate)`.
pub(crate) fn write_table_row_frame(destination: &mut dyn Write, row: &Row) -> CrushResult<()> {
    let frame = table_row_frame(row)?;
    write_length_delimited(destination, &frame)
}

/// Serializes `row`, which must not hold a stream, into the
/// `TableStreamFrame{row: ...}` frame that carries it. (A real stream's rows are
/// serialized by `stream_mux`, which can send streams nested in them.)
fn table_row_frame(row: &Row) -> CrushResult<model::TableStreamFrame> {
    let mut row_state = new_serialization_state(capture::discover(row.cells())?);
    let mut elements = Vec::new();
    let root = row.serialize(&mut elements, &mut row_state)? as u64;
    Ok(model::TableStreamFrame {
        body: Some(model::table_stream_frame::Body::Row(SerializedValue {
            root,
            elements,
        })),
    })
}

/// The wire form of `e`: its stable `type_name()` as the code (see
/// `crush_error_type_from_code`, the reading side's inverse) plus its message.
fn wire_error(e: &crate::lang::errors::CrushError) -> model::Error {
    model::Error {
        code: e.error_type().type_name(),
        message: e.message(),
    }
}

/// `serialize_writer`'s own background path for a top-level `binary_stream` --
/// a `StreamHeader{binary}`, then one `BinaryStreamFrame` per chunk as it arrives
/// (or a final `error` one). Like a table stream's writer (`stream_mux::run_mux`),
/// a reader that goes away first (a broken pipe) just ends the write.
fn write_binary_stream(
    mut reader: Box<dyn BinaryReader + Send + Sync>,
    mut destination: Box<dyn Write + Send>,
) -> CrushResult<()> {
    let header = model::StreamHeader {
        kind: Some(model::stream_header::Kind::Binary(true)),
    };
    write_length_delimited(destination.as_mut(), &header)?;

    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) => {
                // Converted first (rather than just `e.to_string()`) so a real
                // `CrushError` smuggled through this `io::Error` by a producer (see
                // `ChannelReader::read`) keeps its own error code on the wire.
                let e: crate::lang::errors::CrushError = e.into();
                let frame = model::BinaryStreamFrame {
                    body: Some(model::binary_stream_frame::Body::Error(wire_error(&e))),
                };
                write_length_delimited(destination.as_mut(), &frame)?;
                return Err(e);
            }
        };
        let frame = model::BinaryStreamFrame {
            body: Some(model::binary_stream_frame::Body::Chunk(buf[..n].to_vec())),
        };
        match destination.write_all(&frame.encode_length_delimited_to_vec()) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
}

/// Reads one value from `source`, written by `serialize_writer`.
///
/// For an ordinary value (see that function's own doc comment), this reads
/// both of its frames synchronously and returns the decoded value. If that value
/// holds streams, each is a live handle, fed by a background thread that keeps
/// reading their multiplexed frames off `source` -- see `stream_mux`.
///
/// For a top-level `table_input_stream`/`binary_stream`, only the header is
/// read synchronously (it's small, and has to be read before this can return
/// *anything*, including the stream handle itself) -- a background thread is
/// spawned to read the row/chunk frames that follow as they actually arrive
/// and feed them into a fresh stream pair (`pipe::streams`/`binary_channel`),
/// whose input half is returned immediately, well before that thread is done.
/// Consuming that returned stream to its own end is what surfaces the
/// background thread's eventual result, including a real error, via
/// `TableInputStream::with_producer`/`BinaryReader::set_producer` -- the same
/// mechanism a real crush job's own stream result already uses
/// (`with_producer_job`/`set_producer_job`), just handed a plain thread-join
/// closure instead of a job-join one, since this thread isn't a tracked crush
/// job at all.
pub fn deserialize_reader(source: impl Read + Send + 'static, env: &Scope) -> CrushResult<Value> {
    deserialize_reader_impl(source, env, None, None, None, None)
}

/// `deserialize_reader`'s credited counterpart, for a caller with a real way
/// back to the writer of `source` (`execute::pup_inner`'s read of forwarded
/// pipeline input, once it's a `do`/`$remote.exec` exchange's own long-lived
/// pipe) -- any nested stream `source` declares is pulled, credited via
/// `control` (every `StreamControl` the caller's own local reader needs to
/// emit for it -- see `stream_mux::Dispatcher`), exactly like a response's
/// own nested streams already are. `on_violation`, if given, is called the
/// instant a peer is caught sending more of a stream than it was ever
/// granted (see `stream_mux::PushResult::Violation`) -- for the one caller
/// that is also a trusted parent watching its own spawned child (`do`), this
/// is where "additionally kill the child" belongs; everyone else's
/// "universal: stop participating" half already happens on its own, via the
/// error every open stream's handle is failed with.
///
/// `context`, if given, registers any nested stream `source` declares with
/// it (see `ResponseContext::register_exchange`), so the caller can later
/// call `ResponseContext::finish_exchange` to stop requesting more of them
/// -- the read-side counterpart to a writer's blocked pumps being released
/// via `CreditSink::cancel_all` on the same trigger (explicit termination,
/// or the peer going away): one is about streams *this side reads*, the
/// other about streams *this side sends*.
pub fn deserialize_reader_with_control(
    source: impl Read + Send + 'static,
    env: &Scope,
    context: Option<&ResponseContext>,
    control: Sender<model::StreamControl>,
    on_violation: Option<Arc<dyn Fn() + Send + Sync>>,
) -> CrushResult<Value> {
    deserialize_reader_impl(source, env, None, context, Some(control), on_violation)
}

/// `max_len`-threading counterpart to `deserialize_reader`, used by
/// `read_native_request_restricted` (via `read_native_request_impl`) to
/// apply a pre-allocation length cap to every frame this may read --
/// see `read_length_delimited`'s own doc comment for why. `None` here
/// reproduces `deserialize_reader`'s own prior, unbounded behavior exactly.
fn deserialize_reader_impl(
    source: impl Read + Send + 'static,
    env: &Scope,
    max_len: Option<usize>,
    context: Option<&ResponseContext>,
    control: Option<Sender<model::StreamControl>>,
    on_violation: Option<Arc<dyn Fn() + Send + Sync>>,
) -> CrushResult<Value> {
    deserialize_reader_boxed(Box::new(source), env, max_len, context, control, on_violation)
}

fn deserialize_reader_boxed(
    mut source: Box<dyn Read + Send>,
    env: &Scope,
    max_len: Option<usize>,
    context: Option<&ResponseContext>,
    control: Option<Sender<model::StreamControl>>,
    on_violation: Option<Arc<dyn Fn() + Send + Sync>>,
) -> CrushResult<Value> {
    let Some(header) = read_length_delimited::<model::StreamHeader>(source.as_mut(), max_len)?
    else {
        return data_error("Empty pup stream");
    };
    match header.kind {
        Some(model::stream_header::Kind::Table(table_header)) => {
            let hooks = context.map(|c| StreamHooks { context: c.clone(), exit_check: None });
            read_table_stream(table_header, source, env, max_len, hooks, control, on_violation)
        }
        Some(model::stream_header::Kind::Binary(_)) => read_binary_stream(source, max_len, None),
        Some(model::stream_header::Kind::Value(_)) | None => {
            deserialize_value_frame_owned(source, env, max_len, context, control, on_violation)
        }
    }
}

/// Reads an ordinary value's `SerializedValue` frame off a `source` this owns
/// outright, so the value may hold streams: each is handed back as a live handle,
/// fed by a background reader that keeps reading the frames that follow -- see
/// `stream_mux`. Not in restricted mode (`max_len`), which accepts no streams.
fn deserialize_value_frame_owned(
    mut source: Box<dyn Read + Send>,
    env: &Scope,
    max_len: Option<usize>,
    context: Option<&ResponseContext>,
    control: Option<Sender<model::StreamControl>>,
    on_violation: Option<Arc<dyn Fn() + Send + Sync>>,
) -> CrushResult<Value> {
    let Some(sv) = read_length_delimited::<SerializedValue>(source.as_mut(), max_len)? else {
        return data_error("Truncated pup stream: missing its one value frame");
    };
    let allow_streams = max_len.is_none();
    let (value, collector) = on_pup_stack(|| {
        let mut state = new_deserialization_state(env, sv.elements.len());
        if allow_streams {
            state.streams = Some(stream_mux::new_sink_collector());
        }
        let value = deserialize_root::<Value>(sv.root as usize, &sv.elements, &mut state)?;
        Ok((value, state.streams.take()))
    })?;
    if let Some(collector) = collector {
        if stream_mux::declares_streams(&collector) {
            // Uncredited (`control: None`) for every caller except `do`/
            // `pup_inner`/`$remote.exec`'s own bidirectional exchanges, which
            // pass `Some(control)` -- see `deserialize_reader_with_control`/
            // `read_pup_response_with_control`. Once credited, a peer that
            // oversends a nested stream fails every stream of this exchange
            // with a "protocol violation" error (see
            // `stream_mux::Dispatcher::violation`/`FatalSlot`), delivered to
            // whoever reads each stream's handle -- the caller holding that
            // back channel must, on seeing it, close this side's own end of
            // the exchange (stop writing to the peer, drop its input) and
            // propagate the error, not retry or keep other streams of the
            // same exchange alive.
            stream_mux::spawn_reader(
                source,
                env,
                max_len,
                collector,
                stream_mux::ReadMode::Value,
                context,
                control,
                on_violation,
            )?;
        }
    }
    Ok(value)
}

fn deserialize_value_frame(
    source: &mut dyn Read,
    env: &Scope,
    max_len: Option<usize>,
) -> CrushResult<Value> {
    let Some(sv) = read_length_delimited::<SerializedValue>(source, max_len)? else {
        return data_error("Truncated pup stream: missing its one value frame");
    };
    deserialize_serialized_value(&sv, env)
}

/// Deserializes one whole `SerializedValue` -- on a `PUP_STACK_SIZE` thread, see
/// `on_pup_stack`.
fn deserialize_serialized_value(sv: &SerializedValue, env: &Scope) -> CrushResult<Value> {
    on_pup_stack(|| {
        let mut state = new_deserialization_state(env, sv.elements.len());
        deserialize_root::<Value>(sv.root as usize, &sv.elements, &mut state)
    })
}

/// Reads a single *ordinary* value (the `StreamHeader` frame must say `value`,
/// never `table`/`binary`) from `source`, synchronously, without taking
/// ownership of it -- the reading counterpart to `serialize_writer_sync`, for
/// a caller reading more than one pup value off the same source in sequence.
/// `deserialize_reader` is the one to use for the final value read from a
/// given source (the only one allowed to actually be a stream, since a
/// background thread may end up owning the source to keep reading more after
/// this returns).
pub fn deserialize_reader_sync(source: &mut dyn Read, env: &Scope) -> CrushResult<Value> {
    deserialize_reader_sync_impl(source, env, None)
}

/// `max_len`-threading counterpart to `deserialize_reader_sync` -- see
/// `deserialize_reader_impl`'s doc comment.
fn deserialize_reader_sync_impl(
    source: &mut dyn Read,
    env: &Scope,
    max_len: Option<usize>,
) -> CrushResult<Value> {
    let Some(header) = read_length_delimited::<model::StreamHeader>(source, max_len)? else {
        return data_error("Empty pup stream");
    };
    match header.kind {
        Some(model::stream_header::Kind::Value(_)) | None => {
            deserialize_value_frame(source, env, max_len)
        }
        _ => data_error("Expected an ordinary (non-stream) value here"),
    }
}

/// Writes a native command's own request frame to `destination`: a small
/// `NativeCommandRequest{has_input}` header saying whether a forwarded
/// pipeline-input value will follow, then the already-bound `arguments`
/// struct (always a `Value::Struct`, never a stream, so
/// `serialize_writer_sync` is exactly right for it).
///
/// This function does *not* write the input value itself -- exactly like
/// `write_pup_command` (its template), which only ever writes its own small
/// command value and leaves any forwarded input for the caller to write
/// separately. That's because the possibly-streaming input value needs
/// `serialize_writer`, which requires an *owned* `impl Write + Send +
/// 'static` destination (so it can hand a real stream off to a background
/// thread) -- something a borrowed `&mut dyn Write` parameter can never
/// provide. The caller, which holds the real owned destination (e.g. a
/// child process's stdin), is responsible for calling
/// `serialize_writer(input_value, owned_destination)` itself afterward when
/// `has_input` is true -- exactly like `users.rs`'s `do` does for the pup
/// protocol's own command+input pair.
pub fn write_native_request(
    arguments: Value,
    has_input: bool,
    destination: &mut dyn Write,
) -> CrushResult<()> {
    let request = model::NativeCommandRequest { has_input };
    write_length_delimited(destination, &request)?;
    serialize_writer_sync(arguments, destination)
}

/// The receiving-side counterpart to `write_native_request` -- what a real
/// native command implementation does on startup: read the
/// `NativeCommandRequest` frame, then the arguments struct, then, if
/// `has_input` said so, the forwarded pipeline-input value (which, unlike the
/// writing side above, *is* read via the full `deserialize_reader`, since
/// the reading side owns `source` outright and so can take the
/// background-thread path for a genuine stream).
pub fn read_native_request(
    source: impl Read + Send + 'static,
    env: &Scope,
) -> CrushResult<(Value, Option<Value>)> {
    read_native_request_impl(source, env, None)
}

/// `max_len`-threading counterpart to `read_native_request`, used by
/// `read_native_request_restricted` to apply a pre-allocation length cap
/// (see `read_length_delimited`'s own doc comment) to every frame this
/// reads -- the request header, the arguments struct's own frame(s), and
/// the input value's frame(s) if present. `None` here reproduces
/// `read_native_request`'s own prior, unbounded behavior exactly.
fn read_native_request_impl(
    mut source: impl Read + Send + 'static,
    env: &Scope,
    max_len: Option<usize>,
) -> CrushResult<(Value, Option<Value>)> {
    let Some(request) =
        read_length_delimited::<model::NativeCommandRequest>(&mut source, max_len)?
    else {
        return data_error("Empty native command request");
    };
    let arguments = deserialize_reader_sync_impl(&mut source, env, max_len)?;
    let input = if request.has_input {
        Some(deserialize_reader_impl(source, env, max_len, None, None, None)?)
    } else {
        None
    };
    Ok((arguments, input))
}

/// The combined byte budget `read_native_request_restricted` enforces across
/// the *entire* read (request header, arguments struct, and input value
/// frames alike) -- see that function's own doc comment and the plan's
/// Global Constraints.
const RESTRICTED_REQUEST_BYTE_CAP: usize = 1024;

/// A `Read` wrapper that hard-fails (rather than silently truncating) once
/// more than `limit` bytes total have been pulled through it -- the
/// mechanism `read_native_request_restricted` uses to enforce its combined
/// byte cap on the *entire* read, header frames included, regardless of how
/// deep into deserialization the budget happens to run out. Every `read`
/// call is itself bounded to at most the remaining budget, so the
/// underlying reader is never asked for more than `limit` bytes total; once
/// the budget hits zero, any further `read` call -- even one that would
/// otherwise have cleanly hit the underlying reader's own EOF -- is treated
/// as cap-exceeded and reported as a hard `io::Error`, not a clean `Ok(0)`.
struct ByteCappedReader<R> {
    inner: R,
    remaining: usize,
}

impl<R: Read> ByteCappedReader<R> {
    fn new(inner: R, limit: usize) -> Self {
        ByteCappedReader {
            inner,
            remaining: limit,
        }
    }
}

impl<R: Read> Read for ByteCappedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                format!(
                    "native command restricted deserialization: exceeded the {}-byte cap",
                    RESTRICTED_REQUEST_BYTE_CAP
                ),
            ));
        }
        let allowed = buf.len().min(self.remaining);
        let n = self.inner.read(&mut buf[..allowed])?;
        self.remaining -= n;
        Ok(n)
    }
}

/// The Global Constraints' own setuid restricted-deserialization allowlist:
/// every `ValueType` a native command process running setuid is willing to
/// accept from its caller, independent of whatever the caller's own
/// client-side binding already checked. Every member here is a scalar leaf
/// by construction -- nothing in this list can itself nest another value --
/// which is exactly why the value-level check below never needs to recurse.
fn is_restricted_allowed_type(value_type: &ValueType) -> bool {
    matches!(
        value_type,
        ValueType::Integer
            | ValueType::Float
            | ValueType::Bool
            | ValueType::Duration
            | ValueType::Time
            | ValueType::String
            | ValueType::Glob
            | ValueType::Regex
    )
}

/// Checks a single scalar value (the input value, or one field of the
/// arguments struct) against the restricted-mode allowlist, rejecting hard
/// on the first disallowed type found.
fn check_restricted_scalar(value: &Value) -> CrushResult<()> {
    let value_type = value.value_type();
    if is_restricted_allowed_type(&value_type) {
        Ok(())
    } else {
        data_error(format!(
            "Native command restricted deserialization: disallowed value type `{}`",
            value_type
        ))
    }
}

/// Checks the already-deserialized arguments value against the
/// restricted-mode allowlist: the struct wrapper itself is always expected
/// (it's how `bind_native_arguments` hands arguments over, not something a
/// caller can choose), so only its own fields -- one level deep, since
/// nothing allowed can nest -- are checked individually.
///
/// Before checking fields, this also rejects outright if the struct has a
/// `class` link at all, or isn't a plain data struct. An instance's `class`
/// (see `crush-lang/src/data/struct.rs`) is faithfully reconstructed from
/// the wire by pup deserialization (`Struct::deserialize` in
/// `struct_serializer.rs`; see its test `class_instance_round_trips_through_pup`).
/// A class's members stay reachable through the instance's ordinary
/// accessors -- `Struct::get()` and `Struct::map()` both look through the
/// class link -- so without this check, a crafted request could carry an
/// innocuous local field (passing the loop below trivially) while hiding a
/// `Command`/`List`/stream value in its class, invisible to
/// `local_elements()` but handed back unchecked to any caller that reads it
/// by name afterward. The trusted binding path (`bind_native_arguments`)
/// never links a class to the arguments struct it builds, so this costs
/// nothing for an honest caller.
fn check_restricted_arguments(arguments: &Value) -> CrushResult<()> {
    let Value::Struct(s) = arguments else {
        return data_error(
            "Native command restricted deserialization: arguments value must be a struct",
        );
    };
    if s.class().is_some() {
        return data_error(
            "Native command restricted deserialization: arguments struct must not have a class",
        );
    }
    if s.kind() != StructKind::Data {
        return data_error(
            "Native command restricted deserialization: arguments struct must be plain data",
        );
    }
    for (name, field_value) in s.local_elements() {
        if let Err(e) = check_restricted_scalar(&field_value) {
            return data_error(format!("argument `{}`: {}", name, e.message()));
        }
    }
    Ok(())
}

/// The setuid-safe counterpart to `read_native_request`: same contract (same
/// signature, same frame sequence read off `source`), but every value this
/// reads -- the arguments struct's own field values, and the separate input
/// value if `has_input` said one follows -- is independently checked against
/// the Global Constraints' restricted-deserialization allowlist (integer,
/// float, bool, duration, time, string, file, glob, regex -- nothing else,
/// no containers, no closures, no streams) and a combined 1024-byte cap
/// across the entire read, failing hard on the first violation rather than
/// fully deserializing and only checking afterward.
///
/// This exists because a native command detected as setuid-eligible must
/// never trust that its caller's own client-side argument binding already
/// enforced these rules -- a malicious or buggy caller must not be able to
/// make a setuid process deserialize a closure, a list, a struct, or a
/// stream just by skipping or tampering with that client-side check. This
/// is that independent, receiving-side enforcement; see the plan's Review
/// Focus for Task 6.
///
/// The byte cap is enforced two ways, together: a `ByteCappedReader` wraps
/// `source` *before* any frame is read (the `NativeCommandRequest` header
/// included), hard-failing once more than `RESTRICTED_REQUEST_BYTE_CAP`
/// bytes have actually been *read* through it in total; and every
/// length-prefixed frame read along the way (via `read_native_request_impl`,
/// which threads `Some(RESTRICTED_REQUEST_BYTE_CAP)` down to every
/// `read_length_delimited` call it reaches) is also checked against that
/// same cap *before* its payload buffer is ever allocated -- see
/// `read_length_delimited`'s own doc comment. Without that second check, a
/// hostile length prefix alone (claiming e.g. a multi-gigabyte frame, in
/// just a handful of varint bytes) could force a huge allocation attempt
/// long before the byte-counting wrapper's own read-counting ever got a
/// chance to object -- defeating the cap for exactly the attack it exists
/// to prevent. The type check runs only one level deep -- every field of
/// the arguments struct, and the input value itself -- which is sufficient
/// because every allowed type is a scalar leaf; no recursion into the check
/// is needed or possible for anything that could actually get past the
/// allowlist.
pub fn read_native_request_restricted(
    source: impl Read + Send + 'static,
    env: &Scope,
) -> CrushResult<(Value, Option<Value>)> {
    let capped = ByteCappedReader::new(source, RESTRICTED_REQUEST_BYTE_CAP);
    let (arguments, input) =
        read_native_request_impl(capped, env, Some(RESTRICTED_REQUEST_BYTE_CAP))?;
    check_restricted_arguments(&arguments)?;
    if let Some(input_value) = &input {
        check_restricted_scalar(input_value)?;
    }
    Ok((arguments, input))
}

/// The actual dispatch decision `read_native_request_auto` makes, factored out
/// to its own pure function purely so that decision is independently testable
/// without this process ever having to actually *be* setuid -- mirroring
/// `crush-lang/src/command/native_exec.rs`'s own `is_owned_by_root`/
/// `has_safe_permission_bits`/`has_setuid_bit` pattern of splitting a
/// privilege-dependent check into a plain function over raw inputs, so a test
/// can simply construct whatever `Uid` pair it wants to exercise rather than
/// needing a real root-owned fixture (which that module's own tests note is
/// never actually available to a test process either).
///
/// This plain euid/uid comparison is deliberately kept as its own named
/// check (rather than folded away) even though it's no longer the *only*
/// thing `read_native_request_auto` consults -- see
/// `is_security_relevant_exec`'s own doc comment just below for the other
/// half, and `read_native_request_auto_with_uids` for how the two combine.
/// On its own, this comparison misses two real deployments: setgid installs,
/// and -- the sharper gap -- a Linux binary installed via file capabilities
/// (`setcap cap_net_raw+ep`, the actual, standard way `ping` itself ships on
/// most Linux distributions today, this whole feature's own named
/// motivating example): a capability-elevated exec always has
/// `geteuid() == getuid()`, so this check alone would never trigger the
/// restricted path for that case at all.
fn is_running_setuid(effective_uid: nix::unistd::Uid, real_uid: nix::unistd::Uid) -> bool {
    effective_uid != real_uid
}

/// Returns whether the OS marked *this process itself* as "security-relevant"
/// at exec time -- the primitive that actually covers setuid, setgid, AND
/// (on Linux) file-capability-elevated execs uniformly, which the plain
/// `is_running_setuid` euid/uid comparison above cannot: a Linux binary
/// installed via `setcap cap_net_raw+ep` (the standard, modern way `ping`
/// itself is installed on most Linux distributions today -- this feature's
/// own named motivating example) always has `geteuid() == getuid()`, so that
/// comparison alone would never catch it, even though the kernel granted
/// this process elevated capabilities at exec time exactly as it would for
/// a setuid-root exec.
///
/// - **Linux**: `getauxval(AT_SECURE)` -- the kernel sets the `AT_SECURE`
///   auxv entry to nonzero at exec time whenever the exec crossed a
///   privilege boundary (setuid, setgid, or a file-capability-elevated
///   exec), specifically so a security-conscious program (historically
///   glibc itself, for things like `LD_PRELOAD` sanitization) can detect
///   that uniformly without separately re-deriving it from uids/gids/caps.
///   That's exactly the uniform signal this function wants.
/// - **macOS/BSD**: `issetugid()` -- the standard, documented equivalent
///   there (no file-capabilities concept exists on those platforms, so it
///   only needs to cover setuid/setgid).
/// - **Elsewhere**: neither primitive is available, so this falls back to
///   `false` -- harmless, since `read_native_request_auto_with_uids` below
///   combines this with the plain `is_running_setuid` euid/uid check too;
///   `false` here just means this half contributes nothing extra on a
///   platform with no such mechanism, not that detection is disabled
///   entirely.
#[cfg(target_os = "linux")]
fn is_security_relevant_exec() -> bool {
    // Safety: `getauxval` has no preconditions -- it's always safe to call
    // with any `c_ulong` type, including a well-known auxv type like
    // `AT_SECURE` on a kernel too old to have ever set it explicitly
    // (returns 0 in that case, the same as "not security-relevant").
    unsafe { nix::libc::getauxval(nix::libc::AT_SECURE) != 0 }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
fn is_security_relevant_exec() -> bool {
    // Safety: `issetugid()` takes no arguments and has no preconditions.
    unsafe { nix::libc::issetugid() != 0 }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
)))]
fn is_security_relevant_exec() -> bool {
    false
}

/// Reads a native command's own request off `source`, automatically choosing
/// between the plain, unrestricted `read_native_request` and the setuid-safe
/// `read_native_request_restricted` based on whether *this process itself* is
/// currently running under some kind of privilege elevation -- checked
/// independently here, at read time, via `nix::unistd::geteuid()`/`getuid()`
/// (the same real, current idiom `native_exec.rs` already establishes for its
/// own, differently-scoped setuid-eligibility check: a target *file's* mode
/// bits and ownership, checked by the process about to exec it -- this is the
/// complementary check, a process examining its *own* live privilege state)
/// **and** the platform's own "was this exec security-relevant"
/// primitive (`is_security_relevant_exec`, above) -- the former alone misses
/// setgid and, critically, Linux file-capability installs (see that
/// function's own doc comment for why that's not a theoretical gap: it's
/// literally how this feature's own named motivating example, `ping`, is
/// typically installed on a modern Linux system). Either signal alone is
/// enough to take the restricted path; this is the only way a native command
/// binary can ever know at runtime whether it's actually running elevated
/// right now, regardless of what its caller claims or already validated.
///
/// This is the single call a native command author should actually reach
/// for, rather than either reading function directly: it means a native
/// command that's never installed setuid/setgid/capability-elevated behaves
/// exactly as it always did (the plain, unrestricted path), while one an
/// administrator *does* install elevated automatically gets the restricted,
/// self-defending path with no further code required -- the whole point
/// being that this decision must never be left to whatever the calling side
/// already decided or validated; see this module's own
/// `read_native_request_restricted` doc comment and the design background in
/// `docs/superpowers/plans/native-command-hardening-report.md`.
pub fn read_native_request_auto(
    source: impl Read + Send + 'static,
    env: &Scope,
) -> CrushResult<(Value, Option<Value>)> {
    read_native_request_auto_with_uids(
        source,
        env,
        nix::unistd::geteuid(),
        nix::unistd::getuid(),
        is_security_relevant_exec(),
    )
}

/// `read_native_request_auto`'s own implementation, with the two `Uid`s and
/// the `is_security_relevant_exec()` result it would otherwise read live
/// taken as explicit parameters instead. Exists purely so a test can
/// exercise the *entire* dispatch end-to-end -- confirming a disallowed
/// value is actually rejected on each simulated-elevated path and actually
/// accepted on the simulated-ordinary path, not just that `is_running_setuid`
/// or `is_security_relevant_exec` individually return the right bool in
/// isolation -- without this test process ever needing to really be
/// setuid/setgid/capability-elevated (which, same as every privilege-dependent
/// test elsewhere in this codebase, e.g. `native_exec.rs`'s own
/// setuid-eligibility tests, it never can be). `security_relevant` is this
/// module's parallel test seam for `is_security_relevant_exec()`'s own live
/// platform check, mirroring the existing `effective_uid`/`real_uid`
/// injection seam for `geteuid()`/`getuid()` -- that live check has no
/// uid-like parameters of its own to construct a fake value from, so it
/// needs its own injectable boolean rather than reusing the uid seam.
fn read_native_request_auto_with_uids(
    source: impl Read + Send + 'static,
    env: &Scope,
    effective_uid: nix::unistd::Uid,
    real_uid: nix::unistd::Uid,
    security_relevant: bool,
) -> CrushResult<(Value, Option<Value>)> {
    if is_running_setuid(effective_uid, real_uid) || security_relevant {
        read_native_request_restricted(source, env)
    } else {
        read_native_request(source, env)
    }
}

/// Writes a native command's own response frame to `destination`: on
/// `Ok(v)`, a `NativeCommandResponse{outcome: Ok(true)}` header -- nothing
/// else; on `Err(e)`, a `NativeCommandResponse{outcome: Error(e.message())}`
/// header and nothing further -- there is no result value to send in that
/// case either.
///
/// This function never writes the result value `v` itself. An error message
/// is a plain string, never a stream, so that half genuinely needs no
/// change -- but the success value `v` may legitimately be a real top-level
/// stream (a native command's result can be a table/binary stream, meant to
/// be read incrementally), and writing *that* needs `serialize_writer`,
/// which requires an owned `impl Write + Send + 'static` destination (to
/// hand a real stream off to a background thread) -- something this
/// function's borrowed `&mut dyn Write` parameter can never provide. The
/// caller, which holds the real owned destination, is responsible for
/// calling `serialize_native_response_value(v, owned_destination)` itself afterward when
/// the outcome is `Ok` -- exactly like `users.rs`'s `do` does for the pup
/// protocol's own command+input pair.
pub fn write_native_response(result: CrushResult<Value>, destination: &mut dyn Write) -> CrushResult<()> {
    match result {
        Ok(_) => {
            let response = model::NativeCommandResponse {
                outcome: Some(model::native_command_response::Outcome::Ok(true)),
            };
            write_length_delimited(destination, &response)
        }
        Err(e) => write_response_error(destination, &e),
    }
}

/// Writes the terminal `NativeCommandResponse{error}` frame for `e`, by reference --
/// `write_native_response`'s `Err` case, for a caller (`execute::pup_to`) that still
/// needs to return `e` itself afterward (`CrushError` isn't `Clone`).
pub fn write_response_error(destination: &mut dyn Write, e: &CrushError) -> CrushResult<()> {
    let response = model::NativeCommandResponse {
        outcome: Some(model::native_command_response::Outcome::Error(wire_error(e))),
    };
    write_length_delimited(destination, &response)
}

/// What a native-command (or, later, pup) response reader needs beyond the bytes
/// themselves: somewhere to turn a received `Log` frame into a real `Warning`
/// (`global_state`, attributed to `command`/`source` -- the original call site's own,
/// threaded down from wherever a `CommandContext` was still in hand, see
/// `NativeCommand::eval`), and a flag recording whether a structured `Error` frame
/// was received anywhere in this response, for the caller's own exit-status
/// backstop to consult (see `saw_structured_error`).
///
/// `Clone` shares the same flag between clones (it's an `Arc`), which is what lets
/// one clone travel into a stream's background reader thread while another stays
/// with whoever reads the flag afterward.
#[derive(Clone)]
pub struct ResponseContext {
    global_state: GlobalState,
    command: Option<String>,
    source: Option<Source>,
    saw_structured_error: Arc<AtomicBool>,
    /// Every exchange read for this response whose reader may still be running --
    /// see `finish_exchange`.
    exchanges: Arc<parking_lot::Mutex<Vec<stream_mux::ExchangeHandle>>>,
}

impl ResponseContext {
    pub fn new(global_state: GlobalState, command: Option<String>, source: Option<Source>) -> ResponseContext {
        ResponseContext {
            global_state,
            command,
            source,
            saw_structured_error: Arc::new(AtomicBool::new(false)),
            exchanges: Arc::new(parking_lot::Mutex::new(Vec::new())),
        }
    }

    /// Unconditionally cancels every stream nested in this response (or in a
    /// streamed response's rows) that is still open -- credited, with a
    /// `StreamControl{cancel}` that makes its writer stop producing it and end it
    /// right away; either way, whatever of it (or declared after it) still arrives
    /// on the transport from then on is discarded as it arrives, not decoded or
    /// queued (see `stream_mux::Dispatcher::cancel_open`/`declared`) -- then blocks
    /// until this response has been read off its transport to its very end. A
    /// stream already read to its own end by the time this is called is left
    /// alone; one that wasn't is not guaranteed to be readable again afterward,
    /// even partially. Returns at once if the response holds no nested stream, or
    /// once its reader has already finished.
    ///
    /// **Not called on ordinary completion.** By the time a response's result has
    /// been forwarded to its caller, this has no way to tell a nested stream the
    /// caller is about to read from one the caller will never touch -- guessing
    /// wrong would silently break the former. So neither `finish_stream` (the
    /// streamed-response completion step) nor `do`/`$remote.exec`'s own
    /// non-stream branch calls this; both instead rely on `exit_check`
    /// (`apply_exit_status_backstop`) being non-blocking -- it polls whether the
    /// peer process has *already* exited and skips its override otherwise, rather
    /// than waiting for an exit that may depend on a stream nobody has read yet.
    /// This method exists for the one case that *does* need every open stream
    /// unconditionally cancelled: explicit job termination (`terminate`, Ctrl-C),
    /// where there is no "the caller might still want this" question left to
    /// preserve, since the whole job is being torn down regardless -- wired from
    /// the job-termination path added in Task 5 Step 8b / Task 6 Step 4b. Called
    /// (via the non-blocking `request_finish_exchange` below) from `do`'s own
    /// job-control handling (`src/builtins/users.rs`), `$remote.exec`'s
    /// (`src/builtins/remote.rs`), and `pup_inner`'s remote-side termination path
    /// (`crush-lang/src/execute.rs`).
    ///
    /// Uncredited, never returns for a response holding a genuinely unbounded
    /// nested stream: cancelling it is purely local, so its writer never finishes.
    /// Credited, cancelling it does make even an unbounded stream's writer stop.
    ///
    /// **Must never be called from a thread this response's own exchange
    /// depends on to keep running** -- see `stream_mux::ExchangeHandle::finish`'s
    /// own doc comment for the precise reasoning and a real, confirmed deadlock
    /// this caused (not just a theoretical risk): a thread that feeds the
    /// exchange's own reader its raw bytes (e.g. `spawn_detagging_pump`'s own
    /// thread), or that must itself keep relaying this exchange's outgoing
    /// control traffic onto the wire (`do`'s "sudo:relay",
    /// `$remote.exec`'s `relay_remote_control`), blocks here forever: this
    /// call can't finish until that same thread goes back to doing the thing
    /// it's now blocked instead of doing. `request_finish_exchange` is the
    /// non-blocking alternative for exactly those callers -- use it instead.
    pub fn finish_exchange(&self) {
        let handles: Vec<stream_mux::ExchangeHandle> = std::mem::take(&mut *self.exchanges.lock());
        for handle in handles {
            handle.finish();
        }
    }

    /// `finish_exchange`'s non-blocking half, for a caller that is itself the
    /// (or a) thread this response's own exchange depends on to keep running --
    /// see `finish_exchange`'s and `stream_mux::ExchangeHandle::request_finish`'s
    /// own doc comments. Starts the same unconditional cancellation (every
    /// stream still open gets a credited `StreamControl{cancel}`) but doesn't
    /// wait for the reader to actually finish reading the exchange to its end;
    /// the caller must not assume that's happened by the time this returns.
    pub fn request_finish_exchange(&self) {
        let handles: Vec<stream_mux::ExchangeHandle> = std::mem::take(&mut *self.exchanges.lock());
        for handle in handles {
            handle.request_finish();
        }
    }

    pub(crate) fn register_exchange(&self, handle: stream_mux::ExchangeHandle) {
        self.exchanges.lock().push(handle);
    }

    /// Whether a structured `Error` frame was received for this response, at the top
    /// level or mid-stream. Only meaningful once whichever thread reads that part of
    /// the response is known to be done: the flag's only writer is that thread,
    /// storing it as its very last act (see `read_response_outcome` and
    /// `read_table_stream`/`read_binary_stream`'s reader threads), so a read that
    /// happens-after its completion -- a `join()`, or a channel receive of something
    /// it sent afterward -- is race-free, and any earlier read is not.
    pub fn saw_structured_error(&self) -> bool {
        self.saw_structured_error.load(Ordering::SeqCst)
    }

    fn mark_structured_error(&self) {
        self.saw_structured_error.store(true, Ordering::SeqCst);
    }

    fn log(&self, log: model::Log) {
        self.global_state.report_warning(Warning::new_with_level(
            log.message,
            self.command.clone(),
            self.source.clone(),
            log_level_from_wire(log.level),
        ));
    }
}

/// Maps the wire's `model::LogLevel` (an `i32` on the decoded message, as prost
/// represents every enum field) onto `Warning`'s own `LogLevel`. An unrecognized
/// value -- a newer peer's level this build doesn't know -- is shown as a plain
/// `Warning` rather than dropped or rejected.
fn log_level_from_wire(level: i32) -> LogLevel {
    match model::LogLevel::try_from(level) {
        Ok(model::LogLevel::Debug) => LogLevel::Debug,
        Ok(model::LogLevel::Info) => LogLevel::Info,
        Ok(model::LogLevel::Warning) | Err(_) => LogLevel::Warning,
    }
}

/// Rebuilds the real `CrushError` a peer reported in an `Error` frame -- see
/// `crush_error_type_from_code` for how an unrecognized code is handled.
fn error_from_wire(e: model::Error) -> CrushError {
    CrushError::from(crush_error_type_from_code(&e.code, e.message))
}

/// The exit-status backstop a caller hands a streamed response's reader: run once
/// the stream has been fully drained and its reader thread joined, *only* if no
/// structured `Error` frame was received (a structured error always wins -- see
/// `finish_stream`). Its own `Err` (e.g. "unexpected exit status") replaces whatever
/// the stream itself ended with.
pub type ExitStatusCheck = Box<dyn FnOnce() -> CrushResult<()> + Send>;

/// What a streamed value's reader thread needs from `read_native_response`'s caller
/// (see `ResponseContext`/`ExitStatusCheck`). `None` (`deserialize_reader_boxed`'s own,
/// context-free path, used by pup) ignores `Log` frames and runs no backstop.
struct StreamHooks {
    context: ResponseContext,
    exit_check: Option<ExitStatusCheck>,
}

/// Reads the top-level `NativeCommandResponse` frame sequence: zero or more `log`
/// frames (each becoming a `Warning` via `context`, in order), then exactly one
/// terminal frame -- `ok` returns `Ok(())` (the result value itself follows on
/// `source`, for the caller to read); `error` returns the peer's own reconstructed
/// `CrushError`, after marking `context`'s structured-error flag as this function's
/// last act. A clean EOF before any terminal frame (the peer exited without
/// responding at all) is its own, *non*-structured error -- whether that's really
/// a failure is the caller's exit-status backstop's call, not this function's.
pub fn read_response_outcome(source: &mut dyn Read, context: &ResponseContext) -> CrushResult<()> {
    loop {
        let Some(response) = read_length_delimited::<model::NativeCommandResponse>(source, None)? else {
            return data_error("Native command exited without writing a response");
        };
        match response.outcome {
            Some(model::native_command_response::Outcome::Log(log)) => context.log(log),
            Some(model::native_command_response::Outcome::Ok(_)) => return Ok(()),
            Some(model::native_command_response::Outcome::Error(e)) => {
                let err = error_from_wire(e);
                context.mark_structured_error();
                return Err(err);
            }
            None => return data_error("Native command response had neither an ok nor an error outcome"),
        }
    }
}

/// Like `read_response_outcome`, but for a protocol with no `Log` frames at all (the
/// helper protocol): a `Log` frame, like end of input, is an outer error (protocol
/// violation), while the peer's own `error` frame is the inner one.
pub(crate) fn read_response_outcome_strict(source: &mut dyn Read) -> CrushResult<CrushResult<()>> {
    let Some(response) = read_length_delimited::<model::NativeCommandResponse>(source, None)? else {
        return data_error("Helper exited without writing a response");
    };
    match response.outcome {
        Some(model::native_command_response::Outcome::Ok(_)) => Ok(Ok(())),
        Some(model::native_command_response::Outcome::Error(e)) => Ok(Err(error_from_wire(e))),
        Some(model::native_command_response::Outcome::Log(_)) => {
            data_error("Helper sent a log frame where a reply was expected")
        }
        None => data_error("Helper response had neither an ok nor an error outcome"),
    }
}

/// The receiving-side counterpart to `write_native_response` +
/// `serialize_native_response_value`: reads the top-level outcome via
/// `read_response_outcome`, then (only on `ok`) the result value itself -- this side
/// owns `source` outright, so a genuine stream result value is fully supported. An
/// atomic value is read as `serialize_native_response_value` writes it (see
/// `read_atomic_response_value`), not as a bare `SerializedValue`. For a streamed result value,
/// `Log`/`Error` frames inside the stream are handled the same way as top-level
/// ones (see `read_table_stream`), and `exit_check` (if any) is the backstop run
/// once that stream is fully drained -- see `ExitStatusCheck`. For an atomic result
/// value, `exit_check` is simply dropped: the caller already knows everything there
/// is to know as soon as this returns, and runs its own check synchronously.
pub fn read_native_response(
    mut source: impl Read + Send + 'static,
    env: &Scope,
    context: &ResponseContext,
    exit_check: Option<ExitStatusCheck>,
) -> CrushResult<Value> {
    read_response_outcome(&mut source, context)?;
    read_response_value(
        Box::new(source),
        env,
        context,
        exit_check,
        None,
        None,
        |mut source, env, context, _control, _on_violation| read_atomic_response_value(source.as_mut(), env, context),
    )
}

/// The `crush --pup` counterpart to `read_native_response`, for `users.rs`'s `do` and
/// `remote.rs`'s `exec`/`pexec`: reads `execute::pup`'s top-level outcome frame
/// sequence (via `read_response_outcome`, identical to a native command's) and then,
/// only on `ok`, the closure's result value -- written by pup with plain
/// `serialize_writer`, so an atomic value is `StreamHeader{value}` + a bare
/// `SerializedValue`, not `serialize_native_response_value`'s one-row shape. A streamed
/// value gets the same `Log`/`Error`/`exit_check` handling as a native command's.
pub fn read_pup_response(
    source: impl Read + Send + 'static,
    env: &Scope,
    context: &ResponseContext,
    exit_check: Option<ExitStatusCheck>,
) -> CrushResult<Value> {
    read_pup_response_with_control(source, env, context, exit_check, None, None)
}

/// `read_pup_response`'s credited counterpart, for `do`'s own long-lived
/// "sudo:stdout" reader (once it has a real way back to the writer, via
/// `control`, for the *response*'s own nested streams -- see
/// `stream_mux::Dispatcher`). `on_violation`, if given, is called the instant
/// the peer is caught sending more of a stream than it was ever granted --
/// see `deserialize_reader_with_control`'s identical parameter for the full
/// reasoning.
pub fn read_pup_response_with_control(
    mut source: impl Read + Send + 'static,
    env: &Scope,
    context: &ResponseContext,
    exit_check: Option<ExitStatusCheck>,
    control: Option<Sender<model::StreamControl>>,
    on_violation: Option<Arc<dyn Fn() + Send + Sync>>,
) -> CrushResult<Value> {
    read_response_outcome(&mut source, context)?;
    read_response_value(
        Box::new(source),
        env,
        context,
        exit_check,
        control,
        on_violation,
        |source, env, context, control, on_violation| {
            deserialize_value_frame_owned(source, env, None, Some(context), control, on_violation)
        },
    )
}

/// The value half shared by `read_native_response`/`read_pup_response`, read after an
/// `ok` outcome: a streamed value is identical for both; `read_atomic` reads the one
/// part their wire shapes differ in. `control`/`on_violation` are only ever
/// `Some` for `read_pup_response_with_control`'s own callers -- `read_atomic`
/// (a native command's atomic response) never holds a nested stream to credit
/// at all, so it simply ignores them.
fn read_response_value(
    mut source: Box<dyn Read + Send>,
    env: &Scope,
    context: &ResponseContext,
    exit_check: Option<ExitStatusCheck>,
    control: Option<Sender<model::StreamControl>>,
    on_violation: Option<Arc<dyn Fn() + Send + Sync>>,
    read_atomic: impl FnOnce(
        Box<dyn Read + Send>,
        &Scope,
        &ResponseContext,
        Option<Sender<model::StreamControl>>,
        Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> CrushResult<Value>,
) -> CrushResult<Value> {
    let Some(header) = read_length_delimited::<model::StreamHeader>(source.as_mut(), None)? else {
        return data_error("Response had an ok outcome but no value");
    };
    let hooks = Some(StreamHooks {
        context: context.clone(),
        exit_check,
    });
    match header.kind {
        Some(model::stream_header::Kind::Table(table_header)) => {
            read_table_stream(table_header, source, env, None, hooks, control, on_violation)
        }
        Some(model::stream_header::Kind::Binary(_)) => read_binary_stream(source, None, hooks),
        Some(model::stream_header::Kind::Value(_)) | None => {
            read_atomic(source, env, context, control, on_violation)
        }
    }
}

/// Writes one top-level `NativeCommandResponse{log}` frame for `warning` -- the
/// sending-side counterpart to `read_response_outcome`'s `Log` handling, used by
/// `execute::pup` to forward the warnings its closure reported ahead of its outcome.
/// Only the message and level cross the wire: the receiving side attributes it to its
/// own call site, the same as any native command's `Log` frame.
pub fn write_response_log(destination: &mut dyn Write, warning: &Warning) -> CrushResult<()> {
    let level = match warning.log_level() {
        LogLevel::Debug => model::LogLevel::Debug,
        LogLevel::Info => model::LogLevel::Info,
        LogLevel::Warning => model::LogLevel::Warning,
    };
    write_length_delimited(
        destination,
        &model::NativeCommandResponse {
            outcome: Some(model::native_command_response::Outcome::Log(model::Log {
                message: warning.message().to_string(),
                level: level as i32,
            })),
        },
    )
}

/// An atomic response value, as `serialize_native_response_value` (and
/// `crush-restricted-lang`'s `serialize_writer_minimal`) writes it: zero or more
/// `TableStreamFrame{log}` frames (each a `Warning`, via `context`), then exactly
/// one terminal frame -- `row`, the value itself, or `error`, the peer's own
/// reconstructed error, after marking `context`'s structured-error flag as this
/// function's last act (read by `NativeCommand::eval` only after receiving this
/// function's result over a channel, so race-free -- see
/// `ResponseContext::saw_structured_error`).
fn read_atomic_response_value(
    source: &mut dyn Read,
    env: &Scope,
    context: &ResponseContext,
) -> CrushResult<Value> {
    loop {
        let Some(frame) = read_length_delimited::<model::TableStreamFrame>(source, None)? else {
            return data_error("Truncated native command response: missing its value frame");
        };
        match frame.body {
            Some(model::table_stream_frame::Body::Log(log)) => context.log(log),
            Some(model::table_stream_frame::Body::Row(sv)) => {
                return deserialize_serialized_value(&sv, env);
            }
            Some(model::table_stream_frame::Body::Error(e)) => {
                let err = error_from_wire(e);
                context.mark_structured_error();
                return Err(err);
            }
            Some(model::table_stream_frame::Body::Nested(_)) | Some(model::table_stream_frame::Body::End(_)) => {
                return data_error("Corrupt native command response: a stream frame where its value was expected");
            }
            None => return data_error("Empty native command response value frame"),
        }
    }
}

/// The completion step of a streamed response, run (via `with_producer`/
/// `set_producer`) the first time a consumer reaches the stream's real end, after
/// its reader thread has been joined -- so `hooks`' structured-error flag, whose
/// only writer is that thread, is final by now. A structured error always wins, as
/// is; otherwise the exit-status backstop (if any) gets the last word, overriding
/// even a clean end of stream.
///
/// Deliberately does *not* call `finish_exchange` here: by this point the
/// top-level stream has already been forwarded to (and read to its end by) the
/// caller, but streams nested in its rows may not have been sent yet, and may
/// still be exactly what the caller wants to read next -- there is no way to tell
/// "abandoned" from "about to be read" from here, so nothing is cancelled on
/// ordinary completion. `exit_check` (see `apply_exit_status_backstop`) is written
/// to tolerate that: a caller passing one (`do`, `$remote.exec`) polls the
/// process's exit status without blocking, rather than waiting for it, precisely
/// so this doesn't need to force any nested stream's fate to find out. See
/// `ResponseContext::finish_exchange`'s own doc comment for where cancellation
/// actually belongs.
fn finish_stream(result: CrushResult<()>, hooks: Option<StreamHooks>) -> CrushResult<()> {
    let Some(hooks) = hooks else {
        return result;
    };
    match hooks.exit_check {
        Some(check) => apply_exit_status_backstop(result, &hooks.context, check),
        None => result,
    }
}

/// The exit-status backstop's override policy, shared by every reader of a response
/// from a child process (`NativeCommand::eval`, `users.rs`'s `do`, `remote.rs`'s
/// `run_remote`, and a streamed response's own completion step, `finish_stream`):
/// once `result` is fully resolved, a structured `Error` frame received anywhere in
/// the response (`context.saw_structured_error()`) always wins -- `result` is returned
/// as is and `exit_check` never runs. Otherwise `exit_check` (typically
/// `check_exit_status` on the child's real exit status) gets the last word: its `Err`
/// replaces `result` -- even an `Ok`, since a nonzero exit means something went wrong
/// even if a value was delivered first -- and only if it passes is `result` returned
/// unchanged.
///
/// Only race-free once whichever thread(s) read the response are done (see
/// `ResponseContext::saw_structured_error`); `exit_check` may block (e.g. on a channel
/// that only learns the exit status once the child has been reaped), so callers must
/// only call this once the child's stdout has been fully read, never while something
/// the child is blocked on still depends on them.
pub fn apply_exit_status_backstop<T>(
    result: CrushResult<T>,
    context: &ResponseContext,
    exit_check: impl FnOnce() -> CrushResult<()>,
) -> CrushResult<T> {
    if context.saw_structured_error() {
        return result;
    }
    exit_check()?;
    result
}

/// The generic, last-resort error the exit-status backstop reports for command
/// `name`: a failed exit that the command never explained itself with a structured
/// `Error` frame, and whose real exit status is unknown here beyond "it failed" --
/// either because the caller passed along only a success flag (currently
/// `remote.rs`, which does read the SSH channel's real exit code and exit signal, but
/// collapses them into `exit_ok: bool` first -- it could map them to the specific
/// variants `check_exit_status` uses, but doesn't yet), or because a local
/// `ExitStatus` carried neither an exit code nor a signal (see `check_exit_status`).
pub fn unexpected_exit_status<T>(name: &str) -> CrushResult<T> {
    Err(CrushErrorType::ExecutionError(format!("Unexpected exit status for command `{}`", name)).into())
}

/// The exit-status backstop itself, for a locally spawned child: a nonzero or
/// signal-killed `status` means something went wrong, whatever (if anything) the
/// command managed to send first. Callers only consult this via
/// `apply_exit_status_backstop`, i.e. only when no structured `Error` frame was
/// received for the response -- a structured error is always the better explanation.
///
/// Reports the specific variant the real status calls for: `ProcessExitedWithStatus`
/// for a clean nonzero exit, `ProcessKilledBySignal` for a signal-killed one, so a
/// `catch` block can tell a deliberate failure exit from a crash. `ExecutionError`
/// (`unexpected_exit_status`) remains the fallback for a status that is neither,
/// which on Unix should be unreachable for a reaped child.
pub fn check_exit_status(name: &str, status: std::process::ExitStatus) -> CrushResult<()> {
    use std::os::unix::process::ExitStatusExt;
    if status.success() {
        Ok(())
    } else if let Some(code) = status.code() {
        Err(CrushErrorType::ProcessExitedWithStatus(format!("command `{}` exited with status {}", name, code)).into())
    } else if let Some(signal) = status.signal() {
        Err(CrushErrorType::ProcessKilledBySignal(format!("command `{}` was killed by signal {}", name, signal)).into())
    } else {
        unexpected_exit_status(name)
    }
}

// ---------------------------------------------------------------------------
// Long-lived, bidirectional exchange support for `do`/`$remote.exec` (Task 5/6
// of the pup pull-based flow control plan) -- see `PupFrame`'s own doc
// comment in crush.proto for the wire shape this is built around.
// ---------------------------------------------------------------------------

/// The write-side credit ledger for a value written via `write_long_lived`:
/// a thin, fully `pub` handle around `stream_mux::Credit`'s own internals, so
/// a caller in another crate (`do`'s own "sudo:stdout" reader, reading
/// incoming `StreamControl` about the forwarded input it's sending) can feed
/// it every incoming grant/cancel without needing to know anything else
/// about `stream_mux`.
#[derive(Clone)]
pub struct CreditSink(Arc<stream_mux::Credit>);

impl CreditSink {
    pub fn new() -> CreditSink {
        CreditSink(stream_mux::Credit::new())
    }

    /// Applies one incoming `StreamControl` -- a peer's `RequestRows`/`Cancel`
    /// for one of *this* side's own nested streams -- to this ledger. Safe to
    /// call for a stream id this ledger never heard of (not tracked yet, or
    /// already forgotten): a no-op, same as `stream_mux::Credit`'s own methods.
    pub fn apply(&self, control: &model::StreamControl) {
        match control.action {
            Some(model::stream_control::Action::RequestRows(rows)) => {
                self.0.grant_credit(control.stream_id, rows);
            }
            Some(model::stream_control::Action::Cancel(_)) => {
                self.0.cancel(control.stream_id);
            }
            None => {}
        }
    }

    /// Cancels every stream this ledger governs -- for when the peer is
    /// gone (nothing will ever grant credit again) or this side's own job is
    /// being torn down explicitly: releases any pump currently blocked in
    /// `Credit::acquire`, waiting for a grant that will now never come, so
    /// `run_mux`'s own write loop can finally end instead of hanging --
    /// otherwise orphaning the process forever (see `OnDisconnect`'s own doc
    /// comment on `spawn_detagging_pump`).
    pub fn cancel_all(&self) {
        self.0.cancel_all();
    }
}

impl Default for CreditSink {
    fn default() -> CreditSink {
        CreditSink::new()
    }
}

/// What arrived reading one frame off a `do`/`$remote.exec` exchange's own
/// tagged pipe -- see `PupFrame`'s doc comment in crush.proto. `Data` is the
/// opaque bytes of whatever frame this side would otherwise have written
/// unwrapped, handed to the caller's own, unchanged decode logic;
/// `StreamControl`/`JobControl` are already fully decoded.
pub enum TaggedFrame {
    Data(Vec<u8>),
    StreamControl(model::StreamControl),
    JobControl(model::JobControl),
    /// Clean end of the underlying transport: no bytes at all where the next
    /// frame's own length prefix was about to start.
    Eof,
}

/// Reads one `PupFrame` off `source` -- see `TaggedFrame`/`write_tagged`.
pub fn read_tagged_frame(source: &mut dyn Read, max_len: Option<usize>) -> CrushResult<TaggedFrame> {
    let Some(frame) = read_length_delimited::<model::PupFrame>(source, max_len)? else {
        return Ok(TaggedFrame::Eof);
    };
    Ok(match frame.body {
        Some(model::pup_frame::Body::Data(bytes)) => TaggedFrame::Data(bytes),
        Some(model::pup_frame::Body::StreamControl(sc)) => TaggedFrame::StreamControl(sc),
        Some(model::pup_frame::Body::JobControl(jc)) => TaggedFrame::JobControl(jc),
        None => TaggedFrame::Data(Vec::new()),
    })
}

/// Writes `bytes` (an already fully-encoded frame) wrapped as `PupFrame{data}`
/// -- the write-side counterpart to `read_tagged_frame`/`Detagger`.
pub fn write_tagged(destination: &mut dyn Write, bytes: &[u8]) -> CrushResult<()> {
    stream_mux::write_tagged(destination, bytes)
}

/// Encodes `body` as a tagged `PupFrame` and sends it on `extra` -- `true` on success,
/// `false` once nothing reads `extra` any more (the relay/pump thread on the other end
/// has ended). Shared by `users.rs`'s "sudo:relay" (`relay_control_to_wire`) and
/// `remote.rs`'s `relay_remote_control`: both merge this side's own emitted
/// `StreamControl`/`JobControl` traffic into an `extra: Sender<Vec<u8>>` channel feeding
/// whatever long-lived writer (`do`'s write loop, `remote.rs`'s `ChannelIo`) actually
/// puts the bytes on the wire.
pub fn send_frame(extra: &Sender<Vec<u8>>, body: model::pup_frame::Body) -> bool {
    let frame = model::PupFrame { body: Some(body) };
    extra.send(frame.encode_length_delimited_to_vec()).is_ok()
}

/// Spawns a thread that reads tagged `PupFrame`s off `source` for the life of
/// the connection, forwarding every `Data` frame's bytes, verbatim, into the
/// `Read` this returns -- so any existing, unmodified frame-decoding function
/// (`read_pup_response_with_control`, `deserialize_reader_with_control`,
/// `read_length_delimited::<M>`, ...) can read it exactly as if it were the
/// real, untagged source -- and dispatching `StreamControl`/`JobControl`
/// frames directly via `on_control`/`on_job` as they arrive.
///
/// This is what keeps a `do`/`$remote.exec` exchange's control traffic
/// flowing for the connection's whole life, not just while something else
/// happens to be reading the returned `Read`: a *single* thread permanently
/// owns `source` (reading it for as long as the underlying transport stays
/// open), decoupled from however long the data-plane side of the exchange
/// needs its own copy -- which may be nothing at all (e.g. forwarded input
/// with no nested stream, which nothing would otherwise keep reading for
/// past its own one value frame) or may outlive this call by a long margin
/// (a nested stream's own background reader, draining the returned `Read`
/// long after the value it came from was already handed back).
/// Wraps the real end of `spawn_detagging_pump`'s own internal pipe so a
/// genuine error the pump hit reading `source` (a truncated/corrupt frame,
/// a real I/O failure -- anything `read_tagged_frame` reports as `Err`, as
/// opposed to a clean `Eof`) survives to whoever reads this, instead of
/// silently looking like an ordinary, successful end of stream. The pump
/// sets `error` (its last act, strictly before dropping its own write end,
/// which is what lets this ever observe `Ok(0)` from `inner` at all) only on
/// a real error, never on a clean `Eof`; this surfaces it, once, the first
/// time a caller's read of `inner` actually reaches that `Ok(0)` -- not
/// before, since a genuine data frame already in flight must still be
/// delivered first.
struct DetaggedReader<R> {
    inner: R,
    error: Arc<parking_lot::Mutex<Option<CrushError>>>,
}

impl<R: Read> Read for DetaggedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n == 0 {
            if let Some(e) = self.error.lock().take() {
                return Err(std::io::Error::other(e));
            }
        }
        Ok(n)
    }
}

/// Called exactly once, whenever `spawn_detagging_pump`'s own loop ends for
/// any reason -- a clean `Eof`, a real decode/IO error, or the local
/// consumer of its returned `Read` going away -- i.e. the instant this side
/// knows it will never read another tagged frame off the peer again.
///
/// This is the fix for a real, previously-shipped bug (confirmed live: a
/// pump blocked in `Credit::acquire`, waiting for a grant that will now
/// never come because the peer is gone, orphaned `crush --pup` forever):
/// nothing else ever notices "the peer disappeared" from the *write* side's
/// own perspective, since the blocked pump thread itself has nothing to do
/// but wait. Every caller passes a closure that calls
/// `CreditSink::cancel_all` on whichever ledger governs *this side's own*
/// outgoing nested streams (the opposite direction from whatever
/// `spawn_detagging_pump` itself is reading), releasing any pump stuck in
/// `Credit::acquire` so `run_mux`'s own loop can finally end and the process
/// can exit, instead of hanging on a grant that was never coming.
pub type OnDisconnect = Box<dyn FnOnce() + Send>;

pub fn spawn_detagging_pump(
    mut source: impl Read + Send + 'static,
    max_len: Option<usize>,
    mut on_control: impl FnMut(model::StreamControl) + Send + 'static,
    mut on_job: impl FnMut(model::JobControl) + Send + 'static,
    on_disconnect: OnDisconnect,
) -> CrushResult<impl Read + Send + 'static> {
    let (reader, mut writer) = std::io::pipe()?;
    let error: Arc<parking_lot::Mutex<Option<CrushError>>> = Arc::new(parking_lot::Mutex::new(None));
    let pump_error = error.clone();
    thread::Builder::new()
        .name("pup-control-detag".to_string())
        .spawn(move || {
            // Runs on every exit from the loop below, via this guard rather
            // than at each individual `return`: a panic partway through
            // `on_control`/`on_job` must still release any blocked pump
            // instead of leaving it stuck forever with no one left to
            // report the panic's own error either.
            struct RunOnDrop(Option<OnDisconnect>);
            impl Drop for RunOnDrop {
                fn drop(&mut self) {
                    if let Some(f) = self.0.take() {
                        f();
                    }
                }
            }
            let _on_disconnect = RunOnDrop(Some(on_disconnect));
            loop {
                match read_tagged_frame(&mut source, max_len) {
                    Ok(TaggedFrame::Data(bytes)) => {
                        if !bytes.is_empty() && writer.write_all(&bytes).is_err() {
                            return;
                        }
                    }
                    Ok(TaggedFrame::StreamControl(sc)) => on_control(sc),
                    Ok(TaggedFrame::JobControl(jc)) => on_job(jc),
                    // A clean, expected end of the underlying transport: nothing
                    // further to report.
                    Ok(TaggedFrame::Eof) => return,
                    // A real failure reading/decoding `source` -- a truncated or
                    // corrupt frame, a genuine I/O error -- as opposed to the
                    // `Eof` case above: recorded before this thread's own write
                    // end of the pipe is dropped, so `DetaggedReader` can report
                    // it instead of a silently-truncated-but-"successful" read.
                    Err(e) => {
                        *pump_error.lock() = Some(e);
                        return;
                    }
                }
            }
        })?;
    Ok(DetaggedReader { inner: reader, error })
}

/// The long-lived half of writing a value tagged and credited -- see
/// `begin_long_lived_write`/`write_long_lived`. Split out from the quick,
/// synchronous part specifically so a caller whose own thread must finish
/// quickly (`do`'s "sudo:stdin", tagged to its containing job -- see Task 5
/// Step 4e's own doc comment on why that job's own join must not wait on
/// anything open-ended) can hand this part off to a *different* thread
/// (tagged to whichever job defers joining it until the exchange is
/// actually drained/dropped) instead of running it itself.
pub struct LongLivedWrite {
    destination: Box<dyn Write + Send>,
    exchange: Arc<stream_mux::Exchange>,
    declared: Vec<(u64, stream_mux::PendingStream)>,
}

impl LongLivedWrite {
    /// Runs for the life of the connection -- see `write_long_lived`'s own
    /// doc comment (this is its second half, in full).
    pub fn run(self, extra: Receiver<Vec<u8>>) -> CrushResult<()> {
        stream_mux::run_mux(
            self.destination,
            self.exchange,
            stream_mux::Mode::Value,
            stream_mux::Top::None,
            self.declared,
            true,
            Some(extra),
        )
    }
}

/// The quick, synchronous half of `write_long_lived`: writes `value` (if
/// any), tagged (see `PupFrame`), with any stream nested in it -- including
/// a *bare* top-level `table_input_stream`/`binary_stream` value itself,
/// written via the same `StreamRef`-plus-multiplexed-framing path as a
/// nested one rather than the optimized top-level shape `serialize_writer`
/// uses, so it can share one `run_mux` loop with everything else on this
/// pipe -- sent credited via a freshly created ledger (`CreditSink`,
/// returned so the caller's own read-side loop can feed it every incoming
/// grant/cancel for these streams -- see `CreditSink::apply`). Returns
/// `value`'s own nested streams (if any), ready for `LongLivedWrite::run` to
/// take over -- see that method, or `write_long_lived`, for the rest.
pub fn begin_long_lived_write(
    value: Option<Value>,
    destination: impl Write + Send + 'static,
    credit: &CreditSink,
) -> CrushResult<LongLivedWrite> {
    let mut destination: Box<dyn Write + Send> = Box::new(destination);
    let exchange = stream_mux::Exchange::with_credit(credit.0.clone());
    let declared = match value {
        Some(value) => {
            let (sv, declared) = build_serialized_value_with_streams(value, Some(exchange.clone()))?;
            let mut buf = Vec::new();
            write_value_frames(&mut buf, &sv)?;
            write_tagged(destination.as_mut(), &buf)?;
            declared
        }
        None => Vec::new(),
    };
    Ok(LongLivedWrite { destination, exchange, declared })
}

/// `begin_long_lived_write` followed immediately by `LongLivedWrite::run`,
/// both on the calling thread -- for a caller with no equivalent "this
/// thread must finish quickly" constraint of its own (`pup_inner`'s response
/// writer, already a plain, not-job-tracked thread it joins directly) and so
/// no reason to split them across two. Then keeps `destination` open for the
/// life of the connection, interleaving whatever `extra` is given (already
/// fully-encoded `PupFrame` bytes -- the caller's own `StreamControl`/
/// `JobControl` traffic for the exchange's *other* direction) with `value`'s
/// own nested-stream frames.
///
/// Never spawns a thread of its own: meant to run directly on the caller's
/// own single, already-long-lived writer thread, so nothing else ever
/// writes to `destination` concurrently -- see Task 5 Step 5's own doc
/// comment on why a single owner is essential. Returns once `destination`
/// fails (the peer is gone -- not an error, see `stream_mux::run_mux`) or
/// `extra` disconnects and every nested stream of `value` has ended.
pub fn write_long_lived(
    value: Option<Value>,
    destination: impl Write + Send + 'static,
    credit: &CreditSink,
    extra: Receiver<Vec<u8>>,
) -> CrushResult<()> {
    begin_long_lived_write(value, destination, credit)?.run(extra)
}

/// Reads a top-level table stream: hands back a live stream at once, fed by a
/// `pup-stream-reader` thread reading its `TableStreamFrame`s (and those of any
/// stream nested in its rows) as they arrive -- see `stream_mux::run_top_table`.
///
/// The stream's producer hook, run when a consumer reaches its end, takes the
/// stream's own result from that thread (which publishes it, after the
/// structured-error flag, just before disconnecting the stream -- see
/// `ResponseContext::saw_structured_error`), then runs `hooks`' exit-status
/// backstop, see `finish_stream`.
fn read_table_stream(
    header: model::TableStreamHeader,
    source: Box<dyn Read + Send>,
    env: &Scope,
    max_len: Option<usize>,
    hooks: Option<StreamHooks>,
    control: Option<Sender<model::StreamControl>>,
    on_violation: Option<Arc<dyn Fn() + Send + Sync>>,
) -> CrushResult<Value> {
    let column_types: Vec<ColumnType> = on_pup_stack(|| {
        let mut header_state = new_deserialization_state(env, header.elements.len());
        header
            .column_types
            .iter()
            .map(|&idx| ColumnType::deserialize(idx as usize, &header.elements, &mut header_state))
            .collect::<CrushResult<_>>()
    })?;
    let (output, input) = streams(column_types)?;
    let (result_sender, result_receiver) = crossbeam::channel::bounded(1);
    let top = stream_mux::TopTableReader {
        output: Some(output),
        result: result_sender,
        context: hooks.as_ref().map(|h| h.context.clone()),
    };
    // Uncredited (`control: None`) for every caller except `do`/`pup_inner`/
    // `$remote.exec`'s own bidirectional exchanges -- see
    // `deserialize_value_frame_owned`'s identical comment above.
    stream_mux::spawn_reader(
        source,
        env,
        max_len,
        stream_mux::new_sink_collector(),
        stream_mux::ReadMode::TopTable(top),
        hooks.as_ref().map(|h| &h.context),
        control,
        on_violation,
    )?;
    input.with_producer(move || {
        let result = match result_receiver.recv() {
            Ok(res) => res,
            Err(_) => error("pup: stream reader thread panicked"),
        };
        finish_stream(result, hooks)
    });
    Ok(Value::TableInputStream(Arc::new(input)))
}

fn read_binary_stream(
    mut source: Box<dyn Read + Send>,
    max_len: Option<usize>,
    hooks: Option<StreamHooks>,
) -> CrushResult<Value> {
    let (writer, mut reader) = binary_channel();
    let context = hooks.as_ref().map(|h| h.context.clone());
    let handle = thread::Builder::new()
        .name("pup-stream-reader".to_string())
        .spawn(move || -> CrushResult<()> {
            let mut structured = false;
            let result = drain_binary_frames(source.as_mut(), writer, max_len, context.as_ref(), &mut structured);
            drop(source);
            // The very last thing this thread does -- see `read_table_stream`.
            if structured {
                if let Some(context) = &context {
                    context.mark_structured_error();
                }
            }
            result
        })?;
    reader.set_producer(Box::new(move || {
        let result = match handle.join() {
            Ok(res) => res,
            Err(_) => error("pup: stream reader thread panicked"),
        };
        finish_stream(result, hooks)
    }));
    Ok(Value::BinaryInputStream(reader))
}

/// `read_binary_stream`'s reader-thread loop. Takes `writer` by value so it's
/// dropped (disconnecting the consumer's end) as soon as this returns; sets
/// `*structured` exactly when it returns because of an `Error` frame.
fn drain_binary_frames(
    source: &mut dyn Read,
    mut writer: Box<dyn crate::lang::data::binary::BinaryWriter>,
    max_len: Option<usize>,
    context: Option<&ResponseContext>,
    structured: &mut bool,
) -> CrushResult<()> {
    loop {
        let Some(frame) = read_length_delimited::<model::BinaryStreamFrame>(source, max_len)? else {
            return Ok(());
        };
        match frame.body {
            Some(model::binary_stream_frame::Body::Chunk(bytes)) => {
                if writer.write_all(&bytes).is_err() {
                    return Ok(());
                }
            }
            Some(model::binary_stream_frame::Body::Log(log)) => {
                if let Some(context) = context {
                    context.log(log);
                }
            }
            Some(model::binary_stream_frame::Body::Error(e)) => {
                *structured = true;
                return Err(error_from_wire(e));
            }
            None => return data_error("Empty binary stream frame"),
        }
    }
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

// `Value` implements `PartialEq` but deliberately not `Debug` (several of its
// variants -- `Scope`, `Command`, a cyclic `Struct`/`Dict`/`List` -- can't
// support a sensible, terminating `{:?}` in general), so these tests compare
// with plain `==`/`match` rather than `assert_eq!`/`unwrap_err()`, both of
// which would otherwise require `Value: Debug` to format a failure message.
/// A `Write` destination that's both cloneable and shares the same
/// underlying buffer across clones (via `Arc<Mutex<..>>`) -- used only by
/// the tests below so a single in-memory buffer can be handed to
/// `write_native_request`/`write_native_response` (as a borrowed `&mut dyn
/// Write`) and then, separately, to `serialize_writer` (which needs an
/// *owned* `impl Write + Send + 'static`), with both writes landing in the
/// same byte stream -- exactly the two-step pattern `users.rs`'s `do` uses
/// for the real pup protocol (`write_pup_command` then `serialize_writer`
/// into the same child-process stdin), just with a `Vec<u8>` standing in for
/// the stdin pipe.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

#[cfg(test)]
impl SharedBuf {
    pub(crate) fn new() -> Self {
        SharedBuf(std::sync::Arc::new(std::sync::Mutex::new(Vec::new())))
    }

    /// Snapshots the bytes written so far, for handing to a `Read` side.
    pub(crate) fn take(&self) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }
}

#[cfg(test)]
impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod native_command_tests {
    use super::*;
    use crate::lang::errors::command_error;
    use std::io::Cursor;

    fn test_context() -> ResponseContext {
        let (printer, _handle) = crate::lang::printer::noop();
        let global_state = GlobalState::new(printer, crate::lang::state::global_state::RunMode::NonInteractive, Scope::create_root()).unwrap();
        ResponseContext::new(global_state, None, None)
    }

    #[test]
    fn a_request_with_no_input_round_trips() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(vec![("host", Value::from("example.com"))], None));
        let mut buf = Vec::new();
        write_native_request(args.clone(), false, &mut buf).unwrap();
        let (read_args, read_input) = read_native_request(Cursor::new(buf), &env).unwrap();
        assert!(read_args == args);
        assert!(read_input.is_none());
    }

    #[test]
    fn a_request_with_input_round_trips() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(Vec::<(&str, Value)>::new(), None));
        let input = Value::from("piped in");
        let shared = SharedBuf::new();
        write_native_request(args.clone(), true, &mut shared.clone()).unwrap();
        serialize_writer(input.clone(), shared.clone())
            .unwrap()
            .join()
            .unwrap();
        let (_, read_input) = read_native_request(Cursor::new(shared.take()), &env).unwrap();
        assert!(read_input == Some(input));
    }

    #[test]
    fn a_successful_response_round_trips() {
        let env = Scope::create_root();
        let value = Value::from(42i128);
        let shared = SharedBuf::new();
        write_native_response(Ok(value.clone()), &mut shared.clone()).unwrap();
        serialize_native_response_value(value.clone(), shared.clone())
            .unwrap()
            .join()
            .unwrap();
        let result = read_native_response(Cursor::new(shared.take()), &env, &test_context(), None).unwrap();
        assert!(result == value);
    }

    #[test]
    fn a_failure_response_becomes_a_crush_result_err() {
        let env = Scope::create_root();
        let mut buf = Vec::new();
        write_native_response(command_error("boom"), &mut buf).unwrap();
        let err = match read_native_response(Cursor::new(buf), &env, &test_context(), None) {
            Err(e) => e,
            Ok(_) => panic!("expected a command_error, got a value"),
        };
        assert_eq!(err.message(), "boom");
    }

    #[test]
    fn a_completely_empty_response_is_a_crush_result_err_not_a_panic() {
        let env = Scope::create_root();
        let err = match read_native_response(Cursor::new(Vec::new()), &env, &test_context(), None) {
            Err(e) => e,
            Ok(_) => panic!("expected an error, got a value"),
        };
        assert!(err.message().len() > 0); // exact wording is this task's own call
    }
}

/// The reading side of `Log`/`Error` frames, at the top level
/// (`read_response_outcome`) and mid-stream (`read_table_stream`/
/// `read_binary_stream`, via `read_native_response`): every test here feeds real,
/// proto-encoded frame bytes through the real reader, never a hand-built
/// `model::...` value straight into a helper.
#[cfg(test)]
mod response_frame_tests {
    use super::*;
    use crate::lang::ast::source::SourceType;
    use crate::lang::errors::CrushErrorType;
    use crate::lang::state::global_state::RunMode;
    use std::io::Cursor;
    use std::sync::Mutex;

    fn test_global_state() -> GlobalState {
        let (printer, _handle) = crate::lang::printer::noop();
        GlobalState::new(printer, RunMode::NonInteractive, Scope::create_root()).unwrap()
    }

    fn test_source() -> Source {
        Source::new(SourceType::Input, "$io.ping x")
    }

    fn context(global_state: &GlobalState) -> ResponseContext {
        ResponseContext::new(global_state.clone(), Some("ping".to_string()), Some(test_source()))
    }

    fn log(message: &str, level: model::LogLevel) -> model::Log {
        model::Log { message: message.to_string(), level: level as i32 }
    }

    fn wire_error(code: &str, message: &str) -> model::Error {
        model::Error { code: code.to_string(), message: message.to_string() }
    }

    fn response(outcome: model::native_command_response::Outcome) -> model::NativeCommandResponse {
        model::NativeCommandResponse { outcome: Some(outcome) }
    }

    fn table_frame(body: model::table_stream_frame::Body) -> model::TableStreamFrame {
        model::TableStreamFrame { body: Some(body) }
    }

    fn columns() -> Vec<ColumnType> {
        vec![ColumnType::new("n", ValueType::Integer, "n")]
    }

    fn row(n: i128) -> Row {
        Row::new(vec![Value::from(n)])
    }

    /// `NativeCommandResponse{ok}` then a table stream header, then whatever
    /// `frames` writes -- the full byte sequence of a streamed native response.
    fn table_response(frames: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        let mut buf = Vec::new();
        write_length_delimited(&mut buf, &response(model::native_command_response::Outcome::Ok(true))).unwrap();
        write_table_stream_header(&mut buf, &columns()).unwrap();
        frames(&mut buf);
        buf
    }

    fn read_table(bytes: Vec<u8>, ctx: &ResponseContext, exit_check: Option<ExitStatusCheck>) -> Arc<crate::lang::pipe::TableInputStream> {
        match read_native_response(Cursor::new(bytes), &Scope::create_root(), ctx, exit_check) {
            Ok(Value::TableInputStream(s)) => s,
            Ok(other) => panic!("expected a table_input_stream, got {}", other.value_type()),
            Err(e) => panic!("expected a table_input_stream, got error {}", e.message()),
        }
    }

    /// Drains `stream` to its real end: the rows, then the error (if any) its
    /// completion step resolved the end of the stream to.
    fn drain(stream: &crate::lang::pipe::TableInputStream) -> (Vec<Row>, Option<CrushError>) {
        let mut rows = Vec::new();
        loop {
            match stream.recv() {
                Ok(row) => rows.push(row),
                Err(e) if e.is_disconnected() => return (rows, None),
                Err(e) => return (rows, Some(e)),
            }
        }
    }

    fn integers(rows: &[Row]) -> Vec<i128> {
        rows.iter()
            .map(|r| match &r.cells()[0] {
                Value::Integer(i) => *i,
                _ => panic!("expected an integer cell"),
            })
            .collect()
    }

    fn warning_summary(global_state: &GlobalState) -> Vec<(String, LogLevel)> {
        global_state.warnings().iter().map(|w| (w.message().to_string(), w.log_level())).collect()
    }

    #[test]
    fn read_response_outcome_surfaces_logs_as_warnings_before_the_terminal_frame() {
        let global_state = test_global_state();
        let ctx = context(&global_state);
        let mut buf = Vec::new();
        write_length_delimited(&mut buf, &response(model::native_command_response::Outcome::Log(log("careful", model::LogLevel::Info)))).unwrap();
        write_length_delimited(&mut buf, &response(model::native_command_response::Outcome::Ok(true))).unwrap();
        assert!(read_response_outcome(&mut Cursor::new(buf), &ctx).is_ok());
        assert_eq!(warning_summary(&global_state), vec![("careful".to_string(), LogLevel::Info)]);
        assert!(!ctx.saw_structured_error());
    }

    #[test]
    fn read_response_outcome_reconstructs_the_specific_error_code() {
        let global_state = test_global_state();
        let ctx = context(&global_state);
        let mut buf = Vec::new();
        write_length_delimited(&mut buf, &response(model::native_command_response::Outcome::Error(wire_error("InvalidData", "bad")))).unwrap();
        let err = read_response_outcome(&mut Cursor::new(buf), &ctx).unwrap_err();
        assert!(matches!(err.error_type(), CrushErrorType::InvalidData(m) if m == "bad"));
        assert!(ctx.saw_structured_error());
    }

    #[test]
    fn read_response_outcome_falls_back_to_external_for_an_unrecognized_code_over_real_bytes() {
        let global_state = test_global_state();
        let ctx = context(&global_state);
        let mut buf = Vec::new();
        write_length_delimited(&mut buf, &response(model::native_command_response::Outcome::Error(wire_error("SomeFutureVariant", "bad")))).unwrap();
        let err = read_response_outcome(&mut Cursor::new(buf), &ctx).unwrap_err();
        assert!(matches!(err.error_type(), CrushErrorType::External(code, m) if *code == "SomeFutureVariant" && m == "bad"));
        assert!(ctx.saw_structured_error());
    }

    /// No response at all is an error, but not a *structured* one -- whether it's
    /// really a failure is left to the caller's exit-status backstop.
    #[test]
    fn read_response_outcome_on_an_empty_response_is_an_unstructured_error() {
        let ctx = context(&test_global_state());
        assert!(read_response_outcome(&mut Cursor::new(Vec::new()), &ctx).is_err());
        assert!(!ctx.saw_structured_error());
    }

    #[test]
    fn a_top_level_log_is_attributed_to_the_given_command_and_source() {
        let global_state = test_global_state();
        let shared = SharedBuf::new();
        write_length_delimited(&mut shared.clone(), &response(model::native_command_response::Outcome::Log(log("careful", model::LogLevel::Warning)))).unwrap();
        write_native_response(Ok(Value::Empty), &mut shared.clone()).unwrap();
        serialize_native_response_value(Value::from(1i128), shared.clone()).unwrap().join().unwrap();
        let value = read_native_response(Cursor::new(shared.take()), &Scope::create_root(), &context(&global_state), None).unwrap();
        assert!(value == Value::from(1i128));
        let warnings = global_state.warnings();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].command().as_deref(), Some("ping"));
        let source = warnings[0].source().as_ref().expect("the warning should carry the call site's source");
        assert_eq!(source.location(), test_source().location());
        assert!(matches!(source.file(), None)); // `SourceType::Input`, as given
    }

    /// `NativeCommandResponse{ok}`, `StreamHeader{value}`, then whatever `frames`
    /// writes -- an atomic native response, as `serialize_native_response_value`
    /// (and `crush-restricted-lang`'s `serialize_writer_minimal`) frames it.
    fn atomic_response(frames: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        let mut buf = Vec::new();
        write_length_delimited(&mut buf, &response(model::native_command_response::Outcome::Ok(true))).unwrap();
        write_length_delimited(&mut buf, &model::StreamHeader { kind: Some(model::stream_header::Kind::Value(true)) }).unwrap();
        frames(&mut buf);
        buf
    }

    fn value_frame(value: Value) -> model::TableStreamFrame {
        table_frame(model::table_stream_frame::Body::Row(build_serialized_value(value).unwrap()))
    }

    #[test]
    fn an_atomic_value_can_be_preceded_by_logs() {
        let global_state = test_global_state();
        let ctx = context(&global_state);
        let bytes = atomic_response(|buf| {
            write_length_delimited(buf, &table_frame(model::table_stream_frame::Body::Log(log("first", model::LogLevel::Debug)))).unwrap();
            write_length_delimited(buf, &table_frame(model::table_stream_frame::Body::Log(log("second", model::LogLevel::Info)))).unwrap();
            write_length_delimited(buf, &value_frame(Value::from("hi"))).unwrap();
        });
        let value = read_native_response(Cursor::new(bytes), &Scope::create_root(), &ctx, None).unwrap();
        assert!(value == Value::from("hi"));
        assert_eq!(
            warning_summary(&global_state),
            vec![("first".to_string(), LogLevel::Debug), ("second".to_string(), LogLevel::Info)]
        );
        assert!(!ctx.saw_structured_error());
    }

    #[test]
    fn an_atomic_value_frame_can_be_a_structured_error_instead() {
        let ctx = context(&test_global_state());
        let bytes = atomic_response(|buf| {
            write_length_delimited(buf, &table_frame(model::table_stream_frame::Body::Error(wire_error("InvalidData", "bad")))).unwrap();
        });
        let err = match read_native_response(Cursor::new(bytes), &Scope::create_root(), &ctx, None) {
            Err(e) => e,
            Ok(_) => panic!("expected the structured error"),
        };
        assert!(matches!(err.error_type(), CrushErrorType::InvalidData(m) if m == "bad"));
        assert!(ctx.saw_structured_error());
    }

    /// `serialize_native_response_value` and `read_native_response` agree for an
    /// atomic value -- and the value really is framed, not a bare `SerializedValue`.
    #[test]
    fn serialize_native_response_value_frames_an_atomic_value() {
        let shared = SharedBuf::new();
        write_native_response(Ok(Value::Empty), &mut shared.clone()).unwrap();
        serialize_native_response_value(Value::from(7i128), shared.clone()).unwrap().join().unwrap();
        let bytes = shared.take();
        let mut cursor = Cursor::new(bytes.clone());
        read_length_delimited::<model::NativeCommandResponse>(&mut cursor, None).unwrap().unwrap();
        read_length_delimited::<model::StreamHeader>(&mut cursor, None).unwrap().unwrap();
        let frame = read_length_delimited::<model::TableStreamFrame>(&mut cursor, None).unwrap().unwrap();
        assert!(matches!(frame.body, Some(model::table_stream_frame::Body::Row(_))));
        let value = read_native_response(Cursor::new(bytes), &Scope::create_root(), &context(&test_global_state()), None).unwrap();
        assert!(value == Value::from(7i128));
    }

    #[test]
    fn read_table_stream_surfaces_mid_stream_log_as_warning_and_continues() {
        let global_state = test_global_state();
        let ctx = context(&global_state);
        let bytes = table_response(|buf| {
            write_table_row_frame(buf, &row(1)).unwrap();
            write_length_delimited(buf, &table_frame(model::table_stream_frame::Body::Log(log("row 2 skipped", model::LogLevel::Warning)))).unwrap();
            write_table_row_frame(buf, &row(3)).unwrap();
        });
        let stream = read_table(bytes, &ctx, None);
        let (rows, err) = drain(&stream);
        assert_eq!(integers(&rows), vec![1, 3]);
        assert!(err.is_none());
        assert_eq!(warning_summary(&global_state), vec![("row 2 skipped".to_string(), LogLevel::Warning)]);
        let warnings = global_state.warnings();
        assert_eq!(warnings[0].command().as_deref(), Some("ping"));
        assert!(warnings[0].source().is_some());
    }

    #[test]
    fn read_table_stream_sets_the_error_seen_flag_only_on_an_error_frame() {
        // A clean end of stream: flag stays false.
        let ctx = context(&test_global_state());
        let stream = read_table(table_response(|buf| write_table_row_frame(buf, &row(1)).unwrap()), &ctx, None);
        let (rows, err) = drain(&stream);
        assert_eq!(integers(&rows), vec![1]);
        assert!(err.is_none());
        assert!(!ctx.saw_structured_error());

        // Ending in a structured error frame: flag set, error reconstructed exactly.
        let ctx = context(&test_global_state());
        let stream = read_table(
            table_response(|buf| {
                write_table_row_frame(buf, &row(1)).unwrap();
                write_length_delimited(buf, &table_frame(model::table_stream_frame::Body::Error(wire_error("InvalidData", "bad")))).unwrap();
            }),
            &ctx,
            None,
        );
        let (rows, err) = drain(&stream);
        assert_eq!(integers(&rows), vec![1]);
        let err = err.expect("the stream should end with the structured error");
        assert!(matches!(err.error_type(), CrushErrorType::InvalidData(m) if m == "bad"));
        assert!(ctx.saw_structured_error());
    }

    #[test]
    fn read_table_stream_surfaces_multiple_logs_in_order() {
        let global_state = test_global_state();
        let ctx = context(&global_state);
        let bytes = table_response(|buf| {
            write_length_delimited(buf, &table_frame(model::table_stream_frame::Body::Log(log("first", model::LogLevel::Info)))).unwrap();
            write_table_row_frame(buf, &row(1)).unwrap();
            write_length_delimited(buf, &table_frame(model::table_stream_frame::Body::Log(log("second", model::LogLevel::Warning)))).unwrap();
            write_length_delimited(buf, &table_frame(model::table_stream_frame::Body::Log(log("third", model::LogLevel::Debug)))).unwrap();
        });
        let (rows, err) = drain(&read_table(bytes, &ctx, None));
        assert_eq!(integers(&rows), vec![1]);
        assert!(err.is_none());
        assert_eq!(
            warning_summary(&global_state),
            vec![
                ("first".to_string(), LogLevel::Info),
                ("second".to_string(), LogLevel::Warning),
                ("third".to_string(), LogLevel::Debug),
            ]
        );
    }

    /// An `ExitStatusCheck` that records that it ran, then fails the way the real
    /// backstop does for a nonzero exit.
    fn failing_exit_check(ran: &Arc<Mutex<bool>>) -> ExitStatusCheck {
        let ran = ran.clone();
        Box::new(move || {
            *ran.lock().unwrap() = true;
            Err(CrushErrorType::ExecutionError("Unexpected exit status for command `ping`".to_string()).into())
        })
    }

    /// The streaming backstop: a stream that ends cleanly on the wire is still
    /// overridden by the exit check, run only once the stream is fully drained.
    #[test]
    fn the_exit_check_overrides_a_clean_end_of_stream() {
        let ran = Arc::new(Mutex::new(false));
        let ctx = context(&test_global_state());
        let stream = read_table(table_response(|buf| write_table_row_frame(buf, &row(1)).unwrap()), &ctx, Some(failing_exit_check(&ran)));
        assert_eq!(stream.recv().ok().map(|r| integers(&[r])), Some(vec![1]));
        let err = stream.recv().err().expect("the stream should end with the exit check's error");
        assert!(matches!(err.error_type(), CrushErrorType::ExecutionError(_)));
        assert!(*ran.lock().unwrap());
    }

    /// A structured error frame always wins: the exit check is never even run.
    #[test]
    fn a_structured_stream_error_wins_over_the_exit_check() {
        let ran = Arc::new(Mutex::new(false));
        let ctx = context(&test_global_state());
        let stream = read_table(
            table_response(|buf| {
                write_length_delimited(buf, &table_frame(model::table_stream_frame::Body::Error(wire_error("InvalidData", "boom")))).unwrap();
            }),
            &ctx,
            Some(failing_exit_check(&ran)),
        );
        let (_, err) = drain(&stream);
        let err = err.expect("the stream should end with the structured error");
        assert!(matches!(err.error_type(), CrushErrorType::InvalidData(m) if m == "boom"));
        assert!(!*ran.lock().unwrap());
    }

    /// The same three behaviors -- a log continues, a structured error wins over
    /// the exit check, a clean end defers to it -- for a binary stream.
    #[test]
    fn read_binary_stream_handles_log_and_error_frames() {
        fn binary_response(frames: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
            let mut buf = Vec::new();
            write_length_delimited(&mut buf, &response(model::native_command_response::Outcome::Ok(true))).unwrap();
            write_length_delimited(&mut buf, &model::StreamHeader { kind: Some(model::stream_header::Kind::Binary(true)) }).unwrap();
            frames(&mut buf);
            buf
        }
        fn chunk(buf: &mut Vec<u8>, bytes: &[u8]) {
            write_length_delimited(buf, &model::BinaryStreamFrame { body: Some(model::binary_stream_frame::Body::Chunk(bytes.to_vec())) }).unwrap();
        }
        fn read_all(bytes: Vec<u8>, ctx: &ResponseContext, exit_check: Option<ExitStatusCheck>) -> (Vec<u8>, std::io::Result<usize>) {
            let Ok(Value::BinaryInputStream(mut reader)) = read_native_response(Cursor::new(bytes), &Scope::create_root(), ctx, exit_check) else {
                panic!("expected a binary_stream");
            };
            let mut out = Vec::new();
            let res = reader.read_to_end(&mut out);
            (out, res)
        }

        let global_state = test_global_state();
        let ctx = context(&global_state);
        let ran = Arc::new(Mutex::new(false));
        let (out, res) = read_all(
            binary_response(|buf| {
                chunk(buf, b"ab");
                write_length_delimited(buf, &model::BinaryStreamFrame { body: Some(model::binary_stream_frame::Body::Log(log("careful", model::LogLevel::Info))) }).unwrap();
                chunk(buf, b"cd");
                write_length_delimited(buf, &model::BinaryStreamFrame { body: Some(model::binary_stream_frame::Body::Error(wire_error("InvalidData", "boom"))) }).unwrap();
            }),
            &ctx,
            Some(failing_exit_check(&ran)),
        );
        assert_eq!(out, b"abcd");
        let err: CrushError = res.expect_err("the stream should end with the structured error").into();
        assert!(matches!(err.error_type(), CrushErrorType::InvalidData(m) if m == "boom"));
        assert!(ctx.saw_structured_error());
        assert!(!*ran.lock().unwrap());
        assert_eq!(warning_summary(&global_state), vec![("careful".to_string(), LogLevel::Info)]);

        let ctx = context(&test_global_state());
        let ran = Arc::new(Mutex::new(false));
        let (out, res) = read_all(binary_response(|buf| chunk(buf, b"ab")), &ctx, Some(failing_exit_check(&ran)));
        assert_eq!(out, b"ab");
        let err: CrushError = res.expect_err("the exit check should override the clean end").into();
        assert!(matches!(err.error_type(), CrushErrorType::ExecutionError(_)));
        assert!(!ctx.saw_structured_error());
        assert!(*ran.lock().unwrap());
    }
}

/// `check_exit_status`'s classification of a real, raw wait status into the
/// exit-status backstop's specific error variants.
#[cfg(test)]
mod check_exit_status_tests {
    use super::*;
    use crate::lang::errors::CrushErrorType;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn a_successful_exit_passes() {
        assert!(check_exit_status("fault", std::process::ExitStatus::from_raw(0)).is_ok());
    }

    /// A raw wait status of `7 << 8` is a clean `exit(7)`.
    #[test]
    fn a_nonzero_exit_is_process_exited_with_status() {
        let err = check_exit_status("fault", std::process::ExitStatus::from_raw(7 << 8)).unwrap_err();
        assert!(
            matches!(err.error_type(), CrushErrorType::ProcessExitedWithStatus(m) if m == "command `fault` exited with status 7"),
            "got {:?}",
            err.error_type()
        );
    }

    /// A raw wait status of `11` is "terminated by SIGSEGV".
    #[test]
    fn a_signal_killed_exit_is_process_killed_by_signal() {
        let err = check_exit_status("fault", std::process::ExitStatus::from_raw(11)).unwrap_err();
        assert!(
            matches!(err.error_type(), CrushErrorType::ProcessKilledBySignal(m) if m == "command `fault` was killed by signal 11"),
            "got {:?}",
            err.error_type()
        );
    }

    /// Neither `.code()` nor `.signal()` alone ever covers an unknown status, so the
    /// remote-exit-flag path still reports the generic fallback.
    #[test]
    fn the_flag_only_fallback_is_still_execution_error() {
        let err = unexpected_exit_status::<()>("ssh").unwrap_err();
        assert!(matches!(err.error_type(), CrushErrorType::ExecutionError(_)));
    }
}

#[cfg(test)]
mod restricted_native_request_tests {
    use super::*;
    use crate::lang::ast::source::{Source, SourceType};
    use crate::lang::command::CrushCommand;
    use crate::lang::job::Job;
    use std::io::Cursor;

    #[test]
    fn allowed_scalar_types_pass_through() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(
            vec![("n", Value::from(5i128)), ("s", Value::from("ok"))],
            None,
        ));
        let mut buf = Vec::new();
        write_native_request(args.clone(), false, &mut buf).unwrap();
        let (read_args, _) = read_native_request_restricted(Cursor::new(buf), &env).unwrap();
        assert!(read_args == args);
    }

    #[test]
    fn a_list_argument_is_rejected() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(
            vec![(
                "l",
                List::new(ValueType::Integer, vec![Value::from(1i128)]).into(),
            )],
            None,
        ));
        let mut buf = Vec::new();
        write_native_request(args, false, &mut buf).unwrap();
        assert!(read_native_request_restricted(Cursor::new(buf), &env).is_err());
    }

    #[test]
    fn a_closure_argument_is_rejected() {
        let env = Scope::create_root();
        let closure = <dyn CrushCommand>::closure_block(
            Arc::from(Vec::<Job>::new()),
            &env,
            Source::new(SourceType::Input, ""),
        );
        let args = Value::Struct(Struct::new(
            vec![("c", Value::Command(closure))],
            None,
        ));
        let mut buf = Vec::new();
        write_native_request(args, false, &mut buf).unwrap();
        assert!(read_native_request_restricted(Cursor::new(buf), &env).is_err());
    }

    #[test]
    fn a_stream_input_is_rejected() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(Vec::<(&str, Value)>::new(), None));
        let (output, input_stream) = streams(vec![ColumnType::new(
            "x",
            ValueType::Integer,
            "a column",
        )])
        .unwrap();
        drop(output);
        let stream_value = Value::TableInputStream(Arc::new(input_stream));
        let shared = SharedBuf::new();
        write_native_request(args, true, &mut shared.clone()).unwrap();
        serialize_writer(stream_value, shared.clone())
            .unwrap()
            .join()
            .unwrap();
        assert!(read_native_request_restricted(Cursor::new(shared.take()), &env).is_err());
    }

    /// Regression test for a Fix round 2 finding: the arguments struct's own
    /// `class` link is a wire-constructible bypass of
    /// `check_restricted_arguments`'s field loop. An instance's
    /// `class: Option<Struct>` link is faithfully reconstructed by pup
    /// deserialization from the wire (see
    /// `struct_serializer::class_instance_round_trips_through_pup`).
    /// Once deserialized, the class's fields stay reachable through the
    /// struct's ordinary `get()`/`map()` accessors even though
    /// `local_elements()` (what `check_restricted_arguments` used to check
    /// exclusively) never sees them. This builds a struct with an innocuous
    /// local `Integer` field and a class carrying a `Command` (closure) --
    /// exactly the shape that passed the old field-only check cleanly -- and
    /// confirms `read_native_request_restricted` rejects it outright.
    #[test]
    fn a_struct_with_a_disallowed_class_is_rejected() {
        let env = Scope::create_root();
        let closure = <dyn CrushCommand>::closure_block(
            Arc::from(Vec::<Job>::new()),
            &env,
            Source::new(SourceType::Input, ""),
        );
        let class = Struct::new_class(vec![("c", Value::Command(closure))], vec![crate::lang::data::table::ColumnType::new("n", ValueType::Any, "")]).unwrap();
        let args = Value::Struct(Struct::new(
            vec![("n", Value::from(5i128))],
            Some(class),
        ));
        let mut buf = Vec::new();
        write_native_request(args, false, &mut buf).unwrap();
        assert!(read_native_request_restricted(Cursor::new(buf), &env).is_err());
    }

    /// Same bypass shape as above, but with a `List` in the class instead
    /// of a `Command`, to confirm the fix isn't accidentally narrow to one
    /// disallowed type.
    #[test]
    fn a_struct_with_a_list_in_its_class_is_rejected() {
        let env = Scope::create_root();
        let class = Struct::new_class(
            vec![(
                "l",
                List::new(ValueType::Integer, vec![Value::from(1i128)]).into(),
            )],
            vec![crate::lang::data::table::ColumnType::new("n", ValueType::Any, "")],
        )
        .unwrap();
        let args = Value::Struct(Struct::new(
            vec![("n", Value::from(5i128))],
            Some(class),
        ));
        let mut buf = Vec::new();
        write_native_request(args, false, &mut buf).unwrap();
        assert!(read_native_request_restricted(Cursor::new(buf), &env).is_err());
    }

    /// The arguments struct must be plain data: a class (whose members are all
    /// allowed scalars) is still rejected.
    #[test]
    fn an_arguments_struct_that_is_a_class_is_rejected() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new_class(vec![("n", Value::from(5i128))], Vec::<crate::lang::data::table::ColumnType>::new()).unwrap());
        let mut buf = Vec::new();
        write_native_request(args, false, &mut buf).unwrap();
        assert!(read_native_request_restricted(Cursor::new(buf), &env).is_err());
    }

    #[test]
    fn a_payload_over_1024_bytes_is_rejected() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(
            vec![("s", Value::from("x".repeat(2000)))],
            None,
        ));
        let mut buf = Vec::new();
        write_native_request(args, false, &mut buf).unwrap();
        assert!(read_native_request_restricted(Cursor::new(buf), &env).is_err());
    }

    /// Regression test for the finding in "Fix round 1": a malicious length
    /// prefix claiming a frame far larger than the 1024-byte restricted-mode
    /// cap must be rejected the instant that prefix is decoded -- *before*
    /// `read_length_delimited` ever reaches its `vec![0u8; len]` payload
    /// allocation, not just once the capped reader's own byte-counting
    /// eventually notices too many bytes were *read*. This writes only the
    /// hand-encoded varint length prefix itself (claiming a 10 GiB frame) and
    /// no payload bytes at all -- if the fix regressed back to checking only
    /// after allocating, this would either hang/abort attempting a 10 GiB
    /// allocation, or at best spend a very long time truncated-read-failing
    /// on a 10 GiB `read_exact` that can never succeed from an empty buffer.
    ///
    /// A bare `is_err()` plus an elapsed-time bound, as this test originally
    /// had, does *not* actually distinguish the fix from a reversion: with
    /// virtual-memory overcommit, `vec![0u8; 10_GiB]` itself returns near-
    /// instantly (the pages are never actually touched), and an unpopulated
    /// `Cursor` already returns `UnexpectedEof` immediately from the
    /// `read_exact` that follows, regardless of whether the length check
    /// in `read_length_delimited` runs before or after the allocation -- so
    /// the old assertions would pass identically even with the max-length
    /// check deleted. This asserts on the *specific* rejection reason
    /// instead: the exact message `read_length_delimited`'s own `max_len`
    /// check produces (see its `format!` call above --
    /// "pup frame length {len} exceeds the {max}-byte restricted-
    /// deserialization limit"). A reversion that instead fails later, for a
    /// different reason (e.g. a downstream `UnexpectedEof` from
    /// `read_exact`, which is what a reverted build actually produces here),
    /// now produces a different, distinguishable message and this test
    /// fails loudly instead of accidentally passing. The `elapsed` bound is
    /// kept as a secondary, coarse guard on top of that.
    #[test]
    fn a_huge_length_prefix_is_rejected_before_allocating() {
        let env = Scope::create_root();

        // Hand-encode a protobuf varint length prefix claiming a 10 GiB
        // frame -- no `M::encode_length_delimited_to_vec()` call here, since
        // that would require actually materializing a message anywhere near
        // that size first.
        let huge_len: u64 = 10 * 1024 * 1024 * 1024; // 10 GiB
        let mut buf = Vec::new();
        let mut remaining = huge_len;
        loop {
            let mut byte = (remaining & 0x7f) as u8;
            remaining >>= 7;
            if remaining != 0 {
                byte |= 0x80;
            }
            buf.push(byte);
            if remaining == 0 {
                break;
            }
        }
        // Deliberately no payload bytes follow -- the rejection must come
        // from the length prefix alone, never from attempting to read (or
        // allocate for) the claimed payload.
        assert!(buf.len() < 16);

        let start = std::time::Instant::now();
        let result = read_native_request_restricted(Cursor::new(buf), &env);
        let elapsed = start.elapsed();

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("expected a huge claimed length to be rejected, got Ok"),
        };
        let msg = err.message();
        assert!(
            msg.contains("exceeds the") && msg.contains("restricted-deserialization limit"),
            "expected the pre-allocation max-length check's own rejection message \
             (\"pup frame length N exceeds the 1024-byte restricted-deserialization \
             limit\"), got: {:?} -- a reversion to checking only after allocating would \
             instead surface a different error (e.g. an UnexpectedEof from read_exact on \
             the empty payload, or an allocation failure), which this assertion is meant \
             to catch",
            msg
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "rejecting an oversized length prefix took {:?} -- suspiciously long for a check \
             that's supposed to happen before any allocation or read of the claimed payload",
            elapsed
        );
    }

    /// `is_running_setuid` is the whole decision `read_native_request_auto`
    /// makes, reduced to a pure function over two plain `Uid`s -- this never
    /// needs a real root-owned process to exercise, same as
    /// `native_exec.rs`'s own `is_owned_by_root`/`has_setuid_bit` tests.
    #[test]
    fn is_running_setuid_compares_effective_and_real_uid() {
        let root = nix::unistd::Uid::from_raw(0);
        let unprivileged = nix::unistd::Uid::from_raw(1000);
        let other_unprivileged = nix::unistd::Uid::from_raw(1001);

        // A real setuid-root process: effective uid 0, real uid the invoking
        // (unprivileged) user.
        assert!(is_running_setuid(root, unprivileged));
        // Any other mismatched pair, not just the root case, still counts.
        assert!(is_running_setuid(unprivileged, other_unprivileged));
        // An ordinary, non-setuid process: the two always match, whoever is
        // running it.
        assert!(!is_running_setuid(root, root));
        assert!(!is_running_setuid(unprivileged, unprivileged));
    }

    /// End-to-end confirmation that `read_native_request_auto` actually
    /// *dispatches* correctly, not just that `is_running_setuid`'s own bool
    /// comes out right in isolation: with simulated mismatched uids (the
    /// setuid case), a disallowed `List` argument must be rejected exactly
    /// like a direct `read_native_request_restricted` call would reject it;
    /// with matching uids and `security_relevant = false` (the ordinary
    /// case), the exact same bytes must be accepted exactly like a direct
    /// `read_native_request` call would accept them. This is
    /// `read_native_request_auto`'s own real implementation
    /// (`read_native_request_auto_with_uids`) exercised with injected `Uid`s
    /// standing in for `geteuid()`/`getuid()` -- this test process's own real
    /// uids are never touched. See
    /// `read_native_request_auto_dispatches_on_simulated_security_relevant_exec`
    /// just below for the other half of the dispatch decision (matching
    /// uids, but the OS-level "security relevant" signal set anyway -- the
    /// setgid/file-capability case this euid/uid comparison alone can't
    /// see).
    #[test]
    fn read_native_request_auto_dispatches_on_simulated_setuid_state() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(
            vec![(
                "l",
                List::new(ValueType::Integer, vec![Value::from(1i128)]).into(),
            )],
            None,
        ));
        let mut buf = Vec::new();
        write_native_request(args, false, &mut buf).unwrap();

        let root = nix::unistd::Uid::from_raw(0);
        let unprivileged = nix::unistd::Uid::from_raw(1000);

        // Simulated setuid: euid != uid -> restricted path -> the List is rejected.
        let setuid_result = read_native_request_auto_with_uids(
            Cursor::new(buf.clone()),
            &env,
            root,
            unprivileged,
            false,
        );
        assert!(setuid_result.is_err());

        // Simulated ordinary invocation: euid == uid, and the OS-level
        // "security relevant" signal is also off -> plain path -> the exact
        // same List is accepted unchanged.
        let (ordinary_args, _) = read_native_request_auto_with_uids(
            Cursor::new(buf),
            &env,
            unprivileged,
            unprivileged,
            false,
        )
        .unwrap();
        match ordinary_args {
            Value::Struct(s) => {
                assert!(matches!(s.get("l"), Some(Value::List(_))));
            }
            _ => panic!("expected a struct"),
        }
    }

    /// The complementary half of the dispatch decision from the test just
    /// above: matching euid/uid (so `is_running_setuid` alone would say
    /// "not elevated"), but the OS-level "security relevant" signal
    /// (`is_security_relevant_exec`, injected here via the
    /// `security_relevant` parameter rather than this test process's own
    /// real, unprivileged exec state) says otherwise -- exactly the real
    /// setgid/Linux-file-capability case a review found the old,
    /// euid/uid-only check could never detect, since a capability-elevated
    /// exec always has `geteuid() == getuid()`. Confirms the restricted path
    /// is genuinely reachable through *this* signal alone, not just through
    /// a uid mismatch.
    #[test]
    fn read_native_request_auto_dispatches_on_simulated_security_relevant_exec() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(
            vec![(
                "l",
                List::new(ValueType::Integer, vec![Value::from(1i128)]).into(),
            )],
            None,
        ));
        let mut buf = Vec::new();
        write_native_request(args, false, &mut buf).unwrap();

        let unprivileged = nix::unistd::Uid::from_raw(1000);

        // Matching uids (no setuid by the old check's own measure), but the
        // OS says this exec was security-relevant anyway -> restricted path
        // -> the List is rejected.
        let result = read_native_request_auto_with_uids(
            Cursor::new(buf),
            &env,
            unprivileged,
            unprivileged,
            true,
        );
        assert!(
            result.is_err(),
            "a capability/setgid-style security-relevant exec (simulated here with matching \
             uids but security_relevant = true) must still take the restricted path, exactly \
             as a real setuid mismatch would"
        );
    }

    /// `is_security_relevant_exec` itself can't be driven to a chosen value
    /// from a test (same as every other live privilege primitive in this
    /// codebase -- there is no way to make this test process itself actually
    /// setuid/setgid/capability-elevated), so this is a sanity check, not a
    /// behavioral one: calling the real platform primitive must not panic or
    /// otherwise misbehave, and on this (ordinary, unprivileged, not
    /// specially exec'd) test process it must report `false`. The dispatch
    /// logic itself -- that a `true` result actually routes to the
    /// restricted reader -- is exercised via the injectable
    /// `security_relevant` parameter in the test above instead.
    #[test]
    fn is_security_relevant_exec_runs_without_crashing_and_is_false_for_this_ordinary_test_process()
    {
        assert!(
            !is_security_relevant_exec(),
            "this test binary is an ordinary, unprivileged process -- neither setuid, setgid, \
             nor file-capability-elevated -- so the real platform primitive \
             (getauxval(AT_SECURE) on Linux, issetugid() on macOS/BSD) must report false for it"
        );
    }
}


/// Hostile-input tests for the hand-written parts of the pup frame reader and
/// the duration decoder: each of these used to panic (or abort on a huge
/// allocation) instead of returning a clean error.
#[cfg(test)]
mod hostile_wire_input_tests {
    use super::*;
    use chrono::Duration;
    use std::io::Cursor;

    fn value_frames(el: model::element::Element) -> Vec<u8> {
        let mut buf = Vec::new();
        let header = model::StreamHeader { kind: Some(model::stream_header::Kind::Value(true)) };
        write_length_delimited(&mut buf, &header).unwrap();
        let sv = SerializedValue { root: 0, elements: vec![Element { element: Some(el) }] };
        write_length_delimited(&mut buf, &sv).unwrap();
        buf
    }

    fn read_duration(secs: i64, nanos: i32) -> CrushResult<Value> {
        let env = Scope::create_root();
        let bytes = value_frames(model::element::Element::Duration(model::Duration { secs, nanos }));
        deserialize_reader_sync(&mut Cursor::new(bytes), &env)
    }

    #[test]
    fn duration_with_out_of_range_secs_is_a_clean_error() {
        for secs in [i64::MAX, i64::MIN, i64::MAX / 1000 + 1, i64::MIN / 1000 - 1] {
            assert!(read_duration(secs, 0).is_err(), "secs={} should be rejected", secs);
        }
    }

    #[test]
    fn duration_whose_nanos_push_it_out_of_range_is_a_clean_error() {
        assert!(read_duration(Duration::MAX.num_seconds(), i32::MAX).is_err());
        assert!(read_duration(Duration::MIN.num_seconds(), i32::MIN).is_err());
    }

    #[test]
    fn in_range_durations_still_round_trip() {
        let env = Scope::create_root();
        for d in [Duration::seconds(3), Duration::nanoseconds(-1_500_000_001), Duration::MAX, Duration::MIN] {
            let mut buf = Vec::new();
            serialize_writer_sync(Value::Duration(d), &mut buf).unwrap();
            let back = deserialize_reader_sync(&mut Cursor::new(buf), &env).unwrap();
            assert!(back == Value::Duration(d), "{:?} did not round-trip", d);
        }
    }

    #[test]
    fn overlong_frame_length_varint_is_a_clean_error() {
        let mut bytes = vec![0x80u8; 11];
        bytes.push(0x00);
        let res: CrushResult<Option<model::StreamHeader>> =
            read_length_delimited(&mut Cursor::new(bytes), None);
        assert!(res.is_err());
    }

    #[test]
    fn frame_length_varint_overflowing_64_bits_is_a_clean_error() {
        let mut bytes = vec![0xffu8; 9];
        bytes.push(0x02);
        let res: CrushResult<Option<model::StreamHeader>> =
            read_length_delimited(&mut Cursor::new(bytes), None);
        assert!(res.is_err());
    }

    /// With no `max_len` (every non-restricted reader), a length prefix
    /// claiming far more bytes than actually follow used to be allocated up
    /// front -- `u64::MAX`-ish lengths aborted the whole process. It must now
    /// just report a truncated frame.
    #[test]
    fn huge_unbounded_length_prefix_without_payload_is_a_clean_error() {
        let mut bytes = vec![0xffu8; 9];
        bytes.push(0x01);
        let res: CrushResult<Option<model::StreamHeader>> =
            read_length_delimited(&mut Cursor::new(bytes), None);
        assert!(res.is_err());
    }

    #[test]
    fn overlong_varint_through_read_native_request_restricted_is_a_clean_error() {
        let env = Scope::create_root();
        assert!(read_native_request_restricted(Cursor::new(vec![0x80u8; 64]), &env).is_err());
    }
}

/// Unit tests for the pup version-negotiation and format-header primitives
/// (`write_file_preamble`/`read_file_preamble`, `write_protocol_supported`/
/// `read_protocol_supported`, `write_protocol_selected`/
/// `read_protocol_selected`, `pick_shared_version`,
/// `write_format_header`/`read_format_header`) -- pure, in-memory
/// `Cursor`/`Vec<u8>` round trips, no real process/pipe needed.
#[cfg(test)]
mod pup_negotiation_tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn file_preamble_round_trips() {
        let mut buf = Vec::new();
        write_file_preamble(&mut buf, PUP_FILE_FORMAT_VERSION).unwrap();
        assert_eq!(read_file_preamble(&mut Cursor::new(buf)).unwrap(), PUP_FILE_FORMAT_VERSION);
    }

    #[test]
    fn file_version_mismatch_fails_fast() {
        let mut buf = Vec::new();
        write_file_preamble(&mut buf, 0).unwrap();
        assert!(read_file_preamble(&mut Cursor::new(buf)).is_err());
        let mut buf = Vec::new();
        write_file_preamble(&mut buf, 1).unwrap();
        assert!(read_file_preamble(&mut Cursor::new(buf)).is_err());
        let mut buf = Vec::new();
        write_file_preamble(&mut buf, 2).unwrap();
        assert!(read_file_preamble(&mut Cursor::new(buf)).is_err());
    }

    // NOTE: the task brief's literal version of this test asserted
    // `read_file_preamble(...).unwrap() == 1000` -- i.e. that reading back an
    // escaped version succeeds outright. That contradicts the documented
    // contract of `read_file_preamble` (and the design doc's own "Version
    // byte names a version this binary doesn't support: a clean 'unsupported
    // pup version' error" rule), which both say this check is an *exact*
    // match against `PUP_FILE_FORMAT_VERSION` (currently 3) -- so 1000 must
    // be rejected exactly like the 999 case `unsupported_version_is_a_clean_
    // error_naming_both_versions` below checks. Kept the escaping assertion
    // (`buf[3] == 255`) and adjusted the read-back assertion to match the
    // documented behavior: the version is still correctly decoded off the
    // escaped 4-byte big-endian form (proven by the error naming "1000"), it
    // just isn't a *supported* one.
    #[test]
    fn file_preamble_escapes_versions_past_254() {
        let mut buf = Vec::new();
        write_file_preamble(&mut buf, 1000).unwrap();
        assert_eq!(buf[3], 255);
        let err = read_file_preamble(&mut Cursor::new(buf)).unwrap_err();
        assert!(err.to_string().contains("1000"));
    }

    #[test]
    fn empty_stream_is_not_a_pup_stream_error() {
        assert!(read_file_preamble(&mut Cursor::new(Vec::new())).is_err());
    }

    #[test]
    fn wrong_magic_bytes_is_not_a_pup_stream_error() {
        assert!(read_file_preamble(&mut Cursor::new(b"nope".to_vec())).is_err());
    }

    #[test]
    fn unsupported_version_is_a_clean_error_naming_both_versions() {
        let mut buf = Vec::new();
        write_file_preamble(&mut buf, 999).unwrap();
        let err = read_file_preamble(&mut Cursor::new(buf)).unwrap_err();
        assert!(err.to_string().contains("999"));
    }

    #[test]
    fn protocol_supported_round_trips_ranges() {
        let mut buf = Vec::new();
        write_protocol_supported(&mut buf, &[(3, 4), (5, 6), (8, 13)]).unwrap();
        let ranges = read_protocol_supported(&mut Cursor::new(buf)).unwrap();
        assert_eq!(ranges, vec![(3, 4), (5, 6), (8, 13)]);
    }

    #[test]
    fn protocol_supported_with_no_ranges_is_a_bad_handshake_error() {
        let mut buf = Vec::new();
        write_protocol_supported(&mut buf, &[]).unwrap();
        assert!(read_protocol_supported(&mut Cursor::new(buf)).is_err());
    }

    #[test]
    fn protocol_supported_on_empty_stream_is_a_bad_handshake_error() {
        assert!(read_protocol_supported(&mut Cursor::new(Vec::new())).is_err());
    }

    #[test]
    fn protocol_selected_round_trips_both_outcomes() {
        let mut buf = Vec::new();
        write_protocol_selected(&mut buf, ProtocolOutcome::Selected(7)).unwrap();
        assert_eq!(
            read_protocol_selected(&mut Cursor::new(buf)).unwrap(),
            ProtocolOutcome::Selected(7)
        );

        let mut buf = Vec::new();
        write_protocol_selected(&mut buf, ProtocolOutcome::Refused).unwrap();
        assert_eq!(
            read_protocol_selected(&mut Cursor::new(buf)).unwrap(),
            ProtocolOutcome::Refused
        );
    }

    #[test]
    fn protocol_selected_on_empty_stream_is_a_bad_handshake_error() {
        assert!(read_protocol_selected(&mut Cursor::new(Vec::new())).is_err());
    }

    #[test]
    fn pick_shared_version_returns_the_highest_overlap() {
        assert_eq!(pick_shared_version(&[(0, 1), (3, 10)], &[(2, 5)]), Some(4));
    }

    #[test]
    fn pick_shared_version_returns_none_without_overlap() {
        assert_eq!(pick_shared_version(&[(0, 1)], &[(5, 6)]), None);
    }

    #[test]
    fn format_header_round_trips_each_compression() {
        for compression in [
            model::format_header::Compression::None,
            model::format_header::Compression::Zstd,
        ] {
            let mut buf = Vec::new();
            write_format_header(&mut buf, compression).unwrap();
            assert_eq!(read_format_header(&mut Cursor::new(buf)).unwrap(), compression);
        }
    }

    #[test]
    fn format_header_on_empty_stream_is_a_bad_handshake_error() {
        assert!(read_format_header(&mut Cursor::new(Vec::new())).is_err());
    }

    /// Compresses `payload` through `wrap_compressed_writer` into an
    /// in-memory buffer, finishing it explicitly, and returns the bytes.
    fn zstd_compress(payload: &[u8]) -> Vec<u8> {
        let buf = SharedBuf::new();
        let (mut writer, finisher) =
            wrap_compressed_writer(Box::new(buf.clone()), model::format_header::Compression::Zstd).unwrap();
        writer.write_all(payload).unwrap();
        drop(writer);
        finisher.finish().unwrap();
        buf.take()
    }

    fn zstd_decompress(bytes: Vec<u8>) -> std::io::Result<Vec<u8>> {
        let mut reader =
            wrap_compressed_reader(Box::new(Cursor::new(bytes)), model::format_header::Compression::Zstd)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
        let mut out = Vec::new();
        reader.read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn compressed_writer_round_trips_through_the_compressed_reader() {
        let payload = b"pup pup pup pup pup pup pup pup".repeat(100);
        assert_eq!(zstd_decompress(zstd_compress(&payload)).unwrap(), payload);
    }

    /// The zstd frame header's descriptor byte (right after the 4-byte
    /// magic number) has bit 2 (`Content_Checksum_flag`) set: corruption is
    /// detected by zstd's own checksum, by design.
    #[test]
    fn compressed_writer_includes_a_content_checksum() {
        let bytes = zstd_compress(b"some payload");
        assert_eq!(&bytes[0..4], &[0x28, 0xB5, 0x2F, 0xFD]);
        assert_ne!(bytes[4] & 0x04, 0, "Content_Checksum_flag should be set");
    }

    /// Corrupting only the 4-byte checksum trailer -- leaving every content
    /// byte intact, so the payload itself still decodes to perfectly
    /// well-formed bytes -- must still fail: only the checksum can catch this.
    #[test]
    fn corrupted_checksum_is_detected_even_when_the_content_decodes() {
        let mut bytes = zstd_compress(b"some payload");
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        assert!(zstd_decompress(bytes).is_err());
    }

    /// A destination that accepts nothing: every write and flush fails.
    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(std::io::ErrorKind::Other, "disk full"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::new(std::io::ErrorKind::Other, "disk full"))
        }
    }

    /// A small payload sits entirely in the encoder's own buffer, so writing
    /// it "succeeds" -- the destination's failure only surfaces once the
    /// stream is finished, and `finish` must report it rather than lose it.
    #[test]
    fn compressed_writer_finish_reports_a_destination_write_failure() {
        let (mut writer, finisher) =
            wrap_compressed_writer(Box::new(FailingWriter), model::format_header::Compression::Zstd).unwrap();
        writer.write_all(b"small").unwrap();
        drop(writer);
        assert!(finisher.finish().is_err());
    }

    #[test]
    fn writes_after_finish_fail_instead_of_vanishing() {
        let (mut writer, finisher) =
            wrap_compressed_writer(Box::new(SharedBuf::new()), model::format_header::Compression::Zstd).unwrap();
        finisher.finish().unwrap();
        assert!(writer.write_all(b"late").is_err());
    }

    /// A native command's child that fails before negotiating (see
    /// `read_protocol_selected`'s own doc comment) writes a structured error
    /// response where the handshake reply belongs: it must come back as that
    /// error, not as a misleading "no shared protocol version".
    #[test]
    fn error_response_in_place_of_the_handshake_reply_is_reported_as_itself() {
        let mut buf = Vec::new();
        write_length_delimited(
            &mut buf,
            &model::NativeCommandResponse {
                outcome: Some(model::native_command_response::Outcome::Error(model::Error {
                    code: "IOError".to_string(),
                    message: "resource limits: denied".to_string(),
                })),
            },
        )
        .unwrap();
        let err = read_protocol_selected(&mut Cursor::new(buf)).unwrap_err();
        assert!(err.to_string().contains("resource limits: denied"), "got: {}", err);
    }

    /// The initiator still reads (and reports) the peer's error response even
    /// when its own `ProtocolSupported` write fails because the peer already
    /// exited without reading anything.
    #[test]
    fn initiator_reports_the_peer_error_over_its_own_write_failure() {
        let mut reply = Vec::new();
        write_length_delimited(
            &mut reply,
            &model::NativeCommandResponse {
                outcome: Some(model::native_command_response::Outcome::Error(model::Error {
                    code: "InvalidData".to_string(),
                    message: "privilege drop: nope".to_string(),
                })),
            },
        )
        .unwrap();
        let err = negotiate_as_initiator(&mut FailingWriter, &mut Cursor::new(reply), None).unwrap_err();
        assert!(err.to_string().contains("privilege drop: nope"), "got: {}", err);
    }

    #[test]
    fn initiator_rejects_a_selected_version_it_never_offered() {
        let mut reply = Vec::new();
        write_protocol_selected(&mut reply, ProtocolOutcome::Selected(4000)).unwrap();
        let mut sink = Vec::new();
        let err = negotiate_as_initiator(&mut sink, &mut Cursor::new(reply), None).unwrap_err();
        assert!(err.to_string().contains("4000"), "got: {}", err);
    }

    /// After a successful handshake the initiator writes exactly one
    /// `FormatHeader{NONE}` after its `ProtocolSupported` frame.
    #[test]
    fn initiator_writes_an_uncompressed_format_header_after_agreeing() {
        let mut reply = Vec::new();
        write_protocol_selected(&mut reply, ProtocolOutcome::Selected(3)).unwrap();
        let mut sent = Vec::new();
        negotiate_as_initiator(&mut sent, &mut Cursor::new(reply), None).unwrap();
        let mut sent = Cursor::new(sent);
        read_protocol_supported(&mut sent).unwrap();
        assert_eq!(read_format_header(&mut sent).unwrap(), model::format_header::Compression::None);
        assert_eq!(sent.position() as usize, sent.get_ref().len());
    }

    /// A responder refuses a live exchange whose `FormatHeader` names any
    /// compression -- live exchanges are never compressed.
    #[test]
    fn responder_refuses_a_compressed_live_exchange() {
        let mut request = Vec::new();
        write_protocol_supported(&mut request, PUP_SUPPORTED_LIVE_VERSIONS).unwrap();
        write_format_header(&mut request, model::format_header::Compression::Zstd).unwrap();
        let mut reply = Vec::new();
        assert!(negotiate_as_responder(&mut Cursor::new(request), &mut reply, PUP_SUPPORTED_LIVE_VERSIONS).is_err());
    }

    /// Runs `negotiate_as_initiator`/`negotiate_as_responder` against each
    /// other for real, over two real OS pipes (one per direction) -- a plain
    /// `Vec<u8>`/`Cursor` can't stand in here, since each side's call does a
    /// write *then* a blocking read of the other side's reply, and a single
    /// in-memory buffer has no way to let both sides see each other's writes
    /// without a real back-and-forth handoff. One side (the initiator) runs
    /// on a background thread so both sides can be blocked on their reads at
    /// once, exactly as they would be over a real pipe/socket; the other
    /// (the responder) runs on this thread. `responder_supported` is the only
    /// axis a test varies -- the initiator always offers
    /// `PUP_SUPPORTED_LIVE_VERSIONS`, per `negotiate_as_initiator`'s own
    /// contract -- so this helper takes just that one parameter.
    fn run_handshake(responder_supported: &[(u32, u32)]) -> (CrushResult<u32>, CrushResult<u32>) {
        let (mut to_responder_read, mut to_responder_write) = std::io::pipe().unwrap();
        let (mut to_initiator_read, mut to_initiator_write) = std::io::pipe().unwrap();

        let initiator = thread::spawn(move || {
            negotiate_as_initiator(&mut to_responder_write, &mut to_initiator_read, None)
        });

        let responder_result = negotiate_as_responder(
            &mut to_responder_read,
            &mut to_initiator_write,
            responder_supported,
        );

        let initiator_result = initiator.join().unwrap();
        (initiator_result, responder_result)
    }

    #[test]
    fn negotiation_agrees_on_the_highest_shared_version() {
        // The initiator always offers PUP_SUPPORTED_LIVE_VERSIONS (currently
        // just version 3); give the responder a wider range that overlaps it
        // so both sides land on the highest version in that overlap, 3.
        let (initiator_result, responder_result) = run_handshake(&[(0, 5)]);
        assert_eq!(initiator_result.unwrap(), 3);
        assert_eq!(responder_result.unwrap(), 3);
    }

    #[test]
    fn plain_live_initiator_fails_against_a_version_0_only_responder() {
        let (i, r) = run_handshake(&[(0, 1)]);
        assert!(i.is_err());
        assert!(r.is_err());
    }

    #[test]
    fn plain_live_initiator_fails_against_a_version_1_only_responder() {
        let (i, r) = run_handshake(&[(1, 2)]);
        assert!(i.is_err());
        assert!(r.is_err());
    }

    #[test]
    fn plain_live_initiator_fails_against_a_version_2_only_responder() {
        let (i, r) = run_handshake(&[(2, 3)]);
        assert!(i.is_err());
        assert!(r.is_err());
    }

    #[test]
    fn negotiation_fails_cleanly_on_both_sides_without_overlap() {
        // Responder supports only versions 5..6, which never overlaps the
        // initiator's PUP_SUPPORTED_LIVE_VERSIONS (3..4) -- both sides must
        // see a clean error naming their own supported ranges.
        let (initiator_result, responder_result) = run_handshake(&[(5, 6)]);

        let initiator_err = initiator_result.unwrap_err().to_string();
        assert!(initiator_err.contains(&format!("{:?}", PUP_SUPPORTED_LIVE_VERSIONS)));

        let responder_err = responder_result.unwrap_err().to_string();
        assert!(responder_err.contains("(5, 6)"));
    }
}
