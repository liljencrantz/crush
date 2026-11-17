/*!
Argument-shape/type validation and pipe-type-compatibility validation -- the second half
of the static validation pass (see `crate::lang::validate`'s own doc comment). Task 4
(`super`'s `validate()`/`resolve_command`) already resolves every top-level
`CommandInvocation`'s own command *name*; this module checks, for whatever that
resolution actually turns up, whether the arguments given to it and the type flowing
into it through a pipe are ones it could actually accept -- without running anything.

Mirrors `src/util/highlight.rs`'s `finalize_command`/`resolve_output` for the pipe half
(see `check_pipe`), and that same file's `allowed_named_argument`/`named_argument_type`
for the argument-name/type half (see `check_arguments_flat`) -- the two implementations
are deliberately not shared code (see the design spec's own "Non-goals" section: one
drives off a live token stream for a half-typed line, the other off a fully compiled
`Job` tree), but both ultimately lean on the same `Command::completion_data()`/
`dynamic_output()`/`output_type()` machinery.
*/

use super::ValidationError;
use super::env::TypeEnv;
use crate::lang::argument::{ArgumentDefinition, ArgumentType, ArgumentValue, ValidationArgument};
use crate::lang::command::{Command, OutputType, Parameter, PipeInputType};
use crate::lang::command_invocation::resolve_through_namespace;
use crate::lang::job::Job;
use crate::lang::state::scope::Scope;
use crate::lang::value::value_type::ValueTypeExt;
use crate::lang::value::{Value, ValueDefinition, ValueType};
use std::collections::HashSet;

/// Resolves `command` -- the command position of a `CommandInvocation` -- to an actual,
/// concrete `Command`, whenever that's possible without running anything. Mirrors the
/// three resolution paths `super::resolve_command` already validates against
/// (`TypeEnv`-tracked bareword, a direct `env.get`, and the three `GetAttr` cases --
/// namespace member, type constructor, or ordinary method/operator), just returning the
/// resolved `Command` itself instead of only reporting whether resolution would
/// succeed. Needed because argument/pipe checking has to inspect a real command's own
/// `completion_data()`/`dynamic_output()`, which `TypeEnv` alone -- it only ever tracks
/// static *types*, never values -- can't provide.
///
/// Returns `None` whenever no concrete `Command` can be pinned down statically: a local
/// variable (even one whose static *type* `TypeEnv` already knows, e.g. a closure bound
/// by `:=` -- its real value doesn't exist in any real `Scope` yet at validation time,
/// same reasoning as `super::resolve_command`'s own doc comment), an external process
/// (not a `Command` value at all), or a reference this pass otherwise can't resolve.
/// Never a false positive downstream: every caller of this function treats `None` as
/// "nothing further can be checked here", exactly like every other `Option`-returning
/// helper in this pass.
pub(super) fn resolve_command_value(
    command: &ValueDefinition,
    type_env: &TypeEnv,
    env: &Scope,
) -> Option<Command> {
    match command {
        ValueDefinition::Identifier(name, _) => {
            let name_text = name.text();
            let name_str: &str = name_text.as_ref();
            if type_env.lookup(name_str).is_some() {
                return None;
            }
            match env.get(name_str) {
                Ok(Some(Value::Command(cmd))) => Some(cmd),
                _ => None,
            }
        }
        ValueDefinition::GetAttr(parent, entry) => {
            if let Some(Value::Command(cmd)) = resolve_through_namespace(command, env) {
                return Some(cmd);
            }
            let method_name = entry.text();
            if let Some(Value::Type(wrapped)) = super::resolve_known_value(parent, env) {
                // `$list.of`-style constructor access -- see `super::resolve_command`'s
                // own doc comment for why this needs the wrapped type, not just
                // `parent`'s own (always-`ValueType::Type`) static type.
                return ValueType::Type
                    .fields()
                    .get(method_name.as_ref() as &str)
                    .or_else(|| wrapped.fields().get(method_name.as_ref() as &str))
                    .cloned();
            }
            let parent_ty = super::static_type_of(parent, type_env, env)?;
            parent_ty.fields().get(method_name.as_ref() as &str).cloned()
        }
        _ => None,
    }
}

