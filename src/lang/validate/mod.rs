/*!
The static validation pass: a best-effort, pre-execution walk of a parsed job that flags
mistakes a real `Scope` can only catch at runtime (if at all) -- e.g. a variable whose type
changes across a reassignment, a bareword that doesn't resolve to any locally-declared name
or builtin, or a local declaration that silently shadows a builtin.

`env` holds `TypeEnv`, the shared lexical/type tracker every concern in this pass is built
on top of. `declare` holds `as_declaration`, which recognizes a `CommandInvocation` as a
declaration (`:=`/`=`/destructuring, or `use`) regardless of how it was written. `checks`
holds argument-shape/type validation and pipe-type-compatibility validation
(`check_arguments_flat`/`compute_pipe_inputs`) for a single, already-resolved
`CommandInvocation`.

This module (`mod.rs`) is the pass's own entry point, `validate()`, called once by
`source()` (`crate::lang::execute`) right after parsing and before any job actually runs.
`validate()` itself just sets up the shared, per-call state (a fresh `TypeEnv`, the real
`source`/`eval`/`$crush.env`-mutating/`match`/`for`/`where` `Command`s resolved once) and
makes one call into
`walk_jobs`, this pass's single recursive job-list walker -- the same function `walk_jobs`
itself calls back into for every closure body, `$(...)`/`(...)` substitution body, and the
`match`/`for`/`where` carve-outs' own bodies it finds along the way (see `walk_jobs`'s own
doc comment). There is deliberately only one such walker, for Tasks 7/8 to extend without
having to keep a second copy in sync.

`module_root` holds Task 8's `check_module_root`, the one check that doesn't go through
`walk_jobs` at all: a flat, non-recursive scan of the top-level `Job` list, run only when
`validate()`'s own `is_module_root` parameter is true.

As of Task 7 that walk is also a tree rewrite, not just a check: every bareword/`GetAttr`
reference that no local declaration in this compiled unit shadows, and that resolves
through a *read-only* scope frame right now (a builtin namespace, a locked module), is
permanently baked into the returned tree (`ValueDefinition::Bound`) -- so nothing a
separately compiled unit (a later interactive line, a later `eval`) declares can change
what already-compiled code calls. `rewrite` holds the bake itself and the helpers that
rebuild each enclosing `CommandInvocation`/`Job`/closure around it; every recursive
`walk_jobs`-family function returns its (possibly) rewritten result, `None` meaning
"unchanged", threaded all the way back up to what `validate()` returns. See `may_bake`
for when a reference is deliberately *not* baked even though it resolves read-only.

Every closure body is walked as called by one of two kinds of caller (`Caller`, see
`walk_closure`): one of a closed allow-list of builtins this pass knows runs it right
away with no caller-supplied named arguments (`CarveOutCommands`: `if`/`while`/`loop`/
`try`/`timeit`/`timer`/`for`/`match`/the row-binding commands), or anything else --
which may store it and call it at any later time, so its body is walked as if every
declaration and dynamic scope mutation in its enclosing scopes, *wherever* it appears,
had already happened.
*/

pub mod checks;
pub mod declare;
pub mod env;
pub mod module_root;
pub mod rewrite;

use crate::lang::any_sequence::AnySequence;
use crate::lang::any_str::AnyStr;
use crate::lang::argument::ArgumentType;
use crate::lang::ast::source::Source;
use crate::lang::command::{Command, OutputType, ParameterDefinition, PipeInputType};
use crate::lang::command_invocation::{
    CommandInvocation, is_runnable_as_command, resolve_external_command, resolve_through_namespace,
    suggest_similar_commands,
};
use crate::lang::data::table::ColumnType;
use crate::lang::errors::CrushErrorType::ValidationError as ValidationErrorType;
use crate::lang::errors::{CrushError, CrushResult};
use crate::lang::job::Job;
use crate::lang::state::scope::Scope;
use crate::lang::value::value_type::ValueTypeExt;
use crate::lang::value::{Value, ValueDefinition, ValueType};
use declare::{DeclarationKind, as_declaration};
use env::TypeEnv;
use std::cell::Cell;
use std::sync::Arc;

/// The most errors `validate()` ever reports in full -- see `format_errors`.
const MAX_REPORTED_ERRORS: usize = 20;

/// One problem found by the static validation pass -- an unresolved command, a
/// type-changing reassignment, etc. `validate()` collects every one it finds into a
/// `Vec` rather than stopping at the first, so a script with several mistakes gets told
/// about all of them in one pass instead of requiring a fix-rerun-fix cycle.
struct ValidationError {
    message: String,
    /// Where in the source this problem was found. A multi-error report prints every
    /// error's own location next to its message (see `format_errors`); the first
    /// error's is additionally attached to the combined `CrushError` itself, so the
    /// usual source excerpt still points somewhere useful.
    source: Source,
}

impl ValidationError {
    fn new(message: impl Into<String>, source: &Source) -> ValidationError {
        ValidationError {
            message: message.into(),
            source: source.clone(),
        }
    }

    /// `message`, prefixed with this error's own location: `file:line: message` for
    /// code read from a file, `line N: message` otherwise.
    fn located_message(&self) -> String {
        match self.source.file() {
            Some(file) => format!("{}:{}: {}", file.display(), self.source.line_number(), self.message),
            None => format!("line {}: {}", self.source.line_number(), self.message),
        }
    }
}

/// Combines every collected `ValidationError` into one `CrushError`, of type
/// `CrushErrorType::ValidationError` (see that variant's own doc comment). A single error is
/// reported exactly as it would be on its own. Several are reported as a numbered list
/// under a `Found N errors:` header, one per line, each with its own location (see
/// `ValidationError::located_message`) -- the first `MAX_REPORTED_ERRORS` in full,
/// followed by a count of however many more there were. `errors` must be non-empty.
fn format_errors(errors: Vec<ValidationError>) -> CrushError {
    let first_source = errors[0].source.clone();
    if errors.len() == 1 {
        let message = errors.into_iter().next().map(|e| e.message).unwrap_or_default();
        return CrushError::from(ValidationErrorType(message)).with_source(&first_source);
    }
    let total = errors.len();
    let overflow = total.saturating_sub(MAX_REPORTED_ERRORS);
    let mut lines = vec![format!("Found {} errors:", total)];
    lines.extend(
        errors
            .iter()
            .take(MAX_REPORTED_ERRORS)
            .enumerate()
            .map(|(idx, e)| format!("{}. {}", idx + 1, e.located_message())),
    );
    if overflow > 0 {
        lines.push(format!("...and {} more errors", overflow));
    }
    CrushError::from(ValidationErrorType(lines.join("\n"))).with_source(&first_source)
}

/// Looks up `name`'s static type: `type_env` first (an inner frame shadows an outer
/// one, same as real lexical scoping), falling back to the real, already-populated
/// `env` only when `type_env` has nothing bound for `name` at all -- e.g. a variable
/// declared by an earlier, separate top-level `source()` call rather than by this
/// script itself -- and only when `type_env.globals_untrusted()` is false: after a
/// dynamic scope mutation (`source`/`eval`/`var.use`/a spread declaration) `name` may
/// well resolve to something else entirely by the time this code runs, so what `env`
/// says about it *now* proves nothing. Returns `None` whenever no static type can be
/// said, which must never be treated as an error downstream -- only as "nothing further
/// can be checked here".
fn bareword_type(name: &str, type_env: &TypeEnv, env: &Scope) -> Option<ValueType> {
    match type_env.lookup(name) {
        Some(Some(ty)) => Some(ty.clone()),
        Some(None) => None,
        None if type_env.globals_untrusted() => None,
        None => env.get(name).ok().flatten().map(|v| v.value_type()),
    }
}

/// Recursively derives the static `ValueType` of `value_def` *as a value* -- what it
/// evaluates to in argument/value position -- if it's knowable without running
/// anything: a literal's embedded type, or a bareword's type (see `bareword_type`). A
/// `GetAttr` in value position evaluates to the member itself, *uninvoked*
/// (`$m := $s.len` binds the `len` method, not an integer), and every member a type's
/// own method table (`ValueTypeExt::fields`) knows about is a method -- so a `GetAttr`
/// that resolves there is a `command`, never its method's own output type (see
/// `member_parent_type` for where that output type *does* matter). A `JobDefinition`/
/// `JobListDefinition` (a `$(...)`/`(...)` substitution) resolves via
/// `checks::job_output_type`, over its single job or its last one respectively (a
/// `JobListDefinition`'s earlier jobs run with their output discarded -- see
/// `ValueDefinition::eval`'s own `JobListDefinition` arm). Returns `None` for
/// anything else still (an inline closure, an unresolvable `GetAttr`, or a
/// substitution whose own last stage isn't itself statically known), which is never a
/// false positive downstream: every caller of this function treats `None` as "nothing
/// further can be checked here", not as a problem in its own right.
///
/// Stateless and not cached: a `ValueDefinition` already carries enough structure to
/// re-derive its type on demand wherever it's consulted (here, and by
/// `resolve_command`'s own `GetAttr` branch below).
fn static_type_of(value_def: &ValueDefinition, type_env: &TypeEnv, env: &Scope) -> Option<ValueType> {
    match value_def {
        ValueDefinition::Value(v, _) | ValueDefinition::Bound { value: v, .. } => Some(v.value_type()),
        ValueDefinition::Identifier(name, _) => bareword_type(name.text().as_ref(), type_env, env),
        ValueDefinition::GetAttr(parent, entry) => {
            let parent_ty = member_parent_type(parent, type_env, env)?;
            parent_ty.fields().get(entry.text().as_ref() as &str)?;
            Some(ValueType::Command)
        }
        ValueDefinition::JobDefinition(job) => checks::job_output_type(job, type_env, env),
        ValueDefinition::JobListDefinition(jobs, _) => {
            checks::job_output_type(jobs.last()?, type_env, env)
        }
        _ => None,
    }
}

/// The static type of `parent` as seen by a `.member` access on it (`parent.member`),
/// which is not always `parent`'s own value type: evaluating a `GetAttr` first
/// *invokes* its parent if that parent is a command (`ValueDefinition::eval`'s own
/// `GetAttr` arm), so in `$s.upper.len` the `.len` is looked up on `upper`'s *output*
/// (a `string`), not on the `upper` method itself. So a `GetAttr` parent resolving to a
/// method types as that method's declared output type; any other parent whose own type
/// is `command` (a closure-valued variable, say) types as unknown, since what invoking
/// it returns isn't statically knowable here.
fn member_parent_type(parent: &ValueDefinition, type_env: &TypeEnv, env: &Scope) -> Option<ValueType> {
    match parent {
        ValueDefinition::GetAttr(grand_parent, entry) => {
            let grand_parent_ty = member_parent_type(grand_parent, type_env, env)?;
            let method = grand_parent_ty.fields().get(entry.text().as_ref() as &str)?;
            method.output_type(&OutputType::Unknown)
        }
        other => match static_type_of(other, type_env, env)? {
            ValueType::Command => None,
            t => Some(t),
        },
    }
}

/// Resolves `value_def` to a concrete, already-known `Value`, but only through paths
/// that are provably stable at validation time: a literal, or a bareword that's
/// already present in the real `env` right now -- e.g. a pre-existing global like
/// `$list`/`$fs`, never a name this same top-level script declares itself (`type_env`
/// has a binding for it, which shadows `env` at runtime) or one that could have been
/// shadowed by a dynamic scope mutation (`type_env.globals_untrusted()`). Used only to
/// recover a `Value::Type` value's own *wrapped* type for a `$list.of`-style access --
/// `Value::value_type()` collapses every `Value::Type(_)` to the single, generic
/// `ValueType::Type`, throwing away exactly the information (which type it wraps)
/// needed to resolve a constructor like `of` (see `Value::field()`'s own identical
/// two-step lookup, which this mirrors) -- and a closure parameter's type annotation.
fn resolve_known_value(value_def: &ValueDefinition, type_env: &TypeEnv, env: &Scope) -> Option<Value> {
    match value_def {
        ValueDefinition::Value(v, _) | ValueDefinition::Bound { value: v, .. } => Some(v.clone()),
        ValueDefinition::Identifier(name, _) => {
            let name = name.text();
            if type_env.globals_untrusted() || type_env.lookup(name.as_ref()).is_some() {
                return None;
            }
            env.get(name.as_ref()).ok().flatten()
        }
        _ => None,
    }
}

/// Resolves `command` -- any invocation's own command position -- to a real, already-
/// known `Value`, through the same two shapes a bare builtin call (`source`, `match`,
/// `for`, `where`, ...) or a `$global.control.source`-style `GetAttr` chain can take:
/// a bare `Identifier` is resolved via a direct `env.get` (deliberately broader than
/// `resolve_through_namespace`'s own `Identifier` arm, which only ever accepts a
/// `Value::Scope` there -- see that function's own doc comment; a bareword naming a
/// `Value::Command` directly, the common case for every one of these, would otherwise
/// never resolve at all); a `GetAttr` chain is resolved via `resolve_through_namespace`
/// itself. Used by every "is this invocation actually a call to builtin X, however it
/// was written" check in this module (`is_dynamic_scope_mutation` below,
/// `classify_invocation`'s `match`/`for`/`where` identification) -- each just compares
/// the result against its own known `Command`(s) via `Arc::ptr_eq`.
fn resolve_bareword_command(command: &ValueDefinition, env: &Scope) -> Option<Value> {
    match command {
        ValueDefinition::Identifier(name, _) => env.get(name.text().as_ref()).ok().flatten(),
        ValueDefinition::GetAttr(_, _) => resolve_through_namespace(command, env),
        ValueDefinition::Value(v, _) | ValueDefinition::Bound { value: v, .. } => Some(v.clone()),
        _ => None,
    }
}

/// Resolves the real `source` and `eval` builtins (`global.control.source`,
/// `global.control.eval`) once per `validate()` call, for `is_dynamic_scope_mutation`
/// to compare invocations against. Either (or both) may be missing from the result if
/// somehow not declared (never true for a real root scope) -- `is_dynamic_scope_mutation`
/// then simply never matches that one.
///
/// Deliberately does *not* include `global.crush.env.__setitem__`/`.unset` (a `$crush.env`
/// mutation, e.g. `$crush.env["PATH"] = ...`) even though that's a real, confirmed risk
/// of the exact same *shape* -- a runtime action that can make a bareword resolvable in
/// a way this pass has no way to see ahead of time (confirmed by a real regression,
/// `tests/pwd_sigil_command_resolution.crush`). It's handled by a *separate* mechanism
/// instead (`ValidationContext::env_mutated`, a validate()-call-wide sticky `Cell`, set
/// once and never reset or scoped to a job list) because it genuinely needs different
/// semantics: `source`/`eval` only ever affect the real `Scope` they execute directly
/// against, so their suppression is correctly *scoped* to one job list and its own
/// descendants (see `past_dynamic_scope_mutation`'s own doc comment on `walk_jobs`); but
/// `$PATH` is process-global state, visible from *anywhere* in the process regardless of
/// which `Scope`/closure happens to be running when it changes -- confirmed by a second
/// real regression once the *first* fix (giving `$crush.env` the same per-job-list
/// treatment as `source`/`eval`) was tried and found insufficient: a `$crush.env`
/// mutation made *inside* one closure still needs to suppress a reference made *after*
/// that closure returns, or inside a *different*, later-called closure entirely -- a
/// per-job-list flag, even one seeded from its caller's current value, can't do that
/// (it only flows into a *later-processed* scope from its own enclosing one, never into
/// a scope that was already being set up, or a sibling, by the time the mutation
/// happens).
fn dynamic_scope_mutating_commands(env: &Scope) -> Vec<Command> {
    [vec!["global", "control", "source"], vec!["global", "control", "eval"]]
        .into_iter()
        .filter_map(|path| {
            env.global_static_cmd(AnySequence::Owned(
                path.into_iter().map(AnyStr::Borrowed).collect(),
            ))
            .ok()
        })
        .collect()
}

