use crate::data::r#struct::Struct;
use crate::data::table::{ColumnType, Row};
use crate::lang::any_sequence::AnySequence;
use crate::lang::any_str::AnyStr;
use crate::lang::ast::source::Source;
use crate::lang::command::Command;
use crate::lang::errors::{CrushError, CrushResult, command_error, error, invalid_jump, eof_error};
use crate::lang::help::Help;
use crate::lang::pipe::TableStreamReader;
use crate::lang::{value::Value, value::ValueType};
use crate::util::identity_arc::Identity;
use crate::util::replace::Replace;
use chrono::Duration;
use ordered_map::OrderedMap;
use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::sync::Arc;
use std::thread::ThreadId;
use parking_lot::{Condvar, Mutex, MutexGuard};
use smolset::SmolSet;

/// The scopes (by `Identity::id`) one `do_exit`/`get` walk has already visited, so
/// that walk visits each scope at most once. Inline capacity 16: measured against
/// 483k real walks from `generate_docs.crush`, most walks that reach the root visit
/// exactly 13 distinct scopes, so 16 avoids all but ~0.05% of heap spills (vs. ~10.5%
/// at capacity 8), without much wasted inline space.
type VisitedScopes = SmolSet<[u64; 16]>;

/// A lookup walk's own copy of a scope's `uses`, taken so the scope's lock can be
/// released before recursing into them. Inline for up to 12 entries -- the root scope
/// uses eight namespaces, most other scopes none; measured, 8 and 16 save exactly as
/// much as 12, which just leaves room for a few more -- so taking the copy doesn't
/// allocate on every step of every variable lookup, the way cloning the `Vec` did.
type UsesSnapshot = smallvec::SmallVec<[Scope; 12]>;

fn uses_snapshot(uses: &[Scope]) -> UsesSnapshot {
    uses.iter().cloned().collect()
}

/// Names `Scope::declare` (i.e. the `:=` operator, and its destructuring form) refuses to
/// bind a new variable to -- either a bare-word control-flow keyword (`if`, `for`, ...;
/// `$if := ...` would otherwise parse fine, since a `$`-prefixed identifier bypasses the
/// lexer's keyword handling for bare words, but the name would then be unreachable as a
/// *command*, since the bare word always wins there) or a name crush's own bootstrap
/// relies on meaning a specific thing everywhere (`true`, `false`, `global`, `help`,
/// `throw`). Deliberately narrower than "every builtin name" -- shadowing an ordinary
/// command or type name with a local variable is normal and already supported.
const RESERVED_DECLARATION_NAMES: &[&str] = &[
    "global", "true", "false", "if", "else", "for", "while", "try", "catch", "match",
    "break", "continue", "help", "loop", "return", "throw",
];

/**
This is where we store variables, including functions.

The Scope type is both used to implement namespaces and as the function stack.

The data is protected by a mutex, in order to make sure that all threads can read and write
concurrently.

The data is protected by an Arc, in order to make sure that it gets deallocated and can be shared
across threads.

In order to ensure that there are no deadlocks, a given thread will only ever lock one scope at a
time. This forces us to manually drop some variables making some of the code in this file look a
little wonky and cumbersome.
 */
#[derive(Clone)]
pub struct Scope {
    data: Arc<Mutex<ScopeData>>,

    /// Paired with `ScopeData::loading_thread` -- a thread blocked in `lock_for`
    /// because some *other* thread is currently running this scope's loader waits
    /// on this condvar (releasing `data`'s lock while parked) until that load
    /// finishes, instead of busy-polling. Woken by whichever thread clears
    /// `loading_thread` back to `None` (see `lock_for`). Lives next to `data`
    /// rather than inside it since a `Condvar` is paired with a `Mutex`, not with
    /// the data the mutex guards.
    load_cv: Arc<Condvar>,
}

/**
The ScopeLoader type allows us to lazy-load namespaces.
Without it, every single module in Crush would be loaded on startup.
 */
pub struct ScopeLoader {
    mapping: OrderedMap<AnyStr, Value>,
    parent: Scope,
    scope: Scope,
}

/// How a lazy namespace's contents get built, the first time something in it is
/// actually needed.
enum Loader {
    /// The original mechanism: a single closure that declares every member of the
    /// namespace, unconditionally, the first time *anything* in the namespace is
    /// looked up. Simple, but means looking up one command out of a namespace of N
    /// pays for constructing all N of them.
    Closure(Box<dyn Send + Fn(&mut ScopeLoader) -> CrushResult<()>>),
    /// A compile-time perfect-hash table of name -> `Entry` -- `Scope::get` can look
    /// up just the one name being looked up in O(1) and materialize only that entry,
    /// never touching the other entries at all. Still used by `declare`/`dump`/
    /// anything else that genuinely needs every member present, which falls back to
    /// materializing every entry at once -- see `Scope::lock_for`.
    Table(&'static phf::Map<&'static str, Entry>),
}

/// One member of a `Loader::Table` namespace.
pub enum Entry {
    /// An ordinary value -- a command or a constant -- built fresh the first time
    /// this name is looked up. No namespace/`Scope` context needed, since nothing
    /// about this value depends on where it lives.
    Value(fn() -> CrushResult<Value>),
    /// A nested namespace, itself `Loader::Table`-backed. `Scope::lock_for` builds
    /// its `Scope` directly (see `materialize`) rather than going through
    /// `create_namespace`/`create_lazy_namespace`, which would call `declare` on the
    /// *parent* scope -- and the parent is exactly the scope `lock_for` already has
    /// locked while materializing this entry, so re-entering `declare` (which
    /// re-locks it) would deadlock.
    Namespace {
        description: &'static str,
        long_help: &'static str,
        table: &'static phf::Map<&'static str, Entry>,
    },
}

impl Entry {
    /// Builds this entry's `Value`, given the `Scope` it will live in (needed only
    /// by `Namespace`, to set the new sub-scope's `parent_scope`).
    fn materialize(&self, name: &'static str, parent: &Scope) -> CrushResult<Value> {
        match self {
            Entry::Value(ctor) => ctor(),
            Entry::Namespace {
                description,
                long_help,
                table,
            } => Ok(Value::Scope(Scope {
                data: Arc::from(Mutex::new(ScopeData::lazy_namespace(
                    None,
                    Some(parent.clone()),
                    Some(AnyStr::Borrowed(name)),
                    AnyStr::Borrowed(description),
                    AnyStr::Borrowed(long_help),
                    Loader::Table(table),
                ))),
                load_cv: Arc::new(Condvar::new()),
            })),
        }
    }
}

impl ScopeLoader {
    /// Declares `name` in the namespace being loaded. No declared type is recorded (see
    /// `ScopeData::declared_types`): the namespace's own `declared_types` is empty while
    /// it loads, since a namespace is loaded only when its mapping is empty too (it never
    /// was, or `reload`/`clear` emptied both), and is read-only once loaded, so nothing
    /// can reassign a member and give it a declared type. Every member has its value's
    /// type, as a variable with no entry there does.
    pub fn declare(&mut self, name: impl Into<AnyStr>, value: Value) -> CrushResult<()> {
        let name = name.into();
        if self.mapping.contains_key(name.as_ref()) {
            return error(
                format!("Tried to declare variable {}, but it already exists", name).as_str(),
            );
        }
        self.mapping.insert(name, value);
        Ok(())
    }

    /**
    Create a namespace. Namespaces are lazily loaded, so on creating, only a stub is created,
    and the first time a namespace is used, the loader function will be called, and that will
    load the namespace.
     */
    pub fn create_namespace(
        &mut self,
        name: impl Into<AnyStr>,
        description: impl Into<AnyStr>,
        long_help: Option<AnyStr>,
        loader: Box<dyn Send + Fn(&mut ScopeLoader) -> CrushResult<()>>,
    ) -> CrushResult<Scope> {
        self.create_namespace_with_loader(name, description, long_help, Loader::Closure(loader))
    }

    /**
    Create a namespace backed by a static table of (name, constructor) pairs instead
    of a loader closure -- see `Loader::Table`'s own doc comment for why: looking up
    one member doesn't pay for constructing every other member of the namespace.
     */
    pub fn create_lazy_namespace(
        &mut self,
        name: impl Into<AnyStr>,
        description: impl Into<AnyStr>,
        long_help: Option<AnyStr>,
        table: &'static phf::Map<&'static str, Entry>,
    ) -> CrushResult<Scope> {
        self.create_namespace_with_loader(name, description, long_help, Loader::Table(table))
    }

    fn create_namespace_with_loader(
        &mut self,
        name: impl Into<AnyStr>,
        description: impl Into<AnyStr>,
        long_help: Option<AnyStr>,
        loader: Loader,
    ) -> CrushResult<Scope> {
        let name: AnyStr = name.into();
        let res = Scope {
            data: Arc::from(Mutex::new(ScopeData::lazy_namespace(
                None,
                Some(self.scope.clone()),
                Some(name.clone()),
                description.into(),
                long_help.unwrap_or(AnyStr::Borrowed("")),
                loader,
            ))),
            load_cv: Arc::new(Condvar::new()),
        };
        self.declare(name, Value::Scope(res.clone()))?;
        Ok(res)
    }

    fn copy_into(&mut self, target: &mut OrderedMap<AnyStr, Value>) {
        for (k, v) in self.mapping.drain() {
            target.insert(k, v);
        }
    }

    pub fn create_temporary_namespace(&self) -> Scope {
        Scope {
            data: Arc::from(Mutex::new(ScopeData::new(
                Some(self.parent.clone()),
                Some(self.parent.clone()),
                ScopeType::Namespace,
                None,
                AnyStr::Borrowed(""),
                AnyStr::Borrowed(""),
            ))),
            load_cv: Arc::new(Condvar::new()),
        }
    }
}

#[derive(Clone)]
pub enum ScopeType {
    Loop,
    Command {
        source: Source,
        name: Option<AnyStr>,
    },
    Conditional,
    Namespace,
    Block,
}

/// The short and long help every non-namespace scope (a function call, block, loop, or
/// conditional's transient frame -- see `Scope::create_child`) is given, since none of
/// them carry a real `name` the way a namespace does (`ScopeData.name` is `None` for all
/// of them). Plain `&'static str` literals, so using them costs nothing to construct.
const STACK_FRAME_DESCRIPTION: &str = "This is a frame of the function call stack.";
const STACK_FRAME_LONG_HELP: &str = "A scope object can be either used as a namespace or \
     as a stack frame for the function call stack. This scope is the latter.";

