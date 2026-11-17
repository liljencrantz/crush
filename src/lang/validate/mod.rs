/*!
The static validation pass: a best-effort, pre-execution walk of a parsed job that flags
mistakes a real `Scope` can only catch at runtime (if at all) -- e.g. a variable whose type
changes across a reassignment, a bareword that doesn't resolve to any locally-declared name
or builtin, or a local declaration that silently shadows a builtin.

`env` holds `TypeEnv`, the shared lexical/type tracker every concern in this pass is built
on top of. `declare` holds `as_declaration`, which recognizes a `CommandInvocation` as a
declaration (`:=`/`=`/destructuring, or `use`) regardless of how it was written.

This module (`mod.rs`) is the pass's own entry point, `validate()`, called once by
`source()` (`crate::lang::execute`) right after parsing and before any job actually runs.
This task (static validation, Task 4) only walks *top-level* jobs/commands -- no recursion
into a closure's own body, no `match`/`for`/`where` carve-outs, no argument/pipe validation
beyond resolving the invoked command itself. That's deliberate: a command written inside a
closure or a `$(...)` substitution simply isn't checked yet by this pass, which is correct
for this task (later tasks add closure recursion and argument/pipe checks on top of this
same `TypeEnv`).
*/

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

/// Resolves the real `source` builtin (`global.control.source`) once per `validate()`
/// call, for `is_source_call` to compare invocations against. `None` only if `source`
/// itself somehow isn't declared (never true for a real root scope) -- in that case
/// `is_source_call` simply never matches anything, same as if this returned an inert
/// placeholder.
fn source_command(env: &Scope) -> Option<Command> {
    env.global_static_cmd(AnySequence::Owned(vec![
        AnyStr::Borrowed("global"),
        AnyStr::Borrowed("control"),
        AnyStr::Borrowed("source"),
    ]))
    .ok()
}

/// Whether `command` -- a non-declaration invocation's own command position, already
/// known to have resolved successfully -- is actually a call to the real `source`
/// builtin, however it was written. A bare `source` (the common case, matching every
/// existing test) is an `Identifier`, which `resolve_through_namespace` deliberately
/// never resolves on its own (see that function's own doc comment) -- so this checks
/// `env.get` directly for that shape first, falling back to `resolve_through_namespace`
/// for a `$global.control.source`-style `GetAttr` chain. See `validate`'s own
/// `past_dynamic_scope_mutation` for why this matters.
fn is_source_call(command: &ValueDefinition, source_cmd: &Option<Command>, env: &Scope) -> bool {
    let Some(source_cmd) = source_cmd else {
        return false;
    };
    let resolved = match command {
        ValueDefinition::Identifier(name, _) => env.get(name.text().as_ref()).ok().flatten(),
        ValueDefinition::GetAttr(_, _) => resolve_through_namespace(command, env),
        ValueDefinition::Value(v, _) => Some(v.clone()),
        _ => None,
    };
    matches!(resolved, Some(Value::Command(resolved)) if Arc::ptr_eq(&resolved, source_cmd))
}

/// Resolves `command` -- the command position of a non-declaration `CommandInvocation`
/// -- against `type_env`/`env`/`$PATH`, collecting a `ValidationError` into `errors` if
/// it can't be resolved at all. Mirrors (rather than reimplements) the real runtime
/// resolution order -- `TypeEnv` first, then a direct `Scope::get` (deliberately more
/// eager than `resolve_through_namespace`), then, only for a bare word with no `$`
/// sigil, a `$PATH` lookup -- so this can never flag something that would actually
/// resolve at runtime.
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
fn resolve_command(command: &ValueDefinition, type_env: &TypeEnv, env: &Scope, errors: &mut Vec<ValidationError>) {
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
    let source_cmd = source_command(env);
    // Once a top-level `source <file>` call is seen, every *later* top-level command
    // in this same script stops being resolved -- `source` deliberately runs the
    // sourced file's own top-level statements directly against this same, real
    // `Scope` (see `tests/source.crush`'s own doc comment: "source runs the sourced
    // file in the calling scope"), so it can declare a name this pass has no way to
    // see (the sourced file isn't even parsed here, let alone walked) until it
    // actually runs -- which, for this whole-job-list-before-anything-runs pass,
    // hasn't happened yet. Resolving commands only up to the first `source` call is
    // the conservative, never-a-false-positive choice -- it costs this pass precision
    // for the rest of the script, not correctness. `eval` doesn't need the same
    // treatment: its own content is never visible here at all (just an ordinary
    // runtime string argument, not parsed), so it can never cause *this* pass to
    // falsely flag a name -- any problem inside it is instead caught by the fresh,
    // nested `validate()` call `eval` itself triggers once it actually runs.
    let mut past_dynamic_scope_mutation = false;

    for job in &jobs {
        for invocation in job.commands() {
            match as_declaration(invocation, env) {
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
                Some(DeclarationKind::SetDestructure(names, _value)) => {
                    // Same reasoning as `LetDestructure` -- no type-lock check is
                    // possible here either. Still look each name up (rather than
                    // silently skipping the whole invocation) so every name mentioned
                    // here is actually touched by this pass.
                    for name in &names {
                        let _ = type_env.lookup(name.as_ref());
                    }
                }
                Some(DeclarationKind::Use) => {}
                None => {
                    if !past_dynamic_scope_mutation {
                        resolve_command(invocation.command(), &type_env, env, &mut errors);
                    }
                    if is_source_call(invocation.command(), &source_cmd, env) {
                        past_dynamic_scope_mutation = true;
                    }
                }
            }
        }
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
