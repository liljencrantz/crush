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

As of Task 6, this module only ever checks *one* `CommandInvocation` at a time
(`check_arguments_flat`/`compute_pipe_inputs`) -- finding every `CommandInvocation` worth
checking in the first place, including every one nested inside a closure body or a
`$(...)`/`(...)` substitution, is `super`'s own recursive job-list walker's job
(`validate::walk_jobs`), which calls back into `check_arguments_flat` for each one it
resolves. `compute_pipe_inputs` additionally hands that walker the `PipeInputType`
flowing into each stage of a job, needed for the `where` carve-out (seeding its
condition closure's column bindings only when that type is statically known).
*/

use super::ValidationError;
use super::env::TypeEnv;
use crate::lang::argument::{ArgumentDefinition, ArgumentType, ArgumentValue, ValidationArgument};
use crate::lang::command::{Command, CrushCommand, OutputType, Parameter, PipeInputType};
use crate::lang::command_invocation::resolve_through_namespace;
use crate::lang::helper::pool::HelperAccess;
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
    access: &HelperAccess,
) -> Option<Command> {
    match command {
        ValueDefinition::Identifier(name, _) => {
            let name_text = name.text();
            let name_str: &str = name_text.as_ref();
            if type_env.lookup(name_str).is_some() || type_env.globals_untrusted() {
                return None;
            }
            match env.get(name_str) {
                Ok(Some(Value::Command(cmd))) => Some(cmd),
                _ => None,
            }
        }
        ValueDefinition::GetAttr(parent, entry) => {
            // `resolve_through_namespace` only ever consults the real `env`, so it can't
            // tell that the chain's root bareword is shadowed -- by a local declaration
            // this pass already tracks, or by anything a dynamic scope mutation might
            // have declared (`TypeEnv::globals_untrusted`). Either way the namespace it
            // finds says nothing about what will actually run.
            if !type_env.globals_untrusted() && !super::chain_root_is_local(command, type_env) {
                if let Some(Value::Command(cmd)) = resolve_through_namespace(command, env) {
                    return Some(cmd);
                }
            }
            let method_name = entry.text();
            if let Some(Value::Type(wrapped)) = super::resolve_known_value(parent, type_env, env) {
                // `$list.of`-style constructor access -- see `super::resolve_command`'s
                // own doc comment for why this needs the wrapped type, not just
                // `parent`'s own (always-`ValueType::Type`) static type.
                return ValueType::Type
                    .fields()
                    .get(method_name.as_ref() as &str)
                    .or_else(|| wrapped.fields().get(method_name.as_ref() as &str))
                    .cloned();
            }
            let parent_ty = super::member_parent_type(parent, type_env, env, access)?;
            parent_ty.fields().get(method_name.as_ref() as &str).cloned()
        }
        _ => None,
    }
}