impl ScopeType {
    pub fn description(&self) -> &str {
        match self {
            ScopeType::Loop => "loop",
            ScopeType::Command { .. } => "closure",
            ScopeType::Conditional => "conditional",
            ScopeType::Namespace => "namespace",
            ScopeType::Block => "Block",
        }
    }
}

impl From<ScopeType> for i32 {
    fn from(value: ScopeType) -> Self {
        match value {
            ScopeType::Loop => 0,
            ScopeType::Command { .. } => 1,
            ScopeType::Conditional => 2,
            ScopeType::Namespace => 3,
            ScopeType::Block => 4,
        }
    }
}

pub struct ScopeData {
    /// This is the parent scope used to perform variable name resolution. If a variable lookup
    /// fails in the current scope, it proceeds to this scope. This is usually the scope in which this
    /// scope was *created*.
    ///
    /// Note that when scopes are used as namespaces, they do not use this scope.
    pub parent_scope: Option<Scope>,

    /// This is the scope in which the current scope was called. Since a closure can be called
    /// from inside any other scope, it need not be the same as the parent scope. This scope is the one used
    /// for break/continue loop control, and it is also the scope that builds up the namespace hierarchy.
    pub calling_scope: Option<Scope>,

    /// This is a list of scopes that are imported into the current scope. Anything directly inside
    /// one of these scopes is also considered part of this scope.
    pub uses: Vec<Scope>,

    /// The actual data of this scope.
    pub mapping: OrderedMap<AnyStr, Value>,

    /// The declared type of a variable in `mapping`, where it may differ from the type
    /// of the value it holds: a reassignment (`set`) must fit it. A variable's declared
    /// type is the type of the value it was declared with (a value's type never changes),
    /// so it is recorded only once it can differ: given explicitly (a closure parameter's
    /// annotation, pup), or by the first reassignment, which records the old value's
    /// type. A variable with no entry here has the type of its value. Kept apart from
    /// `mapping` so that a lookup costs what it did.
    pub declared_types: HashMap<AnyStr, ValueType>,

    /// The type of scope this is. We need to track loop scopes differently in order to be able to
    /// implement break, continue, etc.
    pub scope_type: ScopeType,

    /// True if this scope should stop executing, i.e. if the continue or break commands have been
    /// called.
    pub is_stopped: bool,

    /// True if this scope can not be further modified. Note that mutable items in it, e.g.
    /// lists or dicts can still be modified.
    pub is_readonly: bool,

    /// The return value of this scope, if any. Used by the return builtin to propagate a value
    pub return_value: Option<Value>,

    /// The name of this scope, if it has one -- a namespace always does; a non-namespace
    /// scope (a function call, block, loop, or conditional's transient frame -- see
    /// `create_child`) never does, since nothing ever looks one up by name. Checked by
    /// `full_path`/`get_recursive`, which both error out on `None` rather than treat a
    /// stack frame as a real, reachable path segment.
    pub name: Option<AnyStr>,

    /// A human readable description of this scope. Used for the short help message. Every
    /// namespace is given a real one at construction; a non-namespace scope gets
    /// `STACK_FRAME_DESCRIPTION`, and the rare namespace that skips it falls back to an
    /// empty string, substituted for "Anonymous namespace" by `short_help`. An empty
    /// `&'static str` literal costs nothing to construct, so this plain `AnyStr` is exactly
    /// as cheap as the `Option` it replaces.
    description: AnyStr,

    /// A longer, human readable description of this scope. If non-empty, it is prepended
    /// to the long help message; see `description`'s doc comment for why this is a plain
    /// `AnyStr` with an empty string standing in for "none given", not an `Option`.
    long_help: AnyStr,

    /// If this scope has been loaded. Used for lazy loading modules.
    is_loaded: bool,

    /// Lazy loading initializer
    loader: Option<Loader>,

    /// The id of the thread currently running this scope's `Loader::Closure`
    /// loader, if any -- `None` otherwise (including once loading finishes,
    /// whether it succeeded or failed). Set and cleared only by `Scope::lock_for`,
    /// which drops this scope's own lock for the duration of the loader call (the
    /// loader runs arbitrary user code -- compiling/validating a module file --
    /// that may itself look up a name that resolves back through this very
    /// scope). While this is `Some`, `lock_for` on a *different* thread blocks on
    /// `Scope::load_cv` until it goes back to `None`; `lock_for` on *this* same
    /// thread (necessarily a reentrant call, further down this thread's own call
    /// stack, since the thread recorded here is mid-`lock_for` itself) instead
    /// returns immediately, reporting the scope as not-yet-loaded, rather than
    /// trying to block (which would deadlock, since only this same thread can
    /// ever clear this field) or recursing into the loader a second time.
    loading_thread: Option<ThreadId>,
}

impl ScopeData {
    fn new(
        parent_scope: Option<Scope>,
        calling_scope: Option<Scope>,
        scope_type: ScopeType,
        name: Option<AnyStr>,
        description: AnyStr,
        long_help: AnyStr,
    ) -> ScopeData {
        ScopeData {
            parent_scope,
            calling_scope,
            scope_type,
            uses: Vec::new(),
            mapping: OrderedMap::new(),
            declared_types: HashMap::new(),
            is_stopped: false,
            is_readonly: false,
            return_value: None,
            name,
            description,
            long_help,
            is_loaded: true,
            loader: None,
            loading_thread: None,
        }
    }

    fn lazy_namespace(
        parent_scope: Option<Scope>,
        calling_scope: Option<Scope>,
        name: Option<AnyStr>,
        description: AnyStr,
        long_help: AnyStr,
        loader: Loader,
    ) -> ScopeData {
        ScopeData {
            parent_scope,
            calling_scope,
            scope_type: ScopeType::Namespace,
            uses: Vec::new(),
            mapping: OrderedMap::new(),
            declared_types: HashMap::new(),
            is_stopped: false,
            is_readonly: false,
            return_value: None,
            name,
            description,
            long_help,
            is_loaded: false,
            loader: Some(loader),
            loading_thread: None,
        }
    }
}

impl Clone for ScopeData {
    fn clone(&self) -> Self {
        ScopeData {
            parent_scope: self.parent_scope.clone(),
            calling_scope: self.calling_scope.clone(),
            scope_type: self.scope_type.clone(),
            uses: self.uses.clone(),
            mapping: self.mapping.clone(),
            declared_types: self.declared_types.clone(),
            is_stopped: self.is_stopped,
            is_readonly: self.is_readonly,
            return_value: self.return_value.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            long_help: self.long_help.clone(),
            is_loaded: true,
            loader: None,
            loading_thread: None,
        }
    }
}

fn lookup(key: &str, data: &MutexGuard<ScopeData>) -> Option<Value> {
    data.mapping.get(key).map(|v| v.clone())
}

impl Scope {
    pub fn create_root() -> Scope {
        Scope {
            data: Arc::from(Mutex::new(ScopeData::new(
                None,
                None,
                ScopeType::Namespace,
                Some(AnyStr::Borrowed("global")),
                AnyStr::Borrowed("The root of all scopes. All scopes directly or indirectly inherit from the root scope."),
                AnyStr::Borrowed(""),
            ))),
            load_cv: Arc::new(Condvar::new()),
        }
    }

    pub fn create(
        name: Option<String>,
        description: Option<AnyStr>,
        long_help: Option<AnyStr>,
        scope_type: ScopeType,
        is_stopped: bool,
        is_readonly: bool,
    ) -> Scope {
        // A deserialized scope's description/long_help aren't part of the pup wire format
        // for an anonymous (non-namespace) scope (see scope_serializer.rs), so this applies
        // the same fallback `create_child` bakes in directly, keyed off the same
        // `scope_type` distinction: a namespace missing one gets an empty string (shown as
        // "Anonymous namespace" by `short_help`), anything else gets the stack-frame text.
        let is_namespace = matches!(scope_type, ScopeType::Namespace);
        Scope {
            data: Arc::from(Mutex::new(ScopeData {
                parent_scope: None,
                calling_scope: None,
                uses: vec![],
                mapping: OrderedMap::new(),
                declared_types: HashMap::new(),
                scope_type,
                is_stopped,
                is_readonly,
                return_value: None,
                name: name.map(AnyStr::from),
                description: description.unwrap_or(if is_namespace {
                    AnyStr::Borrowed("")
                } else {
                    AnyStr::Borrowed(STACK_FRAME_DESCRIPTION)
                }),
                long_help: long_help.unwrap_or(if is_namespace {
                    AnyStr::Borrowed("")
                } else {
                    AnyStr::Borrowed(STACK_FRAME_LONG_HELP)
                }),
                is_loaded: true,
                loader: None,
                loading_thread: None,
            })),
            load_cv: Arc::new(Condvar::new()),
        }
    }

    pub fn create_child(&self, caller: &Scope, scope_type: ScopeType) -> Scope {
        Scope {
            data: Arc::from(Mutex::new(ScopeData::new(
                Some(self.clone()),
                Some(caller.clone()),
                scope_type,
                None,
                AnyStr::Borrowed(STACK_FRAME_DESCRIPTION),
                AnyStr::Borrowed(STACK_FRAME_LONG_HELP),
            ))),
            load_cv: Arc::new(Condvar::new()),
        }
    }

    pub fn create_namespace(
        &self,
        name: impl Into<AnyStr>,
        description: impl Into<AnyStr>,
        long_help: Option<AnyStr>,
        loader: Box<dyn Send + Fn(&mut ScopeLoader) -> CrushResult<()>>,
    ) -> CrushResult<Scope> {
        self.create_namespace_with_loader(name, description, long_help, Loader::Closure(loader))
    }

    /// Same as `create_namespace`, but see `Loader::Table`'s doc comment: looking up one
    /// member of the namespace doesn't construct every other member too.
    pub fn create_lazy_namespace(
        &self,
        name: impl Into<AnyStr>,
        description: impl Into<AnyStr>,
        long_help: Option<AnyStr>,
        table: &'static phf::Map<&'static str, Entry>,
    ) -> CrushResult<Scope> {
        self.create_namespace_with_loader(name, description, long_help, Loader::Table(table))
    }

