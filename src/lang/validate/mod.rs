/*!
The static validation pass: a best-effort, pre-execution walk of a parsed job that flags
mistakes a real `Scope` can only catch at runtime (if at all) -- e.g. a variable whose type
changes across a reassignment, a bareword that doesn't resolve to any locally-declared name
or builtin, or a local declaration that silently shadows a builtin.

`env` holds `TypeEnv`, the shared lexical/type tracker every concern in this pass is built
on top of. `declare` holds `as_declaration`, which recognizes a `CommandInvocation` as a
declaration (`:=`/`=`/destructuring, or `use`) regardless of how it was written. `checks`
holds argument-shape/type validation and pipe-type-compatibility validation
(`check_arguments`/`check_pipe`) for whatever a `CommandInvocation`'s command position
resolves to.

This module (`mod.rs`) is the pass's own entry point, `validate()`, called once by
`source()` (`crate::lang::execute`) right after parsing and before any job actually runs.
This pass only walks *top-level* jobs/commands -- no recursion into a closure's own body,
no `match`/`for`/`where` carve-outs. That's deliberate: a command written inside a closure
simply isn't checked yet by this pass, which is correct for now (a later task adds closure
recursion on top of this same `TypeEnv`). Argument/pipe validation (`checks`) *is* already
wired in for every top-level invocation this pass resolves, and additionally recurses into
a `$(...)`/`(...)` substitution's own nested `CommandInvocation`s (see
`checks::check_nested_jobs`) -- needed because an operator like `3 + 4s` desugars at
compile time into exactly that shape (`crate::lang::ast::operator_method`).
*/

pub mod checks;
pub mod declare;
pub mod env;

use crate::lang::any_sequence::AnySequence;
use crate::lang::any_str::AnyStr;
use crate::lang::ast::source::Source;
use crate::lang::command::{Command, OutputType};
use crate::lang::command_invocation::{
    CommandInvocation, is_runnable_as_command, resolve_external_command, resolve_through_namespace,
};
use crate::lang::errors::CrushErrorType::GenericError;
use crate::lang::errors::{CrushError, CrushResult};
use crate::lang::job::Job;
use crate::lang::state::scope::Scope;
use crate::lang::value::value_type::ValueTypeExt;
use crate::lang::value::{Value, ValueDefinition, ValueType};
use declare::{DeclarationKind, as_declaration};
use env::TypeEnv;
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

/// Resolves the real `source` and `eval` builtins (`global.control.source`,
/// `global.control.eval`) once per `validate()` call, for `is_dynamic_scope_mutation`
/// to compare invocations against. Either (or both) may be missing from the result if
/// somehow not declared (never true for a real root scope) -- `is_dynamic_scope_mutation`
/// then simply never matches that one.
fn dynamic_scope_mutating_commands(env: &Scope) -> Vec<Command> {
    ["source", "eval"]
        .into_iter()
        .filter_map(|name| {
            env.global_static_cmd(AnySequence::Owned(vec![
                AnyStr::Borrowed("global"),
                AnyStr::Borrowed("control"),
                AnyStr::Borrowed(name),
            ]))
            .ok()
        })
        .collect()
}