/// Resolves the real `global.crush.env.__setitem__`/`global.crush.env.unset` builtins
/// (`$crush.env["X"] = ...`/`$crush.env.unset "X"`) once per `validate()` call, for
/// `is_dynamic_scope_mutation` to compare invocations against -- see
/// `dynamic_scope_mutating_commands`'s own doc comment for why this is a *separate* list
/// (and a separate, validate()-call-wide `Cell<bool>` in `ValidationContext`, not a
/// per-job-list `&mut bool`) from `source`/`eval`'s. `unset` is included for symmetry
/// with `__setitem__` (the same kind of unpredictable, process-wide mutation in
/// principle), not from an observed regression of its own.
fn env_mutating_commands(env: &Scope) -> Vec<Command> {
    [
        vec!["global", "crush", "env", "__setitem__"],
        vec!["global", "crush", "env", "unset"],
    ]
    .into_iter()
    .filter_map(|path| {
        env.global_static_cmd(AnySequence::Owned(
            path.into_iter().map(AnyStr::Borrowed).collect(),
        ))
        .ok()
    })
    .collect()
}

/// Whether `command` -- a non-declaration invocation's own command position, already
/// known to have resolved successfully -- is actually a call to one of `mutating_cmds`
/// (either `dynamic_scope_mutating_commands`'s or `env_mutating_commands`'s own list),
/// however it was written (see `resolve_bareword_command`). See `validate`'s own
/// `past_dynamic_scope_mutation` for why this matters.
fn is_dynamic_scope_mutation(command: &ValueDefinition, mutating_cmds: &[Command], env: &Scope) -> bool {
    if mutating_cmds.is_empty() {
        return false;
    }
    matches!(
        resolve_bareword_command(command, env),
        Some(Value::Command(resolved)) if mutating_cmds.iter().any(|c| Arc::ptr_eq(&resolved, c))
    )
}

/// The real builtins this pass's carve-outs identify a `CommandInvocation` against,
/// resolved once per `validate()` call for `classify_invocation` to compare invocations
/// against -- exactly mirroring `dynamic_scope_mutating_commands` above, just for this
/// pass's carve-outs instead of its `source`/`eval` suppression.
///
/// Together these are the *closed allow-list* of commands this pass models as invoking
/// the closures they're given immediately, synchronously, while they themselves run,
/// and with no caller-supplied named arguments beyond the ones modeled here (see
/// `Caller`): every closure argument to anything else is assumed to be stored and
/// called at some unknown later time, with unknown arguments (`Caller::Unknown`).
/// Confirmed against each builtin's own body:
///
/// - `r#match` (`src/builtins/control/match.rs`): runs its body's arms, and the matching
///   arm's own body, in a child scope, with no arguments. Its body also gets the
///   arm-keyword exemption (`CarveOutKind::Match`).
/// - `r#for` (`for.rs`): runs its body once per element, binding only the loop
///   variable (`CarveOutKind::For`).
/// - `r#where`/`each`/`select`/`fold`/`any_match`/`all_match`
///   (`src/builtins/stream/{where,each,select,fold,predicate}.rs`): run their closure(s)
///   once per input row, binding exactly that row's columns by name (plus `acc` for
///   `fold`) -- `handle_row_binding_body`.
/// - `inline` -- `if`/`while`/`loop`/`try`/`timeit`/`timer`/`and`/`or` (`if.rs`, `while.rs`,
///   `loop.rs`, `try.rs`, `timeit.rs`, `timer.rs`): each evaluates its closure
///   argument(s) right away, each time in a fresh child scope, with no arguments at all
///   -- except `try`'s `catch` clause, which gets the error as one *unnamed* argument
///   (which a signature-less block only exposes as its reserved `__unnamed__` list, and a
///   `|$e|` signature declares). `and`/`or` (`src/builtins/cond.rs`, `global.cond`)
///   likewise run each closure argument right away, in order, until one decides the
///   result. Nothing else is modeled for these (`CarveOutKind::Inline`).
///
/// Deliberately *not* on the list: `schedule` (runs its closure later, from a timer),
/// `timeout` (its closure can keep running after the call returns),
/// `cmd`/`help` (don't run a closure argument at all), and every builtin that stores a
/// closure (`struct.of`, `dict.of`, `__setattr__`, ...) or invokes one in some way this
/// pass doesn't model (`$list.each`-style methods, `sort`/`group` keys, ...). Leaving a
/// command off the list only ever costs precision, never soundness.
///
/// Any of these may be `None` (`inline` may be short) if somehow not declared (never
/// true for a real root scope) -- `classify_invocation` then simply never matches that
/// one.
struct CarveOutCommands {
    r#match: Option<Command>,
    r#for: Option<Command>,
    r#where: Option<Command>,
    each: Option<Command>,
    select: Option<Command>,
    fold: Option<Command>,
    any_match: Option<Command>,
    all_match: Option<Command>,
    inline: Vec<Command>,
}

fn carve_out_commands(env: &Scope) -> CarveOutCommands {
    let resolve = |parts: [&'static str; 3]| {
        env.global_static_cmd(AnySequence::Owned(
            parts.iter().map(|s| AnyStr::Borrowed(*s)).collect(),
        ))
        .ok()
    };
    CarveOutCommands {
        r#match: resolve(["global", "control", "match"]),
        r#for: resolve(["global", "control", "for"]),
        r#where: resolve(["global", "stream", "where"]),
        each: resolve(["global", "stream", "each"]),
        select: resolve(["global", "stream", "select"]),
        fold: resolve(["global", "stream", "fold"]),
        any_match: resolve(["global", "stream", "any_match"]),
        all_match: resolve(["global", "stream", "all_match"]),
        inline: ["if", "while", "loop", "try", "timeit", "timer"]
            .into_iter()
            .filter_map(|name| resolve(["global", "control", name]))
            .chain(["and", "or"].into_iter().filter_map(|name| resolve(["global", "cond", name])))
            .collect(),
    }
}

/// Which of this pass's carve-outs (if any) `command` -- an already-successfully-
/// resolved, non-declaration invocation's own command position -- actually is, however
/// it was written (see `resolve_bareword_command`). `walk_jobs` uses this to decide how
/// to recurse into the invocation's own arguments: `Match`'s body gets the arm-keyword
/// exemption, `For`'s body gets its loop variable seeded, a `RowBinding` invocation's
/// closure argument(s) get their columns seeded (or, if the pipe input isn't statically
/// known, get left unchecked) via `extra_seeds` plus whatever the pipe input's own
/// columns resolve to, and an `Inline` invocation's closure arguments are walked as
/// run-right-here bodies (`Caller::Inline`) -- every other invocation (`Other`) gets the
/// plain recursion, where a closure argument's caller is unknown (`Caller::Unknown`).
enum CarveOutKind {
    Match,
    For,
    /// `where`/`each`/`select`/`any_match`/`all_match`/`fold` -- see `CarveOutCommands`'s
    /// own doc comment. `extra_seeds` is additional `(name, None)` bindings beyond the
    /// row's own columns -- just `("acc", None)` for `fold` (its accumulator's type
    /// isn't statically derivable from `initial` without real value-flow analysis), empty
    /// for the rest.
    RowBinding { extra_seeds: &'static [&'static str] },
    /// `if`/`while`/`loop`/`try`/`timeit`/`timer`/`and`/`or`.
    Inline,
    Other,
}

fn classify_invocation(command: &ValueDefinition, cmds: &CarveOutCommands, env: &Scope) -> CarveOutKind {
    let resolved = match resolve_bareword_command(command, env) {
        Some(Value::Command(resolved)) => resolved,
        _ => return CarveOutKind::Other,
    };
    let is = |c: &Option<Command>| c.as_ref().is_some_and(|c| Arc::ptr_eq(&resolved, c));
    if is(&cmds.r#match) {
        CarveOutKind::Match
    } else if is(&cmds.r#for) {
        CarveOutKind::For
    } else if is(&cmds.fold) {
        CarveOutKind::RowBinding { extra_seeds: &["acc"] }
    } else if is(&cmds.r#where) || is(&cmds.each) || is(&cmds.select) || is(&cmds.any_match) || is(&cmds.all_match) {
        CarveOutKind::RowBinding { extra_seeds: &[] }
    } else if cmds.inline.iter().any(|c| Arc::ptr_eq(&resolved, c)) {
        CarveOutKind::Inline
    } else {
        CarveOutKind::Other
    }
}

/// Whether the root bareword of `value_def` -- itself, or the innermost parent of a
/// `GetAttr` chain -- is a name `type_env` has a local binding for, which shadows
/// whatever the real `env` resolves that name to right now.
fn chain_root_is_local(value_def: &ValueDefinition, type_env: &TypeEnv) -> bool {
    match value_def {
        ValueDefinition::Identifier(name, _) => type_env.lookup(name.text().as_ref()).is_some(),
        ValueDefinition::GetAttr(parent, _) => chain_root_is_local(parent, type_env),
        _ => false,
    }
}

