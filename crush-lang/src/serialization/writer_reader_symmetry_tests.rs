//! "Whatever pup writes, it can read back": the writer must walk a value's
//! element graph in exactly the order the reader will, at exactly the depth the
//! reader will -- see `MAX_SERIALIZATION_DEPTH` for why that holds.
//!
//! The deep, cap-sized tests here each pin one concrete shape that used to be
//! written successfully and then rejected on read. The `Trace` tests check the
//! property itself, on many small shapes: with a trace enabled on both sides,
//! every struct/scope/list/dict must be first reached in the same order, at the
//! same depth, when reading as when writing. That needs no deep values to catch
//! an asymmetry -- a single level of difference anywhere shows up.

use super::*;
use crate::lang::argument::ArgumentDefinition;
use crate::lang::ast::source::SourceType;
use crate::lang::ast::location::Location;
use crate::lang::ast::tracked_string::TrackedString;
use crate::lang::command::{Command, CommandBinder, CrushCommand, ParameterDefinition};
use crate::lang::command_invocation::CommandInvocation;
use crate::lang::data::table::{ColumnFormat, Table};
use crate::lang::job::Job;
use crate::lang::state::scope::ScopeType;
use crate::lang::value::ValueDefinition;
use std::io::Cursor;

/// A class with the given members and no declared fields.
fn class(members: Vec<(impl Into<AnyStr>, Value)>) -> Struct {
    class_with_fields(members, &[])
}