/// Converts one real, compiled `ArgumentDefinition` into the `ValidationArgument` shape
/// a command's `dynamic_output` function (and this module's own type-mismatch checks)
/// actually consume -- see `crate::lang::argument::ArgumentValue`'s own doc comment for
/// what each variant means. A literal argument gives the real `Value` directly; a
/// bareword/`GetAttr` whose static type is knowable (via `super::static_type_of`, the
/// same type-locking machinery `TypeEnv` already backs) gives just that `ValueType`;
/// anything else -- a substitution, an inline closure, an unresolvable reference --
/// gives `Unknown`, never a guess.
pub(super) fn to_validation_argument(
    arg: &ArgumentDefinition,
    type_env: &TypeEnv,
    env: &Scope,
) -> ValidationArgument {
    let argument_type = match &arg.argument_type {
        ArgumentType::Named(name) => Some(name.text().to_string()),
        _ => None,
    };
    let value = match &arg.value {
        ValueDefinition::Value(v, _) => ArgumentValue::Value(v.clone()),
        other => match super::static_type_of(other, type_env, env) {
            Some(t) => ArgumentValue::Type(t),
            None => ArgumentValue::Unknown,
        },
    };
    ValidationArgument {
        argument_type,
        switch_style: arg.switch_style,
        value,
        source: arg.source.clone(),
    }
}

/// Whether an argument whose own statically-known type is `actual` could still be
/// accepted by a parameter declared `expected`, accounting for three documented or
/// confirmed-by-real-code exceptions `ValueType::is_compatible_with` alone doesn't
/// know about (plain `==` for anything that isn't `Any`/`OneOf`, both ends of this
/// pass's own real compatibility question):
///
/// 1. A `string` value is silently converted wherever a `file` is expected (see
///    `ValueType::File`'s own `long_help` text: "builtin commands that expect a
///    `file` argument also accept a `string`, which crush converts automatically").
///    Confirmed as a real, no-false-positives-allowed necessity by a real regression:
///    `cmd`'s own body (`src/builtins/control/cmd.rs`'s `fn cmd`) accepts a
///    `Value::File` *or* `Value::String` in its first argument position by hand, even
///    though its own `#[signature(...)]`-declared `command: PathBuf` would, read
///    literally, only ever accept the former -- and a bare, unquoted command-mode
///    argument with no `.`/`/`/`~` in it (`cmd echo "hello"`'s own `echo`) lexes as a
///    plain `string`, not a `file`, in the first place
///    (`Lexer::scan_string_or_file_or_glob`), so this is the ordinary case, not an
///    edge case.
/// 2. A *named* `Vec<T>` field declares `Parameter.value_type` as `List(T)`, but its
///    generated parser (`signature/src/signature.rs`'s `vec_type_data`) *also* accepts
///    a single bare `T` value directly as shorthand for a one-element list --
///    `mappings` matches `(Some(name), T) => push(...)` *and*
///    `(Some(name), Value::List(_)) => dump_all(...)`. Confirmed as a live false
///    positive, not a hypothetical one: `http header="a:b"` (`header: Vec<String>` in
///    `src/builtins/io/http.rs`) was rejected with "expected `list $string`, got
///    `string`" despite being valid, already-accepted-at-runtime code.
/// 3. Two `List`s are accepted regardless of their exact element type, matched by
///    outer constructor only -- the real per-element check happens once each element
///    is actually consumed (`dump_all`), which this static pass has no way to
///    pre-verify any more precisely than `ValueType::List(_)` already says; rejecting
///    on an element-type mismatch alone would be a real false positive for the common
///    case (e.g. a statically-`List(Any)`-typed argument given to a `List(String)`
///    parameter). This also covers a `SimpleSignature::Dict`-typed field (used for a
///    Rust `Dict` field) declaring `Parameter.value_type` as `ValueType::Struct`
///    (`signature/src/simple_signature.rs`'s own `value_type_real()`) while its real
///    generated parser matches `Value::Dict` directly (`value()`, same file) -- a
///    declared/real mismatch in the existing signature macro itself, not something
///    this validator should trust literally. Not reachable through any builtin
///    argument today (there's no way yet to get a statically-`Dict`-typed argument),
///    but a real closure parameter with a `$dict` type annotation (Task 6) will make
///    it reachable, so it's handled here now rather than left for that task to
///    rediscover.
fn type_is_acceptable(expected: &ValueType, actual: &ValueType) -> bool {
    if expected.is_compatible_with(actual) {
        return true;
    }
    if matches!(actual, ValueType::String) && expects_file(expected) {
        return true;
    }
    match expected {
        ValueType::List(inner) => {
            matches!(actual, ValueType::List(_)) || type_is_acceptable(inner, actual)
        }
        ValueType::Struct => matches!(actual, ValueType::Dict(_, _)),
        _ => false,
    }
}

