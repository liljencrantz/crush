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
*/

pub mod checks;
pub mod declare;
pub mod env;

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
use crate::lang::errors::CrushErrorType::GenericError;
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
    /// Where in the source this problem was found. Only the *first* collected error's
    /// source is actually attached to the final, combined `CrushError` (see
    /// `format_errors`) -- there's no single location that could represent every
    /// problem in a multi-error report, but giving the overall error *some* location
    /// is still more useful than none.
    source: Source,
}

impl ValidationError {
    fn new(message: impl Into<String>, source: &Source) -> ValidationError {
        ValidationError {
            message: message.into(),
            source: source.clone(),
        }
    }
}

/// Combines every collected `ValidationError` into one `CrushError`: the first
/// `MAX_REPORTED_ERRORS` in full, one per line, followed by a count of however many
/// more there were. `errors` must be non-empty.
fn format_errors(errors: Vec<ValidationError>) -> CrushError {
    let total = errors.len();
    let overflow = total.saturating_sub(MAX_REPORTED_ERRORS);
    let first_source = errors[0].source.clone();
    let mut lines: Vec<String> = errors
        .into_iter()
        .take(MAX_REPORTED_ERRORS)
        .map(|e| e.message)
        .collect();
    if overflow > 0 {
        lines.push(format!("...and {} more errors", overflow));
    }
    CrushError::from(GenericError(lines.join("\n"))).with_source(&first_source)
}

/// Looks up `name`'s static type: `type_env` first (an inner frame shadows an outer
/// one, same as real lexical scoping), falling back to the real, already-populated
/// `env` only when `type_env` has nothing bound for `name` at all -- e.g. a variable
/// declared by an earlier, separate top-level `source()` call rather than by this
/// script itself. Returns `None` whenever no static type can be said, which must never
/// be treated as an error downstream -- only as "nothing further can be checked here".
fn bareword_type(name: &str, type_env: &TypeEnv, env: &Scope) -> Option<ValueType> {
    match type_env.lookup(name) {
        Some(Some(ty)) => Some(ty.clone()),
        Some(None) => None,
        None => env.get(name).ok().flatten().map(|v| v.value_type()),
    }
}

/// Recursively derives `value_def`'s own static `ValueType`, if it's knowable without
/// running anything: a literal's embedded type, a bareword's type (see
/// `bareword_type`), or -- for a `GetAttr` -- its resolved method's declared output
/// type (recursing into the parent expression first). Returns `None` for anything else
/// (a substitution, an inline closure, an unresolvable `GetAttr`), which is never a
/// false positive downstream: every caller of this function treats `None` as "nothing
/// further can be checked here", not as a problem in its own right.
///
/// Stateless and not cached: a `ValueDefinition` already carries enough structure to
/// re-derive its type on demand wherever it's consulted (here, and by
/// `resolve_command`'s own `GetAttr` branch below).
fn static_type_of(value_def: &ValueDefinition, type_env: &TypeEnv, env: &Scope) -> Option<ValueType> {
    match value_def {
        ValueDefinition::Value(v, _) => Some(v.value_type()),
        ValueDefinition::Identifier(name, _) => bareword_type(name.text().as_ref(), type_env, env),
        ValueDefinition::GetAttr(parent, entry) => {
            let parent_ty = static_type_of(parent, type_env, env)?;
            let method = parent_ty.fields().get(entry.text().as_ref() as &str)?;
            method.output_type(&OutputType::Unknown).cloned()
        }
        _ => None,
    }
}