/// A class with the given members and declared fields (of any type).
fn class_with_fields(members: Vec<(impl Into<AnyStr>, Value)>, fields: &[&'static str]) -> Struct {
    Struct::new_class(
        members,
        fields.iter().map(|f| ColumnType::new(f, ValueType::Any, "")).collect(),
        std::sync::Arc::new(types::struct_type::StructType::empty()),
    )
    .unwrap()
}

fn block() -> Scope {
    Scope::create(None, None, None, ScopeType::Block, false, false)
}

fn src() -> Source {
    Source::new(SourceType::Input, "x")
}

/// A chain of `len` nested structs (`{next: {next: ...}}`) whose innermost one
/// holds `bottom` (if any) as its field `down`.
fn chain_onto(len: usize, bottom: Option<Value>) -> Value {
    let mut node = Value::Struct(Struct::new(
        bottom.into_iter().map(|b| ("down", b)).collect::<Vec<_>>(),
        None,
    ));
    for _ in 1..len {
        node = Value::Struct(Struct::new(vec![("next", node)], None));
    }
    node
}

/// How many structs deep `v` goes through `next`, then `down`, then `next` ...
fn chain_length(mut v: Value) -> usize {
    let mut n = 0;
    while let Value::Struct(s) = v {
        n += 1;
        v = match (s.get("next"), s.get("down")) {
            (Some(next), _) => next,
            (None, Some(down)) => down,
            (None, None) => break,
        };
    }
    n
}

/// Asserts the property itself on `value`: the reader reads it back, first
/// reaching every struct/scope/list/dict in the same order and at the same
/// depth as the writer did, and never nesting deeper than the writer.
fn assert_symmetric(what: &str, value: Value) {
    assert_symmetric_in(what, value, &Scope::create_root())
}

fn assert_symmetric_in(what: &str, value: Value, env: &Scope) {
    let (written, read) = trace_round_trip(value, env)
        .unwrap_or_else(|e| panic!("{}: writing failed: {}", what, e.message()));
    let read = read.unwrap_or_else(|e| panic!("{}: pup wrote it but can't read it back: {}", what, e.message()));
    if written.first_visits != read.first_visits {
        let at = written
            .first_visits
            .iter()
            .zip(read.first_visits.iter())
            .position(|(w, r)| w != r)
            .unwrap_or(written.first_visits.len().min(read.first_visits.len()));
        panic!(
            "{}: the reader's traversal departs from the writer's at step {}: wrote {:?}, read {:?}",
            what,
            at,
            &written.first_visits[at.min(written.first_visits.len())..(at + 5).min(written.first_visits.len())],
            &read.first_visits[at.min(read.first_visits.len())..(at + 5).min(read.first_visits.len())],
        );
    }
    assert!(
        read.max_depth <= written.max_depth,
        "{}: read nested {} deep, but only {} when written",
        what,
        read.max_depth,
        written.max_depth
    );
}

// --- the scope-side variant: a scope with several links ------------------------

/// A scope `x` with two links, parent `p` and calling `c_1` (`c_1` calling
/// `c_2`, ..., calling `c_k`):
///
/// - each `c_i` holds a chain `e_i` of `len` structs, whose innermost holds
///   `e_{i+1}`;
/// - `p` holds `c_1` itself (field `c`), then a chain `l` of `len` structs whose
///   innermost holds `e_1`.
///
/// The writer used to serialize `p` completely -- members included -- before
/// even visiting `calling`. It reached `c_1` through `p.c`, wrote the whole
/// calling chain and every `e_i` (each just `len` deep, finding the next one
/// already written), and `l` then found `e_1` already written too: ~`len` deep.
/// The reader resolves *all* of `x`'s links first (`c_1 .. c_k` included, as
/// member-less skeletons), then fills `p`'s members: `p.c` is already cached, so
/// `l` is the first to reach `e_1`, at the bottom of `l` -- and `e_2` at the
/// bottom of `e_1`, and so on: ~`(k + 1) * len` deep.
fn scope_shared_through_parent_and_calling(k: usize, len: usize) -> Value {
    let cs: Vec<Scope> = (0..k).map(|_| block()).collect();
    for i in 0..k - 1 {
        cs[i].set_calling(Some(cs[i + 1].clone()));
    }
    let mut e: Option<Value> = None;
    for i in (0..k).rev() {
        let chain = chain_onto(len, e.take());
        cs[i].redeclare("e", chain.clone()).unwrap();
        e = Some(chain);
    }
    let p = block();
    p.redeclare("c", Value::Scope(cs[0].clone())).unwrap();
    p.redeclare("l", chain_onto(len, e)).unwrap();
    let x = block();
    x.set_parent(Some(p));
    x.set_calling(Some(cs[0].clone()));
    Value::Scope(x)
}

/// The invariant itself, on a shape whose read depth used to be ~5x its write
/// depth: pup must either refuse to write it, or read it back.
#[test]
fn whatever_pup_writes_through_a_multi_link_scope_it_can_read_back() {
    let value = scope_shared_through_parent_and_calling(4, MAX_SERIALIZATION_DEPTH / 2);
    let mut buf = Vec::new();
    if serialize_writer_sync(value, &mut buf).is_err() {
        return;
    }
    if let Err(e) = deserialize_reader_sync(&mut Cursor::new(buf), &Scope::create_root()) {
        panic!("pup wrote a value it can't read back: {}", e.message());
    }
}

/// The writer now sees the same ~`(k + 1) * len` depth the reader does: right
/// under the write cap the value round-trips, whole; right over it, writing
/// refuses cleanly -- there is no length that writes and then fails to read.
#[test]
fn multi_link_scope_round_trips_up_to_the_write_cap_and_is_refused_past_it() {
    let k = 4;
    let mut accepted = 0;
    let mut refused = 0;
    for len in [150, 190, 196, 197, 198, 199, 200, 205, 250] {
        let mut buf = Vec::new();
        if serialize_writer_sync(scope_shared_through_parent_and_calling(k, len), &mut buf).is_err() {
            refused += 1;
            continue;
        }
        accepted += 1;
        let back = match deserialize_reader_sync(&mut Cursor::new(buf), &Scope::create_root()) {
            Ok(Value::Scope(s)) => s,
            Ok(v) => panic!("expected a scope, got {}", v.value_type()),
            Err(e) => panic!("len {}: pup wrote a value it can't read back: {}", len, e.message()),
        };
        // `l`, through its parent; then every e_i, each continuing into the next.
        let l = back.get("l").unwrap().expect("l lost");
        assert_eq!(chain_length(l), (k + 1) * len, "len {}: chains lost levels", len);
        let Some(Value::Scope(c)) = back.get("c").unwrap() else { panic!("c lost") };
        assert_eq!(chain_length(c.get("e").unwrap().unwrap()), k * len);
    }
    assert!(accepted > 0 && refused > 0, "the sweep should straddle the cap");
    assert_symmetric("multi-link scope", scope_shared_through_parent_and_calling(k, 20));
}

// --- named adversarial shapes, checked with traces --------------------------------

/// Every link combination a scope can have, each link target holding members
/// that share structure with each other and with the scope's own members.
#[test]
fn every_scope_link_combination_is_symmetric() {
    for mask in 0u32..32 {
        let shared = chain_onto(3, None);
        let target = |name: &'static str| {
            let s = block();
            s.redeclare(name, shared.clone()).unwrap();
            s.redeclare("own", chain_onto(2, Some(shared.clone()))).unwrap();
            s
        };
        let x = block();
        let p = target("p");
        let c = target("c");
        let u1 = target("u1");
        let u2 = target("u2");
        if mask & 1 != 0 {
            x.set_parent(Some(p.clone()));
        }
        if mask & 2 != 0 {
            x.set_calling(Some(c.clone()));
        }
        if mask & 4 != 0 {
            x.r#use(&u1);
        }
        if mask & 8 != 0 {
            x.r#use(&u2);
        }
        if mask & 16 != 0 {
            // Link targets reaching each other through their members, too.
            p.redeclare("to_c", Value::Scope(c.clone())).unwrap();
            c.redeclare("to_u1", Value::Scope(u1.clone())).unwrap();
            u2.redeclare("to_p", Value::Scope(p.clone())).unwrap();
        }
        x.redeclare("mine", chain_onto(4, Some(shared.clone()))).unwrap();
        assert_symmetric(&format!("scope link mask {:05b}", mask), Value::Scope(x));
    }
}