/// Whether `expected` is (or, via `OneOf`, could be satisfied by) `ValueType::File` --
/// see `type_is_acceptable`'s own doc comment.
fn expects_file(expected: &ValueType) -> bool {
    match expected {
        ValueType::File => true,
        ValueType::OneOf(types) => types.iter().any(expects_file),
        _ => false,
    }
}

/// Checks a single argument's own statically-known type (if any) against `param`'s
/// declared `value_type`, via `type_is_acceptable` -- itself built on
/// `ValueType::is_compatible_with`, the same compatibility rule the real runtime
/// closure-argument checker already uses (`src/lang/command/closure.rs`), which,
/// unlike a plain `==`, correctly treats `ValueType::Any`/`OneOf(...)` as accepting
/// whatever they're declared to accept. An argument whose static type isn't knowable
/// is silently skipped -- reduced coverage, never a false positive.
fn check_argument_type(
    param: &Parameter,
    arg: &ArgumentDefinition,
    type_env: &TypeEnv,
    env: &Scope,
    errors: &mut Vec<ValidationError>,
) {
    let converted = to_validation_argument(arg, type_env, env);
    let actual = match &converted.value {
        ArgumentValue::Value(v) => Some(v.value_type()),
        ArgumentValue::Type(t) => Some(t.clone()),
        ArgumentValue::Unknown => None,
    };
    if let Some(actual) = actual {
        if !type_is_acceptable(&param.value_type, &actual) {
            errors.push(ValidationError::new(
                format!(
                    "Wrong type for argument `{}`: expected `{}`, got `{}`",
                    param.name, param.value_type, actual
                ),
                &arg.source,
            ));
        }
    }
}