    fn create_namespace_with_loader(
        &self,
        name: impl Into<AnyStr>,
        description: impl Into<AnyStr>,
        long_help: Option<AnyStr>,
        loader: Loader,
    ) -> CrushResult<Scope> {
        let name: AnyStr = name.into();
        let res = Scope {
            data: Arc::from(Mutex::new(ScopeData::lazy_namespace(
                None,
                Some(self.clone()),
                Some(name.clone()),
                description.into(),
                long_help.unwrap_or(AnyStr::Borrowed("")),
                loader,
            ))),
            load_cv: Arc::new(Condvar::new()),
        };
        self.declare(name, Value::Scope(res.clone()))?;
        Ok(res)
    }

    /// Builds a lazily-loaded namespace scope exactly like `create_namespace`,
    /// except it is **not** declared anywhere -- the caller is responsible for
    /// making it reachable itself, typically by attaching it to some other scope
    /// with `r#use`. `calling_scope` is set to `self`, purely for bookkeeping
    /// (e.g. `full_path` on the rare caller that still has a path to one of
    /// these); nothing about this scope's own members comes from `self`. `self`
    /// need not be the same scope the result is later `use`d from -- a caller
    /// may deliberately pick a *different* `self` so the loader (run the first
    /// time anything in the returned scope is looked up, see `Scope::lock_for`)
    /// compiles its own contents against a specific, chosen scope chain, rather
    /// than whichever scope happens to end up `use`ing the result (see
    /// `crate::modules::merge_into_existing_namespace`'s own doc comment for why
    /// that distinction matters there: compiling against the namespace that will
    /// `use` the result, once that `use` has already been wired up, can deadlock).
    ///
    /// Used by `crate::modules::declare` to build the part of a module-discovered
    /// namespace that doesn't collide with anything already in an existing
    /// namespace of the same name, so it can be merged in via `use` instead of
    /// replacing the existing namespace outright -- which a plain
    /// `create_namespace` can't do, since the name is already taken in the
    /// existing namespace's own mapping (or reachable through its own `uses`),
    /// and declaring *this* namespace under that same name would just fail the
    /// same way.
    pub fn create_detached_namespace(
        &self,
        name: impl Into<AnyStr>,
        description: impl Into<AnyStr>,
        long_help: Option<AnyStr>,
        loader: Box<dyn Send + Fn(&mut ScopeLoader) -> CrushResult<()>>,
    ) -> Scope {
        let name: AnyStr = name.into();
        Scope {
            data: Arc::from(Mutex::new(ScopeData::lazy_namespace(
                None,
                Some(self.clone()),
                Some(name),
                description.into(),
                long_help.unwrap_or(AnyStr::Borrowed("")),
                Loader::Closure(loader),
            ))),
            load_cv: Arc::new(Condvar::new()),
        }
    }

    pub fn get_calling_scope(&self) -> CrushResult<Scope> {
        let data = self.lock()?;
        if let Some(scope) = &data.calling_scope {
            Ok(scope.clone())
        } else {
            error("Scope not found")
        }
    }

    pub fn stack_trace(&self) -> CrushResult<String> {
        let data = self.lock()?;
        match &data.scope_type {
            ScopeType::Command { source, name } => {
                let s = source.trace(name);
                let next = data.calling_scope.clone().unwrap();
                drop(data);
                let remainder = next.stack_trace()?;
                Ok(format!("{}\n{}", s, remainder))
            }
            ScopeType::Block | ScopeType::Loop | ScopeType::Conditional => {
                let next = data.calling_scope.clone().unwrap();
                drop(data);
                next.stack_trace()
            }
            ScopeType::Namespace => Ok("".to_string()),
        }
    }

    pub fn do_continue(&self) -> CrushResult<()> {
        let data = self.lock()?;
        if data.is_readonly {
            invalid_jump("`continue` command outside of loop")
        } else if matches!(data.scope_type, ScopeType::Loop) {
            Ok(())
        } else {
            let caller = data.calling_scope.clone();
            drop(data);
            match caller {
                None => invalid_jump("`continue command outside of loop"),
                Some(p) => {
                    p.do_continue()?;
                    self.lock().unwrap().is_stopped = true;
                    Ok(())
                }
            }
        }
    }

    pub fn do_break(&self) -> CrushResult<()> {
        let mut data = self.lock()?;
        if data.is_readonly {
            invalid_jump("`break` command outside of loop")
        } else if matches!(data.scope_type, ScopeType::Loop) {
            data.is_stopped = true;
            Ok(())
        } else {
            let caller = data.calling_scope.clone();
            drop(data);
            match caller {
                None => invalid_jump("`break` command outside of loop"),
                Some(p) => {
                    p.do_break()?;
                    self.lock().unwrap().is_stopped = true;
                    Ok(())
                }
            }
        }
    }

    pub fn do_return(&self, value: Option<Value>) -> CrushResult<()> {
        let mut data = self.lock()?;
        if data.is_readonly {
            invalid_jump("`return` command outside of command definition")
        } else if matches!(data.scope_type, ScopeType::Command { .. }) {
            data.is_stopped = true;
            data.return_value = value;
            Ok(())
        } else {
            let caller = data.calling_scope.clone();
            drop(data);
            match caller {
                None => invalid_jump("`return` command outside of function"),
                Some(p) => {
                    p.do_return(value)?;
                    self.lock().unwrap().is_stopped = true;
                    Ok(())
                }
            }
        }
    }

    pub fn do_exit(&self) -> CrushResult<()> {
        self.do_exit_visiting(&mut VisitedScopes::new())
    }

    /// `do_exit`'s walk over `calling_scope` and `parent_scope`. A scope is commonly
    /// reachable along more than one of those links (an `if` block's parent and
    /// calling scope are the same call scope), so without `visited` the walk would
    /// cost one visit per *path* -- exponential in depth -- instead of one per scope.
    fn do_exit_visiting(&self, visited: &mut VisitedScopes) -> CrushResult<()> {
        if !visited.insert(self.id()) {
            return Ok(());
        }
        let mut data = self.lock()?;
        if !data.is_readonly {
            data.is_stopped = true;
            let caller = data.calling_scope.clone();
            let parent = data.parent_scope.clone();
            drop(data);
            caller.map(|p| p.do_exit_visiting(visited));
            parent.map(|p| p.do_exit_visiting(visited));
        }
        Ok(())
    }

    pub fn is_stopped(&self) -> bool {
        self.lock().unwrap().is_stopped
    }

    pub fn take_return_value(&self) -> Option<Value> {
        self.lock().unwrap().return_value.take()
    }