/// A diamond in the link graph (`x`'s parent and calling scope share a parent),
/// with every scope's members reaching the others.
#[test]
fn diamond_shaped_scope_links_are_symmetric() {
    let d = block();
    let a = block();
    let b = block();
    let x = block();
    a.set_parent(Some(d.clone()));
    b.set_parent(Some(d.clone()));
    b.set_calling(Some(a.clone()));
    x.set_parent(Some(a.clone()));
    x.set_calling(Some(b.clone()));
    x.r#use(&d);
    let shared = chain_onto(5, None);
    d.redeclare("d", chain_onto(3, Some(shared.clone()))).unwrap();
    a.redeclare("a", Value::Scope(b.clone())).unwrap();
    a.redeclare("a2", chain_onto(2, Some(shared.clone()))).unwrap();
    b.redeclare("b", Value::Scope(x.clone())).unwrap();
    b.redeclare("b2", shared.clone()).unwrap();
    x.redeclare("x", Value::Scope(d.clone())).unwrap();
    assert_symmetric("diamond", Value::Scope(x));
}

fn job(env: &Scope, v: Value) -> Job {
    Job::new(
        vec![CommandInvocation::new(
            ValueDefinition::Value(v.clone(), src()),
            src(),
            vec![ArgumentDefinition::unnamed(ValueDefinition::Bound {
                value: Value::Empty,
                reference: Arc::new(ValueDefinition::Value(v, src())),
            })],
            env,
        )],
        src(),
        false,
    )
}

/// A closure with env `env`, whose body (if any) refers to `body` -- directly,
/// and again `nesting` closure definitions deeper.
fn closure_nested(env: &Scope, body: Option<Value>, nesting: usize) -> Command {
    let jobs: Vec<Job> = body
        .map(|v| {
            let mut j = job(env, v.clone());
            for _ in 0..nesting {
                let inner = ValueDefinition::ClosureDefinition {
                    name: None,
                    signature: None,
                    jobs: Arc::from(vec![j]),
                    source: src(),
                };
                j = Job::new(vec![CommandInvocation::new(inner, src(), vec![], env)], src(), false);
            }
            vec![job(env, v), j]
        })
        .unwrap_or_default();
    <dyn CrushCommand>::closure_block(Arc::from(jobs), env, src())
}