/// Resolves `command` -- the command position of a non-declaration `CommandInvocation`
/// -- against `type_env`/`env`/`$PATH`, collecting a `ValidationError` into `errors` if
/// it can't be resolved at all. Mirrors (rather than reimplements) the real runtime
/// resolution order -- `TypeEnv` first, then a direct `Scope::get` (deliberately more
/// eager than `resolve_through_namespace`), then, only for a bare word with no `$`
/// sigil, a `$PATH` lookup -- so this can never flag something that would actually
/// resolve at runtime.
///
/// `past_dynamic_scope_mutation` (see `validate`'s own doc comment) only ever
/// suppresses the final `Identifier` fallback -- the "every real resolution path
/// failed, so this is unknown" error -- never anything else: every lookup above that
/// point still runs exactly as normal and wins immediately if it resolves, and the
/// entire `GetAttr` branch below is untouched by it. A `source`/`eval` call earlier in
/// the same script can only ever *add* names to the real `Scope`, never make an
/// already-resolvable reference (a `TypeEnv`/`env`/`$PATH` hit, or a `GetAttr`'s own
/// namespace/type/method resolution) stop resolving, so narrowing the suppression to
/// just this one fallback can never turn a real mistake into a false negative beyond
/// the specific, accepted tradeoff `past_dynamic_scope_mutation` documents.
///
/// A `GetAttr(parent, name)` is resolved up to three different ways, tried in order,
/// depending on what it actually is:
/// 1. A namespace member access (`$fs.cwd`, `$bin.from`, ...), resolved by
///    `resolve_through_namespace` -- the same stable, read-only-namespace-chain
///    resolution `as_declaration` itself is built on -- since a namespace's own real
///    members are never present in `ValueType::Scope`'s generic method table.
/// 2. A constructor-style access on a type value itself (`$list.of`, ...), resolved via
///    `resolve_known_value`+`Value::Type`'s own wrapped type (see that function's doc
///    comment) -- `parent`'s own static type alone (step 3 below) can't do this, since
///    every type value's `ValueType` is the single, generic `ValueType::Type`.
/// 3. Otherwise, an operator/method call: `parent`'s own static type is derived
///    (`member_parent_type`) and `name` is looked up in *that* type's method table
///    (`ValueTypeExt::fields()`); if `parent`'s type isn't statically known either, the
///    reference is left unchecked, not flagged. This is what resolves `__add__` for
///    `3 + 4s` and every other ordinary operator/method call.
///
/// Every other `ValueDefinition` shape in command position (a literal, a substitution,
/// an inline closure) is left unchecked: either already fully resolved or not
/// statically resolvable at all.
///
/// `checks::resolve_command_value` deliberately re-derives (rather than calls) this
/// same three-way resolution order to additionally return the resolved `Command`
/// itself (needed for argument/pipe checking, which this function has no reason to
/// care about) -- a known, accepted duplication; if either function's resolution
/// order ever changes, the other's doc comment (and this one) should be re-checked
/// for drift.
fn resolve_command(
    command: &ValueDefinition,
    type_env: &TypeEnv,
    env: &Scope,
    past_dynamic_scope_mutation: bool,
    errors: &mut Vec<ValidationError>,
) {
    match command {
        ValueDefinition::Identifier(name_source, explicit_sigil) => {
            let name = name_source.text();
            let name_str: &str = name.as_ref();

            if type_env.lookup(name_str).is_some() {
                return;
            }
            if matches!(env.get(name_str), Ok(Some(_))) {
                return;
            }
            if !explicit_sigil {
                if let Ok(Some(path)) = resolve_external_command(name_str) {
                    if is_runnable_as_command(&path) {
                        return;
                    }
                }
            }
            if past_dynamic_scope_mutation {
                // Every real resolution path above just failed -- but an earlier
                // `source`/`eval` call in this same script could still have declared
                // this exact name dynamically, into the same real `Scope`, before this
                // invocation actually runs (see `validate`'s own doc comment). Left
                // unchecked, not flagged -- this function's own doc comment above
                // explains why this can never suppress a genuine mistake beyond that
                // one, accepted tradeoff.
                return;
            }
            if !explicit_sigil {
                // Suggest similarly-spelled commands, the same way the real runtime
                // "unknown command" path does (`command_invocation.rs`'s own
                // `try_external_command`, which calls this exact function) -- this
                // pass's own rejection now runs *before* that runtime path ever gets a
                // chance to for any statically-unresolvable name, so without this, a
                // typo'd command would regress from a helpful "did you mean `jobs`?" to
                // a bare "Unknown command name" (confirmed by a real regression,
                // `tests/unknown_command_suggestions.crush`).
                let suggestions = suggest_similar_commands(name_str, env);
                let message = if suggestions.is_empty() {
                    format!("Unknown command name `{}`", name)
                } else {
                    format!(
                        "Unknown command name `{}`. Did you mean {}?",
                        name,
                        suggestions
                            .iter()
                            .map(|s| format!("`{}`", s))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                errors.push(ValidationError::new(message, command.source()));
            } else {
                errors.push(ValidationError::new(
                    format!("Unknown variable `{}`", name),
                    command.source(),
                ));
            }
        }
        ValueDefinition::GetAttr(parent, entry) => {
            if resolve_through_namespace(command, env).is_some() {
                // A namespace member access (`$fs.cwd`, `$bin.from`, ...) -- already
                // fully resolved.
                return;
            }
            let method_name = entry.text();
            if let Some(Value::Type(wrapped)) = resolve_known_value(parent, type_env, env) {
                // `$list.of`-style access -- see `resolve_known_value`'s own doc
                // comment for why this needs the actual wrapped type, not just
                // `parent`'s own (always-`ValueType::Type`) static type.
                if ValueType::Type.fields().get(method_name.as_ref() as &str).is_none()
                    && wrapped.fields().get(method_name.as_ref() as &str).is_none()
                {
                    errors.push(ValidationError::new(
                        format!(
                            "Missing field `{}` in value of type `{}`",
                            method_name,
                            ValueType::Type
                        ),
                        command.source(),
                    ));
                }
                return;
            }
            if let Some(parent_ty) = member_parent_type(parent, type_env, env) {
                // `ValueType::Struct`'s own `fields()` table is never exhaustive --
                // unlike every other type, whose methods are all declared up front via
                // `#[signature]`, a real struct instance (especially one created by
                // `class`) can carry arbitrary fields and methods attached dynamically
                // (user-defined members, and the special `__setattr__`/`__setitem__`
                // mechanism itself -- see `struct.rs`'s own doc comment on `$struct.of`)
                // that this static table never lists at all (it only ever has `of`/
                // `join`). So a "missing field" conclusion drawn from it would almost
                // always be wrong, not almost always right like it is for every other
                // type -- this was dormant before `static_type_of` could resolve a
                // `$(class)`-style substitution's own type at all (`job_output_type`),
                // and became a real, reachable false positive the moment it could
                // (confirmed: `$P := $(class)` then `$P.show = {...}`).
                //
                // `ValueType::Any` needs the same exclusion for a different reason:
                // its own `fields()` is the deliberately-empty catch-all (any real
                // value could be of any concrete type, so there's nothing to look
                // up), and a genuinely-untyped value (e.g. an element of a `List
                // (Any)`) legitimately resolves to it -- `closure_param_seeds`'s own
                // doc comment already establishes this same rule for an unannotated
                // closure parameter; this just applies it uniformly, since
                // `job_output_type` now makes `Any` reachable here too (confirmed:
                // `$messages := $($list.of(...)); ($($messages[0]).len)`).
                if !matches!(parent_ty, ValueType::Struct | ValueType::Any)
                    && parent_ty.fields().get(method_name.as_ref() as &str).is_none()
                {
                    errors.push(ValidationError::new(
                        format!(
                            "Missing field `{}` in value of type `{}`",
                            method_name, parent_ty
                        ),
                        command.source(),
                    ));
                }
            }
            // `parent`'s type isn't statically known either -- left unchecked, not
            // flagged.
        }
        _ => {}
    }
}

/// Shared, per-`validate()`-call state `walk_jobs` and its own helpers thread through
/// every recursive call -- bundled into one struct (rather than passed as several
/// separate parameters) purely to keep every recursive `walk_jobs` call site's own
/// argument list from growing every time a later task adds one more piece of global,
/// resolved-once context. Passed by `&ValidationContext` everywhere (never cloned or
/// rebuilt mid-call), which is exactly why `env_mutated` below needs to be a `Cell`:
/// it's the one piece of state in here that *must* actually mutate as the walk
/// progresses, from inside a `&ValidationContext`, not a `&mut`.
struct ValidationContext {
    dynamic_scope_mutating_cmds: Vec<Command>,
    /// `global.crush.env.__setitem__`/`global.crush.env.unset` -- see
    /// `env_mutating_commands`'s own doc comment for why these need separate handling
    /// from `dynamic_scope_mutating_cmds` above.
    env_mutating_cmds: Vec<Command>,
    /// Sticky for the *entire* `validate()` call once set, never reset and never scoped
    /// to any one job list or closure -- unlike `past_dynamic_scope_mutation`, which is
    /// deliberately *not* global for exactly the reason this needs to be (see
    /// `env_mutating_commands`'s own doc comment). Read by `walk_jobs` (OR'd into the
    /// `past_dynamic_scope_mutation` value passed to `resolve_command`) and written by
    /// `walk_jobs` wherever `is_dynamic_scope_mutation` matches against
    /// `env_mutating_cmds`. Sticky in *walk* order, which is only the same as execution
    /// order for code whose call time is known -- see `env_mutated_anywhere` for code
    /// whose call time isn't.
    env_mutated: Cell<bool>,
    /// Whether a `$crush.env` mutation appears *anywhere* in the tree being validated
    /// (`tree_has_env_mutation`, computed once up front). A closure whose call time is
    /// unknown (`WalkMode::unknown_call_time`) may run after any of them, wherever it
    /// appears textually, so for its body this counts the same as `env_mutated`.
    env_mutated_anywhere: bool,
    carve_out_cmds: CarveOutCommands,
}

/// Pushes a fresh child frame seeded with `seeds` -- `TypeEnv::enter_strict_child_with`
/// when there's actually something to seed, `TypeEnv::enter_strict_child` (equivalent,
/// but the more direct call when there's nothing) otherwise.
fn enter_strict_child_seeded(type_env: &mut TypeEnv, seeds: Vec<(AnyStr, Option<ValueType>)>) {
    if seeds.is_empty() {
        type_env.enter_strict_child();
    } else {
        type_env.enter_strict_child_with(seeds);
    }
}

/// Resolves `signature`'s own parameter list into the `(name, Option<ValueType>)` pairs
/// `TypeEnv::enter_strict_child_with`/`enter_collected_child` expect, for seeding a
/// closure's fresh frame with its own parameters before walking its body. A
/// `ParameterDefinition::Normal`'s own type annotation (e.g. the `$integer` in
/// `{|$x: $integer| ...}`) is a `ValueDefinition` that -- unlike a namespace member
/// access -- is never itself nested under a `GetAttr`, so `resolve_through_namespace`
/// can't resolve it (see that function's own doc comment: it deliberately never resolves
/// a bare `Identifier` to anything but a `Value::Scope`); `resolve_known_value` is the
/// right tool here instead, exactly as it already is for a `$list.of`-style access
/// elsewhere in this module. A parameter with no annotation at all (`Named`/`Unnamed`,
/// or a `Normal` whose own type annotation doesn't resolve to a `Value::Type`) is still
/// declared, just with an unknown (`None`) type -- the parameter's *name* must always be
/// known to `TypeEnv` once its body is walked, regardless of whether its type is; a
/// `ParameterDefinition::Meta` carries no name at all and is skipped entirely.
fn closure_param_seeds(
    signature: &Option<Arc<[ParameterDefinition]>>,
    type_env: &TypeEnv,
    env: &Scope,
) -> Vec<(AnyStr, Option<ValueType>)> {
    let Some(params) = signature else {
        return Vec::new();
    };
    params
        .iter()
        .filter_map(|p| match p {
            ParameterDefinition::Normal(name, value_type_def, _default, _doc) => {
                let ty = match resolve_known_value(value_type_def, type_env, env) {
                    // `ValueType::Any` is never treated as a *known* type here, even
                    // though it's a genuinely resolved `Value::Type`: it's what every
                    // parameter with no `: $type` annotation at all gets as its own
                    // `ValueDefinition` (`ParameterNode::generate`'s own fallback,
                    // `src/lang/ast/parameter_node.rs`), so treating it as "known"
                    // would, for the overwhelmingly common unannotated-parameter case,
                    // make `resolve_command`'s `GetAttr` branch see a parent type whose
                    // `fields()` is deliberately *empty* (`ValueTypeExt::fields`'s own
                    // catch-all) -- flagging every single method call on an unannotated
                    // parameter as "Missing field", a real false positive (confirmed:
                    // `{|$whole| $whole.upper}` in `tests/re_replace_all_with.crush`).
                    // An *explicit* `: $any` annotation collapses into this exact same,
                    // intentionally-permissive case too -- correctly so, since `$any`
                    // itself promises nothing about what methods the real value will
                    // have either.
                    Some(Value::Type(t)) if !matches!(*t, ValueType::Any) => Some((*t).clone()),
                    _ => None,
                };
                Some((name.string.clone(), ty))
            }
            ParameterDefinition::Named { name, .. } | ParameterDefinition::Unnamed { name, .. } => {
                Some((name.string.clone(), None))
            }
            ParameterDefinition::Meta(_, _) => None,
        })
        .collect()
}

/// How a job list `walk_jobs` is asked to walk should be treated -- decided by the
/// caller before the walk starts. See `walk_jobs`'s own doc comment for what each flag
/// means.
#[derive(Clone, Copy, Default)]
struct WalkMode {
    skip_first_command_resolution: bool,
    /// Nothing in `jobs` can be told apart from a binding this pass can't see: skip
    /// resolution, argument checking, pipe-type errors, type-locking and baking
    /// entirely (see `walk_jobs`). Set for an unknown-schema row-binding body
    /// (`handle_row_binding_body`) and for the body of a signature-less closure whose
    /// caller is unknown (`Caller::Unknown` -- a block binds every named argument its
    /// caller passes as a local variable, `ClosureType::Block`'s `push_arguments_to_env`
    /// in `src/lang/command/closure.rs`, so `$f := {$cb "hi"}; $f cb=$echo` must see the
    /// caller's `cb`). Inherited by everything nested inside, since a nested closure or
    /// carve-out body still sees the same invisible bindings.
    suppress_resolution: bool,
    /// Some job list in the lexical scope chain this walk is inside -- this one, or any
    /// enclosing one that is a real scope of its own -- contains a dynamic scope
    /// mutation somewhere, at any position (`scope_has_dynamic_mutation`). A closure
    /// whose call time is unknown may run after it even if it's textually earlier, so
    /// such a closure's body starts out as if the mutation had already happened (see
    /// `walk_closure`).
    scope_chain_mutated: bool,
    /// This job list is (inside) the body of a closure whose call time is unknown
    /// (`Caller::Unknown`) -- see `ValidationContext::env_mutated_anywhere`.
    unknown_call_time: bool,
}

/// The flags a recursion inherits from the job list it's found in -- see `WalkMode`.
/// Passed (instead of a whole `WalkMode`) to every helper that recurses on `walk_jobs`'s
/// behalf, because `skip_first_command_resolution` must never be inherited.
#[derive(Clone, Copy, Default)]
struct Inherited {
    suppress_resolution: bool,
    scope_chain_mutated: bool,
    unknown_call_time: bool,
}

impl WalkMode {
    /// Ordinary recursion.
    const NORMAL: WalkMode = WalkMode {
        skip_first_command_resolution: false,
        suppress_resolution: false,
        scope_chain_mutated: false,
        unknown_call_time: false,
    };

    /// `jobs` is a `match` body: each arm's own first command position is its keyword
    /// (`case`/`any`/`is`/`default`), not a real command or variable.
    const MATCH_ARMS: WalkMode = WalkMode {
        skip_first_command_resolution: true,
        ..WalkMode::NORMAL
    };

    /// `jobs` is a row-binding closure's body (`where`/`each`/`select`/`fold`/
    /// `any_match`/`all_match`) whose pipe input's columns aren't statically known.
    const SUPPRESSED: WalkMode = WalkMode {
        suppress_resolution: true,
        ..WalkMode::NORMAL
    };

    /// For a `$(...)`/`(...)` substitution, which shares its enclosing job list's exact
    /// scope, and so every one of its flags too (confirmed by a real regression: `$t |
    /// where {($definition.starts_with("x"))} | count`, the parenthesized form of a
    /// `where` condition, was still wrongly rejected once the plain form was correctly
    /// suppressed).
    fn inherit(inherited: Inherited) -> WalkMode {
        WalkMode {
            skip_first_command_resolution: false,
            suppress_resolution: inherited.suppress_resolution,
            scope_chain_mutated: inherited.scope_chain_mutated,
            unknown_call_time: inherited.unknown_call_time,
        }
    }

    /// This job list's own flags, for passing on to whatever it recurses into.
    fn inherited(self) -> Inherited {
        Inherited {
            suppress_resolution: self.suppress_resolution,
            scope_chain_mutated: self.scope_chain_mutated,
            unknown_call_time: self.unknown_call_time,
        }
    }

    /// `self`, plus whatever the enclosing job list's own flags force on a closure body
    /// nested in it: a closure body nested inside an unknown-schema row-binding body (or
    /// an unknown-caller block) still runs in that outer body's scope, so it still sees
    /// the outer body's invisible bindings -- every bareword in it is exactly as
    /// unverifiable, and exactly as unsafe to bake, as one written directly in the outer
    /// body (`$t | each {for i=$(seq 1) {echo $definition}}` used to bake `$definition`
    /// to the global builtin -- see
    /// `tests/validate_carve_out_inside_suppressed_body_is_not_baked.crush`). Likewise
    /// anything nested inside an unknown-call-time closure has an unknown call time too.
    /// `scope_chain_mutated` is deliberately left alone: it's set by `walk_closure` for
    /// the body's own, new scope.
    fn with_inherited_suppression(self, inherited: Inherited) -> WalkMode {
        WalkMode {
            suppress_resolution: self.suppress_resolution || inherited.suppress_resolution,
            unknown_call_time: self.unknown_call_time || inherited.unknown_call_time,
            ..self
        }
    }
}

/// Who invokes a closure found in the tree, as far as this pass can tell -- which
/// decides both what it may see and what may be assumed about when it runs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Caller {
    /// One of `CarveOutCommands`'s allow-listed builtins (or a `match` arm), which runs
    /// it right away, synchronously, while the enclosing job list is still at this
    /// exact point, with no caller-supplied named arguments beyond the ones this pass
    /// models (`extra_seeds`). So its body sees exactly the names declared *so far*
    /// (strict, text-order visibility), and exactly the dynamic scope mutations that
    /// happened *so far*.
    Inline,
    /// Anything else: a closure stored with `:=`/`=`, put into a `dict.of`/`struct.of`
    /// member, attached to a class (`$Point.show = {...}`, a `__setattr__` call), passed
    /// to any command not on the allow-list, ... It may be called at any later time --
    /// after anything else in its enclosing scopes has run -- and, if it has no
    /// signature, with arbitrary caller-supplied named arguments. See `walk_closure`.
    Unknown,
}

/// The lexical chain of job lists that are real scopes, innermost first: the job list
/// currently being walked's own scope-owning list (for a `$(...)`/`(...)` substitution,
/// that's its enclosing list -- a substitution has no scope of its own), then the one
/// enclosing *that*, and so on up to the top level. Used to collect the declarations a
/// `Caller::Unknown` closure may see by the time it runs (`walk_closure`).
struct ScopeChain<'a> {
    jobs: &'a [Job],
    parent: Option<&'a ScopeChain<'a>>,
    /// The index, in `jobs`, of the job currently being walked -- kept up to date by
    /// `walk_jobs` while it walks `jobs` itself (never while walking a substitution that
    /// merely shares this chain), so a closure found anywhere inside that job knows
    /// which of `jobs`'s declarations come textually before it (see `walk_closure`).
    position: Cell<usize>,
}

/// Every `ValueDefinition` directly in `invocation` that may hold a nested job list: its
/// command position and every argument value.
fn invocation_values(invocation: &CommandInvocation) -> impl Iterator<Item = &ValueDefinition> {
    std::iter::once(invocation.command()).chain(invocation.arguments().iter().map(|a| &a.value))
}

/// Whether `jobs` -- a job list that is a real scope of its own -- contains a dynamic
/// scope mutation of that scope anywhere at all, regardless of position: a
/// `source`/`eval` call, a `var.use`, a spread declaration (`has_spread_argument`), or
/// any declaration inside a `$(...)`/`(...)` substitution (which declares into this same
/// scope, but isn't one of the top-level declarations a `Caller::Unknown` closure is
/// given visibility of -- see `collect_top_level_declarations`). Recurses into
/// substitutions (same scope), never into a closure body (a scope of its own -- what it
/// declares is never visible here).
fn scope_has_dynamic_mutation(jobs: &[Job], env: &Scope, ctx: &ValidationContext, inside_substitution: bool) -> bool {
    jobs.iter().flat_map(|job| job.commands()).any(|invocation| {
        let is_mutation = match as_declaration(invocation, env) {
            Some(DeclarationKind::Use) => true,
            Some(_) => inside_substitution || has_spread_argument(invocation),
            None => is_dynamic_scope_mutation(invocation.command(), &ctx.dynamic_scope_mutating_cmds, env),
        };
        is_mutation
            || invocation_values(invocation).any(|value| match value {
                ValueDefinition::JobDefinition(job) => {
                    scope_has_dynamic_mutation(std::slice::from_ref(job.as_ref()), env, ctx, true)
                }
                ValueDefinition::JobListDefinition(jobs, _) => scope_has_dynamic_mutation(jobs, env, ctx, true),
                _ => false,
            })
    })
}

/// Whether a `$crush.env` mutation (`env_mutating_cmds`) appears anywhere in `jobs`, at
/// any depth -- closure bodies included, since `$PATH` is process-global (see
/// `env_mutating_commands`).
fn tree_has_env_mutation(jobs: &[Job], env: &Scope, env_mutating_cmds: &[Command]) -> bool {
    fn value_has(value: &ValueDefinition, env: &Scope, cmds: &[Command]) -> bool {
        match value {
            ValueDefinition::ClosureDefinition { jobs, .. } | ValueDefinition::JobListDefinition(jobs, _) => {
                tree_has_env_mutation(jobs, env, cmds)
            }
            ValueDefinition::JobDefinition(job) => tree_has_env_mutation(std::slice::from_ref(job.as_ref()), env, cmds),
            ValueDefinition::GetAttr(parent, _) => value_has(parent, env, cmds),
            _ => false,
        }
    }
    jobs.iter().flat_map(|job| job.commands()).any(|invocation| {
        is_dynamic_scope_mutation(invocation.command(), env_mutating_cmds, env)
            || invocation_values(invocation).any(|value| value_has(value, env, env_mutating_cmds))
    })
}