/// Resolves a bare `ValueDefinition` to the `ArgumentValue` shape a `dynamic_output`
/// function consumes -- see `crate::lang::argument::ArgumentValue`'s own doc comment
/// for what each variant means. A literal value gives the real `Value` directly; a
/// bareword/`GetAttr` whose static type is knowable (via `super::static_type_of`, the
/// same type-locking machinery `TypeEnv` already backs) gives just that `ValueType`;
/// anything else -- a substitution, an inline closure, an unresolvable reference --
/// gives `Unknown`, never a guess. Shared by `to_validation_argument` (a real argument)
/// and `compute_pipe_inputs` (a `GetAttr` invocation's own *parent*, for
/// `DynamicOutputFn`'s `receiver` parameter).
pub(super) fn value_def_to_argument_value(
    value_def: &ValueDefinition,
    type_env: &TypeEnv,
    env: &Scope,
    access: &HelperAccess,
) -> ArgumentValue {
    match value_def {
        ValueDefinition::Value(v, _) | ValueDefinition::Bound { value: v, .. } => ArgumentValue::Value(v.clone()),
        // A closure literal (`{...}`) written directly as an argument -- the
        // overwhelmingly common shape for a `Command`-typed argument (`if`/`try`'s own
        // true_clause/false_clause, `timeout`'s command, a future `fold`'s body) --
        // compiles the exact same `Value::Command` `ValueDefinition::eval`'s own
        // `ClosureDefinition` arm would produce at runtime, via the same
        // `closure_block` constructor, without running any of the closure's own body:
        // `Closure::block` only computes its return type statically
        // (`return_type_of`), the same mechanism `help` on a closure already relies on.
        // Before this, a `dynamic_output` function taking a `Command` argument (e.g.
        // `if_dynamic_output`) only ever saw `ArgumentValue::Unknown` for a closure
        // literal, never resolving unless it was written through a bound variable
        // first -- a real, documented gap this closes for the common, parameterless
        // case.
        //
        ValueDefinition::ClosureDefinition {
            signature: None,
            jobs,
            source,
            ..
        } => ArgumentValue::Value(Value::Command(<dyn CrushCommand>::closure_block(
            jobs.clone(),
            env,
            source.clone(),
        ))),
        // A closure declared with an explicit signature (`{ |x: integer| ... }`) --
        // resolved via `closure_command_pure`, which only succeeds when every one of
        // the signature's own type/default expressions is provably side-effect-free
        // (`ValueDefinition::eval_pure`); falls through to the generic
        // `static_type_of` path below (-> `Unknown`) the moment any of them isn't,
        // same as this whole `ClosureDefinition` case behaved before `eval_pure`
        // existed -- never partially resolved, and never executing anything to find
        // out either way.
        ValueDefinition::ClosureDefinition {
            signature: Some(signature),
            name,
            jobs,
            source,
        } => match <dyn CrushCommand>::closure_command_pure(
            name.clone(),
            signature.clone(),
            jobs.clone(),
            env,
            source.clone(),
        ) {
            Some(cmd) => ArgumentValue::Value(Value::Command(cmd)),
            None => ArgumentValue::Unknown,
        },
        // A name bound to a type value (`$integer`, or a type an earlier interactive
        // statement declared) -- or to a class or mixin, which `Value::as_type` reads as
        // the type of its instances -- is that very value, as far as a `dynamic_output`
        // needing a type argument (`convert`, `cast`) is concerned -- through the same
        // trusted-binding lookup a closure parameter's annotation is resolved with. So is a
        // `$(list $integer)` substitution (see `super::known_parametrized_type`), the
        // receiver of `$($(list $integer).new)`.
        ValueDefinition::Identifier(_, _)
        | ValueDefinition::JobDefinition(_)
        | ValueDefinition::JobListDefinition(_, _)
            if super::resolve_known_value(value_def, type_env, env)
                .is_some_and(|v| v.as_type().is_ok()) =>
        {
            ArgumentValue::Value(super::resolve_known_value(value_def, type_env, env).unwrap())
        }
        other => match super::static_type_of(other, type_env, env, access) {
            Some(t) => ArgumentValue::Type(t),
            None => ArgumentValue::Unknown,
        },
    }
}

/// Converts one real, compiled `ArgumentDefinition` into the `ValidationArgument` shape
/// a command's `dynamic_output` function (and this module's own type-mismatch checks)
/// actually consume.
pub(super) fn to_validation_argument(
    arg: &ArgumentDefinition,
    type_env: &TypeEnv,
    env: &Scope,
    access: &HelperAccess,
) -> ValidationArgument {
    let argument_type = match &arg.argument_type {
        ArgumentType::Named(name) => Some(name.text().to_string()),
        _ => None,
    };
    let value = value_def_to_argument_value(&arg.value, type_env, env, access);
    ValidationArgument {
        argument_type,
        switch_style: arg.switch_style,
        value,
        source: arg.source.clone(),
    }
}

/// Whether an argument whose own statically-known type is `actual` could still be
/// accepted by a parameter declared `expected`. Built on `ValueType::may_accept`, the
/// static form of compatibility: struct types are checked strictly, field by field, but a
/// type that is `Any` (statically unknown) at any depth might fit, so it is accepted. On
/// top of that, three documented or confirmed-by-real-code exceptions `may_accept` alone
/// doesn't know about:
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
///    parameter).
fn type_is_acceptable(expected: &ValueType, actual: &ValueType) -> bool {
    if expected.may_accept(actual) {
        return true;
    }
    if matches!(actual, ValueType::String) && expects_file(expected) {
        return true;
    }
    match expected {
        ValueType::List(inner) => {
            matches!(actual, ValueType::List(_)) || type_is_acceptable(inner, actual)
        }
        _ => false,
    }
}