/// The flat, single-invocation half of `check_arguments` -- most of what the design
/// spec's "Argument validation" section describes, checked against `cmd.completion_data()`
/// exactly as `src/util/highlight.rs` already checks named arguments against (see
/// `allowed_named_argument`/`named_argument_type` there): an unknown named argument, a
/// knowable argument type mismatched against `Parameter.value_type`, and too many
/// positional arguments. Does *not* recurse into any argument's own nested
/// substitution -- that's `check_nested_jobs`'s job, called once per argument by
/// `check_arguments` below.
///
/// **Deliberately does not check for a missing *required* parameter, despite the
/// design spec's own "Argument validation" section describing one** (confirmed, by a
/// real regression, not assumed going in): `Parameter.default.is_none()` cannot
/// actually distinguish "genuinely required" from "an `Option<T>`-typed field with no
/// explicit `#[default(...)]`, which is still optional at runtime" -- both produce the
/// exact same `Parameter { default: None, .. }`, since `default` is populated purely
/// from an explicit `#[default(...)]` attribute (see `signature/src/lib.rs`'s own field
/// loop), never from the Rust field's type. `seq`'s `from`/`to`/`step: Option<i128>`
/// (no `#[default(...)]`, all genuinely optional) is exactly this shape, and a first
/// attempt at this check flagged a bare `seq` call -- and so every real script using
/// `for`/`while`/`if`/`group`/anything built on `seq` -- as "missing required
/// arguments `from`, `to`, `step`", a real false positive, not a hypothetical one.
/// Implementing this soundly would need a new, dedicated "is this truly required"
/// signal added to `Parameter` itself (a `signature`-crate change touching every
/// existing builtin's generated code) -- far beyond this task's own stated scope
/// (`checks.rs` plus wiring into `validate()`). Per this project's own overriding
/// principle ("never a false positive, reduced coverage is fine"), this one specific
/// bullet from the design spec is left unimplemented here rather than implemented
/// unsoundly.
///
/// Positional arguments are matched against `params` **in declaration order** (the
/// order `completion_data()` preserves, field by field), skipping any parameter already
/// supplied by name -- mirroring exactly how the real `#[signature(...)]`-generated
/// parser itself consumes its `_unnamed` argument queue (see
/// `signature/src/signature.rs`'s per-type `unnamed_mutate` blocks). This is why the
/// walk below is a single pass over `params` in order, not "every ordinary parameter,
/// then whatever's left over goes to the one variadic parameter": in every real
/// `#[unnamed()]`-using signature (`echo`, `files`, `sort`, `group`, ...) the variadic
/// field is declared *first*, so it's the one that greedily drains the *entire*
/// positional queue, and every ordinary field declared *after* it (always given a
/// `#[default(...)]` in practice, matching this) is left with nothing positional at
/// all -- never a false positive against something like `echo hello`, which a naive
/// "ordinary params first" ordering would wrongly try to match `hello` against `echo`'s
/// own trailing `raw: bool` parameter instead of its leading, variadic `values`.
/// A spread argument (`@ $list`/`@@ $dict`) short-circuits every count/presence check
/// below -- it expands into an unknown number of ordinary arguments only at eval time,
/// so none of that is knowable statically; the named-argument-name/type checks above
/// that point are unaffected, since they only ever look at this call's *other*,
/// ordinary arguments.
fn check_arguments_flat(
    cmd: &Command,
    args: &[ArgumentDefinition],
    type_env: &TypeEnv,
    env: &Scope,
    errors: &mut Vec<ValidationError>,
) {
    let params = cmd.completion_data();
    if params.is_empty() {
        // An empty `completion_data()` isn't itself a declaration that this command
        // accepts zero arguments -- a hand-built `Command` that genuinely takes an
        // arbitrary number of arguments with no fixed shape (`and`/`or`, built via
        // `<dyn CrushCommand>::condition(...)` with `vec![]`, `src/builtins/cond.rs`)
        // looks exactly the same as one that truly accepts none at all; there is no
        // signal here to tell the two apart. Confirmed by a real regression: without
        // this, `$x or $y` (two ordinary, legal arguments to `or`) was flagged as
        // "too many positional arguments: expected 0, got 2". Skipping every check
        // below whenever there's nothing declared to check against is the
        // conservative, never-a-false-positive choice.
        return;
    }
    let accepts_arbitrary_named = params.iter().any(|p| p.named);

    let has_spread = args.iter().any(|a| {
        matches!(
            a.argument_type,
            ArgumentType::ArgumentList | ArgumentType::ArgumentDict
        )
    });

    let mut named_given: HashSet<String> = HashSet::new();

    for arg in args {
        if let ArgumentType::Named(name) = &arg.argument_type {
            let name_str = name.text().to_string();
            named_given.insert(name_str.clone());
            match params.iter().find(|p| p.name.to_string() == name_str) {
                Some(param) => check_argument_type(param, arg, type_env, env, errors),
                None if accepts_arbitrary_named => {}
                None => {
                    errors.push(ValidationError::new(
                        format!("Unknown named argument `{}`", name_str),
                        &arg.source,
                    ));
                }
            }
        }
    }

    if has_spread {
        return;
    }

    let positional: Vec<&ArgumentDefinition> = args
        .iter()
        .filter(|a| matches!(a.argument_type, ArgumentType::Unnamed))
        .collect();

    let mut idx = 0usize;
    // Once the one `#[unnamed()]` parameter (if any) has drained the queue, every
    // ordinary parameter declared after it can never get a positional value either --
    // see this function's own doc comment.
    let mut past_variadic = false;
    for param in params {
        if named_given.contains(&param.name.to_string()) {
            if param.unnamed {
                past_variadic = true;
            }
            continue;
        }
        if param.unnamed {
            // Checked *before* `param.named` below: a hand-built `Parameter` can set
            // both flags on the very same entry at once (e.g. `select`'s own
            // placeholder parameter, `src/builtins/stream/mod.rs`'s `select_command`),
            // meaning it's simultaneously "accepts any named argument" *and* "also
            // greedily consumes whatever's left positionally" -- `select file type`
            // is exactly this. Skipping the positional consumption below just because
            // `named` is *also* true would wrongly reject that as "too many positional
            // arguments" (confirmed by a real regression: `files | select file`).
            for arg in &positional[idx..] {
                check_argument_type(param, arg, type_env, env, errors);
            }
            idx = positional.len();
            past_variadic = true;
            continue;
        }
        if param.named {
            // A pure named catch-all (`unnamed` false) never consumes a positional
            // argument on its own.
            continue;
        }
        if past_variadic {
            // Nothing left in the positional queue could ever reach this field (see
            // this function's own doc comment) -- but whether that's actually a
            // problem is exactly the "missing required" question this function
            // deliberately doesn't attempt to answer.
            continue;
        }
        if idx < positional.len() {
            check_argument_type(param, positional[idx], type_env, env, errors);
            idx += 1;
        }
    }

    // No variadic parameter ever ran (`past_variadic` would already be true
    // otherwise), so any positional argument left unconsumed here is provably one too
    // many -- there is nothing left in `params` that could ever claim it.
    if !past_variadic && idx < positional.len() {
        errors.push(ValidationError::new(
            format!(
                "Too many positional arguments: expected {}, got {}",
                params.iter().filter(|p| !p.unnamed && !p.named).count(),
                positional.len()
            ),
            &positional[idx].source,
        ));
    }
}