/// Resolves `value_def` to a concrete, already-known `Value`, but only through paths
/// that are provably stable at validation time: a literal, or a bareword that's
/// already present in the real `env` right now -- e.g. a pre-existing global like
/// `$list`/`$fs`, never a name this same top-level script might itself declare later
/// (nothing has run yet, so `env` can't have it). Used only to recover a `Value::Type`
/// value's own *wrapped* type for a `$list.of`-style access -- `Value::value_type()`
/// collapses every `Value::Type(_)` to the single, generic `ValueType::Type`, throwing
/// away exactly the information (which type it wraps) needed to resolve a constructor
/// like `of` (see `Value::field()`'s own identical two-step lookup, which this mirrors).
fn resolve_known_value(value_def: &ValueDefinition, env: &Scope) -> Option<Value> {
    match value_def {
        ValueDefinition::Value(v, _) => Some(v.clone()),
        ValueDefinition::Identifier(name, _) => env.get(name.text().as_ref()).ok().flatten(),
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
        ValueDefinition::Value(v, _) => Some(v.clone()),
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
/// pass's carve-outs instead of its `source`/`eval` suppression. `r#match`/`r#for` each
/// get their own distinct treatment (see `CarveOutKind`); `r#where`/`each`/`select`/
/// `fold`/`any_match`/`all_match` all get the *same* row-column-binding treatment
/// (`handle_row_binding_body`) -- each one injects the upstream row's own columns into
/// whatever closure(s) it's given, by name, exactly like `where` does (confirmed by
/// reading `src/builtins/stream/each.rs`/`select.rs`/`fold.rs`/`predicate.rs`, each
/// building `Argument::named(column_name, cell, ...)` from the input row the same way
/// `where.rs`'s own `evaluate` does; `fold` additionally injects `acc`). Any of these may
/// be `None` if somehow not declared (never true for a real root scope) --
/// `classify_invocation` then simply never matches that one.
struct CarveOutCommands {
    r#match: Option<Command>,
    r#for: Option<Command>,
    r#where: Option<Command>,
    each: Option<Command>,
    select: Option<Command>,
    fold: Option<Command>,
    any_match: Option<Command>,
    all_match: Option<Command>,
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
    }
}

/// Which of this pass's carve-outs (if any) `command` -- an already-successfully-
/// resolved, non-declaration invocation's own command position -- actually is, however
/// it was written (see `resolve_bareword_command`). `walk_jobs` uses this to decide how
/// to recurse into the invocation's own arguments: `Match`'s body gets the arm-keyword
/// exemption, `For`'s body gets its loop variable seeded, a `RowBinding` invocation's
/// closure argument(s) get their columns seeded (or, if the pipe input isn't statically
/// known, get left unchecked) via `extra_seeds` plus whatever the pipe input's own
/// columns resolve to -- every other invocation (`Other`) just gets the plain, Step-3
/// recursion.
enum CarveOutKind {
    Match,
    For,
    /// `where`/`each`/`select`/`any_match`/`all_match`/`fold` -- see `CarveOutCommands`'s
    /// own doc comment. `extra_seeds` is additional `(name, None)` bindings beyond the
    /// row's own columns -- just `("acc", None)` for `fold` (its accumulator's type
    /// isn't staticaly derivable from `initial` without real value-flow analysis), empty
    /// for the rest.
    RowBinding { extra_seeds: &'static [&'static str] },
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
    } else {
        CarveOutKind::Other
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
///    (`static_type_of`) and `name` is looked up in *that* type's method table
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
            if let Some(Value::Type(wrapped)) = resolve_known_value(parent, env) {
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
            if let Some(parent_ty) = static_type_of(parent, type_env, env) {
                if parent_ty.fields().get(method_name.as_ref() as &str).is_none() {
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
    /// `env_mutating_cmds`.
    env_mutated: Cell<bool>,
    carve_out_cmds: CarveOutCommands,
}

/// Pushes a fresh child frame seeded with `seeds` -- `TypeEnv::enter_strict_child_with`
/// when there's actually something to seed, `TypeEnv::enter_strict_child` (equivalent,
/// but the more direct call when there's nothing) otherwise. Every one of this module's
/// own "recurse into a closure body with a fresh frame" call sites goes through this,
/// rather than calling `enter_strict_child_with` unconditionally even for an empty
/// `seeds` (functionally identical, but `enter_strict_child` exists precisely for this
/// no-bindings case).
fn enter_strict_child_seeded(type_env: &mut TypeEnv, seeds: Vec<(AnyStr, Option<ValueType>)>) {
    if seeds.is_empty() {
        type_env.enter_strict_child();
    } else {
        type_env.enter_strict_child_with(seeds);
    }
}

/// Resolves `signature`'s own parameter list into the `(name, Option<ValueType>)` pairs
/// `TypeEnv::enter_strict_child_with`/`enter_collected_child` expect, for seeding a
/// closure's fresh frame with its own parameters before walking its body (Step 3's
/// plain recursion case). A `ParameterDefinition::Normal`'s own type annotation (e.g.
/// the `$integer` in `{|$x: $integer| ...}`) is a `ValueDefinition` that -- unlike a
/// namespace member access -- is never itself nested under a `GetAttr`, so
/// `resolve_through_namespace` can't resolve it (see that function's own doc comment:
/// it deliberately never resolves a bare `Identifier` to anything but a `Value::Scope`);
/// `resolve_known_value` is the right tool here instead, exactly as it already is for a
/// `$list.of`-style access elsewhere in this module. A parameter with no annotation at
/// all (`Named`/`Unnamed`, or a `Normal` whose own type annotation doesn't resolve to a
/// `Value::Type`) is still declared, just with an unknown (`None`) type -- the
/// parameter's *name* must always be known to `TypeEnv` once its body is walked,
/// regardless of whether its type is; a `ParameterDefinition::Meta` carries no name at
/// all and is skipped entirely.
fn closure_param_seeds(
    signature: &Option<Arc<[ParameterDefinition]>>,
    env: &Scope,
) -> Vec<(AnyStr, Option<ValueType>)> {
    let Some(params) = signature else {
        return Vec::new();
    };
    params
        .iter()
        .filter_map(|p| match p {
            ParameterDefinition::Normal(name, value_type_def, _default, _doc) => {
                let ty = match resolve_known_value(value_type_def, env) {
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

/// The two per-job-list flags `walk_jobs` otherwise would have taken as two bare,
/// easy-to-transpose-by-accident `bool` parameters -- bundled into one small `Copy`
/// struct instead so that (a) every call site names which flag it's setting, and (b)
/// later tasks needing to pass down one more such "how should this particular
/// recursion behave" flag (Task 7/8 are both expected to) have one obvious place to add
/// a field, rather than `walk_jobs`'s own positional parameter list growing by one
/// `bool` again. See `walk_jobs`'s own doc comment for what each flag means.
#[derive(Clone, Copy, Default)]
struct WalkMode {
    skip_first_command_resolution: bool,
    suppress_resolution: bool,
}

impl WalkMode {
    /// Ordinary recursion -- every call site except `handle_match_body`'s own body
    /// argument and `handle_row_binding_body`'s unknown-pipe-schema case.
    const NORMAL: WalkMode = WalkMode {
        skip_first_command_resolution: false,
        suppress_resolution: false,
    };

    /// `jobs` is a `match` body: each arm's own first command position is its keyword
    /// (`case`/`any`/`is`/`default`), not a real command or variable.
    const MATCH_ARMS: WalkMode = WalkMode {
        skip_first_command_resolution: true,
        suppress_resolution: false,
    };

    /// `jobs` is a row-binding closure's body (`where`/`each`/`select`/`fold`/
    /// `any_match`/`all_match`) whose pipe input's columns aren't statically known --
    /// every bareword inside is left unchecked (see `walk_jobs`'s own doc comment on
    /// `suppress_resolution`).
    const SUPPRESSED: WalkMode = WalkMode {
        skip_first_command_resolution: false,
        suppress_resolution: true,
    };

    /// Always `skip_first_command_resolution: false`, but carries forward *this* job
    /// list's own `suppress_resolution` value into whatever's recursed into from it via
    /// `recurse_into_argument_value` -- used for both its `JobDefinition`/
    /// `JobListDefinition` arms (a substitution shares its enclosing job list's exact
    /// scope, so it must share that same suppression too -- confirmed by a real
    /// regression: `$t | where {($definition.starts_with("x"))} | count`, the
    /// parenthesized/substitution form of a `where` condition, was still wrongly
    /// rejected even once the plain, non-parenthesized form was correctly suppressed)
    /// and its `ClosureDefinition` arm (an inline `if`/`while`/... body found as an
    /// *ordinary argument inside* an already-suppressed row-binding body still runs in
    /// that exact same lexical scope at runtime, so it needs the same suppression too --
    /// confirmed by a second real regression, `$t | where { if ($true) {
    /// $definition.starts_with "x" } else {$false} } | count` -- see
    /// `recurse_into_argument_value`'s own doc comment for why this is narrow, not a
    /// general "closures inherit their caller's suppression" rule).
    fn inherit_suppression(suppress_resolution: bool) -> WalkMode {
        WalkMode {
            skip_first_command_resolution: false,
            suppress_resolution,
        }
    }
}

/// Recurses into `value_def` if (and only if) it's a closure or a substitution --
/// `ValueDefinition::ClosureDefinition`/`JobDefinition`/`JobListDefinition` -- the
/// *default*, Step-3 handling used for every ordinary argument (anything not covered by
/// one of the narrower carve-outs below: the two-tier-visibility case for a `var.let`/
/// `var.set`-assigned closure, or the `match`/row-binding carve-outs' own bodies). A
/// `ClosureDefinition` gets its own fresh `TypeEnv` frame (`enter_strict_child_with`,
/// seeded from its own signature via `closure_param_seeds`) -- its own declarations, and
/// anything it binds as a parameter, must not leak into the enclosing frame once its
/// body is done, and it must not see a sibling declared later in the same enclosing job
/// list either (that order-independent visibility is `enter_collected_child`'s own,
/// narrower job, used only for the two-tier-visibility carve-out); it also gets its own,
/// independent `past_dynamic_scope_mutation`, *seeded from* (but never written back to)
/// the caller's own current value (see `walk_jobs`'s own doc comment on that parameter
/// for why this is a one-way copy, not a shared flag) -- a real new scope, but one that,
/// like a real runtime child `Scope`, still starts out seeing whatever the enclosing
/// scope had *already* mutated by the time this closure is reached, even though nothing
/// that happens *inside* this closure's own body can mutate that enclosing scope's own
/// state in turn. `skip_first_command_resolution` never carries into one -- a closure
/// argument found this way is never itself a `match` body (`handle_match_body` only
/// ever calls this for a closure's own *non*-closure arguments), so there's nothing to
/// inherit there. `suppress_resolution` *does* carry into one, via
/// `WalkMode::inherit_suppression`, for the same reason a substitution does (below): a
/// closure found as an ordinary argument *inside* an already-suppressed row-binding
/// body (e.g. an `if`/`while` written directly inside `where {...}`'s own condition)
/// still runs in that exact same lexical scope at runtime -- its own column bindings are
/// visible inside it exactly as they are at the body's own top level -- so a reference
/// inside it is exactly as unverifiable as one written directly in the suppressed body
/// itself (confirmed by a real regression: `$t | where { if ($true) {
/// $definition.starts_with "x" } else {$false} } | count` was wrongly rejected even
/// though `$t`'s columns aren't statically known, the same "nothing here can tell a
/// real mistake apart from a legitimate reference" case `suppress_resolution` exists
/// for in the first place). This is narrow, not a general "closures inherit their
/// caller's suppression" rule: every *other* call site passes `suppress_resolution =
/// false` in the first place (an ordinary, unsuppressed enclosing context), so
/// `WalkMode::inherit_suppression(suppress_resolution)` is simply `WalkMode::NORMAL`
/// for them -- a `:=`-stored closure defined elsewhere, or a closure passed to some
/// unrelated command, still always gets its own fresh decision, never one inherited
/// from an unrelated caller, exactly as before.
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
/// `suppress_resolution` (this function's own parameter, the *caller's* current value)
/// is carried into the substitution's own `WalkMode` the same way, via
/// `WalkMode::inherit_suppression` -- see that constructor's own doc comment for the
/// real regression this specifically fixes. Every other `ValueDefinition` shape (a
/// literal, a bareword, a `GetAttr`) has nothing to recurse into and is left alone.
fn recurse_into_argument_value(
    value_def: &ValueDefinition,
    type_env: &mut TypeEnv,
    env: &Scope,
    ctx: &ValidationContext,
    suppress_resolution: bool,
    past_dynamic_scope_mutation: &mut bool,
    errors: &mut Vec<ValidationError>,
) {
    match value_def {
        ValueDefinition::ClosureDefinition { jobs, signature, .. } => {
            enter_strict_child_seeded(type_env, closure_param_seeds(signature, env));
            let mut own_past_dynamic_scope_mutation = *past_dynamic_scope_mutation;
            walk_jobs(
                jobs,
                type_env,
                env,
                ctx,
                WalkMode::inherit_suppression(suppress_resolution),
                &mut own_past_dynamic_scope_mutation,
                errors,
            );
            type_env.exit_child();
        }
        ValueDefinition::JobDefinition(job) => {
            walk_jobs(
                std::slice::from_ref(job.as_ref()),
                type_env,
                env,
                ctx,
                WalkMode::inherit_suppression(suppress_resolution),
                past_dynamic_scope_mutation,
                errors,
            );
        }
        ValueDefinition::JobListDefinition(jobs, _) => {
            walk_jobs(
                jobs,
                type_env,
                env,
                ctx,
                WalkMode::inherit_suppression(suppress_resolution),
                past_dynamic_scope_mutation,
                errors,
            );
        }
        _ => {}
    }
}

/// One-level scan of `jobs`'s own top-level `CommandInvocation`s (`Job::commands()`,
/// never recursing into any argument's own nested closure/substitution) for every
/// `var.let`/`var.let_destructure` target and its statically-known type, in whatever
/// order they appear in `jobs` -- *not* filtered to only names declared so far. Used to
/// seed `TypeEnv::enter_collected_child` for a closure that is itself the value of a
/// `var.let`/`var.set` declaration (see `recurse_declared_value`), so that closure's
/// body can see every sibling declared anywhere in the same enclosing job list,
/// regardless of whether that sibling's own declaration happens to appear earlier or
/// later in the script's text (see `tests/validate_sibling_closures_call_each_other.crush`).
/// Deliberately does not recurse into a further nested `ClosureDefinition` while
/// scanning -- only *this* job list's own, immediate declarations count as "the
/// enclosing level's own declarations"; a name declared inside some other nested
/// closure is a different, inner scope entirely, never visible here regardless of
/// order.
fn collect_top_level_declarations(
    jobs: &[Job],
    type_env: &TypeEnv,
    env: &Scope,
) -> Vec<(AnyStr, Option<ValueType>)> {
    let mut result = Vec::new();
    for job in jobs {
        for invocation in job.commands() {
            match as_declaration(invocation, env) {
                Some(DeclarationKind::Let(pairs)) => {
                    for (name, value_def) in pairs {
                        let ty = static_type_of(&value_def, type_env, env);
                        result.push((name, ty));
                    }
                }
                Some(DeclarationKind::LetDestructure(names, _value)) => {
                    for name in names {
                        result.push((name, None));
                    }
                }
                _ => {}
            }
        }
    }
    result
}

/// Recurses into `value_def` -- one `var.let`/`var.set` pair's own assigned value --
/// using whichever of this pass's two `TypeEnv`-frame visibility tiers applies (Step 7):
/// a `ClosureDefinition` gets the *order-independent* tier, `enter_collected_child`
/// seeded by `collect_top_level_declarations` over `enclosing_jobs` (the job list this
/// declaration itself appears in), so its body can call a sibling closure declared
/// later in the same script, same as a real `Scope` would once every declaration has
/// actually run; anything else (most commonly a substitution, e.g. `$x := (3 + 4s)`)
/// falls back to `recurse_into_argument_value`'s plain, *strict*, text-order-only
/// handling -- there is no closure body here to need order-independence, and a
/// `var.let`/`var.set` can never be itself a `JobDefinition`/`JobListDefinition`'s own
/// closure case in the first place (only a `ClosureDefinition` carries a body at all).
fn recurse_declared_value(
    value_def: &ValueDefinition,
    enclosing_jobs: &[Job],
    type_env: &mut TypeEnv,
    env: &Scope,
    ctx: &ValidationContext,
    suppress_resolution: bool,
    past_dynamic_scope_mutation: &mut bool,
    errors: &mut Vec<ValidationError>,
) {
    if let ValueDefinition::ClosureDefinition { jobs, signature, .. } = value_def {
        // The closure's *own* parameters (`closure_param_seeds`, exactly as the plain,
        // Step-3 case would seed) must land in this same frame too -- `enter_collected_child`
        // only replaces *where the sibling declarations come from* (every top-level
        // name in `enclosing_jobs`, instead of none), never the closure's own
        // parameter binding, which still has to happen regardless of which tier this
        // particular closure uses. Appended after the collected siblings so that, in
        // the one unusual case where a parameter happens to share a sibling's name, the
        // parameter -- the innermost, most locally-meaningful binding -- wins, exactly
        // like real parameter shadowing would.
        let mut collected = collect_top_level_declarations(enclosing_jobs, type_env, env);
        collected.extend(closure_param_seeds(signature, env));
        type_env.enter_collected_child(collected);
        // A real new scope, same as any other closure -- its own independent
        // `past_dynamic_scope_mutation`, seeded from (never written back to) the
        // caller's own current value. `suppress_resolution` is inherited from the
        // caller via `WalkMode::inherit_suppression`, exactly as in
        // `recurse_into_argument_value`'s own `ClosureDefinition` arm: a `:=`-stored
        // closure inside an already-suppressed row-binding body runs in that same
        // lexical scope, so it sees the same unknowable column bindings and would
        // otherwise be falsely flagged for referencing them (see
        // `tests/validate_declared_closure_suppression_reaches_nested_closure.crush`).
        // For every unsuppressed caller this is simply `WalkMode::NORMAL`.
        let mut own_past_dynamic_scope_mutation = *past_dynamic_scope_mutation;
        walk_jobs(
            jobs,
            type_env,
            env,
            ctx,
            WalkMode::inherit_suppression(suppress_resolution),
            &mut own_past_dynamic_scope_mutation,
            errors,
        );
        type_env.exit_child();
    } else {
        recurse_into_argument_value(
            value_def,
            type_env,
            env,
            ctx,
            suppress_resolution,
            past_dynamic_scope_mutation,
            errors,
        );
    }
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
/// (its value/stream/type argument, and its own body closure) still gets walked
/// completely normally -- an arm's own body closure, for instance, recurses right back
/// into `recurse_into_argument_value`'s plain handling, same as any other closure
/// argument. `match`'s one other argument (`subject`) is never itself a closure, so it
/// always falls through to the plain, Step-3 handling too.
fn handle_match_body(
    invocation: &CommandInvocation,
    type_env: &mut TypeEnv,
    env: &Scope,
    ctx: &ValidationContext,
    suppress_resolution: bool,
    past_dynamic_scope_mutation: &mut bool,
    errors: &mut Vec<ValidationError>,
) {
    for arg in invocation.arguments() {
        if let ValueDefinition::ClosureDefinition { jobs, signature, .. } = &arg.value {
            enter_strict_child_seeded(type_env, closure_param_seeds(signature, env));
            let mut own_past_dynamic_scope_mutation = *past_dynamic_scope_mutation;
            walk_jobs(
                jobs,
                type_env,
                env,
                ctx,
                WalkMode::MATCH_ARMS,
                &mut own_past_dynamic_scope_mutation,
                errors,
            );
            type_env.exit_child();
        } else {
            recurse_into_argument_value(
                &arg.value,
                type_env,
                env,
                ctx,
                suppress_resolution,
                past_dynamic_scope_mutation,
                errors,
            );
        }
    }
}

/// The `for` carve-out (Step 6): recurses into every argument of a `CommandInvocation`
/// already identified as a real call to `global.control.for`. `for`'s own loop-variable
/// name is read directly off its *named* argument's own name (`ArgumentType::Named`,
/// `#[named()] iterator: OrderedStringMap<Value>` in `src/builtins/control/for.rs`) --
/// never its value, which is the stream being iterated, not the loop variable itself.
/// `for`'s one `#[unnamed()]` argument is its body `ClosureDefinition`; walking it gets
/// `enter_strict_child_with` seeded with that loop variable name bound to an unknown
/// (`None`) type (its real type depends on the, not statically known, stream `for`
/// iterates), plus whatever the body's own signature would otherwise contribute (always
/// empty in practice -- `for`'s body is always written as a plain, signature-less
/// `{ ... }` -- but there's no reason to special-case that away). The iterator's own
/// (named) argument value -- almost always a substitution like `$(seq 1 4)` -- gets the
/// plain, Step-3 handling, same as any other argument that happens to not be `for`'s own
/// body.
fn handle_for_body(
    invocation: &CommandInvocation,
    type_env: &mut TypeEnv,
    env: &Scope,
    ctx: &ValidationContext,
    suppress_resolution: bool,
    past_dynamic_scope_mutation: &mut bool,
    errors: &mut Vec<ValidationError>,
) {
    let loop_var = invocation.arguments().iter().find_map(|arg| match &arg.argument_type {
        ArgumentType::Named(name) => Some(name.text()),
        _ => None,
    });
    for arg in invocation.arguments() {
        if matches!(arg.argument_type, ArgumentType::Unnamed) {
            if let ValueDefinition::ClosureDefinition { jobs, signature, .. } = &arg.value {
                let mut seeds = closure_param_seeds(signature, env);
                if let Some(name) = &loop_var {
                    seeds.push((name.clone(), None));
                }
                enter_strict_child_seeded(type_env, seeds);
                let mut own_past_dynamic_scope_mutation = *past_dynamic_scope_mutation;
                walk_jobs(
                    jobs,
                    type_env,
                    env,
                    ctx,
                    WalkMode::NORMAL,
                    &mut own_past_dynamic_scope_mutation,
                    errors,
                );
                type_env.exit_child();
                continue;
            }
        }
        recurse_into_argument_value(
            &arg.value,
            type_env,
            env,
            ctx,
            suppress_resolution,
            past_dynamic_scope_mutation,
            errors,
        );
    }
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
/// For every `ClosureDefinition`-valued argument found (there can be more than one --
/// `select foo={...} bar={...}` has two): if `pipe_input`'s columns are statically known
/// (`known_columns`), each is seeded into that closure's own fresh frame as `(name,
/// Some(cell_type))`, so a genuinely unlisted column reference still gets correctly
/// flagged -- this carve-out only ever adds knowledge, it never suppresses it when
/// there's real knowledge to seed. `extra_seeds` (just `["acc"]` for `fold`, empty for
/// the rest -- see `CarveOutKind::RowBinding`'s own doc comment) is seeded alongside the
/// columns, with an unknown (`None`) type, regardless of whether the columns themselves
/// are known. If the columns aren't statically known, there is nothing safe to seed for
/// them, and no story to tell any bareword inside the body apart from a real column
/// reference versus a genuine typo -- so this falls back to this pass's general "unknown
/// type -> reduced coverage, not a false positive" rule by seeding nothing but
/// `extra_seeds` *and* walking with `WalkMode::SUPPRESSED` for the body.
///
/// Reusing `past_dynamic_scope_mutation`'s own suppression here (an earlier
/// implementation's approach) is *not* enough on its own: that flag only ever
/// suppresses `resolve_command`'s final "nothing resolved" fallback for a plain
/// `Identifier`, never the separate `GetAttr` branch there, which has no such
/// suppression at all and keeps trying every other resolution path regardless --
/// including a name this body's own column binding shadows at runtime but that still,
/// right now, resolves to some unrelated, real global of the same name (e.g. `jobs`'s
/// own `definition` column versus the real, global `definition` builtin,
/// `src/builtins/types/mod.rs` -- confirmed by a real regression,
/// `tests/command_substitution_has_parent_job.crush`'s `$definition.starts_with ...`,
/// wrongly resolving `$definition`'s type to `command`, not `string`, and flagging
/// `starts_with` as a missing field). `WalkMode::SUPPRESSED` instead skips
/// `resolve_command`/argument-checking entirely for this job list's own invocations --
/// not just that one fallback -- which is the only way to correctly leave every
/// bareword in an unknown-schema body alone, `GetAttr` included.
///
/// Every non-`ClosureDefinition` argument (`select`'s own copy-field names, `fold`'s
/// `initial`, ...) falls through to `recurse_into_argument_value`'s plain handling,
/// carrying forward `suppress_resolution` -- the *caller's* own current value -- for a
/// substitution-valued one of those (see that function's own doc comment on why this
/// has to flow through).
fn handle_row_binding_body(
    invocation: &CommandInvocation,
    pipe_input: &PipeInputType,
    extra_seeds: &[&'static str],
    type_env: &mut TypeEnv,
    env: &Scope,
    ctx: &ValidationContext,
    suppress_resolution: bool,
    past_dynamic_scope_mutation: &mut bool,
    errors: &mut Vec<ValidationError>,
) {
    let columns = known_columns(pipe_input);
    for arg in invocation.arguments() {
        if let ValueDefinition::ClosureDefinition { jobs, signature, .. } = &arg.value {
            let mut seeds = closure_param_seeds(signature, env);
            seeds.extend(extra_seeds.iter().map(|name| (AnyStr::from(*name), None)));
            let mode = match columns {
                Some(cols) => {
                    for col in cols {
                        seeds.push((col.name_any().clone(), Some(col.cell_type.clone())));
                    }
                    WalkMode::NORMAL
                }
                None => WalkMode::SUPPRESSED,
            };
            enter_strict_child_seeded(type_env, seeds);
            let mut own_past_dynamic_scope_mutation = *past_dynamic_scope_mutation;
            walk_jobs(jobs, type_env, env, ctx, mode, &mut own_past_dynamic_scope_mutation, errors);
            type_env.exit_child();
        } else {
            recurse_into_argument_value(
                &arg.value,
                type_env,
                env,
                ctx,
                suppress_resolution,
                past_dynamic_scope_mutation,
                errors,
            );
        }
    }
}

/// This pass's single recursive job-list walker -- every entry point funnels through
/// here: `validate`'s own top-level call, and every recursive call this function makes
/// into itself for a closure body, a `$(...)`/`(...)` substitution body, and the
/// `match`/row-binding carve-outs' own bodies (`handle_match_body`/`handle_for_body`/
/// `handle_row_binding_body`, each called from the `None` arm below once
/// `classify_invocation` identifies the invocation). Mutates `type_env`/`errors` in
/// place; never pushes/pops a `TypeEnv` frame itself for `jobs` as a whole -- that's
/// always done by whichever *caller* decided this particular recursion needed a fresh
/// frame (and which kind), so that this function only ever has to know about `jobs`'s
/// own commands, never which kind of enclosing scope it happens to be running inside.
///
/// `mode` (see `WalkMode`'s own doc comment for why this is a struct, not two bare
/// `bool` parameters): `mode.skip_first_command_resolution` is true only when `jobs` is
/// itself a `match` body, where each arm's first command position is a keyword, not a
/// real command or variable (see `handle_match_body`). `mode.suppress_resolution` is
/// true only when `jobs` is a row-binding carve-out's closure body whose pipe input's
/// columns are *not* statically known (see `handle_row_binding_body`) -- skips
/// `resolve_command`/argument-checking entirely for every invocation in `jobs` (though
/// recursion into nested closures/substitutions still happens normally, carrying this
/// same value forward into any substitution it finds, via
/// `recurse_into_argument_value`/`WalkMode::inherit_suppression`). Unlike
/// `past_dynamic_scope_mutation` below, `suppress_resolution` isn't something that
/// becomes true partway through a job list -- it's decided once, by the caller, before
/// `jobs` is walked at all, because *every* bareword in an unknown-schema body is
/// equally unverifiable from the very first invocation onward, not
/// just-from-some-point-on the way a `source`/`eval` call's effect is. A plain
/// `past_dynamic_scope_mutation` suppression wouldn't be enough here on its own: that
/// only ever covers `resolve_command`'s final `Identifier` fallback, never the separate
/// `GetAttr` branch, which would otherwise still happily resolve a column-shadowed
/// bareword against some unrelated, real global of the same name (see
/// `handle_row_binding_body`'s own doc comment for the real regression this caused).
///
/// `past_dynamic_scope_mutation`: the live `source`/`eval` suppression flag for *this*
/// job list (see `validate`'s own doc comment on why this exists at all -- and on why a
/// `$crush.env` mutation is handled by a *separate*, validate()-call-wide mechanism,
/// `ctx.env_mutated`, ORed in below rather than folded into this same flag), passed as
/// a `&mut bool` rather than a plain seed so that a `$(...)`/`(...)` substitution --
/// which shares this very same job list's scope, per `recurse_into_argument_value`'s
/// own doc comment -- can be handed the *same* `&mut bool` and have its own mutations
/// (and the enclosing list's mutations before it) flow both ways, exactly as if it had
/// been written inline. A closure body, by contrast, is a real new scope: every call
/// site that recurses into one (`recurse_into_argument_value`/`recurse_declared_value`/
/// `handle_match_body`/`handle_for_body`/`handle_row_binding_body`, each at their own
/// `ClosureDefinition` arm) declares its own fresh, local `bool`, seeded from (but never
/// written back to) the caller's own current value -- a one-way copy, not a shared
/// flag, mirroring how a real runtime child `Scope` sees whatever its parent had
/// already mutated by the time the child is created, but can never itself mutate the
/// parent back. This is still never a flag shared *across* nesting levels in the
/// direction that matters for soundness: a `source`/`eval` call *inside* one closure
/// body must not suppress unresolved-bareword errors in a sibling closure body
/// processed afterward (that sibling only ever sees the *enclosing* list's own value as
/// of the moment *it's* reached, never anything a previously-processed sibling did
/// internally), or leak back out into the enclosing scope once the closure returns.
fn walk_jobs(
    jobs: &[Job],
    type_env: &mut TypeEnv,
    env: &Scope,
    ctx: &ValidationContext,
    mode: WalkMode,
    past_dynamic_scope_mutation: &mut bool,
    errors: &mut Vec<ValidationError>,
) {
    for job in jobs {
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
        // difference there.
        let pipe_inputs = checks::compute_pipe_inputs(job, type_env, env, errors);

        for (idx, invocation) in job.commands().iter().enumerate() {
            let is_arm_keyword_position = mode.skip_first_command_resolution && idx == 0;

            match as_declaration(invocation, env) {
                // Type-locking (`Let`/`Set` below) stays fully active even after
                // `past_dynamic_scope_mutation` becomes true -- unlike bareword/command
                // resolution, it's never suppressed. This is technically not airtight
                // (a sourced/eval'd file could `$var.unset`+redeclare a name this
                // script already tracks, with a different type, invisibly to this
                // pass), but that's a deliberately contrived case not worth the extra
                // complexity of suppressing type-locking too; left as-is.
                Some(DeclarationKind::Let(pairs)) => {
                    for (name, value_def) in &pairs {
                        let ty = static_type_of(value_def, type_env, env);
                        type_env.declare(name.clone(), ty);
                    }
                    for (_, value_def) in &pairs {
                        recurse_declared_value(
                            value_def,
                            jobs,
                            type_env,
                            env,
                            ctx,
                            mode.suppress_resolution,
                            past_dynamic_scope_mutation,
                            errors,
                        );
                    }
                }
                Some(DeclarationKind::Set(pairs)) => {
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
                    for (_, value_def) in &pairs {
                        recurse_declared_value(
                            value_def,
                            jobs,
                            type_env,
                            env,
                            ctx,
                            mode.suppress_resolution,
                            past_dynamic_scope_mutation,
                            errors,
                        );
                    }
                }
                Some(DeclarationKind::LetDestructure(names, value)) => {
                    // The shared value's type can't be attributed to any one of these
                    // names without real value-flow analysis (out of scope here) -- so
                    // every name is declared with an unknown (`None`) type. This still
                    // correctly prevents a later, same-named reference from being
                    // wrongly early-bound to an enclosing/global name instead.
                    for name in names {
                        type_env.declare(name, None);
                    }
                    recurse_into_argument_value(
                        &value,
                        type_env,
                        env,
                        ctx,
                        mode.suppress_resolution,
                        past_dynamic_scope_mutation,
                        errors,
                    );
                }
                Some(DeclarationKind::SetDestructure(_names, value)) => {
                    // Same reasoning as `LetDestructure` -- the shared value's type
                    // can't be attributed to any one name, so no type-lock check is
                    // possible here. Unlike `Set`, there's deliberately no presence
                    // check either: a name `type_env.lookup` doesn't know about could
                    // just as well be a pre-existing global this script never
                    // declared itself (exactly the same reasoning `Set`'s own
                    // `lookup`-returns-`None` case already relies on) -- treating
                    // that as an error would be a real false positive, not reduced
                    // coverage, so there is genuinely nothing safe to act on here.
                    recurse_into_argument_value(
                        &value,
                        type_env,
                        env,
                        ctx,
                        mode.suppress_resolution,
                        past_dynamic_scope_mutation,
                        errors,
                    );
                }
                Some(DeclarationKind::Use) => {}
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
                            // never-reset flag instead of the per-job-list one.
                            *past_dynamic_scope_mutation || ctx.env_mutated.get(),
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
                    // Always safe to call even for an arm keyword invocation (`case
                    // 2 {...}`'s own command position is always a plain `Identifier`,
                    // never one of these three) or a carve-out invocation itself (same
                    // reasoning -- its own command position is always a bareword/
                    // `GetAttr`, resolved by `resolve_command` above, not a
                    // substitution).
                    recurse_into_argument_value(
                        invocation.command(),
                        type_env,
                        env,
                        ctx,
                        mode.suppress_resolution,
                        past_dynamic_scope_mutation,
                        errors,
                    );

                    // ... plus the `match`/`for`/row-binding carve-outs (Steps 5/6) for
                    // whichever of these this invocation's command position actually
                    // identifies as -- an arm keyword invocation
                    // (`case`/`any`/`is`/`default`) never identifies as any of these
                    // (it isn't a real command at all), so it always falls through to
                    // the plain, per-argument handling below, exactly like any other
                    // ordinary invocation.
                    match classify_invocation(invocation.command(), &ctx.carve_out_cmds, env) {
                        CarveOutKind::Match => handle_match_body(
                            invocation,
                            type_env,
                            env,
                            ctx,
                            mode.suppress_resolution,
                            past_dynamic_scope_mutation,
                            errors,
                        ),
                        CarveOutKind::For => handle_for_body(
                            invocation,
                            type_env,
                            env,
                            ctx,
                            mode.suppress_resolution,
                            past_dynamic_scope_mutation,
                            errors,
                        ),
                        CarveOutKind::RowBinding { extra_seeds } => handle_row_binding_body(
                            invocation,
                            &pipe_inputs[idx],
                            extra_seeds,
                            type_env,
                            env,
                            ctx,
                            mode.suppress_resolution,
                            past_dynamic_scope_mutation,
                            errors,
                        ),
                        CarveOutKind::Other => {
                            for arg in invocation.arguments() {
                                recurse_into_argument_value(
                                    &arg.value,
                                    type_env,
                                    env,
                                    ctx,
                                    mode.suppress_resolution,
                                    past_dynamic_scope_mutation,
                                    errors,
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Type-locks and resolves every command invocation in `jobs` before any of them
/// actually runs, recursing into every closure body, `$(...)`/`(...)` substitution
/// body, and `match`/`for`/`where` carve-out along the way (see `walk_jobs`, this
/// function's own single entry point into that recursive walk). On success, returns
/// `jobs` completely unchanged -- this task does no rewriting (that's a later task); on
/// failure, every problem collected along the way is reported together as a single
/// `CrushError` (see `format_errors`).
///
/// `is_module_root` is threaded through from `source()`/`file()`/`string()` for a later
/// task (e.g. namespace-shadow detection, where only a module's own top level may
/// legally declare into the shared namespace) -- unused by this task's checks.
pub fn validate(jobs: Vec<Job>, env: &Scope, _is_module_root: bool) -> CrushResult<Vec<Job>> {
    let mut type_env = TypeEnv::new();
    let mut errors: Vec<ValidationError> = Vec::new();
    let ctx = ValidationContext {
        dynamic_scope_mutating_cmds: dynamic_scope_mutating_commands(env),
        env_mutating_cmds: env_mutating_commands(env),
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
    walk_jobs(
        &jobs,
        &mut type_env,
        env,
        &ctx,
        WalkMode::NORMAL,
        &mut past_dynamic_scope_mutation,
        &mut errors,
    );

    if errors.is_empty() {
        Ok(jobs)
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
}