/// Whether a parameter of type `expected` takes a type (or, as a named `Vec<T>` does, a
/// list of them): what a class or mixin argument is read as.
fn param_accepts_type(expected: &ValueType) -> bool {
    match expected {
        ValueType::Type => true,
        ValueType::List(inner) => param_accepts_type(inner),
        ValueType::OneOf(types) => types.iter().any(param_accepts_type),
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
/// `ValueType::may_accept`, the static form of the compatibility rule the real runtime
/// closure-argument checker uses (`crush-lang/src/command/closure.rs`), which,
/// unlike a plain `==`, correctly treats `ValueType::Any`/`OneOf(...)` as accepting
/// whatever they're declared to accept. An argument whose static type isn't knowable
/// is silently skipped -- reduced coverage, never a false positive.
fn check_argument_type(
    param: &Parameter,
    arg: &ArgumentDefinition,
    type_env: &TypeEnv,
    env: &Scope,
    access: &HelperAccess,
    errors: &mut Vec<ValidationError>,
) {
    let converted = to_validation_argument(arg, type_env, env, access);
    let actual = match &converted.value {
        // A class or mixin is read as a type wherever one is expected (`Value::as_type`),
        // so it is one as far as this check is concerned.
        ArgumentValue::Value(v) if param_accepts_type(&param.value_type) && v.as_type().is_ok() => {
            Some(ValueType::Type)
        }
        ArgumentValue::Value(v) => Some(v.value_type()),
        // A struct only known by its type may be a class or mixin, or a data struct: only
        // the value can tell.
        ArgumentValue::Type(ValueType::Struct(_)) if param_accepts_type(&param.value_type) => None,
        ArgumentValue::Type(t) => Some(t.clone()),
        ArgumentValue::Unknown => None,
    };
    if let Some(actual) = actual {
        if !type_is_acceptable(&param.value_type, &actual) {
            errors.push(ValidationError::new(
                format!(
                    "Wrong type for argument `{}`: expected `{}`, got `{}`",
                    param.name,
                    param.value_type.brief(),
                    actual.brief()
                ),
                &arg.source,
            ));
            return;
        }
    }

    // `#[values(...)]` (`Parameter.allowed`) is a value-level constraint, not a
    // type-level one, so it can only ever be checked against a literal/baked
    // `ArgumentValue::Value` -- knowing just the argument's *type* (`ArgumentValue::
    // Type`, e.g. a type-locked local variable) says nothing about which of the
    // allowed values it might hold at runtime, so that case is left unchecked here,
    // same as everywhere else in this pass. Skipped entirely once the type check
    // above already failed, to avoid reporting two different complaints about the
    // same argument.
    if let Some(allowed) = &param.allowed {
        if let ArgumentValue::Value(v) = &converted.value {
            if !allowed.contains(v) {
                errors.push(ValidationError::new(
                    format!(
                        "Invalid value for argument `{}`: `{}` is not one of {}",
                        param.name,
                        v,
                        allowed
                            .iter()
                            .map(|a| format!("`{}`", a))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    &arg.source,
                ));
            }
        }
    }
}

/// The flat, single-invocation half of argument validation -- most of what the design
/// spec's "Argument validation" section describes, checked against `cmd.completion_data()`
/// exactly as `src/util/highlight.rs` already checks named arguments against (see
/// `allowed_named_argument`/`named_argument_type` there): an unknown named argument, a
/// knowable argument type mismatched against `Parameter.value_type`, and too many
/// positional arguments. Does *not* recurse into any argument's own nested
/// closure/substitution -- as of Task 6, that's `super`'s own recursive job-list walker's
/// job (`validate::walk_jobs`), which calls back into this function for every nested
/// `CommandInvocation` it resolves, exactly the way it calls it for a top-level one.
/// (Up through Task 5, this recursion lived here, in a since-removed `check_nested_jobs`/
/// `check_arguments` pair -- folded into the general walk rather than kept as a second,
/// narrower path, per Task 6's own required refactor.)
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
pub(super) fn check_arguments_flat(
    cmd: &Command,
    args: &[ArgumentDefinition],
    type_env: &TypeEnv,
    env: &Scope,
    access: &HelperAccess,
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
                Some(param) => check_argument_type(param, arg, type_env, env, access, errors),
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
                check_argument_type(param, arg, type_env, env, access, errors);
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
            check_argument_type(param, positional[idx], type_env, env, access, errors);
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

/// Whether `t` is one of the extra types `Value::stream()` (`crush-lang/src/value/mod.rs`)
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
        ValueType::List(_) | ValueType::Dict(_, _) | ValueType::Struct(_) | ValueType::Scope | ValueType::Glob
    )
}

/// One entry per stage of a job: a job is usually a single command or a short
/// pipeline, and this is computed for every job the validator looks at.
pub(super) type PipeInputs = smallvec::SmallVec<[PipeInputType; 4]>;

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
///
/// Also returns, alongside the per-stage vector, the `PipeInputType` that flows *into*
/// each of `job`'s own stages (aligned with `job.commands()`, one entry per invocation,
/// pushed *before* that invocation's own output is folded in) -- needed by `super`'s
/// recursive job-list walker to know, at the moment it reaches a `where` invocation,
/// what its condition closure's own column bindings should be seeded with (see that
/// carve-out's own doc comment) -- and, as the second element of the returned tuple,
/// `job`'s own *final* output (the running `pipe_input` after the last stage), used by
/// `job_output_type` below to let `static_type_of` see through a `$(...)`/`(...)`
/// substitution.
pub(super) fn compute_pipe_inputs(
    job: &Job,
    type_env: &TypeEnv,
    env: &Scope,
    access: &HelperAccess,
    errors: &mut Vec<ValidationError>,
) -> (PipeInputs, PipeInputType) {
    let mut result = PipeInputs::new();
    let mut pipe_input = PipeInputType::None;

    for invocation in job.commands() {
        result.push(pipe_input.clone());
        if let Some(instance_type) = new_instance_type(invocation.command(), type_env) {
            pipe_input = PipeInputType::Known(instance_type.clone());
            continue;
        }
        let resolved = resolve_command_value(invocation.command(), type_env, env, access);
        pipe_input = match &resolved {
            // A spread's arguments can't be known statically (see
            // `has_spread_argument`), so neither can the output they produce.
            Some(cmd) if cmd.has_dynamic_output() && super::has_spread_argument(invocation) => {
                PipeInputType::Unknown
            }
            Some(cmd) => {
                let dynamic = if cmd.has_dynamic_output() {
                    // A method call's `GetAttr` parent is this invocation's own
                    // receiver (`this`) -- the only way `dynamic_output` can see it,
                    // since it's never one of `invocation.arguments()`.
                    let receiver = match invocation.command() {
                        ValueDefinition::GetAttr(parent, _) => {
                            Some(value_def_to_argument_value(parent, type_env, env, access))
                        }
                        _ => None,
                    };
                    let args: smallvec::SmallVec<[ValidationArgument; 4]> = invocation
                        .arguments()
                        .iter()
                        .map(|a| to_validation_argument(a, type_env, env, access))
                        .collect();
                    let dynamic_input = match &pipe_input {
                        PipeInputType::Known(t) if is_extra_streamable(t) => PipeInputType::Unknown,
                        other => other.clone(),
                    };
                    cmd.dynamic_output_with(access, receiver, dynamic_input.clone(), &args)
                        .map(|result| (result, dynamic_input))
                } else {
                    None
                };
                match dynamic {
                    Some((Ok(output), dynamic_input)) => resolve_output(&output, &dynamic_input),
                    Some((Err(e), _)) => {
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
                    None => {
                        let as_output = match &pipe_input {
                            PipeInputType::None | PipeInputType::Unknown => OutputType::Unknown,
                            PipeInputType::Known(t) => OutputType::Known(t.clone()),
                        };
                        match cmd.output_type(&as_output) {
                            Some(t) => PipeInputType::Known(t),
                            None => PipeInputType::Unknown,
                        }
                    }
                }
            }
            None => {
                // `static_type_of` subsumes the old, narrower `Value`/`Bound`-only
                // match: it handles those identically, plus a `$(...)`/`(...)`
                // substitution used directly as a job's own head with no further
                // arguments (e.g. `$(echo 3) | sort`'s first stage) -- see
                // `job_output_type`'s own doc comment.
                let literal_output = if invocation.arguments().is_empty() {
                    super::static_type_of(invocation.command(), type_env, env, access)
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

    (result, pipe_input)
}

/// The type of what `command` creates, if it is `$point.new` with `$point` a variable
/// known to hold a class (see `TypeEnv::set_instance_type`): an instance of it.
fn new_instance_type<'a>(command: &ValueDefinition, type_env: &'a TypeEnv) -> Option<&'a ValueType> {
    let ValueDefinition::GetAttr(parent, entry) = command else {
        return None;
    };
    if entry.text().as_ref() as &str != "new" {
        return None;
    }
    let ValueDefinition::Identifier(name, _) = parent.as_ref() else {
        return None;
    };
    type_env.instance_type(name.text().as_ref())
}

/// `job`'s own statically-known final output type, if any -- the type a
/// `$(job)`/`(job)` substitution evaluates to. Reuses `compute_pipe_inputs`'s own
/// pipeline-walking logic (so a substitution's output is resolved exactly as
/// precisely as a top-level pipeline's own last stage is), discarding any errors it
/// collects along the way: those are already reported separately, by the real
/// recursive walk over this same job (see `recurse_into_argument_value`'s own
/// `JobDefinition`/`JobListDefinition` arms) -- this is purely a type lookup, run
/// again, possibly from a different call site, for `static_type_of`'s own purposes.
pub(super) fn job_output_type(
    job: &Job,
    type_env: &TypeEnv,
    env: &Scope,
    access: &HelperAccess,
) -> Option<ValueType> {
    // Memoized (see `TypeEnv::job_output_type_cache`'s own doc comment): a left-nested
    // chain of method calls (`1+1+1+...`) makes `static_type_of`'s `GetAttr` arm
    // recurse into this same `job`'s own type from two independent call paths at every
    // level, which is exponential, uncached. Keyed by the job's `Arc`-backed command
    // list's own stable address, not `&Job as *const Job` -- `Job` itself is a cheap
    // `Clone` (an `Arc` refcount bump) on every dispatch, which would give two
    // different addresses for what is semantically the same job.
    let key = job.commands().as_ptr() as usize;
    type_env.cached_job_output_type(key, || {
        // A backgrounded job (`cmd &`) is its own independent execution context: it
        // returns its own job id (an `Integer`) immediately, never whatever its last
        // stage would otherwise produce -- see `Job::eval`'s own `is_background` arm
        // (`context.output.send(Value::from(job_id))`). Checked first, since the job's
        // last stage's own type is simply irrelevant here, not merely unknown.
        if job.is_background() {
            return Some(ValueType::Integer);
        }
        match compute_pipe_inputs(job, type_env, env, access, &mut Vec::new()).1 {
            PipeInputType::Known(t) => Some(t),
            PipeInputType::None | PipeInputType::Unknown => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::data::table::ColumnType;

    #[test]
    fn a_dict_typed_argument_is_accepted_by_a_rust_dict_parameter() {
        // A Rust `Dict` signature field is declared as `Dict(Any, Any)` (Ruling 1).
        let expected = ValueType::Dict(Box::new(ValueType::Any), Box::new(ValueType::Any));
        let actual = ValueType::Dict(Box::new(ValueType::String), Box::new(ValueType::Integer));
        assert!(type_is_acceptable(&expected, &actual));
    }

    #[test]
    fn a_struct_field_of_unknown_type_might_fit() {
        let expected = ValueType::struct_of(&[ColumnType::new("x", ValueType::Integer, "")]);
        let actual = ValueType::struct_of(&[ColumnType::new("x", ValueType::Any, "")]);
        assert!(type_is_acceptable(&expected, &actual));
        let missing = ValueType::struct_of(&[ColumnType::new("y", ValueType::Any, "")]);
        assert!(!type_is_acceptable(&expected, &missing));
    }
}