/// Recurses into every `Job` reachable from `value_def` through a substitution --
/// `ValueDefinition::JobDefinition`/`JobListDefinition`, the shape a parenthesized
/// expression-mode argument (`echo (3 + 4s)`) or a `$(...)` substitution compiles to.
/// This matters even for an *operator* like `3 + 4s`: operators desugar to exactly this
/// same shape at compile time (`crate::lang::ast::operator_method` wraps the method call
/// in a `Node::Substitution`), so without this, `echo (3 + 4s)`'s own `__add__` call --
/// one level down inside `echo`'s own argument -- would never be reached at all.
///
/// Deliberately narrow: this only ever calls `check_arguments` on whatever nested
/// `CommandInvocation`s it finds (so a nested call's own arguments get exactly the same
/// treatment a top-level one does, including further recursion into *its* arguments).
/// It does **not** attempt command-*name* resolution-error reporting for an invocation
/// that doesn't resolve (reduced coverage there, not a false positive -- full recursive
/// resolution is Task 6's job), and it does **not** check pipe-type compatibility for a
/// nested job's own pipeline (`check_pipe` is only ever called on a real top-level `Job`
/// by `validate()`, in `super`). It also never recurses into a `ClosureDefinition`'s own
/// body -- a substitution introduces no new scope of its own (see the design spec's
/// "What it walks" section), so it's walked in this very same `type_env` frame with no
/// new bindings; a closure gets its own fresh frame and its own recursion, which is
/// Task 6's job, not this one.
fn check_nested_jobs(
    value_def: &ValueDefinition,
    type_env: &TypeEnv,
    env: &Scope,
    errors: &mut Vec<ValidationError>,
) {
    let jobs: &[Job] = match value_def {
        ValueDefinition::JobDefinition(job) => std::slice::from_ref(job.as_ref()),
        ValueDefinition::JobListDefinition(jobs, _) => jobs,
        _ => return,
    };
    for job in jobs {
        for invocation in job.commands() {
            match resolve_command_value(invocation.command(), type_env, env) {
                Some(cmd) => {
                    errors.extend(check_arguments(&cmd, invocation.arguments(), type_env, env));
                }
                None => {
                    for arg in invocation.arguments() {
                        check_nested_jobs(&arg.value, type_env, env, errors);
                    }
                }
            }
        }
    }
}

/// Checks `args` -- the real arguments a `CommandInvocation` resolved to `cmd` was
/// actually given -- against `cmd`'s own declared parameters (see
/// `check_arguments_flat`), then recurses into every argument's own value in turn to
/// find and check any further, substitution-nested `CommandInvocation` the same way
/// (see `check_nested_jobs`) -- so a mismatch buried inside a parenthesized sub-
/// expression or a `$(...)` substitution is caught exactly like one written directly as
/// a top-level argument.
pub(super) fn check_arguments(
    cmd: &Command,
    args: &[ArgumentDefinition],
    type_env: &TypeEnv,
    env: &Scope,
) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    check_arguments_flat(cmd, args, type_env, env, &mut errors);
    for arg in args {
        check_nested_jobs(&arg.value, type_env, env, &mut errors);
    }
    errors
}

/// Resolves `output`/`input` into whatever flows into the *next* pipeline stage --
/// `OutputType::calculate`'s own job, but that method is private to
/// `crate::lang::command`, so this is a local re-implementation, exactly mirroring
/// `src/util/highlight.rs`'s private `resolve_output` of the same name.
fn resolve_output(output: &OutputType, input: &PipeInputType) -> PipeInputType {
    match output {
        OutputType::Unknown => PipeInputType::Unknown,
        OutputType::Known(t) => PipeInputType::Known(t.clone()),
        OutputType::Passthrough => match input {
            PipeInputType::Known(t) => PipeInputType::Known(t.clone()),
            _ => PipeInputType::Unknown,
        },
    }
}