/// A closure with a signature: one parameter per entry of `defaults`, each with
/// that value as its default. Building a signature string renders each default
/// with `Value::repr`, which panics on a struct/list/dict -- including one held by
/// a scope, or inside a closure's body -- a separate known bug (see todo.md), so
/// callers only pass bodiless closures.
fn command_closure(env: &Scope, defaults: Vec<Value>, body: Option<Value>, state: &GlobalState) -> Command {
    const NAMES: [&str; 3] = ["a", "b", "c"];
    let signature: Vec<ParameterDefinition> = defaults
        .into_iter()
        .zip(NAMES)
        .map(|(d, name)| {
            ParameterDefinition::Normal(
                TrackedString::new(name, Location::new(0, 1)),
                ValueDefinition::Value(Value::Type(Arc::new(ValueType::Any)), src()),
                Some(ValueDefinition::Value(d, src())),
                None,
            )
        })
        .collect();
    let jobs: Vec<Job> = body.map(|v| job(env, v)).into_iter().collect();
    <dyn CrushCommand>::closure_command(None, Arc::from(signature), Arc::from(jobs), env, state, src()).unwrap()
}

fn closure(env: &Scope, body: Option<Value>) -> Command {
    closure_nested(env, body, 0)
}

/// Closures created inside a chain of calls (each call scope's parent is where
/// the closure was defined, its calling scope the previous call), stored in each
/// other's scopes and bodies -- the realistic source of multi-link scopes.
#[test]
fn closures_with_deeply_shared_envs_are_symmetric() {
    let def = block();
    let mut caller = block();
    let mut closures = Vec::new();
    let shared = chain_onto(4, None);
    for i in 0..6 {
        let call = def.create_child(&caller, ScopeType::Block);
        call.redeclare(format!("v{}", i), chain_onto(2, Some(shared.clone()))).unwrap();
        let body = closures.last().cloned().map(Value::Command);
        let c = closure(&call, body);
        if let Some(prev) = closures.last() {
            call.redeclare("prev", Value::Command(prev.clone())).unwrap();
        }
        def.redeclare(format!("c{}", i), Value::Command(c.clone())).unwrap();
        closures.push(c);
        caller = call;
    }
    def.redeclare("last_call", Value::Scope(caller.clone())).unwrap();
    for (i, c) in closures.iter().enumerate() {
        assert_symmetric(&format!("closure {}", i), Value::Command(c.clone()));
    }
}

/// Bound commands, bound to structs whose classes and members share structure
/// with the bound closure's env.
#[test]
fn bound_command_chains_are_symmetric() {
    let env = block();
    let shared = chain_onto(3, None);
    let class = class_with_fields(vec![("m", shared.clone())], &["f"]);
    env.redeclare("class", Value::Struct(class.clone())).unwrap();
    let mut cmd = closure(&env, Some(shared.clone()));
    for _ in 0..5 {
        let this = Struct::new(vec![("f", chain_onto(2, Some(shared.clone())))], Some(class.clone()));
        cmd = cmd.bind(Value::Struct(this));
    }
    env.redeclare("cmd", Value::Command(cmd.clone())).unwrap();
    assert_symmetric("bound commands", Value::Command(cmd));
}