/// Walks the body of `value_def` -- which must be a `ValueDefinition::ClosureDefinition`
/// -- in a fresh `TypeEnv` frame of its own, and returns it rebuilt around its
/// rewritten body (Task 7), or `None` if nothing in it changed. Every closure body this
/// pass recurses into goes through here; `caller` decides how:
///
/// - `Caller::Inline`: a strict frame (`enter_strict_child_with`), seeded with the
///   closure's own parameters plus `extra_seeds` (a `for` loop variable, a row's
///   columns, ...), walked with `base` (`NORMAL`/`MATCH_ARMS`/`SUPPRESSED`) plus whatever
///   the enclosing job list forces on it (`WalkMode::with_inherited_suppression`). Its
///   own `past_dynamic_scope_mutation` is seeded from the caller's *current* value: it
///   runs right here, so exactly the mutations walked so far have happened.
/// - `Caller::Unknown`: it may run at any later time, so:
///   - its frame gets the order-independent ("collected") tier,
///     `enter_collected_child`, seeded with every declaration anywhere in every job list
///     of its `scope_chain` (`collect_top_level_declarations`) -- so a sibling declared
///     *after* it is visible, as it will be by the time it's called (confirmed false
///     positive: `$Point.show = {|| helper}` followed by `$helper := ...` was rejected),
///     and a later declaration of a global's name keeps that global from being baked in
///     (confirmed wrong bake: `$Point.show = {|| files}` followed by `$files := ...`
///     kept calling the real `files`);
///   - its own `past_dynamic_scope_mutation` starts out `true` if any job list in its
///     scope chain contains a dynamic scope mutation *anywhere*
///     (`WalkMode::scope_chain_mutated`), even after it textually -- the same
///     confirmed wrong bake, with an `eval`/`source`/spread/substitution-nested
///     declaration doing the shadowing instead;
///   - a signature-less one is walked with `suppress_resolution` (see
///     `WalkMode::suppress_resolution`), since its caller may bind any name in it;
///   - and everything inside it is `unknown_call_time`.
///
/// Either way, nothing the body declares or mutates leaks back out: its own
/// `past_dynamic_scope_mutation` is a local copy (a real runtime child `Scope` sees what
/// its parent had already mutated when it was created, but can never mutate the parent
/// back), and its frame is popped once the body is done. Its body's own
/// `scope_chain_mutated` additionally includes its own body's own
/// `scope_has_dynamic_mutation`, for any `Caller::Unknown` closure nested in it in turn.
#[must_use]
fn walk_closure(
    value_def: &ValueDefinition,
    caller: Caller,
    base: WalkMode,
    extra_seeds: Vec<(AnyStr, Option<ValueType>)>,
    scope_chain: &ScopeChain,
    type_env: &mut TypeEnv,
    env: &Scope,
    ctx: &ValidationContext,
    inherited: Inherited,
    past_dynamic_scope_mutation: bool,
    errors: &mut Vec<ValidationError>,
) -> Option<ValueDefinition> {
    let ValueDefinition::ClosureDefinition { jobs, signature, .. } = value_def else {
        unreachable!("walk_closure called on a non-closure ValueDefinition")
    };
    let mut mode = base.with_inherited_suppression(inherited);
    let mut own_past_dynamic_scope_mutation = past_dynamic_scope_mutation;
    match caller {
        Caller::Inline => {
            let mut seeds = closure_param_seeds(signature, type_env, env);
            seeds.extend(extra_seeds);
            enter_strict_child_seeded(type_env, seeds);
        }
        Caller::Unknown => {
            own_past_dynamic_scope_mutation |= inherited.scope_chain_mutated;
            mode.unknown_call_time = true;
            if signature.is_none() {
                mode.suppress_resolution = true;
            }
            // The types of the collected declarations are derived as of this closure's
            // own (unknown) call time.
            type_env.set_globals_untrusted(own_past_dynamic_scope_mutation);
            // Outermost scope first, so a nearer scope's declaration of the same name
            // wins; the closure's own parameters last, since they're nearer still (the
            // innermost, most locally-meaningful binding, exactly like real parameter
            // shadowing).
            let mut levels = Vec::new();
            let mut level = Some(scope_chain);
            while let Some(l) = level {
                levels.push(l.jobs);
                level = l.parent;
            }
            let mut collected = Vec::new();
            for (depth, level_jobs) in levels.iter().enumerate().rev() {
                let declarations = collect_top_level_declarations(level_jobs, type_env, env);
                if depth == 0 {
                    // A declaration's type is only what this closure will see when the
                    // name is declared exactly once in this list, and textually before
                    // the closure: one declared after it may not have run yet when the
                    // closure is called (the name may still mean something else, e.g. a
                    // global), and one declared more than once (`$var.unset "x"` then
                    // `$x := ...` again) may be either. Either way the name stays
                    // locally bound -- it must still resolve -- just with an unknown
                    // type, so nothing type-dependent is checked against it (confirmed
                    // false positive: `$x := "abc"; $run := {|| timeout 5s {|| echo
                    // $($x.upper)}; $x := 1}` rejected `.upper` for an integer).
                    let position = scope_chain.position.get();
                    let mut counts: std::collections::HashMap<AnyStr, usize> = std::collections::HashMap::new();
                    for (name, _, _) in &declarations {
                        *counts.entry(name.clone()).or_default() += 1;
                    }
                    collected.extend(declarations.into_iter().map(|(name, ty, job_idx)| {
                        let ty = if job_idx < position && counts[&name] == 1 { ty } else { None };
                        (name, ty)
                    }));
                } else {
                    // An enclosing scope's declaration may have been typed against a
                    // frame this walk isn't in any more -- only its name is trusted.
                    collected.extend(declarations.into_iter().map(|(name, _, _)| (name, None)));
                }
            }
            collected.extend(closure_param_seeds(signature, type_env, env));
            collected.extend(extra_seeds);
            type_env.enter_collected_child(collected);
        }
    }
    mode.scope_chain_mutated = inherited.scope_chain_mutated || scope_has_dynamic_mutation(jobs, env, ctx, false);
    let body_chain = ScopeChain {
        jobs,
        parent: Some(scope_chain),
        position: Cell::new(0),
    };
    let new_jobs = walk_jobs(
        jobs,
        &body_chain,
        type_env,
        env,
        ctx,
        mode,
        &mut own_past_dynamic_scope_mutation,
        errors,
    );
    type_env.exit_child();
    new_jobs.map(|new_jobs| rewrite::with_closure_jobs(value_def, new_jobs))
}

/// Recurses into `value_def` if (and only if) it's a closure or a substitution --
/// `ValueDefinition::ClosureDefinition`/`JobDefinition`/`JobListDefinition` -- or bakes
/// it in if it's a bareword/`GetAttr` reference (Task 7). The default handling for every
/// argument value, declared value and command position not covered by one of the
/// carve-outs' own special handling of their body arguments.
///
/// A `ClosureDefinition` is walked by `walk_closure`, as called by `caller` -- almost
/// always `Caller::Unknown`: only a carve-out's own body arguments (and a `match` arm's
/// arguments) are known to be invoked inline.
///
/// A `JobDefinition`/`JobListDefinition` (a `$(...)`/`(...)` substitution), by contrast,
/// walks in the *same* frame, with no push/pop at all -- a substitution introduces no
/// new scope of its own -- and for exactly that reason also shares the *same*
/// `past_dynamic_scope_mutation` as whatever's recursing into it here, via
/// `past_dynamic_scope_mutation`'s own `&mut bool`: an `eval`/`source` call lexically
/// inside a substitution is, scope-wise, no different from one written directly in the
/// enclosing job list at that same point, and a mutation must flow both ways -- in, so
/// an earlier `eval`/`source` in the enclosing list already suppresses unresolved
/// barewords inside the substitution too, and back out, so one found *inside* the
/// substitution keeps suppressing them in the rest of the enclosing list afterward
/// (confirmed by a real regression: `tests/closure_arguments.crush`'s own
/// `eval $src` followed by `$($restored_complex ...)`, a substitution, not a closure).
/// It shares the enclosing list's `scope_chain` and every `WalkMode` flag for the same
/// reason (`WalkMode::inherit`). A literal has nothing to recurse into and is left
/// alone; a bareword or `GetAttr` has nothing to recurse into either, but is where
/// Task 7's permanent early-binding happens (`rewrite::bake_reference`, gated by
/// `may_bake`).
///
/// Returns the rewritten `value_def` (Task 7) -- a closure/substitution rebuilt around
/// its rewritten body, or a baked-in reference -- or `None` if nothing changed.
#[must_use]
fn recurse_into_argument_value(
    value_def: &ValueDefinition,
    caller: Caller,
    scope_chain: &ScopeChain,
    type_env: &mut TypeEnv,
    env: &Scope,
    ctx: &ValidationContext,
    inherited: Inherited,
    past_dynamic_scope_mutation: &mut bool,
    errors: &mut Vec<ValidationError>,
) -> Option<ValueDefinition> {
    match value_def {
        ValueDefinition::ClosureDefinition { .. } => walk_closure(
            value_def,
            caller,
            WalkMode::NORMAL,
            Vec::new(),
            scope_chain,
            type_env,
            env,
            ctx,
            inherited,
            *past_dynamic_scope_mutation,
            errors,
        ),
        ValueDefinition::JobDefinition(job) => walk_jobs(
            std::slice::from_ref(job.as_ref()),
            scope_chain,
            type_env,
            env,
            ctx,
            WalkMode::inherit(inherited),
            past_dynamic_scope_mutation,
            errors,
        )
        .map(|new_jobs| {
            // `walk_jobs` always returns exactly one rewritten job per input job --
            // here, exactly one.
            let new_job = new_jobs
                .into_iter()
                .next()
                .expect("walk_jobs returned no job for a one-job input");
            ValueDefinition::JobDefinition(Arc::new(new_job))
        }),
        ValueDefinition::JobListDefinition(jobs, source) => walk_jobs(
            jobs,
            scope_chain,
            type_env,
            env,
            ctx,
            WalkMode::inherit(inherited),
            past_dynamic_scope_mutation,
            errors,
        )
        .map(|new_jobs| ValueDefinition::JobListDefinition(Arc::from(new_jobs), source.clone())),
        ValueDefinition::Identifier(_, _) | ValueDefinition::GetAttr(_, _) => {
            // Permanent early-binding (Task 7) -- see `may_bake` for exactly when this
            // is allowed, and `rewrite::bake_reference` for what it does.
            if may_bake(inherited, *past_dynamic_scope_mutation) {
                rewrite::bake_reference(value_def, type_env, env)
            } else {
                None
            }
        }
        // A literal (the common case), or an already-baked reference (only if an
        // already-rewritten tree were ever walked again) -- nothing to recurse into or bake.
        ValueDefinition::Value(_, _) | ValueDefinition::Bound { .. } => None,
    }
}

/// One-level scan of `jobs`'s own top-level `CommandInvocation`s (`Job::commands()`,
/// never recursing into any argument's own nested closure/substitution) for every
/// `var.let`/`var.let_destructure` target and its statically-known type, in whatever
/// order they appear in `jobs`, each with the index of the job declaring it -- *not*
/// filtered to only names declared so far. Used to
/// seed `TypeEnv::enter_collected_child` for a `Caller::Unknown` closure (see
/// `walk_closure`), so that closure's body can see every sibling declared anywhere in
/// the same enclosing job list, regardless of whether that sibling's own declaration
/// happens to appear earlier or later in the script's text (see
/// `tests/validate_sibling_closures_call_each_other.crush`). Deliberately does not
/// recurse into a further nested `ClosureDefinition` while scanning -- only *this* job
/// list's own, immediate declarations count as "the enclosing level's own
/// declarations"; a name declared inside some other nested closure is a different,
/// inner scope entirely, never visible here regardless of order. (A declaration nested
/// inside a substitution *is* in this same scope, but is treated as a dynamic scope
/// mutation instead -- see `scope_has_dynamic_mutation`.)
fn collect_top_level_declarations(
    jobs: &[Job],
    type_env: &TypeEnv,
    env: &Scope,
) -> Vec<(AnyStr, Option<ValueType>, usize)> {
    let mut result = Vec::new();
    for (job_idx, job) in jobs.iter().enumerate() {
        for invocation in job.commands() {
            match as_declaration(invocation, env) {
                Some(DeclarationKind::Let(pairs)) => {
                    for (name, value_def) in pairs {
                        let ty = static_type_of(&value_def, type_env, env);
                        result.push((name, ty, job_idx));
                    }
                }
                Some(DeclarationKind::LetDestructure(names, _value)) => {
                    for name in names {
                        result.push((name, None, job_idx));
                    }
                }
                _ => {}
            }
        }
    }
    result
}

/// The `match` carve-out (Step 5): recurses into every argument of a `CommandInvocation`
/// already identified (`classify_invocation`) as a real call to `global.control.match`.
/// `match`'s own body argument is a `ClosureDefinition` whose jobs are its arms -- each
/// arm is a single `CommandInvocation` (enforced at runtime by `match`'s own body,
/// `src/builtins/control/match.rs`) whose *command* position is the arm's bare keyword
/// (`case`/`any`/`is`/`default`), read directly off the raw AST there rather than
/// resolved as a real command or variable the same way this pass otherwise would --
/// so, walking that body, `walk_jobs` must be told (`WalkMode::MATCH_ARMS`) to leave
/// every arm's own first command position alone, while every other part of each arm
/// (its value/stream/type argument, and its own body closure, `Caller::Inline` -- see
/// `walk_jobs`) still gets walked completely normally. `match`'s one other argument
/// (`subject`) is never itself a closure, so it always falls through to the plain
/// handling.
#[must_use]
fn handle_match_body(
    invocation: &CommandInvocation,
    scope_chain: &ScopeChain,
    type_env: &mut TypeEnv,
    env: &Scope,
    ctx: &ValidationContext,
    inherited: Inherited,
    past_dynamic_scope_mutation: &mut bool,
    errors: &mut Vec<ValidationError>,
) -> Vec<Option<ValueDefinition>> {
    invocation
        .arguments()
        .iter()
        .map(|arg| {
            if let ValueDefinition::ClosureDefinition { .. } = &arg.value {
                walk_closure(
                    &arg.value,
                    Caller::Inline,
                    WalkMode::MATCH_ARMS,
                    Vec::new(),
                    scope_chain,
                    type_env,
                    env,
                    ctx,
                    inherited,
                    *past_dynamic_scope_mutation,
                    errors,
                )
            } else {
                recurse_into_argument_value(
                    &arg.value,
                    Caller::Unknown,
                    scope_chain,
                    type_env,
                    env,
                    ctx,
                    inherited,
                    past_dynamic_scope_mutation,
                    errors,
                )
            }
        })
        .collect()
}

/// The `for` carve-out (Step 6): recurses into every argument of a `CommandInvocation`
/// already identified as a real call to `global.control.for`. `for`'s own loop-variable
/// name is read directly off its *named* argument's own name (`ArgumentType::Named`,
/// `#[named()] iterator: OrderedStringMap<Value>` in `src/builtins/control/for.rs`) --
/// never its value, which is the stream being iterated, not the loop variable itself.
/// `for`'s one `#[unnamed()]` argument is its body `ClosureDefinition`, walked as
/// `Caller::Inline` with that loop variable name seeded with an unknown (`None`) type
/// (its real type depends on the, not statically known, stream `for` iterates). The
/// iterator's own (named) argument value -- almost always a substitution like
/// `$(seq 1 4)` -- gets the plain handling, same as any other argument that happens to
/// not be `for`'s own body.
#[must_use]
fn handle_for_body(
    invocation: &CommandInvocation,
    scope_chain: &ScopeChain,
    type_env: &mut TypeEnv,
    env: &Scope,
    ctx: &ValidationContext,
    inherited: Inherited,
    past_dynamic_scope_mutation: &mut bool,
    errors: &mut Vec<ValidationError>,
) -> Vec<Option<ValueDefinition>> {
    let loop_var = invocation.arguments().iter().find_map(|arg| match &arg.argument_type {
        ArgumentType::Named(name) => Some(name.text()),
        _ => None,
    });
    invocation
        .arguments()
        .iter()
        .map(|arg| {
            if matches!(arg.argument_type, ArgumentType::Unnamed)
                && matches!(arg.value, ValueDefinition::ClosureDefinition { .. })
            {
                walk_closure(
                    &arg.value,
                    Caller::Inline,
                    WalkMode::NORMAL,
                    loop_var.iter().map(|name| (name.clone(), None)).collect(),
                    scope_chain,
                    type_env,
                    env,
                    ctx,
                    inherited,
                    *past_dynamic_scope_mutation,
                    errors,
                )
            } else {
                recurse_into_argument_value(
                    &arg.value,
                    Caller::Unknown,
                    scope_chain,
                    type_env,
                    env,
                    ctx,
                    inherited,
                    past_dynamic_scope_mutation,
                    errors,
                )
            }
        })
        .collect()
}