    /// Fully materializes the namespace (every member, not just one) -- used by
    /// everything except `get`, which has its own `lock_for_lookup` fast path.
    fn lock(&self) -> CrushResult<MutexGuard<'_, ScopeData>> {
        self.lock_for(None)
    }

    /// `get`'s own entry point: for a `Loader::Table` namespace not yet fully loaded,
    /// materializes *only* `name`, if the table has it, leaving every other member
    /// unconstructed. Every other loader shape (`Loader::Closure`, or a `Loader::Table`
    /// that's already fully loaded) behaves exactly like plain `lock`.
    fn lock_for_lookup(&self, name: &str) -> CrushResult<MutexGuard<'_, ScopeData>> {
        self.lock_for(Some(name))
    }

    fn lock_for(&self, want: Option<&str>) -> CrushResult<MutexGuard<'_, ScopeData>> {
        let this_thread = std::thread::current().id();
        let mut data = self.data.lock();

        // Wait out (if some *other* thread is loading this scope) or short-circuit
        // (if *this* thread is already loading it, further up its own call stack)
        // before ever touching the loader. See `ScopeData::loading_thread`'s doc
        // comment for the full reasoning.
        loop {
            if data.is_loaded {
                return Ok(data);
            }
            match data.loading_thread {
                None => break,
                Some(tid) if tid == this_thread => {
                    // Re-entrant: this exact scope is already being loaded, further
                    // down this same thread's call stack (e.g. a module file being
                    // compiled/validated as part of this namespace's own load
                    // refers to a sibling name in the same namespace, and that
                    // lookup resolves back through here). Recursing into the
                    // loader again would run it a second time, concurrently with
                    // itself, on one thread; blocking would deadlock, since the
                    // only thread that could ever clear `loading_thread` back to
                    // `None` is this very one, lower in the stack. From this call's
                    // point of view the scope genuinely isn't populated yet, so
                    // just report that -- the same as if this lookup had simply
                    // arrived before the load started.
                    return Ok(data);
                }
                Some(_) => {
                    // A *different* thread is loading this scope right now. Block
                    // until it finishes -- `wait` releases `data` while parked (so
                    // the loading thread can make progress) and re-locks it before
                    // returning -- then loop back and re-check `is_loaded` against
                    // the fresh state (the load may have failed, leaving this scope
                    // for whoever gets here next -- possibly this thread -- to
                    // retry).
                    self.load_cv.wait(&mut data);
                    continue;
                }
            }
        }

        // Copy the loader's own `&'static` payload out (both variants are Copy: a
        // phf::Map reference, or -- for the closure case, taken via `data.loader.take()`
        // right below -- an owned `Loader`) so the match doesn't hold a borrow of
        // `data.loader` across the `data.mapping` mutations that follow.
        let table = match data.loader.as_ref().ok_or("Missing module loader")? {
            Loader::Table(t) => Some(*t),
            Loader::Closure(_) => None,
        };

        match table {
            None => {
                // Closure loader. Mark this scope as being loaded by this thread,
                // then DROP the lock before running the loader: it runs arbitrary
                // user-supplied code (compiling/validating a module file), and
                // nothing about that is safe to run while holding this scope's own
                // lock -- any lookup it performs that resolves back through this
                // same scope, on this same thread, must come back through the
                // reentrant branch above instead of deadlocking against this very
                // lock. A genuinely different thread calling `lock_for` while
                // `loading_thread` is set instead blocks on `load_cv` above,
                // functionally the same as if this lock were still held.
                data.loading_thread = Some(this_thread);
                let parent = data.calling_scope.as_ref().unwrap().clone();
                // Take the loader out (rather than just borrowing it) so it isn't
                // reachable through `data`, which we're about to drop, while it
                // runs. Put back below -- always, success or failure -- so a
                // failed load can still be retried and `reload()` keeps working,
                // exactly like before this change.
                let taken_loader = data.loader.take();
                drop(data);

                // Always restores the loader and clears `loading_thread` (waking
                // any waiters), on *every* exit path -- the early return from
                // `f(&mut tmp)?` below on error, or even a panic inside it.
                struct RestoreGuard<'s> {
                    scope: &'s Scope,
                    loader: Option<Loader>,
                }
                impl<'s> Drop for RestoreGuard<'s> {
                    fn drop(&mut self) {
                        let mut data = self.scope.data.lock();
                        data.loader = self.loader.take();
                        data.loading_thread = None;
                        // Notified while still holding the lock: `Condvar::wait`
                        // re-locks before returning, so a waiter is guaranteed to
                        // observe this exact, fully-settled state -- never
                        // `loading_thread == None` paired with a stale `is_loaded
                        // == false`, since a successful load's results are
                        // committed (see below) before this guard ever runs.
                        self.scope.load_cv.notify_all();
                    }
                }
                let guard = RestoreGuard {
                    scope: self,
                    loader: taken_loader,
                };

                let mut tmp = ScopeLoader {
                    mapping: OrderedMap::new(),
                    parent,
                    scope: self.clone(),
                };
                // The loader is kept rather than consumed (restored by `RestoreGuard`
                // above), and the scope is only marked as loaded once the loader
                // succeeds. A loader that fails (e.g. because it talks to an external
                // service that is temporarily unavailable) is retried the next time the
                // scope is used, instead of leaving behind a permanently empty scope.
                let Some(Loader::Closure(f)) = guard.loader.as_ref() else {
                    unreachable!()
                };
                f(&mut tmp)?;

                // Success: commit the results while we still exclusively "own" this
                // load (`loading_thread` is still `this_thread`, so no one else can
                // be mid-load of this same scope), *then* drop `guard` -- so any
                // thread waking from `load_cv.wait` always finds `is_loaded ==
                // true` already, never a stale `false`.
                data = self.data.lock();
                // No entry in `declared_types` can be stale for these: see
                // `ScopeLoader::declare`.
                tmp.copy_into(&mut data.mapping);
                data.is_loaded = true;
                data.is_readonly = true;
                drop(data);
                drop(guard);
                data = self.data.lock();
            }
            Some(table) => {
                // `table.len()` is the namespace's exact eventual membership, known
                // statically -- reserve for all of it on the very first entry inserted
                // (whether this call only materializes one name or every one of them),
                // rather than growing `data.mapping` from empty via doubling as entries
                // trickle in one lookup at a time. `capacity() == 0` is precisely "never
                // sized yet": nothing can have been inserted at zero capacity, so
                // replacing it here never loses an already-materialized entry.
                if data.mapping.capacity() == 0 {
                    data.mapping = OrderedMap::with_capacity(table.len());
                }
                match want {
                    Some(name) => {
                        if !data.mapping.contains_key(name) {
                            if let Some((entry_name, entry)) = table.get_entry(name) {
                                let value = entry.materialize(*entry_name, self)?;
                                // No entry in `declared_types` can be stale for it: see
                                // `ScopeLoader::declare`.
                                data.mapping.insert(AnyStr::Borrowed(*entry_name), value);
                            }
                        }
                        // Not necessarily fully loaded -- leave is_loaded false so a later
                        // lookup for some other name still gets its own chance here, rather
                        // than silently missing because this scope looks "done".
                    }
                    None => {
                        for (entry_name, entry) in table.entries() {
                            if !data.mapping.contains_key(*entry_name) {
                                let value = entry.materialize(*entry_name, self)?;
                                data.mapping.insert(AnyStr::Borrowed(*entry_name), value);
                            }
                        }
                        data.is_loaded = true;
                        data.is_readonly = true;
                    }
                }
            }
        }

        Ok(data)
    }

    /// Discard the contents of a lazily loaded namespace, so that the loader runs again the next
    /// time the namespace is used. Useful for namespaces that mirror external state which may
    /// change over time.
    pub fn reload(&self) -> CrushResult<()> {
        let mut data = self.data.lock();
        if data.loader.is_none() {
            return error("Only lazily loaded namespaces can be reloaded");
        }
        data.mapping.clear();
        data.declared_types.clear();
        data.is_loaded = false;
        Ok(())
    }

    /// Empty this scope
    pub fn clear(&self) -> CrushResult<()> {
        let mut data = self.lock()?;
        data.mapping.clear();
        data.declared_types.clear();
        data.uses.clear();
        Ok(())
    }

    pub fn full_path(&self) -> CrushResult<Vec<String>> {
        let data = self.data.lock();
        let Some(name) = data.name.clone() else {
            return error("Tried to get full path of anonymous scope");
        };
        let name = name.to_string();
        match data.calling_scope.clone() {
            None => Ok(vec![name]),
            Some(parent) => {
                drop(data);
                let mut full_path = parent.full_path()?;
                full_path.push(name);
                Ok(full_path)
            }
        }
    }

    /**
    Returns the root mixin, whose members every class includes first.
     */
    pub fn root_object(&self) -> Struct {
        static PATH: [AnyStr; 3] = [
            AnyStr::Borrowed("global"),
            AnyStr::Borrowed("types"),
            AnyStr::Borrowed("root"),
        ];
        match self.get_absolute_path(AnySequence::Borrowed(&PATH)) {
            Ok(Value::Struct(s)) => s,
            _ => panic!("Root missing!"),
        }
    }

    pub fn global_static_cmd(&self, full_path: impl Into<AnySequence<AnyStr>>) -> CrushResult<Command> {
        match self.get_absolute_path(full_path) {
            Ok(Value::Command(cmd)) => Ok(cmd),
            Err(e) => Err(e),
            _ => error("Expected a command"),
        }
    }

    /**
    Resolve the given path from the root of the namespace
     */
    pub fn get_absolute_path(&self, absolute_path: impl Into<AnySequence<AnyStr>>) -> CrushResult<Value> {
        let absolute_path = absolute_path.into();
        let data = self.lock()?;
        match data.calling_scope.clone() {
            Some(parent) => {
                drop(data);
                parent.get_absolute_path(absolute_path)
            }
            None => {
                drop(data);
                self.get_recursive(&absolute_path[..])
            }
        }
    }

    fn get_recursive(&self, path: &[AnyStr]) -> CrushResult<Value> {
        if path.is_empty() {
            error("Invalid path")
        } else {
            let data = self.lock()?;
            if data.name.is_none() {
                error("Anonymous scope!")
            } else {
                let name = data.name.clone().unwrap();
                if name != path[0] {
                    error(format!(
                        "Invalid scope during lookup, expected scope named {}, found one named {}",
                        path[0], name).as_str())
                } else {
                    match path.len() {
                            1 => Ok(Value::Scope(self.clone())),
                            2 => match lookup(&path[1], &data) {
                                Some(v) => Ok(v),
                                _ => error(
                                    format!(
                                        "Could not find command {} in scope {}",
                                        path[1], path[0]
                                    )
                                    .as_str(),
                                ),
                            },

                            _ => {
                                match lookup(&path[1], &data) {
                                    Some(Value::Scope(s)) => {
                                        drop(data);
                                        s.get_recursive(&path[1..])
                                    }
                                    Some(v) => {
                                        drop(data);
                                        v.get_recursive(&path[1..])
                                    }
                                    _ => {
                                        error(format!(
                                            "Could not find subscope {} in scope {} {}. Candidates are {}",
                                            path.iter()
                                                .map(|k| k.to_string())
                                                .collect::<Vec<_>>()
                                                .join("."),
                                            //path[1],
                                            name.clone(),
                                            self.id(),
                                            data.mapping
                                                .iter()
                                                .map(|(k, _)| k.to_string())
                                                .collect::<Vec<_>>()
                                                .join(", "),
                                        ))
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

    pub fn declare(&self, name: impl Into<AnyStr>, value: Value) -> CrushResult<()> {
        let name = name.into();
        if name.starts_with("__") {
            return command_error(format!(
                "Illegal operation: Can't declare variables beginning with double underscores. ({})",
                name
            ));
        }
        if RESERVED_DECLARATION_NAMES.contains(&name.as_ref()) {
            return command_error(format!(
                "Illegal operation: `{}` is a reserved word and can't be used as a variable name.",
                name
            ));
        }
        let mut data = self.lock()?;
        if data.is_readonly {
            return error("Scope is read only");
        }
        if data.mapping.contains_key(name.as_ref()) {
            return error(
                format!("Tried to declare variable {}, but it already exists", name).as_str(),
            );
        }
        data.mapping.insert(name, value);
        Ok(())
    }

    /// Redeclare a variable.
    pub fn redeclare(&self, name: impl Into<AnyStr>, value: Value) -> CrushResult<()> {
        let name = name.into();
        if name.starts_with("$") {
            return command_error(format!("Illegal name, starts with sigil. ({})", name));
        }
        if name.starts_with("__") {
            return command_error(format!(
                "Illegal operation: Can't redeclare variables beginning with double underscores. ({})",
                name
            ));
        }
        self.redeclare_reserved(name, value)
    }

    /// Redeclare a variable while ignoring naming restictions, i.e. even names beginning with "__" are
    /// allowed.
    pub fn redeclare_reserved(&self, name: impl Into<AnyStr>, value: Value) -> CrushResult<()> {
        let mut data = self.lock()?;
        if data.is_readonly {
            return error("Scope is read only");
        }
        let name = name.into();
        if !data.declared_types.is_empty() {
            data.declared_types.remove(name.as_ref());
        }
        data.mapping.insert(name, value);
        Ok(())
    }

    /// Redeclare a variable with the declared type `declared_type` (a closure parameter
    /// bound to an argument of its annotated type). The caller checks that `value` fits:
    /// a parameter's argument and its default are both checked (`bind_arguments`).
    pub fn redeclare_typed(
        &self,
        name: impl Into<AnyStr>,
        value: Value,
        declared_type: ValueType,
    ) -> CrushResult<()> {
        let name = name.into();
        if name.starts_with("$") {
            return command_error(format!("Illegal name, starts with sigil. ({})", name));
        }
        if name.starts_with("__") {
            return command_error(format!(
                "Illegal operation: Can't redeclare variables beginning with double underscores. ({})",
                name
            ));
        }
        let mut data = self.lock()?;
        if data.is_readonly {
            return error("Scope is read only");
        }
        data.mapping.insert(name.clone(), value);
        data.declared_types.insert(name, declared_type);
        Ok(())
    }

    /// The declared type of the variable `name` in this scope itself (not a parent's),
    /// if it has one that may differ from its value's type: see `ScopeData::declared_types`.
    pub fn declared_type_here(&self, name: &str) -> CrushResult<Option<ValueType>> {
        Ok(self.lock()?.declared_types.get(name).cloned())
    }

    /// Set a new value for an existing variable
    pub fn set(&self, name: impl Into<AnyStr>, value: Value) -> CrushResult<()> {
        let name = name.into();
        if name.starts_with("__") {
            return command_error(format!(
                "Illegal operation: Can't set variables beginning with double underscores. ({})",
                name
            ));
        }
        let mut data = self.lock()?;
        if !data.mapping.contains_key(name.as_ref()) {
            match data.parent_scope.clone() {
                Some(p) => {
                    drop(data);
                    p.set(name, value)
                }
                None => error(format!("Unknown variable {}", name).as_str()),
            }
        } else if data.is_readonly {
            error(format!(
                "Tried to modify {}, a member of a read-only scope",
                name
            ))
        } else {
            let fits = match data.declared_types.get(name.as_ref()) {
                Some(declared) => replacement_is_compatible(declared, &value),
                None => {
                    // Declared with the type of the value it still holds. Once the
                    // value changes, its type may no longer be the declared one, so
                    // that is recorded now.
                    let declared = data.mapping[name.as_ref()].value_type();
                    let fits = replacement_is_compatible(&declared, &value);
                    if fits {
                        data.declared_types.insert(name.clone(), declared);
                    }
                    fits
                }
            };
            if !fits {
                return error(format!(
                    "Type mismatch when reassigning variable {}. Use `$var.unset \"{}\"` to remove the old variable if you want to reassign it.",
                    name,
                    name).as_str());
            }
            data.mapping.insert(name, value);
            Ok(())
        }
    }

    /// Remove a variable.
    pub fn remove_str(&self, path: &str) -> CrushResult<Option<Value>> {
        let n = &path
            .split(':')
            .map(|s| s.to_string())
            .collect::<Vec<String>>()[..];
        self.remove(n)
    }

    pub fn remove(&self, path: &[String]) -> CrushResult<Option<Value>> {
        if path.is_empty() {
            return Ok(None);
        }
        if path.len() == 1 {
            self.remove_here(path[0].as_ref())
        } else {
            match self.get(path[0].as_ref())? {
                None => Ok(None),
                Some(Value::Scope(env)) => env.remove(&path[1..path.len()]),
                _ => Ok(None),
            }
        }
    }

    fn remove_here(&self, key: &str) -> CrushResult<Option<Value>> {
        if key.starts_with("__") {
            return command_error(format!(
                "Illegal operation: Can't remove variables beginning with double underscores. ({})",
                key
            ));
        }
        let mut data = self.lock()?;
        if !data.mapping.contains_key(key) {
            match data.parent_scope.clone() {
                Some(p) => {
                    drop(data);
                    p.remove_here(key)
                }
                None => Ok(None),
            }
        } else {
            if data.is_readonly {
                return Ok(None);
            }
            data.declared_types.remove(key);
            Ok(data.mapping.remove(key))
        }
    }

    pub fn get(&self, name: &str) -> CrushResult<Option<Value>> {
        self.get_visiting(name, &mut VisitedScopes::new())
    }

    /// `get`'s walk: own mapping, then each `uses` scope, then `parent_scope`,
    /// recursively, stopping at the first match. A scope already in `visited` was
    /// either fully searched earlier in this same walk and missed (any hit would have
    /// ended the walk), or is still being searched further up the stack (a cycle) --
    /// either way searching it again can't produce a match, so it's skipped. That
    /// keeps the walk to one visit per distinct scope instead of one per path, which
    /// is exponential in depth when scopes reach each other through both `uses` and
    /// `parent_scope`, without changing which match is found first.
    fn get_visiting(&self, name: &str, visited: &mut VisitedScopes) -> CrushResult<Option<Value>> {
        if !visited.insert(self.id()) {
            return Ok(None);
        }
        let data = self.lock_for_lookup(name)?;
        match lookup(name, &data) {
            Some(v) => Ok(Some(v)),
            None => {
                let uses = uses_snapshot(&data.uses);
                drop(data);
                for used in &uses {
                    if let Some(res) = used.get_visiting(name, visited)? {
                        return Ok(Some(res));
                    }
                }

                // name wasn't in this scope's own table/mapping and no `use`d scope had
                // it either -- re-locking here (rather than reusing the dropped `data`)
                // only ever needs parent_scope, which is fixed at construction, so this
                // never needs to force a full load on a Loader::Table scope that only
                // had `name` checked so far.
                let data = self.lock_for_lookup(name)?;

                match data.parent_scope.clone() {
                    Some(p) => {
                        drop(data);
                        p.get_visiting(name, visited)
                    }
                    None => Ok(None),
                }
            }
        }
    }

    pub fn get_local(&self, name: &str) -> CrushResult<Option<Value>> {
        let data = self.lock_for_lookup(name)?;
        match lookup(name, &data) {
            Some(v) => Ok(Some(v)),
            None => Ok(None),
        }
    }

    /// Resolves `name` the same way `get` does for its first two steps -- this
    /// scope's own mapping, then each scope reached through `uses` (recursively)
    /// -- but never falls through to `parent_scope` the way `get` finally does.
    ///
    /// Used by `crate::modules::declare` to decide whether a module-discovered
    /// name is already reachable from a scope it's about to declare into, even
    /// when it isn't in that scope's own `mapping` directly: e.g. the root scope
    /// doesn't declare `files` itself, but `root.r#use(fs)` makes `fs.files`
    /// (and therefore bare `files`) reachable from `root` anyway, via `uses` --
    /// something `Scope::declare`'s own "already in my own mapping" check can't
    /// see on its own, and the root cause of a module's own `files` command
    /// wrongly shadowing the real `$fs.files` builtin.
    pub fn get_locally_visible(&self, name: &str) -> CrushResult<Option<Value>> {
        let data = self.lock_for_lookup(name)?;
        if let Some(v) = lookup(name, &data) {
            return Ok(Some(v));
        }
        let uses = uses_snapshot(&data.uses);
        drop(data);
        let mut visited = VisitedScopes::new();
        visited.insert(self.id());
        for used in &uses {
            if let Some(v) = used.get_visiting(name, &mut visited)? {
                return Ok(Some(v));
            }
        }
        Ok(None)
    }

    /// A member of this namespace: one in its own mapping, or in a `use`d scope that is
    /// part of this same namespace, i.e. one with the same full path. That's how
    /// `crate::modules::merge_into_existing_namespace` attaches module entries merged
    /// into an existing namespace (native commands under `modules/host/`, say), so they
    /// count as members. A `use`d namespace with a path of its own, like the root's
    /// `use fs`, is an import rather than part of this namespace, so unlike
    /// `get_locally_visible` this doesn't look inside it. Backs `$scope[name]`.
    pub fn get_member(&self, name: &str) -> CrushResult<Option<Value>> {
        let data = self.lock_for_lookup(name)?;
        if let Some(v) = lookup(name, &data) {
            return Ok(Some(v));
        }
        let uses = uses_snapshot(&data.uses);
        drop(data);
        let Ok(my_path) = self.full_path() else {
            return Ok(None);
        };
        for used in &uses {
            if used.full_path().ok().as_ref() == Some(&my_path) {
                if let Some(v) = used.get_member(name)? {
                    return Ok(Some(v));
                }
            }
        }
        Ok(None)
    }

    /// Like `get`, but also reports whether the scope frame that actually answered the
    /// lookup is read-only. Used by the static validator's early-binding rewrite
    /// (`crate::lang::validate::rewrite::bake_reference`) to decide
    /// whether a name can be baked in permanently at validation time: only safe when
    /// `name` resolved in a read-only frame -- a builtin namespace, a locked module --
    /// never when it resolved in an ordinary writable frame (an interactive session's
    /// own variables, a closure's locals, ...), since those can be legitimately
    /// reassigned later.
    ///
    /// Must walk the exact same resolution order as `get` (own mapping, then `uses`,
    /// then `parent_scope`, recursively) -- the two have to agree on *which* value
    /// resolves, differing only in also tagging it with the origin frame's
    /// read-only-ness.
    pub(crate) fn get_with_read_only_origin(
        &self,
        name: &str,
    ) -> CrushResult<Option<(Value, bool)>> {
        self.get_with_read_only_origin_visiting(name, &mut VisitedScopes::new())
    }

    /// See `get_visiting`: the same visit-each-scope-once walk, so the two keep
    /// agreeing on which value resolves.
    fn get_with_read_only_origin_visiting(
        &self,
        name: &str,
        visited: &mut VisitedScopes,
    ) -> CrushResult<Option<(Value, bool)>> {
        if !visited.insert(self.id()) {
            return Ok(None);
        }
        let data = self.lock_for_lookup(name)?;
        match lookup(name, &data) {
            Some(v) => {
                // `data.is_readonly` here would only reflect `lock_for_lookup`'s
                // partial load, which never flips `is_readonly` to `true` for a
                // `Loader::Table` namespace until something forces a *full* load (see
                // `lock_for`'s `Some(table)` arm: only its `want = None` branch sets
                // it) -- so reading it straight off this guard would wrongly report
                // "writable" for a builtin/locked namespace whose members just haven't
                // all been touched yet, which is the common case for a validator
                // running near parse time. Drop this partial lock and go through
                // `is_read_only()` instead, which forces a full load before answering
                // -- the same two-step pattern `resolve_through_namespace` already
                // relies on (a `get`, then separately `is_read_only()`) -- so the
                // reported flag never depends on whether some unrelated earlier call
                // happened to already fully load this scope first.
                drop(data);
                Ok(Some((v, self.is_read_only()?)))
            }
            None => {
                let uses = uses_snapshot(&data.uses);
                drop(data);
                for used in &uses {
                    if let Some(res) = used.get_with_read_only_origin_visiting(name, visited)? {
                        return Ok(Some(res));
                    }
                }

                // Same rationale as `get`: re-locking here only ever needs
                // `parent_scope`, which is fixed at construction, so this never forces
                // a full load on a `Loader::Table` scope that only had `name` checked
                // so far.
                let data = self.lock_for_lookup(name)?;

                match data.parent_scope.clone() {
                    Some(p) => {
                        drop(data);
                        p.get_with_read_only_origin_visiting(name, visited)
                    }
                    None => Ok(None),
                }
            }
        }
    }

    pub fn r#use(&self, other: &Scope) {
        let mut inner = self.lock().unwrap();
        if inner
            .uses
            .iter()
            .position(|s| s.id() == other.id())
            .is_none()
        {
            inner.uses.push(other.clone());
        }
    }

    pub fn unuse(&self, other: &Scope) {
        let mut inner = self.lock().unwrap();
        inner
            .uses
            .iter()
            .position(|s| s.id() == other.id())
            .map(|i| inner.uses.remove(i));
        drop(inner);
        self.parent().map(|parent| parent.unuse(other));
    }

    /// Every variable in scope, with its declared type (see `ScopeData::declared_types`).
    pub fn dump(&self) -> CrushResult<OrderedMap<AnyStr, ValueType>> {
        self.collect_types(true)
    }

    /// `collect_internal`, each value replaced by its variable's declared type.
    fn collect_types(&self, recurse_parent: bool) -> CrushResult<OrderedMap<AnyStr, ValueType>> {
        let mut res = OrderedMap::new();
        let mut declared = HashMap::new();
        self.collect_internal(&mut res, recurse_parent, Some(&mut declared))?;
        Ok(res
            .drain()
            .map(|(k, v)| {
                let t = declared.remove(&k).unwrap_or_else(|| v.value_type());
                (k, t)
            })
            .collect())
    }

    /// Every member reachable from this scope without walking `parent_scope` --
    /// this scope's own `mapping`, plus (recursively) everything reachable
    /// through a `use`d scope. The latter is *not* gated behind `recurse`
    /// (unlike `parent_scope`): a member merged into a namespace via
    /// `crate::modules::merge_into_existing_namespace` is exactly as "local" to
    /// it as one it declared directly (see `get_locally_visible`'s own doc
    /// comment for the same distinction) -- so this must include it too, the
    /// same way `dump`/completion's own `Value::fields()` (which already
    /// recurses into `uses` on its own path to `dump`) already did, or a merged
    /// member goes missing from `$scope.local`/`ScopeReader` (`$scope | ...`)/
    /// `help $scope` alone, inconsistently with everything else that lists a
    /// namespace's members.
    pub fn dump_local(&self) -> CrushResult<OrderedMap<AnyStr, ValueType>> {
        self.collect_types(false)
    }

    /// Like `dump_local`, but keeps each member's actual `Value` rather than
    /// collapsing it to its `ValueType` -- needed by `Help::long_help`, which
    /// calls `short_help()` on every member's value, not just its type. Used by
    /// nothing else, so it stays private.
    fn local_value_pairs(&self) -> CrushResult<Vec<(AnyStr, Value)>> {
        let mut map = OrderedMap::new();
        self.collect_internal(&mut map, false, None)?;
        Ok(map.drain().collect())
    }

    /// Shared implementation behind `dump`/`dump_local`/`local_value_pairs`:
    /// collects every (name, Value) pair reachable from this scope, in `Scope::
    /// get`'s own precedence order (own `mapping` wins over `uses`, which wins
    /// over `parent_scope`) -- `recurse_parent` gates only the `parent_scope`
    /// step, never the `uses` step; see `dump_local`'s own doc comment for why.
    /// `declared`, if given, gets the declared type of each collected variable that has
    /// one (see `ScopeData::declared_types`), from the same scope its value came from.
    fn collect_internal(
        &self,
        map: &mut OrderedMap<AnyStr, Value>,
        recurse_parent: bool,
        mut declared: Option<&mut HashMap<AnyStr, ValueType>>,
    ) -> CrushResult<()> {
        if recurse_parent {
            let p = self.lock()?.parent_scope.clone();
            if let Some(p) = p {
                p.collect_internal(map, true, declared.as_deref_mut())?;
            }
        }

        let u = self.lock()?.uses.clone();
        for u in u.iter().rev() {
            u.collect_internal(map, true, declared.as_deref_mut())?;
        }

        let data = self.lock()?;
        for (k, v) in data.mapping.iter() {
            map.insert(k.clone(), v.clone());
            if let Some(declared) = declared.as_deref_mut() {
                match data.declared_types.get(k) {
                    Some(t) => declared.insert(k.clone(), t.clone()),
                    None => declared.remove(k),
                };
            }
        }
        Ok(())
    }

    pub fn read_only(&self) {
        self.lock().unwrap().is_readonly = true;
    }

    /// Whether this scope is write protected. Forces a lazily-loaded namespace to finish
    /// loading first (a not-yet-loaded one only becomes read-only once its loader has
    /// run -- see `lock_for`), so this fails, rather than panics, when that loader does:
    /// a module whose file doesn't load (e.g. one the static validation pass rejects)
    /// must surface as an ordinary error to whoever touched it, not crash the process.
    pub fn is_read_only(&self) -> CrushResult<bool> {
        Ok(self.lock()?.is_readonly)
    }

    /// This scope's own name, if it has one -- read directly off the raw mutex
    /// (never forcing a lazily-loaded namespace to actually load, unlike
    /// `self.lock()`/`lock_for`): `name` is fixed at construction time (see
    /// `ScopeData::lazy_namespace`) and never mutated afterward, so there's
    /// nothing a load could tell this that isn't already known, and nothing
    /// here that a failing loader should be able to turn into a panic (e.g.
    /// `crate::modules::merge_into_existing_namespace`'s own warning path,
    /// reporting *why* a namespace that itself can't load couldn't be merged
    /// into -- calling what used to be `self.lock().unwrap()` here would
    /// re-run that exact same failing loader and panic right back).
    pub fn name(&self) -> Option<AnyStr> {
        self.data.lock().name.clone()
    }

    /// This scope's own `uses` list, read directly off the raw mutex -- like
    /// `name()`, never forcing a lazily-loaded namespace to actually load:
    /// `uses` is only ever populated by `r#use`/`unuse` explicitly adding to
    /// it, never as a side effect of the loader running (a `ScopeLoader` has
    /// no way to reach it at all -- see `register_children`'s own `loader:
    /// &mut ScopeLoader`), so there's nothing a load could tell this that a
    /// load-independent read doesn't already see, and (same reasoning as
    /// `name()`) nothing here that a failing loader should be able to turn
    /// into a panic -- e.g. simply confirming that a namespace whose own
    /// load failed was left with no new `use` attached to it at all.
    pub fn get_use(&self) -> Vec<Scope> {
        self.data.lock().uses.clone()
    }

    pub fn export(&self) -> CrushResult<ScopeData> {
        Ok(self.lock()?.clone())
    }

    pub fn set_parent(&self, parent: Option<Scope>) {
        self.lock().unwrap().parent_scope = parent;
    }

    pub fn parent(&self) -> Option<Scope> {
        self.lock().unwrap().parent_scope.clone()
    }

    pub fn set_calling(&self, calling: Option<Scope>) {
        self.lock().unwrap().calling_scope = calling;
    }

    pub fn set_return_value(&self, value: Value) {
        self.lock().unwrap().return_value = Some(value);
    }
}

impl Display for Scope {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut map = OrderedMap::new();
        // A lazily-loaded namespace whose loader fails (e.g. a module file that doesn't
        // load) can't list its members. `fmt::Error` would make every `to_string()` of
        // it panic, so say what happened instead.
        if let Err(e) = self.collect_internal(&mut map, false, None) {
            return write!(f, "<failed to load: {}>", e.message());
        }

        let mut first = true;
        for (key, _) in map.iter() {
            if first {
                first = false;
            } else {
                f.write_str(", ")?;
            }
            f.write_str(&key)?;
        }
        Ok(())
    }
}

impl Identity for Scope {
    fn id(&self) -> u64 {
        self.data.id()
    }
}

impl Help for Scope {
    fn signature(&self) -> String {
        // A namespace is always referenced as a value (`$global`, `$fs`, ...), never
        // as a bareword, so its own signature needs the same `$` every other dotted
        // value reference in a signature gets.
        self.full_path()
            .map(|p| format!("${}", p.join(".")))
            .unwrap_or_else(|_| "<Anonymous scope>".to_string())
    }

    fn short_help(&self) -> String {
        let data = self.lock().unwrap();
        if !data.description.is_empty() {
            data.description.to_string()
        } else {
            match data.scope_type {
                ScopeType::Namespace => "Anonymous namespace".to_string(),
                _ => STACK_FRAME_DESCRIPTION.to_string(),
            }
        }
    }

    fn long_help(&self) -> Option<String> {
        let mut lines = vec![
            "This scope contains the following elements:".to_string(),
            "".to_string(),
        ];

        {
            let data = self.lock().unwrap();
            if !data.long_help.is_empty() {
                lines.insert(0, "".to_string());
                lines.insert(0, data.long_help.to_string());
            }
        }
        // `local_value_pairs`, not this scope's own `mapping` directly: a
        // member merged in via `Scope::r#use` (see
        // `crate::modules::merge_into_existing_namespace`) is listed here too,
        // consistent with completion/`$scope.all` (`Scope::dump`), which
        // already included it -- see `dump_local`'s own doc comment.
        let mut keys: Vec<_> = self.local_value_pairs().unwrap_or_default();
        keys.sort_by(|x, y| x.0.cmp(&y.0));
        long_help_methods(&mut keys, &mut lines);
        Some(lines.join("\n"))
    }
}

fn long_help_methods(fields: &mut Vec<(AnyStr, Value)>, lines: &mut Vec<String>) {
    for (k, v) in fields.drain(..) {
        lines.push(format!(" * `{}` {}", k, v.short_help()));
    }
}

pub struct ScopeReader {
    idx: usize,
    rows: Vec<(AnyStr, Value)>,
}

impl ScopeReader {
    pub fn new(s: Scope) -> ScopeReader {
        ScopeReader {
            idx: 0,
            // `local_value_pairs`, not `dump_local` + a separate `get_local` per
            // name: a member merged into this namespace via `Scope::r#use` (see
            // `crate::modules::merge_into_existing_namespace`) is listed by
            // `dump_local` (see its own doc comment) but invisible to
            // `get_local`, which never consults `uses` -- that combination used
            // to filter every merged member straight back out here.
            rows: s.local_value_pairs().unwrap_or_default(),
        }
    }
}

impl TableStreamReader for ScopeReader {
    fn read(&mut self) -> Result<Row, CrushError> {
        if self.idx >= self.rows.len() {
            return eof_error();
        }
        self.idx += 1;
        let (k, v) = self
            .rows
            .replace(self.idx - 1, (AnyStr::Borrowed(""), Value::Empty));
        Ok(Row::new(vec![Value::from(k), v]))
    }

    fn read_timeout(&mut self, _timeout: Duration) -> CrushResult<Row> {
        self.read()
    }

    fn types(&self) -> &[ColumnType] {
        static SCOPE_STREAM_TYPE: [ColumnType; 2] = [
            ColumnType::new("name", ValueType::String, "the variable's name."),
            ColumnType::new("value", ValueType::Any, "the variable's value."),
        ];
        &SCOPE_STREAM_TYPE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_help_prepends_scope_long_help_when_present() -> CrushResult<()> {
        let root = Scope::create_root();
        let ns = root.create_namespace(
            "test_scope_with_long_help",
            "short description",
            Some("this is the long help text".into()),
            Box::new(|_| Ok(())),
        )?;
        let help = ns.long_help().expect("expected long help");
        assert!(help.starts_with("this is the long help text"));
        assert!(help.contains("This scope contains the following elements:"));
        Ok(())
    }

    #[test]
    fn long_help_has_no_prefix_when_absent() -> CrushResult<()> {
        let root = Scope::create_root();
        let ns = root.create_namespace(
            "test_scope_without_long_help",
            "short description",
            None,
            Box::new(|_| Ok(())),
        )?;
        let help = ns.long_help().expect("expected long help");
        assert!(help.starts_with("This scope contains the following elements:"));
        Ok(())
    }

    #[test]
    fn failed_lazy_load_is_retried() -> CrushResult<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in_loader = calls.clone();
        let root = Scope::create_root();
        let ns = root.create_namespace(
            "test_scope_failing_loader",
            "short description",
            None,
            Box::new(move |env| {
                if calls_in_loader.fetch_add(1, Ordering::SeqCst) == 0 {
                    return error("first load fails");
                }
                env.declare("x", Value::from(1))
            }),
        )?;
        assert!(ns.get_local("x").is_err());
        assert!(matches!(ns.get_local("x")?, Some(Value::Integer(1))));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[test]
    fn reload_runs_loader_again() -> CrushResult<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in_loader = calls.clone();
        let root = Scope::create_root();
        let ns = root.create_namespace(
            "test_scope_reload",
            "short description",
            None,
            Box::new(move |env| {
                let n = calls_in_loader.fetch_add(1, Ordering::SeqCst);
                env.declare("n", Value::from(n))
            }),
        )?;
        assert!(matches!(ns.get_local("n")?, Some(Value::Integer(0))));
        assert!(matches!(ns.get_local("n")?, Some(Value::Integer(0))));
        ns.reload()?;
        assert!(matches!(ns.get_local("n")?, Some(Value::Integer(1))));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[test]
    fn reload_fails_for_regular_scope() {
        let root = Scope::create_root();
        assert!(root.reload().is_err());
    }

    /// The correctness property the whole `loading_thread`/`load_cv` mechanism in
    /// `lock_for` exists to guarantee: a lookup from a genuinely *different* thread
    /// must correctly BLOCK while this scope is loading, then see the real,
    /// fully-loaded result -- never race ahead to a wrong "not found" answer, and
    /// never hang either.
    ///
    /// Uses a real `std::thread::spawn` for both the loading thread and the
    /// observing thread, plus a `Barrier` to force the race deterministically: the
    /// loader itself only reaches the barrier *after* `lock_for` has already
    /// recorded it as the loading thread (see `lock_for`'s own closure branch), and
    /// the observing thread only starts its own lookup *after* that same barrier
    /// releases -- so the observing thread's lookup can never win a race to become
    /// the loader itself, only ever either see the scope already loaded or
    /// correctly block waiting for it.
    #[test]
    fn a_different_thread_blocks_until_the_load_finishes_then_sees_the_loaded_result() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicBool, Ordering};

        let root = Scope::create_root();
        let barrier = Arc::new(Barrier::new(2));
        let loader_entered = Arc::new(AtomicBool::new(false));

        let barrier_in_loader = barrier.clone();
        let loader_entered_in_loader = loader_entered.clone();
        let ns = root
            .create_namespace(
                "test_cross_thread_block",
                "short description",
                None,
                Box::new(move |env| {
                    loader_entered_in_loader.store(true, Ordering::SeqCst);
                    // Only reached once this thread is already recorded as the
                    // loader (`lock_for` sets `loading_thread` and drops its lock
                    // *before* ever calling into this closure) -- so releasing the
                    // observer thread's own `wait()` below never races this one to
                    // become the loader instead.
                    barrier_in_loader.wait();
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    env.declare("x", Value::from(42))
                }),
            )
            .unwrap();

        let ns_for_observer = ns.clone();
        let barrier_for_observer = barrier.clone();
        let (done_tx, done_rx) = crossbeam::channel::bounded(1);
        std::thread::spawn(move || {
            barrier_for_observer.wait();
            // At this point the loading thread is guaranteed to already be
            // recorded as this scope's `loading_thread` (see the barrier
            // reasoning above), and is about to sleep for 200ms before
            // committing `x` -- so this call can only either block (correct) or
            // hang (a regression); it can never legitimately observe "not
            // loaded yet" the way the *same*-thread reentrant case does.
            let result = ns_for_observer.get_local("x");
            let _ = done_tx.send(result);
        });

        // Drives the actual load, on its own dedicated thread (never the test's
        // main thread, which needs to stay free to enforce the bounded wait below).
        let loading_thread = std::thread::spawn(move || ns.get_local("x"));

        match done_rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Ok(Some(Value::Integer(42)))) => {}
            Ok(Ok(other)) => panic!(
                "expected the *other* thread to block until the load finished and then see \
                 the real result, got {:?} instead",
                other.map(|v| v.value_type())
            ),
            Ok(Err(e)) => panic!("other thread's lookup failed: {}", e.message()),
            Err(_) => panic!("other thread's lookup hung instead of correctly blocking and returning"),
        }

        assert!(loader_entered.load(Ordering::SeqCst));
        assert!(matches!(loading_thread.join().unwrap(), Ok(Some(Value::Integer(42)))));
    }

    #[test]
    fn get_member_sees_a_merged_subtree_but_not_an_import() -> CrushResult<()> {
        let root = Scope::create_root();
        let ns = root.create_namespace(
            "test_member_ns",
            "short description",
            None,
            Box::new(|env| env.declare("own", Value::from(1))),
        )?;
        // Built the way `modules::merge_into_existing_namespace` builds one: same
        // calling scope and name as `ns`, so the same full path.
        let merged = root.create_detached_namespace(
            "test_member_ns",
            "short description",
            None,
            Box::new(|env| env.declare("merged", Value::from(2))),
        );
        ns.r#use(&merged);
        // A namespace with a path of its own, `use`d the way the root uses `fs`.
        let imported = root.create_namespace(
            "test_member_imported",
            "short description",
            None,
            Box::new(|env| env.declare("imported", Value::from(3))),
        )?;
        ns.r#use(&imported);

        assert!(matches!(ns.get_member("own")?, Some(Value::Integer(1))));
        assert!(matches!(ns.get_member("merged")?, Some(Value::Integer(2))));
        assert!(ns.get_member("imported")?.is_none());
        // ...while it's still visible, the way `dir` and `$ns.imported` see it.
        assert!(ns.get_locally_visible("imported")?.is_some());
        Ok(())
    }

    #[test]
    fn get_with_read_only_origin_reports_origin_frames_readonly_ness() -> CrushResult<()> {
        let root = Scope::create_root();

        // A namespace scope: read-only once its loader has run (see `lock_for`).
        let ns = root.create_namespace(
            "test_ro_origin_namespace",
            "short description",
            None,
            Box::new(|env| env.declare("ro_val", Value::from(1))),
        )?;
        // Force the loader to run so the namespace actually becomes read-only.
        ns.get_local("ro_val")?;
        assert!(ns.is_read_only()?);

        // An ordinary writable child scope with its own `:=`-declared value.
        let writable = root.create_child(&root, ScopeType::Loop);
        writable.declare("rw_val", Value::from(2))?;
        assert!(!writable.is_read_only()?);

        // A scope reachable only through `uses`, also read-only.
        let used = root.create_namespace(
            "test_ro_origin_used_namespace",
            "short description",
            None,
            Box::new(|env| env.declare("use_val", Value::from(3))),
        )?;
        used.get_local("use_val")?;
        assert!(used.is_read_only()?);
        writable.r#use(&used);

        // A name in the read-only namespace -> Some((value, true)).
        let expected = ns.get("ro_val")?.map(|v| (v, true));
        assert!(ns.get_with_read_only_origin("ro_val")? == expected);

        // A name only in the writable scope -> Some((value, false)).
        let expected = writable.get("rw_val")?.map(|v| (v, false));
        assert!(writable.get_with_read_only_origin("rw_val")? == expected);

        // A name only reachable via `uses` -> the right value, tagged with the
        // read-only-ness of the scope that actually held it (the used namespace, so
        // `true`), not of `writable` itself (which is not read-only).
        let expected = writable.get("use_val")?.map(|v| (v, true));
        assert!(writable.get_with_read_only_origin("use_val")? == expected);

        // An unknown name -> None.
        assert!(writable.get_with_read_only_origin("does_not_exist")?.is_none());
        assert!(writable.get("does_not_exist")?.is_none());

        Ok(())
    }

    /// A `Loader::Table` namespace (`create_lazy_namespace` -- the real mechanism
    /// virtually every builtin module uses, e.g. `var`/`math`/`fs`) only materializes
    /// the single requested entry on a partial lookup and -- unlike the `Loader::Closure`
    /// case above -- does *not* flip `is_readonly` to `true` until something forces a
    /// *full* load (see `lock_for`'s `Some(table)` arm: only its `want = None` branch
    /// sets `is_readonly`). `ScopeData::lazy_namespace` starts `is_readonly: false`.
    /// So the very first lookup of any one member, before anything else has
    /// incidentally fully loaded the namespace, is exactly the case a naive partial-lock
    /// read of `is_readonly` gets wrong.
    static TEST_LAZY_NAMESPACE_TABLE: phf::Map<&'static str, Entry> = phf::phf_map! {
        "lazy_val" => Entry::Value(|| Ok(Value::from(10))),
        "other_lazy_val" => Entry::Value(|| Ok(Value::from(20))),
    };

    #[test]
    fn get_with_read_only_origin_is_true_for_lazy_table_namespace_on_first_lookup() -> CrushResult<()>
    {
        let root = Scope::create_root();
        let lazy_ns = root.create_lazy_namespace(
            "test_ro_origin_lazy_namespace",
            "short description",
            None,
            &TEST_LAZY_NAMESPACE_TABLE,
        )?;

        // Nothing above has touched `lazy_ns` yet, so it is still fully unloaded here
        // -- this lookup must report read-only regardless, not just once some other,
        // unrelated full load has already happened to run first.
        let expected = lazy_ns.get("lazy_val")?.map(|v| (v, true));
        assert!(lazy_ns.get_with_read_only_origin("lazy_val")? == expected);

        Ok(())
    }

    /// `dump_local` used to only ever look at this scope's own `mapping`, never its
    /// `uses` -- unlike `dump` (recurse=true, used by completion/`$scope.all`), which
    /// already walked `uses` on its own path. A member merged into a namespace via
    /// `Scope::r#use` (see `crate::modules::merge_into_existing_namespace`) is exactly
    /// as "local" to it as a directly-declared one (`get_locally_visible`'s own
    /// resolution order), so `dump_local` (and anything built on it -- `$scope.local`,
    /// `ScopeReader`/`$scope | ...`) must include it too.
    #[test]
    fn dump_local_includes_a_member_reachable_only_through_use() -> CrushResult<()> {
        let root = Scope::create_root();
        let own = root.create_namespace("test_dump_local_own", "d", None, Box::new(|env| {
            env.declare("own_member", Value::from(1))
        }))?;
        let used = root.create_namespace("test_dump_local_used", "d", None, Box::new(|env| {
            env.declare("used_member", Value::from(2))
        }))?;
        own.r#use(&used);

        let local = own.dump_local()?;
        assert!(local.contains_key("own_member"));
        assert!(
            local.contains_key("used_member"),
            "expected dump_local to include a member reachable only through `uses`, got {:?}",
            local.iter().map(|(k, _)| k.to_string()).collect::<Vec<_>>()
        );

        // Not inherited from `parent_scope`, unlike `dump` -- `dump_local` still draws
        // the line there, same as before.
        let child = own.create_child(&own, ScopeType::Block);
        assert!(!child.dump_local()?.contains_key("own_member"));

        Ok(())
    }

    /// `ScopeReader` (`$scope | ...`) used to pair `dump_local`'s own keys with a
    /// separate `get_local` lookup per key, which -- unlike `dump_local` itself --
    /// never consulted `uses`, silently filtering every merged member back out. It
    /// must see the actual value of a member reachable only through `uses`, not just
    /// its name.
    #[test]
    fn scope_reader_includes_a_member_reachable_only_through_use() -> CrushResult<()> {
        let root = Scope::create_root();
        let own = root.create_namespace("test_scope_reader_own", "d", None, Box::new(|env| {
            env.declare("own_member", Value::from(1))
        }))?;
        let used = root.create_namespace("test_scope_reader_used", "d", None, Box::new(|env| {
            env.declare("used_member", Value::from(2))
        }))?;
        own.r#use(&used);

        let mut reader = ScopeReader::new(own);
        let mut names = Vec::new();
        while let Ok(row) = reader.read() {
            if let Value::String(s) = &row.cells()[0] {
                names.push(s.to_string());
            }
        }
        assert!(names.contains(&"own_member".to_string()));
        assert!(
            names.contains(&"used_member".to_string()),
            "expected ScopeReader to include a member reachable only through `uses`, got {:?}",
            names
        );

        Ok(())
    }

    /// `help $<namespace>` (`Help::long_help`) used to list only this scope's own
    /// `mapping`, the same gap `dump_local` had -- a member merged in via `Scope::
    /// r#use` must show up here too, consistent with completion/`$scope.all`, which
    /// already included it.
    #[test]
    fn long_help_includes_a_member_reachable_only_through_use() -> CrushResult<()> {
        let root = Scope::create_root();
        let own = root.create_namespace("test_long_help_own", "d", None, Box::new(|env| {
            env.declare("own_member", Value::from(1))
        }))?;
        let used = root.create_namespace("test_long_help_used", "d", None, Box::new(|env| {
            env.declare("used_member", Value::from(2))
        }))?;
        own.r#use(&used);

        let help = own.long_help().expect("expected long help");
        assert!(help.contains("own_member"));
        assert!(
            help.contains("used_member"),
            "expected long_help to list a member reachable only through `uses`:\n{}",
            help
        );

        Ok(())
    }

    /// The scope shape an ordinary recursion builds by itself:
    /// `$rec := {|$n| if ($n == 0) { ... } else { $rec ($n - 1) } }`. Each call's
    /// scope has the closure's definition scope (`root`) as its parent and the
    /// caller's `if` block as its calling scope, and each `if` block has the call
    /// scope as *both* its parent and its calling scope -- so the number of
    /// parent/calling *paths* from the innermost block back to `root` doubles with
    /// every level, while the number of distinct scopes only grows by two.
    /// Returns the innermost `if` block.
    fn recursion_shaped_scope_dag(root: &Scope, depth: usize) -> Scope {
        let mut caller = root.clone();
        for _ in 0..depth {
            let call = root.create_child(&caller, ScopeType::Block);
            caller = call.create_child(&call, ScopeType::Conditional);
        }
        caller
    }

    /// A chain where every scope both has the previous one as its parent and `use`s
    /// it, so a *missing* name's lookup has two paths into every earlier level.
    /// Returns the innermost scope.
    fn parent_and_use_scope_dag(root: &Scope, depth: usize) -> Scope {
        let mut prev = root.clone();
        for _ in 0..depth {
            let next = prev.create_child(&prev, ScopeType::Block);
            next.r#use(&prev);
            prev = next;
        }
        prev
    }

    /// `do_exit` used to walk this shape once per path -- 114ms at 10 levels, not
    /// finished in 60s at 20. Visiting each scope once makes it linear in depth.
    #[test]
    fn do_exit_visits_each_scope_once_on_a_recursion_shaped_dag() -> CrushResult<()> {
        let root = Scope::create_root();
        let innermost = recursion_shaped_scope_dag(&root, 200);
        let start = std::time::Instant::now();
        innermost.do_exit()?;
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "do_exit on a 200-level recursion-shaped scope DAG took {:?}",
            elapsed
        );
        // Every scope on the way back to `root` must still have been stopped.
        let mut s = Some(innermost);
        while let Some(scope) = s {
            assert!(scope.is_stopped());
            s = scope.lock().unwrap().calling_scope.clone();
        }
        Ok(())
    }

    /// Same as above for `get`'s `uses` + `parent` walk: a name no scope has must be
    /// a quick miss, and a name only `root` has must still resolve.
    #[test]
    fn get_visits_each_scope_once_on_a_parent_and_use_dag() -> CrushResult<()> {
        let root = Scope::create_root();
        root.declare("only_in_root", Value::from(7))?;
        let innermost = parent_and_use_scope_dag(&root, 200);
        let start = std::time::Instant::now();
        assert!(innermost.get("no_such_name")?.is_none());
        assert!(innermost.get_with_read_only_origin("no_such_name")?.is_none());
        assert!(innermost.get_locally_visible("no_such_name")?.is_none());
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "missing-name lookups on a 200-level parent+use scope DAG took {:?}",
            elapsed
        );
        assert!(innermost.get("only_in_root")? == Some(Value::from(7)));
        assert!(
            innermost.get_with_read_only_origin("only_in_root")?.map(|(v, _)| v)
                == Some(Value::from(7))
        );
        Ok(())
    }

    /// A nearer definition still shadows a farther one: skipping already-visited
    /// scopes must not change which match `get` finds first.
    #[test]
    fn get_still_returns_the_first_match_on_a_dag() -> CrushResult<()> {
        let root = Scope::create_root();
        root.declare("x", Value::from(1))?;
        let mid = parent_and_use_scope_dag(&root, 5);
        mid.declare("x", Value::from(2))?;
        let innermost = parent_and_use_scope_dag(&mid, 5);
        assert!(innermost.get("x")? == Some(Value::from(2)));
        assert!(root.get("x")? == Some(Value::from(1)));
        Ok(())
    }

    /// Not a regression test -- prints how long the scope walks take on the
    /// pathological shapes above at several depths. Run with
    /// `cargo test -p crush-lang scope_walk_timings -- --ignored --nocapture`.
    /// `CRUSH_SCOPE_WALK_DEPTHS` overrides the depth list (comma-separated).
    #[test]
    #[ignore]
    fn scope_walk_timings() -> CrushResult<()> {
        let depths: Vec<usize> = std::env::var("CRUSH_SCOPE_WALK_DEPTHS")
            .unwrap_or("10,20,30,40".to_string())
            .split(',')
            .map(|s| s.trim().parse().unwrap())
            .collect();
        for depth in depths {
            let root = Scope::create_root();
            let innermost = recursion_shaped_scope_dag(&root, depth);
            let start = std::time::Instant::now();
            innermost.do_exit()?;
            println!("do_exit depth {}: {:?}", depth, start.elapsed());

            let root = Scope::create_root();
            let innermost = parent_and_use_scope_dag(&root, depth);
            let start = std::time::Instant::now();
            innermost.get("no_such_name")?;
            println!("get-miss depth {}: {:?}", depth, start.elapsed());
        }
        Ok(())
    }
}

/// Whether `new` may replace the value of a variable whose declared type is `declared`
/// (see `ScopeData::declared_types`): the new value's *type* must be compatible with the
/// declared type (`ValueType::is_compatible_with`), never with the current value's, so a
/// reassignment that narrows a variable doesn't keep it narrowed. Only the types are
/// compared, never the new value itself: a list or dict has the element types it
/// declares, a data struct the type its members give it, an instance its class's
/// pattern. Both are cheap to get (struct and table types are shared, an instance's type
/// is its class's pattern, a struct's type derivation is depth-limited and memoized), and
/// the comparison is memoized per pair of struct types.
///
/// This is the rule the static validator checks reassignment by, too
/// (`DeclarationKind::Set` in `validate::walk_jobs`, against the type a variable was
/// declared with); this runtime check is the backstop for a reassignment whose types
/// validation couldn't know. Validation compares with `may_accept`, which differs only in
/// taking an `any` in the new type as "unknown, might fit"; for types without `any` both
/// give the same answer.
fn replacement_is_compatible(declared: &ValueType, new: &Value) -> bool {
    declared.is_compatible_with(&new.value_type())
}