/// The struct-side shapes from the previous rounds, re-checked with traces.
#[test]
fn struct_class_shapes_are_symmetric() {
    // Instances of classes held as fields, the class holding a chain into them.
    let k = 4;
    let len = 5;
    let mut classes: Vec<Struct> = Vec::new();
    let mut next: Option<Struct> = None;
    for _ in 0..k {
        let mut node = Value::Struct(Struct::new(Vec::<(&str, Value)>::new(), next.clone()));
        for _ in 1..len {
            node = Value::Struct(Struct::new(vec![("next", node)], None));
        }
        let q = class(vec![("c", node)]);
        classes.push(q.clone());
        next = Some(q);
    }
    let p = class_with_fields(
        vec![("n", Value::Struct(Struct::new(Vec::<(&str, Value)>::new(), Some(classes[k - 1].clone()))))],
        &["x0", "x1", "x2", "x3"][..k],
    );
    let members: Vec<(String, Value)> = classes
        .iter()
        .enumerate()
        .map(|(i, q)| (format!("x{}", i), Value::Struct(Struct::new(Vec::<(&str, Value)>::new(), Some(q.clone())))))
        .collect();
    let root = block();
    root.redeclare("s", Value::Struct(Struct::new(members, Some(p)))).unwrap();
    assert_symmetric("instances and classes", Value::Scope(root));

    // An instance of a class holding several chains of its own.
    let c = class((1..=5).map(|i| (format!("n{}", i), chain_onto(3, None))).collect());
    assert_symmetric("class with chains", Value::Struct(Struct::new(Vec::<(&str, Value)>::new(), Some(c))));
}

/// A struct reached while an outer drain is still in progress, whose class is
/// a node that same drain has queued but not yet filled -- and scopes reached
/// the same way.
#[test]
fn links_to_nodes_still_queued_are_symmetric() {
    let grand = class_with_fields(vec![("g", chain_onto(3, None))], &["l"]);
    let held = Struct::empty();
    let holder = class_with_fields(vec![("p", chain_onto(2, None)), ("held", Value::Struct(held.clone()))], &["m"]);
    // An instance of `grand`, reached through a mutable member of `holder`, while
    // `holder` itself is being filled.
    let late = Struct::new(vec![("l", chain_onto(2, None))], Some(grand.clone()));
    held.set("late", Value::Struct(late)).unwrap();
    let me = Struct::new(vec![("m", Value::Struct(grand.clone()))], Some(holder));
    assert_symmetric("struct queued", Value::Struct(me));

    let gs = block();
    let ps = block();
    ps.set_parent(Some(gs.clone()));
    let late_scope = block();
    late_scope.set_parent(Some(gs.clone()));
    late_scope.set_calling(Some(ps.clone()));
    ps.redeclare("late", Value::Scope(late_scope.clone())).unwrap();
    gs.redeclare("g", chain_onto(3, Some(Value::Scope(late_scope)))).unwrap();
    let x = block();
    x.set_parent(Some(ps));
    x.r#use(&gs);
    assert_symmetric("scope queued", Value::Scope(x));
}

/// Lists and dicts carrying the shared elements, so the order containers are
/// filled in matters too.
#[test]
fn containers_sharing_link_targets_are_symmetric() {
    let p = block();
    let c = block();
    let shared = chain_onto(3, None);
    let list = Arc::new(List::new(ValueType::Any, [Value::Scope(c.clone()), shared.clone()]));
    let dict = Arc::new(Dict::new(ValueType::String, ValueType::Any).unwrap());
    dict.insert(Value::from("k"), Value::List(list.clone())).unwrap();
    dict.insert(Value::from("j"), Value::Scope(p.clone())).unwrap();
    p.redeclare("d", Value::Dict(dict.clone())).unwrap();
    c.redeclare("l", Value::List(list)).unwrap();
    c.redeclare("s", chain_onto(2, Some(shared))).unwrap();
    let x = block();
    x.set_parent(Some(p));
    x.set_calling(Some(c));
    x.redeclare("d", Value::Dict(dict)).unwrap();
    assert_symmetric("containers", Value::Scope(x));
}

// --- random shapes -----------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