/// Whether `pipe_input`'s own column types are statically known -- `Known` of a
/// `Table`/`TableInputStream`/`TableOutputStream`, the three table-shaped
/// `ValueType`s, each carrying the same `Vec<ColumnType>` (see
/// `handle_row_binding_body`'s own doc comment for what this feeds into).
fn known_columns(pipe_input: &PipeInputType) -> Option<&Vec<ColumnType>> {
    match pipe_input {
        PipeInputType::Known(ValueType::Table(cols))
        | PipeInputType::Known(ValueType::TableInputStream(cols))
        | PipeInputType::Known(ValueType::TableOutputStream(cols)) => Some(cols),
        _ => None,
    }
}

/// The row-binding carve-out (Step 6, generalized beyond `where` in the task-6 fix
/// round): recurses into every argument of a `CommandInvocation` already identified
/// (`classify_invocation`) as a real call to `global.stream.where`/`each`/`select`/
/// `fold`/`any_match`/`all_match`, given `pipe_input` -- the `PipeInputType` flowing
/// into *this* invocation specifically, from `checks::compute_pipe_inputs` (see that
/// function's own doc comment for why it has to be computed by the caller, not here).
/// Each of these six commands injects the upstream row's own columns into whatever
/// closure argument(s) it's given, as plain named arguments by column name -- confirmed
/// by reading `where.rs`'s own `evaluate`, and the equivalent `run`/`accumulate`/
/// `evaluate` helpers in `each.rs`/`fold.rs`/`predicate.rs`, each building
/// `Argument::named(column_name, cell, ...)` from the input row the same way; `select`
/// (`select.rs`) does the same per computed-column closure, just without its own
/// single, dedicated helper function. Each binding is referenced *with* a `$` sigil
/// like any other variable, not bareword like `for`'s loop variable.
///
/// Every `ClosureDefinition`-valued argument found (there can be more than one --
/// `select foo={...} bar={...}` has two) is walked as `Caller::Inline`: if
/// `pipe_input`'s columns are statically known (`known_columns`), each is seeded into
/// that closure's own fresh frame as `(name, Some(cell_type))`, so a genuinely unlisted
/// column reference still gets correctly flagged -- this carve-out only ever adds
/// knowledge, it never suppresses it when there's real knowledge to seed. `extra_seeds`
/// (just `["acc"]` for `fold`, empty for the rest -- see `CarveOutKind::RowBinding`'s
/// own doc comment) is seeded alongside the columns, with an unknown (`None`) type,
/// regardless of whether the columns themselves are known. If the columns aren't
/// statically known, there is nothing safe to seed for them, and no story to tell any
/// bareword inside the body apart from a real column reference versus a genuine typo --
/// so the body is walked with `WalkMode::SUPPRESSED`.
///
/// `past_dynamic_scope_mutation`'s own suppression would *not* be enough here on its
/// own: a name this body's own column binding shadows at runtime may still resolve,
/// right now, to some unrelated, real global of the same name *through a path that
/// suppression doesn't cover* -- `jobs`'s own `definition` column versus the real,
/// global `definition` builtin, confirmed by a real regression,
/// `tests/command_substitution_has_parent_job.crush`'s `$definition.starts_with ...`,
/// wrongly typed as a `command` and flagged `starts_with` as a missing field.
/// `WalkMode::SUPPRESSED` instead skips every check for this job list's own
/// invocations, which is the only way to correctly leave every bareword in an
/// unknown-schema body alone, `GetAttr` included.
///
/// Every non-`ClosureDefinition` argument (`select`'s own copy-field names, `fold`'s
/// `initial`, ...) falls through to `recurse_into_argument_value`'s plain handling.
#[must_use]
fn handle_row_binding_body(
    invocation: &CommandInvocation,
    pipe_input: &PipeInputType,
    extra_seeds: &[&'static str],
    scope_chain: &ScopeChain,
    type_env: &mut TypeEnv,
    env: &Scope,
    ctx: &ValidationContext,
    inherited: Inherited,
    past_dynamic_scope_mutation: &mut bool,
    errors: &mut Vec<ValidationError>,
) -> Vec<Option<ValueDefinition>> {
    let columns = known_columns(pipe_input);
    invocation
        .arguments()
        .iter()
        .map(|arg| {
            if let ValueDefinition::ClosureDefinition { .. } = &arg.value {
                let mut seeds: Vec<(AnyStr, Option<ValueType>)> =
                    extra_seeds.iter().map(|name| (AnyStr::from(*name), None)).collect();
                let base = match columns {
                    Some(cols) => {
                        for col in cols {
                            seeds.push((col.name_any().clone(), Some(col.cell_type.clone())));
                        }
                        WalkMode::NORMAL
                    }
                    None => WalkMode::SUPPRESSED,
                };
                walk_closure(
                    &arg.value,
                    Caller::Inline,
                    base,
                    seeds,
                    scope_chain,
                    type_env,
                    env,
                    ctx,
                    inherited,
                    *past_dynamic_scope_mutation,
                    errors,
                )
            } else {
                recurse_into_argument_value(
                    &arg.value,
                    Caller::Unknown,
                    scope_chain,
                    type_env,
                    env,
                    ctx,
                    inherited,
                    past_dynamic_scope_mutation,
                    errors,
                )
            }
        })
        .collect()
}

/// Whether a bareword/`GetAttr` reference reached right now may be permanently baked
/// in (Task 7, `rewrite::bake_reference`) at all -- before even asking whether it
/// resolves through a read-only frame. Two things rule it out, each because the frame
/// `Scope::get_with_read_only_origin` would report *now* is no longer guaranteed to be
/// the frame that answers the same lookup at runtime:
///
/// - `suppress_resolution`: an unknown-schema row-binding body (see
///   `handle_row_binding_body`), or a signature-less closure whose caller is unknown
///   (`Caller::Unknown`). At runtime the row's own columns -- or the caller's named
///   arguments -- are bound as plain variables in that body's scope, a frame *nearer*
///   than any global one, and one this pass can't see the names of -- so a bareword
///   that resolves to some read-only global right now may well be one of them at
///   runtime instead (the confirmed `$definition` column versus the global `definition`
///   builtin, see `tests/validate_row_binding_column_shadowing_global_not_baked.crush`;
///   `$f := {echo $type}; $f type=3`, see
///   `tests/validate_block_named_argument_is_not_baked.crush`). Baking it would not
///   merely lose precision, it would silently replace the binding with the global.
/// - `past_dynamic_scope_mutation`: a `source`/`eval`/`var.use` call or spread
///   declaration earlier in this same job list (or inherited from an enclosing one),
///   or -- for a closure whose call time is unknown -- anywhere in its scope chain at
///   all (see `walk_closure`). `source`/`eval` declare into an ordinary *writable*
///   frame, never into a read-only one -- but the frame they declare into is the
///   *current* one, which `Scope::get` checks *before* walking up to the read-only
///   root, so a name they declare (`eval "$files := ..."`) still shadows the read-only
///   global that this pass would otherwise bake in. `var.use` likewise puts a new scope
///   in the current frame's `uses` chain, also consulted before `parent_scope`. Left as
///   an ordinary, dynamically-resolved reference instead, exactly as before Task 7 (see
///   `tests/validate_eval_shadow_is_not_baked.crush`,
///   `tests/validate_stored_closure_later_shadow_is_not_baked.crush`).
///
/// `ctx.env_mutated` (a `$crush.env` mutation) is deliberately *not* a reason: it only
/// changes what `$PATH` resolves an *unresolvable* bareword to, never what a `Scope`
/// lookup returns -- and a reference is only ever baked when its `Scope` lookup
/// succeeds, which at runtime also wins before `$PATH` is ever consulted
/// (`command_invocation.rs`'s `eval_command_definition` only falls back to an external
/// command once scope lookup has failed).
fn may_bake(inherited: Inherited, past_dynamic_scope_mutation: bool) -> bool {
    !inherited.suppress_resolution && !past_dynamic_scope_mutation
}

/// Bakes in (Task 7) a declaration invocation's own command position -- a
/// directly-written `$var.let x=1`/`$var.use $fs`'s `$var.let`/`$var.use` `GetAttr` chain
/// (the `:=`/`=` sugar's command position is already a pre-resolved
/// `ValueDefinition::Value`, so `rewrite::bake_reference` leaves it alone). A
/// declaration's command position is never a closure or substitution, so this only ever
/// needs the bake itself, not `recurse_into_argument_value`'s recursion.
#[must_use]
fn bake_declaration_command(
    invocation: &CommandInvocation,
    type_env: &TypeEnv,
    env: &Scope,
    mode: WalkMode,
    past_dynamic_scope_mutation: bool,
) -> Option<ValueDefinition> {
    if may_bake(mode.inherited(), past_dynamic_scope_mutation) {
        rewrite::bake_reference(invocation.command(), type_env, env)
    } else {
        None
    }
}

/// Whether `invocation` -- already identified as a `var.let`/`var.set`/destructuring
/// declaration -- carries an `@ $list`/`@@ $dict` spread argument, which declares
/// names only known at runtime (`$var.let @@ $d` declares one variable per key of
/// `$d`). `declare::named_pairs` can only ever see literally-written `name=value` pairs,
/// so such a declaration is treated exactly like a `source`/`eval` call instead: from
/// this point on in this job list, an unresolved bareword isn't flagged and nothing is
/// early-bound (see `may_bake`) -- any name might now be shadowed by one of the spread's
/// keys (see `tests/validate_spread_declaration_is_dynamic_scope_mutation.crush`).
///
/// A declaration builtin reached through an *alias* (`$l := $var.let; $l files=...`)
/// is a related, deliberately-accepted gap: `as_declaration` only recognizes the real
/// `var.*` commands written directly (or via the `:=` sugar), so such a call is just an
/// ordinary invocation to this pass -- its declared names are invisible to it, and a
/// later reference to one may still be (wrongly) early-bound. Contrived enough not to be
/// worth tracking value flow for.
fn has_spread_argument(invocation: &CommandInvocation) -> bool {
    invocation
        .arguments()
        .iter()
        .any(|arg| matches!(arg.argument_type, ArgumentType::ArgumentList | ArgumentType::ArgumentDict))
}

/// The index, in `invocation.arguments()`, of every *named* argument, in order --
/// exactly the arguments (and the order) `declare::named_pairs` builds a
/// `DeclarationKind::Let`/`Set`'s own `(name, value)` pairs from, so zipping the two
/// maps each pair back onto the argument it was cloned from, for Task 7's rewrite.
fn named_argument_indices(invocation: &CommandInvocation) -> Vec<usize> {
    invocation
        .arguments()
        .iter()
        .enumerate()
        .filter(|(_, arg)| matches!(arg.argument_type, ArgumentType::Named(_)))
        .map(|(idx, _)| idx)
        .collect()
}

/// The index, in `invocation.arguments()`, of a `var.let_destructure`/
/// `var.set_destructure` call's own `value` argument -- the last one named `value`,
/// matching `declare::destructure_names_and_value`'s own (last-one-wins) choice of
/// which argument a `DeclarationKind::LetDestructure`/`SetDestructure`'s value was
/// cloned from.
fn destructure_value_index(invocation: &CommandInvocation) -> Option<usize> {
    invocation
        .arguments()
        .iter()
        .rposition(|arg| matches!(&arg.argument_type, ArgumentType::Named(name) if name.text() == "value"))
}

/// This pass's single recursive job-list walker -- every entry point funnels through
/// here: `validate`'s own top-level call, and every recursive call this function makes
/// into itself for a closure body (`walk_closure`), a `$(...)`/`(...)` substitution
/// body, and the `match`/`for`/row-binding carve-outs' own bodies
/// (`handle_match_body`/`handle_for_body`/`handle_row_binding_body`, each called from the
/// `None` arm below once `classify_invocation` identifies the invocation). Mutates
/// `type_env`/`errors` in place, and returns `jobs` rewritten (Task 7) -- exactly one
/// output job per input job, in order -- or `None` if nothing in `jobs`, at any depth,
/// was rewritten. Every recursive call this function (directly or through its helpers)
/// makes returns the same way and is threaded back into the rebuilt invocation/job here,
/// never discarded; each such function is `#[must_use]` so a dropped result is a
/// compiler warning. Never pushes/pops a `TypeEnv` frame itself for `jobs` as a whole --
/// that's always done by whichever *caller* decided this particular recursion needed a
/// fresh frame (and which kind).
///
/// `scope_chain`: see `ScopeChain` -- for a substitution, its enclosing list's chain;
/// otherwise a chain whose innermost level is `jobs` itself.
///
/// `mode` (see `WalkMode`): `mode.skip_first_command_resolution` is true only when
/// `jobs` is itself a `match` body, where each arm's first command position is a
/// keyword, not a real command or variable (see `handle_match_body`).
/// `mode.suppress_resolution` skips `resolve_command`, argument checking, pipe-type
/// errors and `=` type-locking entirely for every invocation in `jobs` (though
/// recursion into nested closures/substitutions still happens normally, carrying this
/// same value forward), and rules out baking (`may_bake`). Unlike
/// `past_dynamic_scope_mutation` below, it isn't something that becomes true partway
/// through a job list -- it's decided once, by the caller, because *every* bareword in
/// such a body is equally unverifiable from the very first invocation onward.
///
/// `past_dynamic_scope_mutation`: the live `source`/`eval`/`var.use`/spread-declaration
/// flag for *this* job list (see `validate`'s own doc comment on why this exists at all
/// -- and on why a `$crush.env` mutation is handled by a *separate*, validate()-call-wide
/// mechanism, `ctx.env_mutated`, ORed in below rather than folded into this same flag).
/// Once true, it suppresses `resolve_command`'s unresolved-bareword fallback error,
/// rules out baking (`may_bake`), and makes `type_env` stop trusting the real `Scope`'s
/// current answer for any name it has no binding of its own for
/// (`TypeEnv::globals_untrusted` -- a name `eval` just declared may have shadowed a
/// global of an entirely different type). Passed as a `&mut bool` rather than a plain
/// seed so that a `$(...)`/`(...)` substitution -- which shares this very same job
/// list's scope -- can be handed the *same* `&mut bool` and have its own mutations (and
/// the enclosing list's mutations before it) flow both ways, exactly as if it had been
/// written inline. A closure body, by contrast, is a real new scope: `walk_closure`
/// gives it its own local copy, seeded from (but never written back to) the caller's own
/// value -- so a `source`/`eval` call *inside* one closure body never suppresses
/// anything in a sibling closure body processed afterward, or leaks back out into the
/// enclosing scope once the closure returns.
#[must_use]
fn walk_jobs(
    jobs: &[Job],
    scope_chain: &ScopeChain,
    type_env: &mut TypeEnv,
    env: &Scope,
    ctx: &ValidationContext,
    mode: WalkMode,
    past_dynamic_scope_mutation: &mut bool,
    errors: &mut Vec<ValidationError>,
) -> Option<Vec<Job>> {
    let mut new_jobs: Vec<Option<Job>> = Vec::with_capacity(jobs.len());
    let owns_scope_chain_level = std::ptr::eq(jobs.as_ptr(), scope_chain.jobs.as_ptr());
    for (job_idx, job) in jobs.iter().enumerate() {
        if owns_scope_chain_level {
            scope_chain.position.set(job_idx);
        }
        type_env.set_globals_untrusted(*past_dynamic_scope_mutation);
        // Pipe-type-compatibility validation (Task 5) and, as of Task 6, the per-stage
        // `PipeInputType`s the row-binding carve-out needs (see
        // `handle_row_binding_body`) are both computed together, up front, for this job
        // -- safe to do before this job's own commands loop below despite mirroring
        // Task 5's original "after" timing, since a job whose commands loop actually
        // mutates `type_env` (i.e. one that's itself a `var.let`/etc. declaration,
        // detected below) is always a single-command job with an already-fully-resolved
        // `Value::Command` in command position (see `declare`'s own doc comment) --
        // `compute_pipe_inputs` already treats that case as fully unresolved either way,
        // so computing it before or after this job's own single command makes no
        // difference there. In a suppressed body any command name may be one of the
        // body's invisible bindings, so its errors are discarded there.
        let (pipe_inputs, _) = if mode.suppress_resolution {
            checks::compute_pipe_inputs(job, type_env, env, &mut Vec::new())
        } else {
            checks::compute_pipe_inputs(job, type_env, env, errors)
        };

        let mut new_commands: Vec<Option<CommandInvocation>> = Vec::with_capacity(job.commands().len());
        for (idx, invocation) in job.commands().iter().enumerate() {
            // Re-synced per invocation: a substitution walked as part of an earlier
            // invocation in this job may have just set `past_dynamic_scope_mutation`,
            // and a closure body walked since then left its own value behind.
            type_env.set_globals_untrusted(*past_dynamic_scope_mutation);
            let is_arm_keyword_position = mode.skip_first_command_resolution && idx == 0;

            // Task 7: every arm below fills in `new_command` (a rewritten command
            // position, if any) and `new_arguments` (exactly one entry per
            // `invocation.arguments()` entry, in order) -- rebuilt into a new
            // `CommandInvocation` after the `match` only if anything changed.
            let mut new_command: Option<ValueDefinition> = None;
            let mut new_arguments: Vec<Option<ValueDefinition>> = vec![None; invocation.arguments().len()];

            let declaration = as_declaration(invocation, env);
            // Checked now, acted on only once this invocation's own values have been
            // walked below (they're evaluated before the declaration takes effect) --
            // see `has_spread_argument`.
            let is_spread_declaration = matches!(
                declaration,
                Some(
                    DeclarationKind::Let(_)
                        | DeclarationKind::Set(_)
                        | DeclarationKind::LetDestructure(_, _)
                        | DeclarationKind::SetDestructure(_, _)
                )
            ) && has_spread_argument(invocation);

            match declaration {
                // Type-locking (`Let`/`Set` below) stays fully active even after
                // `past_dynamic_scope_mutation` becomes true -- unlike bareword/command
                // resolution, it's never suppressed by it. This is technically not
                // airtight (a sourced/eval'd file could `$var.unset`+redeclare a name
                // this script already tracks, with a different type, invisibly to this
                // pass), but that's a deliberately contrived case not worth the extra
                // complexity of suppressing type-locking too; left as-is.
                Some(DeclarationKind::Let(pairs)) => {
                    new_command = bake_declaration_command(invocation, type_env, env, mode, *past_dynamic_scope_mutation);
                    for (name, value_def) in &pairs {
                        // In a suppressed body, `name` may be one of the body's own
                        // invisible bindings rather than the outer variable `type_env`
                        // knows about -- same reasoning as `Set`'s own presence check
                        // below. `declared_in_current_frame`, not `lookup`: redeclaring
                        // a name that only shadows an *enclosing* frame is a new, inner
                        // scope and legal at runtime (`Scope::declare`'s own check is
                        // local-only) -- only the exact same frame matters here. A
                        // `$var.unset` of this name earlier in this same frame already
                        // cleared it via `TypeEnv::undeclare`, so declare/unset/declare
                        // again is not flagged.
                        if !mode.suppress_resolution && type_env.declared_in_current_frame(name.as_ref()) {
                            errors.push(ValidationError::new(
                                format!(
                                    "Tried to declare variable {}, but it already exists. Use `$var.unset \"{}\"` first if you want to redeclare it.",
                                    name, name
                                ),
                                value_def.source(),
                            ));
                        }
                        let ty = static_type_of(value_def, type_env, env);
                        type_env.declare(name.clone(), ty);
                    }
                    for ((_, value_def), arg_idx) in pairs.iter().zip(named_argument_indices(invocation)) {
                        new_arguments[arg_idx] = recurse_into_argument_value(
                            value_def,
                            Caller::Unknown,
                            scope_chain,
                            type_env,
                            env,
                            ctx,
                            mode.inherited(),
                            past_dynamic_scope_mutation,
                            errors,
                        );
                    }
                }
                Some(DeclarationKind::Set(pairs)) => {
                    new_command = bake_declaration_command(invocation, type_env, env, mode, *past_dynamic_scope_mutation);
                    // In a suppressed body, `name` may be one of the body's own
                    // invisible bindings rather than the outer variable `type_env` knows.
                    if !mode.suppress_resolution {
                        for (name, value_def) in &pairs {
                            if let Some(Some(existing_ty)) = type_env.lookup(name.as_ref()) {
                                if let Some(new_ty) = static_type_of(value_def, type_env, env) {
                                    if *existing_ty != new_ty {
                                        errors.push(ValidationError::new(
                                            format!(
                                                "Type mismatch when reassigning variable {}. Use `$var.unset \"{}\"` to remove the old variable if you want to reassign it.",
                                                name, name
                                            ),
                                            value_def.source(),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    for ((_, value_def), arg_idx) in pairs.iter().zip(named_argument_indices(invocation)) {
                        new_arguments[arg_idx] = recurse_into_argument_value(
                            value_def,
                            Caller::Unknown,
                            scope_chain,
                            type_env,
                            env,
                            ctx,
                            mode.inherited(),
                            past_dynamic_scope_mutation,
                            errors,
                        );
                    }
                }
                Some(DeclarationKind::LetDestructure(names, value)) => {
                    new_command = bake_declaration_command(invocation, type_env, env, mode, *past_dynamic_scope_mutation);
                    // The shared value's type can't be attributed to any one of these
                    // names without real value-flow analysis (out of scope here) -- so
                    // every name is declared with an unknown (`None`) type. This still
                    // correctly prevents a later, same-named reference from being
                    // wrongly early-bound to an enclosing/global name instead.
                    for name in names {
                        // Same reasoning (and same suppress_resolution/current-frame-only
                        // gating) as `Let`'s own check above -- see its comment.
                        if !mode.suppress_resolution && type_env.declared_in_current_frame(name.as_ref()) {
                            errors.push(ValidationError::new(
                                format!(
                                    "Tried to declare variable {}, but it already exists. Use `$var.unset \"{}\"` first if you want to redeclare it.",
                                    name, name
                                ),
                                value.source(),
                            ));
                        }
                        type_env.declare(name, None);
                    }
                    let new_value = recurse_into_argument_value(
                        &value,
                        Caller::Unknown,
                        scope_chain,
                        type_env,
                        env,
                        ctx,
                        mode.inherited(),
                        past_dynamic_scope_mutation,
                        errors,
                    );
                    if let Some(arg_idx) = destructure_value_index(invocation) {
                        new_arguments[arg_idx] = new_value;
                    }
                }
                Some(DeclarationKind::SetDestructure(_names, value)) => {
                    new_command = bake_declaration_command(invocation, type_env, env, mode, *past_dynamic_scope_mutation);
                    // Same reasoning as `LetDestructure` -- the shared value's type
                    // can't be attributed to any one name, so no type-lock check is
                    // possible here. Unlike `Set`, there's deliberately no presence
                    // check either: a name `type_env.lookup` doesn't know about could
                    // just as well be a pre-existing global this script never
                    // declared itself (exactly the same reasoning `Set`'s own
                    // `lookup`-returns-`None` case already relies on) -- treating
                    // that as an error would be a real false positive, not reduced
                    // coverage, so there is genuinely nothing safe to act on here.
                    let new_value = recurse_into_argument_value(
                        &value,
                        Caller::Unknown,
                        scope_chain,
                        type_env,
                        env,
                        ctx,
                        mode.inherited(),
                        past_dynamic_scope_mutation,
                        errors,
                    );
                    if let Some(arg_idx) = destructure_value_index(invocation) {
                        new_arguments[arg_idx] = new_value;
                    }
                }
                Some(DeclarationKind::Use) => {
                    new_command = bake_declaration_command(invocation, type_env, env, mode, *past_dynamic_scope_mutation);
                    for (arg_idx, arg) in invocation.arguments().iter().enumerate() {
                        new_arguments[arg_idx] = recurse_into_argument_value(
                            &arg.value,
                            Caller::Unknown,
                            scope_chain,
                            type_env,
                            env,
                            ctx,
                            mode.inherited(),
                            past_dynamic_scope_mutation,
                            errors,
                        );
                    }
                    // `var.use` adds a scope to the *current* real scope's `uses` chain
                    // at runtime -- and `Scope::get` (and so
                    // `Scope::get_with_read_only_origin`) consults that chain *before*
                    // `parent_scope`. So from this point on in this job list, a
                    // bareword may resolve to a member of the `use`d scope -- which this
                    // pass can't see (the scope isn't actually `use`d yet) -- instead of
                    // whatever `env` resolves it to right now, exactly the same shape of
                    // invisible, runtime scope mutation as `source`/`eval`, with the
                    // same per-job-list extent (see
                    // `tests/validate_use_is_dynamic_scope_mutation.crush`).
                    *past_dynamic_scope_mutation = true;
                }
                Some(DeclarationKind::Unset(names)) => {
                    new_command = bake_declaration_command(invocation, type_env, env, mode, *past_dynamic_scope_mutation);
                    for (arg_idx, arg) in invocation.arguments().iter().enumerate() {
                        new_arguments[arg_idx] = recurse_into_argument_value(
                            &arg.value,
                            Caller::Unknown,
                            scope_chain,
                            type_env,
                            env,
                            ctx,
                            mode.inherited(),
                            past_dynamic_scope_mutation,
                            errors,
                        );
                    }
                    // Lets a later declaration of the same name start from a clean
                    // slate instead of being wrongly flagged by `Let`'s own
                    // `declared_in_current_frame` check below -- see `TypeEnv::undeclare`'s
                    // own doc comment for why this searches outward, not just the
                    // current frame, and tests/validate_declare_unset_redeclare.crush.
                    for name in &names {
                        type_env.undeclare(name.as_ref());
                    }
                }
                None => {
                    if !is_arm_keyword_position && !mode.suppress_resolution {
                        resolve_command(
                            invocation.command(),
                            type_env,
                            env,
                            // `ctx.env_mutated` is ORed in here, not folded into
                            // `past_dynamic_scope_mutation` itself -- see
                            // `env_mutating_commands`'s own doc comment for why a
                            // `$crush.env` mutation needs this validate()-call-wide,
                            // never-reset flag instead of the per-job-list one; and
                            // `ctx.env_mutated_anywhere` for code whose call time is
                            // unknown, since walk order isn't its execution order.
                            *past_dynamic_scope_mutation
                                || ctx.env_mutated.get()
                                || (mode.unknown_call_time && ctx.env_mutated_anywhere),
                            errors,
                        );
                        // Argument validation (Task 5): only ever runs for whatever this
                        // invocation's command position actually resolves to a real
                        // `Command` for -- see `checks::resolve_command_value`'s own doc
                        // comment for exactly which cases that covers. An invocation
                        // whose name didn't resolve at all (already reported by
                        // `resolve_command` above, including the
                        // `past_dynamic_scope_mutation`-suppressed case) or that only
                        // resolves to a local variable/external process simply isn't
                        // checked any further here -- reduced coverage, never a second,
                        // redundant error on top of `resolve_command`'s own.
                        if let Some(cmd) = checks::resolve_command_value(invocation.command(), type_env, env) {
                            checks::check_arguments_flat(&cmd, invocation.arguments(), type_env, env, errors);
                        }
                    }
                    // Both deliberately detected even in a suppressed body, where nothing
                    // is checked: a `source`/`eval` there still rules out baking in the
                    // rest of this job list, and a `$crush.env` mutation still affects
                    // everything walked after it, anywhere.
                    if !is_arm_keyword_position {
                        if is_dynamic_scope_mutation(invocation.command(), &ctx.dynamic_scope_mutating_cmds, env) {
                            *past_dynamic_scope_mutation = true;
                        }
                        if is_dynamic_scope_mutation(invocation.command(), &ctx.env_mutating_cmds, env) {
                            ctx.env_mutated.set(true);
                        }
                    }

                    // Closure/substitution recursion (Step 3): the invocation's own
                    // *command* position, not just its arguments, can itself be a bare
                    // `ClosureDefinition`/`JobDefinition`/`JobListDefinition` -- a
                    // standalone `(3 + 4s)` or `$(...)` statement (no command wrapping
                    // it at all, e.g. a closure body whose only statement is one of
                    // these) compiles to exactly this shape, with an *empty* argument
                    // list, so recursing into arguments alone would never reach it.
                    // As of Task 7 this is also where a bareword/`GetAttr` command
                    // position gets permanently baked in (see
                    // `recurse_into_argument_value`'s own `Identifier`/`GetAttr` arm) --
                    // except for a `match` arm's keyword (`case`/`any`/`is`/`default`),
                    // which `match` itself reads directly off the raw AST as a bare
                    // `Identifier` (`src/builtins/control/match.rs`) and which must
                    // therefore never be rewritten: `any` in particular *is* a real,
                    // read-only global builtin, so baking it would turn every `any` arm
                    // into a `Value`, which `match` rejects outright. Skipping the call
                    // entirely there loses nothing else: an arm keyword's command
                    // position is always a plain `Identifier`, never a closure or
                    // substitution with anything inside it to walk.
                    if !is_arm_keyword_position {
                        new_command = recurse_into_argument_value(
                            invocation.command(),
                            Caller::Unknown,
                            scope_chain,
                            type_env,
                            env,
                            ctx,
                            mode.inherited(),
                            past_dynamic_scope_mutation,
                            errors,
                        );
                    }

                    // ... plus the `match`/`for`/row-binding/inline carve-outs for
                    // whichever of these this invocation's command position actually
                    // identifies as -- an arm keyword invocation
                    // (`case`/`any`/`is`/`default`) never identifies as any of these
                    // (it isn't a real command at all), but its body closure is invoked
                    // by `match` itself, right away, with no arguments: `Caller::Inline`.
                    let plain_arguments = |caller: Caller,
                                           type_env: &mut TypeEnv,
                                           past_dynamic_scope_mutation: &mut bool,
                                           errors: &mut Vec<ValidationError>| {
                        invocation
                            .arguments()
                            .iter()
                            .map(|arg| {
                                recurse_into_argument_value(
                                    &arg.value,
                                    caller,
                                    scope_chain,
                                    type_env,
                                    env,
                                    ctx,
                                    mode.inherited(),
                                    past_dynamic_scope_mutation,
                                    errors,
                                )
                            })
                            .collect::<Vec<_>>()
                    };
                    new_arguments = match classify_invocation(invocation.command(), &ctx.carve_out_cmds, env) {
                        CarveOutKind::Match => handle_match_body(
                            invocation,
                            scope_chain,
                            type_env,
                            env,
                            ctx,
                            mode.inherited(),
                            past_dynamic_scope_mutation,
                            errors,
                        ),
                        CarveOutKind::For => handle_for_body(
                            invocation,
                            scope_chain,
                            type_env,
                            env,
                            ctx,
                            mode.inherited(),
                            past_dynamic_scope_mutation,
                            errors,
                        ),
                        CarveOutKind::RowBinding { extra_seeds } => handle_row_binding_body(
                            invocation,
                            &pipe_inputs[idx],
                            extra_seeds,
                            scope_chain,
                            type_env,
                            env,
                            ctx,
                            mode.inherited(),
                            past_dynamic_scope_mutation,
                            errors,
                        ),
                        CarveOutKind::Inline => {
                            plain_arguments(Caller::Inline, type_env, past_dynamic_scope_mutation, errors)
                        }
                        CarveOutKind::Other if is_arm_keyword_position => {
                            plain_arguments(Caller::Inline, type_env, past_dynamic_scope_mutation, errors)
                        }
                        CarveOutKind::Other => {
                            plain_arguments(Caller::Unknown, type_env, past_dynamic_scope_mutation, errors)
                        }
                    };
                }
            }

            if is_spread_declaration {
                *past_dynamic_scope_mutation = true;
            }

            new_commands.push(rewrite::rebuild_invocation(invocation, new_command, new_arguments, env));
        }
        new_jobs.push(rewrite::rebuild_job(job, new_commands));
    }
    rewrite::rebuild_jobs(jobs, new_jobs)
}

/// Type-locks and resolves every command invocation in `jobs` before any of them
/// actually runs, recursing into every closure body, `$(...)`/`(...)` substitution
/// body, and `match`/`for`/`where` carve-out along the way (see `walk_jobs`, this
/// function's own single entry point into that recursive walk). On success, returns
/// `jobs` with every eligible namespace lookup permanently baked in (Task 7 -- see this
/// module's own doc comment, `may_bake` and `rewrite::bake_reference`), or the original
/// `jobs` untouched if nothing anywhere needed rewriting; on failure, every problem
/// collected along the way is reported together as a single `CrushError` (see
/// `format_errors`).
///
/// `is_module_root` is threaded through from `source()`/`file()`/`string()`, true only
/// for a module's own top-level job list (a `*.crush` file lazily loaded as a namespace,
/// `src/lang/modules.rs`'s own `execute::file(..., true)` call) -- Task 8's
/// `module_root::check_module_root` restricts such a job list's own top level to
/// declarations only; see that module's own doc comment for why. Never true for an
/// ordinary script, `source`d file, `eval`d string, or interactive line.
/// Builds the one-off `TypeEnv` `static_type_of_in_scope`/`job_output_type_in_scope`
/// resolve against: a fresh, empty tracker (so every bareword lookup not covered by
/// `seeds` falls straight through to the real `env`, per `bareword_type`'s own `None`
/// branch) with `seeds` declared into it directly -- a closure's own parameters,
/// which aren't bound in the real `Scope` yet at the point its return type is
/// computed (parameters only bind when the closure is actually *called*, not when
/// it's created), but whose own `: $type` annotations (if any) are already known.
fn scope_seeded_type_env(seeds: Vec<(AnyStr, Option<ValueType>)>) -> TypeEnv {
    let mut type_env = TypeEnv::new();
    for (name, ty) in seeds {
        type_env.declare(name, ty);
    }
    type_env
}

/// `value_def`'s own statically-known type, resolved purely against a real, already-
/// populated `env` plus `seeds` -- no `TypeEnv` of the caller's own, since this is
/// meant for callers outside the validation pass itself (`Closure::command`/
/// `Closure::block`, computing a closure's own return type at creation time from real,
/// already-bound values, not from a pre-execution static walk). See
/// `scope_seeded_type_env`'s own doc comment for what `seeds` is for; pass an empty
/// `Vec` when there's nothing of the sort to seed.
pub(crate) fn static_type_of_in_scope(
    value_def: &ValueDefinition,
    env: &Scope,
    seeds: Vec<(AnyStr, Option<ValueType>)>,
) -> Option<ValueType> {
    static_type_of(value_def, &scope_seeded_type_env(seeds), env)
}

/// `job`'s own statically-known final output type, resolved purely against a real
/// `env` plus `seeds` -- see `static_type_of_in_scope`'s own doc comment for both.
/// Used by `Closure::block`/`Closure::command` to resolve "the return type of the
/// last command" from a closure body's own last job.
pub(crate) fn job_output_type_in_scope(
    job: &Job,
    env: &Scope,
    seeds: Vec<(AnyStr, Option<ValueType>)>,
) -> Option<ValueType> {
    checks::job_output_type(job, &scope_seeded_type_env(seeds), env)
}

pub fn validate(jobs: Vec<Job>, env: &Scope, is_module_root: bool) -> CrushResult<Vec<Job>> {
    let mut type_env = TypeEnv::new();
    let mut errors: Vec<ValidationError> = Vec::new();
    if is_module_root {
        errors.extend(module_root::check_module_root(&jobs, env));
    }
    let env_mutating_cmds = env_mutating_commands(env);
    let ctx = ValidationContext {
        dynamic_scope_mutating_cmds: dynamic_scope_mutating_commands(env),
        env_mutated_anywhere: tree_has_env_mutation(&jobs, env, &env_mutating_cmds),
        env_mutating_cmds,
        env_mutated: Cell::new(false),
        carve_out_cmds: carve_out_commands(env),
    };
    // Once a top-level `source <file>` or `eval <string>` call is seen, an
    // *otherwise-unresolved* bareword/command name in every *later* invocation in this
    // same job list stops being flagged as an error (see `resolve_command`'s own doc
    // comment for exactly how narrow this is -- it only ever suppresses that one
    // fallback, nothing else). Both run their own content -- a file's statements, or an
    // arbitrary string -- directly against this same, real `Scope` (see
    // `tests/source.crush`'s own doc comment: "source runs the sourced file in the
    // calling scope"; `src/builtins/control/mod.rs`'s `run_units` passes
    // `&context.scope` to both `execute::file`/`execute::string` the same way), so
    // either can declare a name this pre-execution pass has no way to see yet -- the
    // sourced file/`eval`d string isn't even parsed here, let alone walked, and for
    // this whole-job-list-before-anything-runs pass, it hasn't actually run yet either.
    // Suppressing the "unresolved" error for the rest of the job list once either is
    // seen is the conservative, never-a-false-positive choice -- it costs this pass
    // precision for the rest of that job list, not correctness: a genuinely bogus,
    // unrelated name after that point is simply left unchecked by this pass (reduced
    // coverage, not a false positive) and still correctly errors once actually reached
    // at runtime -- see
    // `tests/validate_dynamic_scope_mutation_does_not_hide_unrelated_runtime_errors.crush`.
    //
    // As of Task 6, this is tracked independently *per job list that is itself a real,
    // new scope* -- a fresh, local `bool` declared at every closure-body recursion (see
    // `walk_jobs`'s own doc comment on its `past_dynamic_scope_mutation` parameter for
    // exactly how, and why a `$(...)`/`(...)` substitution's job list is the one
    // exception, sharing its enclosing list's own flag instead of getting a fresh one).
    // A `source`/`eval` call inside one closure body must not suppress
    // unresolved-bareword errors in a sibling closure body, or in the enclosing scope
    // after the closure returns -- its own declarations only ever land in whatever real
    // `Scope` that job list actually executes against, never any other one. This call,
    // for the top-level job list, declares its own fresh `false` the same way, since
    // there is no "enclosing" list above it to share one with.
    //
    // A `$crush.env` mutation (`$crush.env["PATH"] = ...`/`$crush.env.unset "X"`) is a
    // *different*, separately-tracked risk of the same general shape (see
    // `env_mutating_commands`'s own doc comment for exactly why it needs its own,
    // validate()-call-wide `ctx.env_mutated` instead of folding into the per-job-list
    // mechanism above) -- `walk_jobs` ORs `ctx.env_mutated.get()` into whatever it
    // passes `resolve_command` as its own `past_dynamic_scope_mutation` argument.
    let mut past_dynamic_scope_mutation = false;
    let root_chain = ScopeChain {
        jobs: &jobs,
        parent: None,
        position: Cell::new(0),
    };
    let rewritten = walk_jobs(
        &jobs,
        &root_chain,
        &mut type_env,
        env,
        &ctx,
        WalkMode {
            scope_chain_mutated: scope_has_dynamic_mutation(&jobs, env, &ctx, false),
            ..WalkMode::NORMAL
        },
        &mut past_dynamic_scope_mutation,
        &mut errors,
    );

    if errors.is_empty() {
        // Task 7: every reference `walk_jobs` permanently baked in (see `may_bake`/
        // `rewrite::bake_reference`), anywhere in the tree, has already been threaded
        // back up to this one top-level result -- `None` means nothing anywhere needed
        // rewriting, so the original, untouched `jobs` are handed back as-is.
        Ok(rewritten.unwrap_or(jobs))
    } else {
        Err(format_errors(errors))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::ast::lexer::LanguageMode;
    use crate::lang::ast::source::{Source as AstSource, SourceType};
    use crate::lang::parser::Parser;
    use crate::lang::state::global_state::{GlobalState, RunMode};

    fn test_global_state() -> GlobalState {
        let (printer, _handle) = crate::lang::printer::noop();
        GlobalState::new(printer, RunMode::NonInteractive).unwrap()
    }

    fn root_with_builtins() -> Scope {
        let root = Scope::create_root();
        crate::builtins::declare(&root, &test_global_state()).unwrap();
        root
    }

    fn parse(source: &str, env: &Scope) -> Vec<Job> {
        let src = AstSource::new(SourceType::Input, source);
        Parser::new()
            .parse(&src, env, LanguageMode::Command)
            .unwrap()
    }

    #[test]
    fn an_unknown_bareword_command_is_rejected() {
        let env = root_with_builtins();
        let jobs = parse("totally_bogus_command_name_nobody_has 1 2 3", &env);
        assert!(validate(jobs, &env, false).is_err());
    }

    #[test]
    fn a_known_builtin_command_is_accepted() {
        let env = root_with_builtins();
        let jobs = parse("echo hello", &env);
        assert!(validate(jobs, &env, false).is_ok());
    }

    #[test]
    fn a_type_changing_reassignment_is_rejected() {
        let env = root_with_builtins();
        let jobs = parse("$x := 5\n$x = \"hello\"\n", &env);
        assert!(validate(jobs, &env, false).is_err());
    }

    #[test]
    fn a_same_type_reassignment_is_accepted() {
        let env = root_with_builtins();
        let jobs = parse("$x := 5\n$x = 6\n", &env);
        assert!(validate(jobs, &env, false).is_ok());
    }

    #[test]
    fn destructuring_declares_every_name_with_unknown_type() {
        let env = root_with_builtins();
        let jobs = parse("[$a $b] := $($list.of 1 2)\n$a = \"anything\"\n", &env);
        // $a's type is unknown after a destructure, so reassigning it to any type at
        // all is accepted -- there is nothing to lock it against.
        assert!(validate(jobs, &env, false).is_ok());
    }

    #[test]
    fn multiple_errors_are_all_collected() {
        let env = root_with_builtins();
        let jobs = parse(
            "totally_bogus_command_name_one 1\ntotally_bogus_command_name_two 2\n",
            &env,
        );
        let message = match validate(jobs, &env, false) {
            Ok(_) => panic!("expected validate() to reject both unknown commands"),
            Err(e) => e.message(),
        };
        assert!(message.contains("totally_bogus_command_name_one"));
        assert!(message.contains("totally_bogus_command_name_two"));
    }

    // --- Task 7: permanent early-binding ---------------------------------------------
    //
    // Each test below validates one snippet and inspects the tree `validate()` actually
    // *returns*: a reference that got baked in no longer appears anywhere in it as an
    // `Identifier`, one that didn't still does. Between them they reach every recursive
    // call site in `walk_jobs`/`recurse_into_argument_value`/`walk_closure`/
    // `handle_match_body`/`handle_for_body`/`handle_row_binding_body` that has to thread a
    // rewrite back up -- a call site that silently dropped its rewrite would leave the
    // old `Identifier` in place, and fail its test here.

    /// Every `Identifier` name anywhere in `jobs`, at any nesting depth: command
    /// positions, argument values, `GetAttr` parents, closure bodies and substitutions.
    fn remaining_identifiers(jobs: &[Job]) -> Vec<String> {
        fn value(v: &ValueDefinition, out: &mut Vec<String>) {
            match v {
                ValueDefinition::Identifier(name, _) => out.push(name.text().to_string()),
                ValueDefinition::GetAttr(parent, _) => value(parent, out),
                ValueDefinition::ClosureDefinition { jobs, .. } => job_list(jobs, out),
                ValueDefinition::JobDefinition(job) => job_list(std::slice::from_ref(job.as_ref()), out),
                ValueDefinition::JobListDefinition(jobs, _) => job_list(jobs, out),
                ValueDefinition::Value(_, _) | ValueDefinition::Bound { .. } => {}
            }
        }
        fn job_list(jobs: &[Job], out: &mut Vec<String>) {
            for job in jobs {
                for invocation in job.commands() {
                    value(invocation.command(), out);
                    for arg in invocation.arguments() {
                        value(&arg.value, out);
                    }
                }
            }
        }
        let mut out = Vec::new();
        job_list(jobs, &mut out);
        out
    }

    /// Validates `source` (which must validate cleanly) and returns every `Identifier`
    /// name left in the returned, possibly-rewritten tree. Also asserts `name` *was* an
    /// `Identifier` somewhere in the tree before validation, so an `assert_baked` can
    /// never pass vacuously just because the snippet didn't parse the way the test
    /// assumed.
    fn identifiers_after_validate(source: &str, name: &str) -> Vec<String> {
        let env = root_with_builtins();
        let jobs = parse(source, &env);
        assert!(
            remaining_identifiers(&jobs).iter().any(|id| id == name),
            "test snippet {:?} never contained `{}` as an Identifier in the first place",
            source,
            name
        );
        let rewritten = match validate(jobs, &env, false) {
            Ok(jobs) => jobs,
            Err(e) => panic!("expected {:?} to validate, got: {}", source, e.message()),
        };
        remaining_identifiers(&rewritten)
    }

    fn assert_baked(source: &str, name: &str) {
        let ids = identifiers_after_validate(source, name);
        assert!(
            !ids.iter().any(|id| id == name),
            "expected `{}` to be baked in everywhere in {:?}, but it's still an Identifier (remaining: {:?})",
            name,
            source,
            ids
        );
    }

    fn assert_not_baked(source: &str, name: &str) {
        let ids = identifiers_after_validate(source, name);
        assert!(
            ids.iter().any(|id| id == name),
            "expected `{}` to stay an ordinary Identifier in {:?} (remaining: {:?})",
            name,
            source,
            ids
        );
    }

    #[test]
    fn bakes_top_level_command_position() {
        assert_baked("files", "files");
    }

    #[test]
    fn bakes_getattr_root_in_argument_position() {
        assert_baked("echo $fs.files", "fs");
    }

    #[test]
    fn bakes_getattr_root_in_command_position() {
        assert_baked("$fs.files", "fs");
    }

    #[test]
    fn bakes_inside_closure_argument() {
        assert_baked("echo {|| files}", "files");
    }

    #[test]
    fn bakes_inside_job_substitution() {
        assert_baked("echo $(files | count)", "files");
    }

    #[test]
    fn bakes_inside_getitem_job_definition() {
        // `a[b]` compiles to a `JobDefinition` (a one-job `a.__getitem__ b` call) --
        // unlike `$(...)`, which compiles to a `JobListDefinition`.
        assert_baked("echo $crush.env[\"HOME\"]", "crush");
    }

    #[test]
    fn bakes_inside_job_list_substitution() {
        assert_baked("echo $(echo 1; files)", "files");
    }

    #[test]
    fn bakes_substitution_in_command_position() {
        assert_baked("$(files | count)", "files");
    }

    #[test]
    fn bakes_inside_let_declared_closure() {
        assert_baked("$f := {|| files}", "files");
    }

    #[test]
    fn bakes_let_declared_reference() {
        assert_baked("$f := $fs.files", "fs");
    }

    #[test]
    fn bakes_inside_set_declared_closure() {
        assert_baked("$f := {|| 1}\n$f = {|| files}", "files");
    }

    #[test]
    fn bakes_let_destructure_value() {
        assert_baked("[$a $b] := $($list.of 1 2)", "list");
    }

    #[test]
    fn bakes_set_destructure_value() {
        assert_baked("$a := 1\n$b := 2\n[$a $b] = $($list.of 3 4)", "list");
    }

    #[test]
    fn bakes_directly_written_declaration_command() {
        assert_baked("$var.let x=1", "var");
    }

    #[test]
    fn bakes_every_directly_written_declaration_command() {
        assert_baked("$x := 1\n$var.set x=2", "var");
        assert_baked("$var.let_destructure \"a\" \"b\" value=1", "var");
        assert_baked("$a := 1\n$b := 1\n$var.set_destructure \"a\" \"b\" value=1", "var");
        assert_baked("$var.use $math", "var");
    }

    #[test]
    fn bakes_use_argument() {
        assert_baked("$var.use $math", "math");
    }

    #[test]
    fn bakes_match_subject_and_arm_bodies_but_never_arm_keywords() {
        let source = "match $true {\n case $true {files}\n any $false {files}\n default {files}\n}";
        assert_baked(source, "files");
        // `true` appears as the subject and as an arm value -- both ordinary references.
        assert_baked(source, "true");
        // ...but each arm's own keyword must stay a raw `Identifier`: `match` reads it
        // straight off the AST, and `any` is itself a real, read-only global builtin.
        assert_not_baked(source, "case");
        assert_not_baked(source, "any");
        assert_not_baked(source, "default");
    }

    #[test]
    fn bakes_for_iterator_and_body_but_not_loop_variable() {
        let source = "for i=$(seq 2) {files; echo $i}";
        assert_baked(source, "files");
        assert_baked(source, "seq");
        assert_not_baked(source, "i");
    }

    #[test]
    fn bakes_known_schema_row_binding_body_but_not_its_columns() {
        // `files`'s output columns are statically known (`type`, `file`, ...); `type`
        // is also a real global, but here it's a column, seeded into the body's frame.
        let source = "files | where {($type == \"file\")} | each {files}";
        assert_baked(source, "files");
        assert_not_baked(source, "type");
    }

    #[test]
    fn bakes_row_binding_non_closure_argument() {
        assert_baked("seq 1 6 | fold {($acc + $value)} initial=$(seq 1 | count)", "count");
    }

    #[test]
    fn does_not_bake_inside_unknown_schema_row_binding_body() {
        let source = "$t := $($json.from \"[]\")\n$t | where {$definition.starts_with \"x\"} | count";
        assert_not_baked(source, "definition");
        // ...nor inside a closure nested in that body.
        assert_not_baked(
            "$t := $($json.from \"[]\")\n$t | each {if $true {echo $definition}}",
            "definition",
        );
    }

    #[test]
    fn does_not_bake_after_eval_in_same_job_list() {
        assert_not_baked("eval \"1\"\nfiles", "files");
        assert_not_baked("eval \"1\"\n$f := {|| files}", "files");
        // An `eval` inside a closure only affects that closure's own scope.
        assert_baked("$g := {|| eval \"1\"}\nfiles", "files");
    }

    #[test]
    fn does_not_bake_after_a_spread_declaration_in_same_job_list() {
        assert_not_baked("$d := $($dict.of a=1)\n$var.let @@ $d\nfiles", "files");
        assert_not_baked("$d := $($dict.of a=1)\n$var.set @@ $d\nfiles", "files");
        assert_not_baked(
            "$l := $($list.of 1)\n$var.let_destructure @ $l value=$($list.of 1)\nfiles",
            "files",
        );
        // ...but only from that point on.
        assert_baked("files\n$d := $($dict.of a=1)\n$var.let @@ $d", "files");
    }

    #[test]
    fn does_not_bake_inside_a_carve_out_nested_in_an_unknown_schema_body() {
        let prefix = "$t := $($json.from \"[]\")\n";
        for body in [
            "$t | each {for i=$(seq 1) {echo $definition}}",
            "$t | each {match $true {case $true {echo $definition}}}",
            "$t | each {files | each {echo $definition}}",
            "$t | each {files | where {($definition == \"x\")} | count}",
        ] {
            assert_not_baked(&format!("{}{}", prefix, body), "definition");
        }
    }

    #[test]
    fn does_not_bake_after_use_in_same_job_list() {
        assert_not_baked("$var.use $math\nfiles", "files");
    }

    #[test]
    fn does_not_bake_inside_a_signature_less_block() {
        // A block binds whatever named arguments its caller passes -- see
        // `WalkMode::suppress_resolution`.
        assert_not_baked("$f := {files}", "files");
        assert_not_baked("echo {files}", "files");
        // ...including inside anything nested in it.
        assert_not_baked("$f := {$g := {|| files}; $g}", "files");
        assert_not_baked("$f := {echo $(files)}", "files");
        assert_not_baked("$f := {for i=$(seq 1) {files}}", "files");
        assert_not_baked("$f := {for i=$(files) {echo $i}}", "files");
        assert_not_baked("$f := {match $true {case $true {files}}}", "files");
        // (`files`'s own output columns are statically known, so the `each` body isn't
        // already suppressed for an unknown schema -- only for being inside the block.)
        assert_not_baked("$f := {files | each {seq 1}}", "seq");
        assert_not_baked("$f := {echo $crush.env[\"HOME\"]}", "crush");
        // A closure *with* a signature (even an empty one) is still baked.
        assert_baked("$f := {|| files}", "files");
        assert_baked("$f := {|| files | each {seq 1}}", "seq");
    }

    #[test]
    fn a_match_arm_body_is_baked_but_a_block_inside_it_is_not() {
        // The arm body itself is invoked by `match`, with no arguments...
        assert_baked("match $true {case $true {files}}", "files");
        // ...but a block it merely passes on to some other command is not.
        assert_not_baked("match $true {case $true {echo {files}}}", "files");
    }

    #[test]
    fn does_not_bake_a_locally_declared_name() {
        assert_not_baked("$files := {|| 1}\nfiles", "files");
        // Order-independent for a `:=`-stored closure, same as sibling visibility.
        assert_not_baked("$f := {|| files}\n$files := {|| 1}", "files");
    }

    #[test]
    fn does_not_bake_a_writable_origin() {
        let env = root_with_builtins();
        let local = env.create_child(&env, crate::lang::state::scope::ScopeType::Namespace);
        local.declare("counter", Value::Integer(1)).unwrap();
        let jobs = parse("$later := {|| counter}", &local);
        let rewritten = validate(jobs, &local, false).unwrap();
        assert!(remaining_identifiers(&rewritten).iter().any(|id| id == "counter"));
    }

    #[test]
    fn a_baked_tree_renders_exactly_like_the_original() {
        // A baked reference (`ValueDefinition::Bound`) renders as the reference written,
        // not as its value -- so a closure's `definition` still re-parses to the same
        // thing (`$struct.of`'s scope would otherwise print as a bare `struct`).
        let env = root_with_builtins();
        let source = "echo {|| files; $fs.files; $struct.of a=$true}";
        let jobs = parse(source, &env);
        let before: Vec<String> = jobs.iter().map(|j| j.to_string()).collect();
        let rewritten = validate(jobs, &env, false).unwrap();
        assert!(!remaining_identifiers(&rewritten).iter().any(|id| id == "struct"));
        let after: Vec<String> = rewritten.iter().map(|j| j.to_string()).collect();
        assert_eq!(before, after);
    }

    #[test]
    fn unchanged_jobs_are_returned_as_is() {
        let env = root_with_builtins();
        let jobs = parse("\"hello\"", &env);
        let original = jobs[0].commands().as_ptr();
        let rewritten = validate(jobs, &env, false).unwrap();
        assert!(std::ptr::eq(original, rewritten[0].commands().as_ptr()));
    }

    // --- Final review: closure invocation timing ----------------------------------------

    fn assert_validates(source: &str) {
        let env = root_with_builtins();
        let jobs = parse(source, &env);
        if let Err(e) = validate(jobs, &env, false) {
            panic!("expected {:?} to validate, got: {}", source, e.message());
        }
    }

    fn assert_rejected(source: &str) {
        let env = root_with_builtins();
        let jobs = parse(source, &env);
        assert!(validate(jobs, &env, false).is_err(), "expected {:?} to be rejected", source);
    }

    #[test]
    fn an_unknown_caller_closure_is_not_baked_after_a_later_mutation() {
        for later in [
            "eval \"1\"",
            "source \"/dev/null\"",
            "$var.use $math",
            "$var.let @@ $($dict.of)",
            "$ignored := $($files := {|| 1})",
            "$files := {|| 1}",
        ] {
            assert_not_baked(&format!("$f := {{|| files}}\n{}", later), "files");
            assert_not_baked(&format!("echo {{|| files}}\n{}", later), "files");
            assert_not_baked(&format!("$P := $(class)\n$P.show = {{|| files}}\n{}", later), "files");
            assert_not_baked(&format!("$d := $($dict.of show={{|| files}})\n{}", later), "files");
        }
    }

    #[test]
    fn an_unknown_caller_closure_sees_mutations_anywhere_in_its_scope_chain() {
        // A mutation in an enclosing scope's job list, after the closure...
        assert_not_baked("if $true {$f := {|| files}}\neval \"1\"", "files");
        // ...and a later plain declaration there too.
        assert_not_baked("if $true {$P := $(class); $P.show = {|| files}}\n$files := {|| 1}", "files");
        assert_validates("if $true {$g := {|| later_helper}}\n$later_helper := {|| 1}");
        // But not a mutation inside some other closure's own, separate scope.
        assert_baked("$f := {|| files}\n$g := {|| eval \"1\"}", "files");
    }

    #[test]
    fn an_inline_body_is_baked_even_without_a_signature() {
        assert_baked("if $true {files}", "files");
        assert_baked("if $false {echo 1} else {files}", "files");
        assert_baked("while {$false} {files}", "files");
        assert_baked("loop {files; break}", "files");
        assert_baked("try {files} catch {files}", "files");
        assert_baked("timeit {files} number=1 repeat=1", "files");
        assert_baked("$f := {|| if $true {files}}", "files");
        // ...but only up to a mutation that really runs before it.
        assert_baked("if $true {files}\neval \"1\"", "files");
        assert_not_baked("eval \"1\"\nif $true {files}", "files");
        // And a block nested inside an unknown-caller block still sees that block's
        // caller's named arguments.
        assert_not_baked("$f := {if $true {files}}", "files");
    }

    #[test]
    fn a_signature_less_unknown_caller_block_is_not_checked() {
        assert_validates("$f := {$cb \"hi\"}");
        assert_validates("$f := {$type.upper}");
        assert_validates("$f := {$x = \"str\"}\n$x := 1");
        // A signature means no caller-supplied names, so it's still checked...
        assert_rejected("$f := {|| totally_bogus_command_name}");
        // ...and so is an inline block.
        assert_rejected("if $true {totally_bogus_command_name}");
    }

    #[test]
    fn a_dynamic_scope_mutation_untrusts_global_types() {
        assert_validates("eval \"1\"\necho $($true.upper)");
        assert_validates("eval \"1\"\n$true.upper");
        // A local shadowing a namespace isn't checked against the namespace's member.
        assert_validates("$fs := $($struct.of files={|$x| $x})\n$fs.files x=1");
        // Without the mutation, the global's type is trusted as before.
        assert_rejected("echo $($true.upper)");
    }

    #[test]
    fn an_env_mutation_anywhere_reaches_an_unknown_caller_closure() {
        assert_validates("$f := {|| totally_bogus_command_name}\n$crush.env[\"PATH\"] = \"/tmp\"");
        // An inline body really runs before the mutation, so it's still checked.
        assert_rejected("if $true {totally_bogus_command_name}\n$crush.env[\"PATH\"] = \"/tmp\"");
    }

    #[test]
    fn a_collected_name_is_typed_only_by_a_single_earlier_declaration() {
        // Declared once, before the closure: its type is still checked.
        assert_rejected("$x := 5\n$f := {|| $x.upper}");
        // Declared after the closure, or more than once: name known, type not.
        assert_validates("$f := {|| $x.upper}\n$x := 5");
        assert_validates("$x := \"abc\"\n$f := {|| $x.upper}\n$var.unset \"x\"\n$x := 5");
        assert_validates("$x := \"abc\"\n$r := {|| timeout 5s {|| $x.upper}; $x := 1}");
    }

    #[test]
    fn and_or_bodies_are_inline() {
        assert_rejected("and $true {totally_bogus_command_name}");
        assert_rejected("or $false {totally_bogus_command_name}");
        assert_baked("and $true {files | count}", "files");
    }

    #[test]
    fn a_getattr_in_value_position_is_a_command() {
        assert_validates("$s := \"abc\"\n$m := $s.len\n$m = $s.upper");
        assert_rejected("$s := \"abc\"\n$m := $s.len\n$m = 5");
        // In command position the chain's parent is invoked first.
        assert_validates("$s := \"abc\"\n$s.upper.len");
        assert_rejected("$s := \"abc\"\n$s.upper.totally_bogus_method");
    }

    #[test]
    fn several_errors_are_numbered_with_their_own_locations() {
        let env = root_with_builtins();
        let jobs = parse("echo 1\nbogus_one\nbogus_two", &env);
        let message = validate(jobs, &env, false).err().unwrap().message();
        assert!(message.starts_with("Found 2 errors:\n"), "{}", message);
        assert!(message.contains("\n1. line 2: Unknown command name `bogus_one`"), "{}", message);
        assert!(message.contains("\n2. line 3: Unknown command name `bogus_two`"), "{}", message);
        // A single error is reported exactly as before.
        let jobs = parse("bogus_one", &env);
        assert_eq!(validate(jobs, &env, false).err().unwrap().message(), "Unknown command name `bogus_one`");
    }

    // --- Task 8: module root-level restriction -- wiring ------------------------------
    //
    // The rule itself (which shapes count as a declaration) is covered exhaustively by
    // `module_root`'s own tests, which call `check_module_root` directly; these two just
    // confirm `validate()` actually consults it, and only when `is_module_root` is true.

    #[test]
    fn is_module_root_rejects_a_non_declaration_top_level_statement() {
        let env = root_with_builtins();
        let jobs = parse("echo \"side effect\"", &env);
        assert!(validate(jobs, &env, true).is_err());
    }

    #[test]
    fn is_module_root_false_does_not_apply_the_restriction() {
        let env = root_with_builtins();
        let jobs = parse("echo \"side effect\"", &env);
        assert!(validate(jobs, &env, false).is_ok());
    }

    // --- static_type_of seeing through a $(...)/(...) substitution ---------------------

    #[test]
    fn a_pipe_type_mismatch_through_a_substitution_is_rejected() {
        let env = root_with_builtins();
        // The substitution's own last stage is a bare literal `3` -- unstreamable --
        // same shape as the already-established `3 | sort` case, just reached through
        // `$(...)` instead of written directly.
        let jobs = parse("$(echo \"x\"; 3) | sort", &env);
        assert!(validate(jobs, &env, false).is_err());
    }

    #[test]
    fn a_method_call_on_a_parenthesized_expression_sees_its_real_type() {
        let env = root_with_builtins();
        // `(1h)` is expression mode's own synthetic `$global.types.val`-wrapped job
        // (see `Node::val`'s doc comment) -- resolving it via `job_output_type` is
        // what lets this bogus method name be rejected ahead of time at all.
        let jobs = parse("(1h).bogus_method_nobody_has(5)", &env);
        assert!(validate(jobs, &env, false).is_err());
    }

    #[test]
    fn a_struct_receiver_is_never_flagged_for_a_missing_field() {
        let env = root_with_builtins();
        // `class`'s own struct instances carry dynamically-attached members
        // (`__setattr__` among them) that `ValueType::Struct`'s static `fields()`
        // table never lists -- a real false positive once `$(class)`'s own type
        // became resolvable at all (confirmed regression, fixed by excluding
        // `Struct` from the "missing field" check).
        let jobs = parse("$p := $(class)\n$p.anything = 1\n", &env);
        assert!(validate(jobs, &env, false).is_ok());
    }

    #[test]
    fn a_background_job_types_as_its_own_integer_job_id_not_its_last_stage() {
        let env = root_with_builtins();
        // `cmd &`'s own real runtime value is always its own job id (an `Integer`),
        // regardless of what its last stage would otherwise produce -- so adding an
        // `Integer` to it must be accepted, not rejected against whatever the bare
        // `echo "x"` literal job would otherwise resolve to.
        let jobs = parse("$id := $(echo \"x\" &)\necho ($id + 1)\n", &env);
        assert!(validate(jobs, &env, false).is_ok());
    }
}