/// Whether `t` is one of the extra types `Value::stream()` (`src/lang/value/mod.rs`)
/// silently accepts as real pipe input beyond an actual table shape -- `List`, `Dict`,
/// `Struct`, `Scope`, `Glob`. A `dynamic_output` function's own declared check (e.g.
/// `sort_dynamic_output`, which only ever recognizes `Table`/`TableInputStream`/
/// `TableOutputStream`) typically has no way to know about this broader real-runtime
/// conversion -- it just sees whatever `PipeInputType` is declared to flow in.
/// Confirmed by a real regression: without narrowing one of these to
/// `PipeInputType::Unknown` before calling `dynamic_output` (see `check_pipe` below),
/// `$list.of 1 2 3 | sort` -- a real, already-passing case, `tests/sort_nan.crush` --
/// was wrongly flagged as a pipe-type mismatch, even though `sort`'s own real body
/// accepts a `List` just fine via exactly this conversion. This is the conservative,
/// never-a-false-positive choice: it costs this check precision for these five extra
/// types specifically, not correctness -- a `dynamic_output` function that genuinely
/// can't handle one of them still rejects it, just at runtime instead of statically.
fn is_extra_streamable(t: &ValueType) -> bool {
    matches!(
        t,
        ValueType::List(_) | ValueType::Dict(_, _) | ValueType::Struct | ValueType::Scope | ValueType::Glob
    )
}

/// Checks `job`'s own pipeline for type compatibility between consecutive stages --
/// mirroring `src/util/highlight.rs`'s `finalize_command`/`resolve_output` exactly (see
/// that function's own doc comment), just driven by real, already-resolved types from
/// the compiled `Job` instead of ones approximated from a token stream. Walks
/// `job.commands()` in order, computing `PipeInputType::None` for the first stage and
/// the previous stage's own resolved output for every later one, then feeding that into
/// the next stage's `dynamic_output()` (via arguments converted by
/// `to_validation_argument`) if it has one, falling back to its static `output_type()`
/// otherwise -- exactly as `sort_dynamic_output` (`src/builtins/stream/sort.rs`)
/// expects, which is what actually rejects `3 | sort`.
///
/// A stage whose command doesn't resolve to a concrete `Command` (see
/// `resolve_command_value`) can still be a bare literal job head with no arguments at
/// all (`3 | sort`'s own first stage) -- that literal's own type still flows forward,
/// the same way `highlight.rs`'s own `literal_job_output` does; anything else
/// unresolved (a local variable, a substitution, an external process) simply can't be
/// ruled out further downstream, so pipe checking continues with `PipeInputType::Unknown`
/// from that point on -- reduced coverage, never a false positive.
pub(super) fn check_pipe(job: &Job, type_env: &TypeEnv, env: &Scope) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    let mut pipe_input = PipeInputType::None;

    for invocation in job.commands() {
        let resolved = resolve_command_value(invocation.command(), type_env, env);
        pipe_input = match &resolved {
            Some(cmd) => match cmd.dynamic_output() {
                Some(f) => {
                    let args: Vec<ValidationArgument> = invocation
                        .arguments()
                        .iter()
                        .map(|a| to_validation_argument(a, type_env, env))
                        .collect();
                    let dynamic_input = match &pipe_input {
                        PipeInputType::Known(t) if is_extra_streamable(t) => PipeInputType::Unknown,
                        other => other.clone(),
                    };
                    match f(dynamic_input.clone(), &args) {
                        Ok(output) => resolve_output(&output, &dynamic_input),
                        Err(e) => {
                            // `e` may already carry a more precise location than this
                            // whole invocation's own `source()` -- e.g. `sort`'s own
                            // unknown-column case (`sort_dynamic_output`) builds its
                            // error via `arg.error(...)`, which attaches that one
                            // argument's own `Source`. Falling back to the
                            // invocation's source only when the error itself didn't
                            // attach a more specific one of its own.
                            let location = e
                                .source()
                                .clone()
                                .unwrap_or_else(|| invocation.source().clone());
                            errors.push(ValidationError::new(e.message(), &location));
                            PipeInputType::Unknown
                        }
                    }
                }
                None => {
                    let as_output = match &pipe_input {
                        PipeInputType::None | PipeInputType::Unknown => OutputType::Unknown,
                        PipeInputType::Known(t) => OutputType::Known(t.clone()),
                    };
                    match cmd.output_type(&as_output) {
                        Some(t) => PipeInputType::Known(t.clone()),
                        None => PipeInputType::Unknown,
                    }
                }
            },
            None => {
                let literal_output = if invocation.arguments().is_empty() {
                    match invocation.command() {
                        ValueDefinition::Value(v, _) => Some(v.value_type()),
                        _ => None,
                    }
                } else {
                    None
                };
                match literal_output {
                    Some(t) => PipeInputType::Known(t),
                    None => PipeInputType::Unknown,
                }
            }
        };
    }

    errors
}