/// A random value graph of `n` nodes: structs (classes, instances or plain data),
/// scopes with any combination of parent, calling and several uses, lists,
/// dicts, closures (with bodies referring to other nodes), bound commands and
/// plain leaves. Links only ever point at earlier nodes (so the link graph is
/// acyclic, as the runtime's always is), but members may point anywhere: struct,
/// list and dict members can close member cycles (a struct containing itself),
/// and scope members can point back at the scope's own descendants through
/// closures, the honest back-reference shape.
fn random_graph(rng: &mut Rng, n: usize, global: &Scope, state: &GlobalState) -> Value {
    let mut nodes: Vec<Value> = Vec::new();
    // `global` has a full path, so it is written by reference (`InternalScope`) and
    // looked up again on the reading side, never linked as a skeleton.
    let mut scopes: Vec<Scope> = vec![global.clone()];
    let mut classes: Vec<Struct> = Vec::new();
    let mut commands: Vec<Command> = Vec::new();
    let pick = |rng: &mut Rng, nodes: &Vec<Value>| -> Option<Value> {
        if nodes.is_empty() { None } else { Some(nodes[rng.below(nodes.len())].clone()) }
    };
    for i in 0..n {
        let value = match rng.below(12) {
            11 => {
                let env = scopes[rng.below(scopes.len())].clone();
                // Bodiless closures over random scopes: anything with a body would
                // have that body rendered, see `command_closure`.
                let defaults: Vec<Value> = (0..rng.below(3))
                    .map(|_| Value::Command(closure(&scopes[rng.below(scopes.len())].clone(), None)))
                    .collect();
                let body = pick(rng, &nodes);
                let c = command_closure(&env, defaults, body, state);
                commands.push(c.clone());
                Value::Command(c)
            }
            10 => {
                let bottom = pick(rng, &nodes);
                chain_onto(2 + rng.below(5), bottom)
            }
            9 => {
                let rows: Vec<Row> = (0..rng.below(3))
                    .map(|_| Row::new(vec![pick(rng, &nodes).unwrap_or(Value::Empty), Value::from(1i128)]))
                    .collect();
                let columns = vec![
                    ColumnType::new_with_format_from_string("a".to_string(), ColumnFormat::None, ValueType::Any, String::new()),
                    ColumnType::new_with_format_from_string("b".to_string(), ColumnFormat::None, ValueType::Integer, String::new()),
                ];
                Value::Table(Arc::new(Table::from((columns, rows))))
            }
            0 => {
                if rng.chance(50) { Value::from(i as i128) } else { Value::from(format!("s{}", i % 3)) }
            }
            1 | 2 => {
                let members: Vec<(String, Value)> = (0..rng.below(4))
                    .filter_map(|m| pick(rng, &nodes).map(|v| (format!("m{}", m), v)))
                    .collect();
                // A class, an instance of one (whose fields are always `f0` and `f1`),
                // or a data struct.
                let s = if rng.chance(30) {
                    let c = class_with_fields(members, &["f0", "f1"]);
                    classes.push(c.clone());
                    c
                } else if !classes.is_empty() && rng.chance(60) {
                    let c = classes[rng.below(classes.len())].clone();
                    let mut field = || pick(rng, &nodes).unwrap_or(Value::Empty);
                    Struct::new(vec![("f0", field()), ("f1", field())], Some(c))
                } else {
                    Struct::new(members, None)
                };
                Value::Struct(s)
            }
            3 | 4 => {
                let s = if !scopes.is_empty() && rng.chance(40) {
                    let p = scopes[rng.below(scopes.len())].clone();
                    let c = scopes[rng.below(scopes.len())].clone();
                    p.create_child(&c, ScopeType::Block)
                } else {
                    let s = block();
                    if !scopes.is_empty() && rng.chance(60) {
                        s.set_parent(Some(scopes[rng.below(scopes.len())].clone()));
                    }
                    if !scopes.is_empty() && rng.chance(60) {
                        s.set_calling(Some(scopes[rng.below(scopes.len())].clone()));
                    }
                    s
                };
                for _ in 0..rng.below(3) {
                    if !scopes.is_empty() {
                        s.r#use(&scopes[rng.below(scopes.len())].clone());
                    }
                }
                scopes.push(s.clone());
                Value::Scope(s)
            }
            5 => {
                let elements: Vec<Value> = (0..rng.below(4)).filter_map(|_| pick(rng, &nodes)).collect();
                Value::List(Arc::new(List::new(ValueType::Any, elements)))
            }
            6 => {
                let d = Arc::new(Dict::new(ValueType::String, ValueType::Any).unwrap());
                for k in 0..rng.below(3) {
                    if let Some(v) = pick(rng, &nodes) {
                        d.insert(Value::from(format!("k{}", k)), v).unwrap();
                    }
                }
                Value::Dict(d)
            }
            7 => {
                let env = if !scopes.is_empty() { scopes[rng.below(scopes.len())].clone() } else { block() };
                let body = if rng.chance(70) { pick(rng, &nodes) } else { None };
                let c = closure_nested(&env, body, rng.below(3));
                commands.push(c.clone());
                Value::Command(c)
            }
            _ => {
                if commands.is_empty() {
                    Value::from(true)
                } else {
                    let c = commands[rng.below(commands.len())].clone();
                    let this = pick(rng, &nodes).unwrap_or(Value::Empty);
                    let b = c.bind(this);
                    commands.push(b.clone());
                    Value::Command(b)
                }
            }
        };
        nodes.push(value);
    }
    // Extra struct/list/dict members, anywhere -- including the node itself or a
    // later node holding it, so member cycles.
    for v in nodes.clone().iter() {
        if !rng.chance(25) {
            continue;
        }
        let target = nodes[rng.below(nodes.len())].clone();
        match v {
            // A class can't change; an instance can only have a field set.
            Value::Struct(s) if s.is_frozen() => {}
            Value::Struct(s) if s.class().is_some() => {
                s.set("f1", target).unwrap();
            }
            Value::Struct(s) => {
                s.set("late", target).unwrap();
            }
            Value::List(l) => l.append(&mut vec![target]).unwrap(),
            Value::Dict(d) => {
                d.insert(Value::from("late".to_string()), target).unwrap();
            }
            _ => {}
        }
    }
    // Scope members (and return values), anywhere.
    for s in scopes.iter().skip(1) {
        if rng.chance(25) {
            s.set_return_value(nodes[rng.below(nodes.len())].clone());
        }
        for m in 0..rng.below(4) {
            let v = nodes[rng.below(nodes.len())].clone();
            s.redeclare(format!("x{}", m), v).unwrap();
        }
    }
    // The root: a scope with random links of its own, holding a random selection of
    // the nodes, or one of the nodes itself.
    if rng.chance(30) {
        return nodes[rng.below(nodes.len())].clone();
    }
    let root = block();
    if !scopes.is_empty() && rng.chance(70) {
        root.set_parent(Some(scopes[rng.below(scopes.len())].clone()));
    }
    if !scopes.is_empty() && rng.chance(70) {
        root.set_calling(Some(scopes[rng.below(scopes.len())].clone()));
    }
    if !scopes.is_empty() && rng.chance(40) {
        root.r#use(&scopes[rng.below(scopes.len())].clone());
    }
    for m in 0..1 + rng.below(nodes.len()) {
        root.redeclare(format!("r{}", m), nodes[rng.below(nodes.len())].clone()).unwrap();
    }
    Value::Scope(root)
}

#[test]
fn random_value_graphs_are_symmetric() {
    let iterations: u64 = std::env::var("PUP_SYMMETRY_ITERATIONS").ok().and_then(|s| s.parse().ok()).unwrap_or(3000);
    let (printer, _printer_handle) = crate::lang::printer::noop();
    let state = GlobalState::new(printer, crate::lang::state::global_state::RunMode::NonInteractive, Scope::create_root()).unwrap();
    for seed in 1..=iterations {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let n = 2 + rng.below(30);
        let global = Scope::create_root();
        let value = random_graph(&mut rng, n, &global, &state);
        assert_symmetric_in(&format!("random graph, seed {}, {} nodes", seed, n), value, &global);
    }
}