/// Whether `command` -- a non-declaration invocation's own command position, already
/// known to have resolved successfully -- is actually a call to the real `source` or
/// `eval` builtin, however it was written. A bare `source`/`eval` (the common case,
/// matching every existing test) is an `Identifier`, which `resolve_through_namespace`
/// deliberately never resolves on its own (see that function's own doc comment) -- so
/// this checks `env.get` directly for that shape first, falling back to
/// `resolve_through_namespace` for a `$global.control.source`-style `GetAttr` chain.
/// See `validate`'s own `past_dynamic_scope_mutation` for why this matters.
fn is_dynamic_scope_mutation(command: &ValueDefinition, mutating_cmds: &[Command], env: &Scope) -> bool {
    if mutating_cmds.is_empty() {
        return false;
    }
    let resolved = match command {
        ValueDefinition::Identifier(name, _) => env.get(name.text().as_ref()).ok().flatten(),
        ValueDefinition::GetAttr(_, _) => resolve_through_namespace(command, env),
        ValueDefinition::Value(v, _) => Some(v.clone()),
        _ => None,
    };
    matches!(
        resolved,
        Some(Value::Command(resolved)) if mutating_cmds.iter().any(|c| Arc::ptr_eq(&resolved, c))
    )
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
                errors.push(ValidationError::new(
                    format!("Unknown command name `{}`", name),
                    command.source(),
                ));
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

/// Type-locks and resolves every top-level command invocation in `jobs` before any of
/// them actually runs. On success, returns `jobs` completely unchanged -- this task
/// does no rewriting (that's a later task); on failure, every problem collected along
/// the way is reported together as a single `CrushError` (see `format_errors`).
///
/// Walks `jobs` top-level only: a fresh `TypeEnv`, one `Job` at a time, one
/// `CommandInvocation` (`Job::commands()`) at a time, in order. Each invocation is
/// first checked against `as_declaration` (`crate::lang::validate::declare`) to see
/// whether it's really one of the five `var.*` declaration-shaped builtins (however it
/// was written) -- if so, its names/types are tracked in `TypeEnv` instead of being
/// resolved as an ordinary command. Otherwise, `resolve_command` resolves the
/// invocation's own command position.
///
/// `is_module_root` is threaded through from `source()`/`file()`/`string()` for a later
/// task (e.g. namespace-shadow detection, where only a module's own top level may
/// legally declare into the shared namespace) -- unused by this task's checks.
pub fn validate(jobs: Vec<Job>, env: &Scope, _is_module_root: bool) -> CrushResult<Vec<Job>> {
    let mut type_env = TypeEnv::new();
    let mut errors: Vec<ValidationError> = Vec::new();
    let dynamic_scope_mutating_cmds = dynamic_scope_mutating_commands(env);
    // Once a top-level `source <file>` or `eval <string>` call is seen, an
    // *otherwise-unresolved* bareword/command name in every *later* top-level
    // invocation in this same script stops being flagged as an error (see
    // `resolve_command`'s own doc comment for exactly how narrow this is -- it only
    // ever suppresses that one fallback, nothing else). Both builtins run their own
    // content -- a file's statements, or an arbitrary string -- directly against this
    // same, real `Scope` (see `tests/source.crush`'s own doc comment: "source runs the
    // sourced file in the calling scope"; `src/builtins/control/mod.rs`'s `run_units`
    // passes `&context.scope` to both `execute::file`/`execute::string` the same way),
    // so either can declare a name this pre-execution pass has no way to see yet --
    // the sourced file/`eval`d string isn't even parsed here, let alone walked, and
    // for this whole-job-list-before-anything-runs pass, it hasn't actually run yet
    // either. Suppressing the "unresolved" error for the rest of the script once
    // either is seen is the conservative, never-a-false-positive choice -- it costs
    // this pass precision for the rest of the script, not correctness: a genuinely
    // bogus, unrelated name after that point is simply left unchecked by this pass
    // (reduced coverage, not a false positive) and still correctly errors once actually
    // reached at runtime -- see `tests/validate_dynamic_scope_mutation_does_not_hide_unrelated_runtime_errors.crush`.
    //
    // Known, accepted limitation (parked for Task 6, not fixed here): a `source`/
    // `eval` call *hidden* inside a `try`/`if`/`for`/`match` body or a `$(...)`
    // substitution is not detected by this check at all, since Task 4 deliberately
    // never recurses into any closure/substitution yet (see this module's own top
    // doc comment) -- a name such a hidden call declares is therefore still flagged
    // as unresolved by this pass today. That is reduced coverage, consistent with
    // this design's "a false positive is never acceptable, reduced coverage is" --
    // not a new false-positive risk -- and is Task 6's job to close once it adds real
    // recursion into those bodies.
    let mut past_dynamic_scope_mutation = false;

    for job in &jobs {
        for invocation in job.commands() {
            match as_declaration(invocation, env) {
                // Type-locking (`Let`/`Set` below) stays fully active even after
                // `past_dynamic_scope_mutation` becomes true -- unlike bareword/command
                // resolution, it's never suppressed. This is technically not airtight
                // (a sourced/eval'd file could `$var.unset`+redeclare a name this
                // script already tracks, with a different type, invisibly to this
                // pass), but that's a deliberately contrived case not worth the extra
                // complexity of suppressing type-locking too; left as-is.
                Some(DeclarationKind::Let(pairs)) => {
                    for (name, value_def) in pairs {
                        let ty = static_type_of(&value_def, &type_env, env);
                        type_env.declare(name, ty);
                    }
                }
                Some(DeclarationKind::Set(pairs)) => {
                    for (name, value_def) in pairs {
                        if let Some(Some(existing_ty)) = type_env.lookup(name.as_ref()) {
                            if let Some(new_ty) = static_type_of(&value_def, &type_env, env) {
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
                Some(DeclarationKind::LetDestructure(names, _value)) => {
                    // The shared value's type can't be attributed to any one of these
                    // names without real value-flow analysis (out of scope here) -- so
                    // every name is declared with an unknown (`None`) type. This still
                    // correctly prevents a later, same-named reference from being
                    // wrongly early-bound to an enclosing/global name instead.
                    for name in names {
                        type_env.declare(name, None);
                    }
                }
                Some(DeclarationKind::SetDestructure(_names, _value)) => {
                    // Same reasoning as `LetDestructure` -- the shared value's type
                    // can't be attributed to any one name, so no type-lock check is
                    // possible here. Unlike `Set`, there's deliberately no presence
                    // check either: a name `type_env.lookup` doesn't know about could
                    // just as well be a pre-existing global this script never
                    // declared itself (exactly the same reasoning `Set`'s own
                    // `lookup`-returns-`None` case already relies on) -- treating
                    // that as an error would be a real false positive, not reduced
                    // coverage, so there is genuinely nothing safe to act on here.
                }
                Some(DeclarationKind::Use) => {}
                None => {
                    resolve_command(
                        invocation.command(),
                        &type_env,
                        env,
                        past_dynamic_scope_mutation,
                        &mut errors,
                    );
                    // Argument/pipe validation (Task 5): only ever runs for whatever
                    // this invocation's command position actually resolves to a real
                    // `Command` for -- see `checks::resolve_command_value`'s own doc
                    // comment for exactly which cases that covers. An invocation whose
                    // name didn't resolve at all (already reported by `resolve_command`
                    // above, including the `past_dynamic_scope_mutation`-suppressed
                    // case) or that only resolves to a local variable/external process
                    // simply isn't checked any further here -- reduced coverage, never
                    // a second, redundant error on top of `resolve_command`'s own.
                    if let Some(cmd) = checks::resolve_command_value(invocation.command(), &type_env, env) {
                        errors.extend(checks::check_arguments(
                            &cmd,
                            invocation.arguments(),
                            &type_env,
                            env,
                        ));
                    }
                    if is_dynamic_scope_mutation(invocation.command(), &dynamic_scope_mutating_cmds, env) {
                        past_dynamic_scope_mutation = true;
                    }
                }
            }
        }
        // Pipe-type-compatibility validation (Task 5): checked once per `Job`, after
        // every one of its commands has had a chance to type-lock/declare (so this
        // walk's own `TypeEnv` state is fully caught up for this job) -- see
        // `checks::check_pipe`'s own doc comment. Harmless to run unconditionally, even
        // for a job that's really a `var.let`/etc. declaration in disguise: such a job's
        // own pipeline never has anything meaningful to reject (see that function's own
        // doc comment on what "unresolved" falls back to), so this never produces a
        // false positive there either.
        errors.extend(checks::check_pipe(job, &type_env, env));
    }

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
