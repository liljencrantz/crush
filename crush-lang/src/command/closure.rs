use crate::lang::any_str::AnyStr;
use crate::lang::argument::{Argument, ArgumentDefinition, ArgumentType, SwitchStyle};
use crate::lang::ast::source::{Source, SourceType};
use crate::lang::ast::tracked_string::TrackedString;
use crate::lang::command::{Command, CrushCommand, OutputType, Parameter, ParameterDefinition};
use crate::lang::command_invocation::CommandInvocation;
use crate::lang::data::dict::Dict;
use crate::lang::data::list::List;
use crate::lang::data::table::ColumnType;
use crate::lang::errors::{
    CrushResult, CrushResultExtra, argument_error, error, serialization_error, terminate,
};
use crate::lang::help::Help;
use crate::lang::job::Job;
use crate::lang::pipe::{ValueSender, black_hole, empty_channel, pipe};
use crate::lang::serialization::model;
use crate::lang::serialization::model::{
    Element, SignatureDefinition, Values, element, normal_parameter_definition,
};
use crate::lang::serialization::capture::Discovery;
use crate::lang::serialization::{DeserializationState, Serializable, SerializationState, element_at};
use crate::lang::validate::declare::{DeclarationKind, as_declaration};
use crate::lang::state::contexts::{CommandContext, EvalContext, JobContext};
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::handles::JobHandle;
use crate::lang::state::scope::{Scope, ScopeType};
use crate::lang::value::value_type::ValueTypeExt;
use crate::lang::value::{Value, ValueDefinition, ValueType};
use crate::util::escape::unescape;
use ordered_map::{Entry, OrderedMap};
use std::collections::{HashSet, VecDeque};
use std::fmt::Display;
use std::sync::Arc;

#[derive(Clone)]
enum ClosureType {
    Block,
    Command {
        name: Option<AnyStr>,
        /// The parameter list as written, kept so that `recompile_with_self` can compile
        /// it again in another scope.
        signature: Arc<[ParameterDefinition]>,
        signature_data: Vec<Parameter>,
        signature_string: String,
        short_help: String,
        long_help: String,
    },
}

static BLOCK_SIGNATURE_DATA: Vec<Parameter> = vec![];

struct ArgumentData {
    value: Option<Value>,
    value_type: ValueType,
    /// `Parameter::annotated`.
    annotated: bool,
    default: Option<Value>,
    /// Whether `value` is a list the caller passed, bound as it is (shared): a list-typed
    /// parameter given a list by name once is that list, like any other argument. Given
    /// by name again, the arguments are collected into a new list instead, so the
    /// caller's list is copied into it first, never appended to.
    shared: bool,
}

impl ClosureType {
    fn scope_type(&self, source: &Source) -> ScopeType {
        match self {
            ClosureType::Block => ScopeType::Block,
            ClosureType::Command { name, .. } => ScopeType::Command {
                source: source.clone(),
                name: name.clone(),
            },
        }
    }

    fn completion_data(&self) -> &[Parameter] {
        match self {
            ClosureType::Block => &BLOCK_SIGNATURE_DATA,
            ClosureType::Command { signature_data, .. } => &signature_data,
        }
    }

    fn signature(&self) -> String {
        match self {
            ClosureType::Block => "block".to_string(),
            ClosureType::Command {
                signature_string, ..
            } => signature_string.clone(),
        }
    }

    fn short_help(&self) -> String {
        match self {
            ClosureType::Block => "A block of code".to_string(),
            ClosureType::Command { short_help, .. } => short_help.clone(),
        }
    }

    fn long_help(&self) -> Option<String> {
        match self {
            ClosureType::Block => None,
            ClosureType::Command { long_help, .. } => Some(long_help.clone()),
        }
    }

    fn name(&self) -> AnyStr {
        match self {
            ClosureType::Block => AnyStr::Borrowed("<block>"),
            ClosureType::Command { name, .. } => name
                .clone()
                .unwrap_or(AnyStr::Borrowed("<anonymous command>")),
        }
    }

    fn push_arguments_to_env(
        &self,
        source: &Source,
        mut arguments: Vec<Argument>,
        context: &mut EvalContext,
    ) -> CrushResult<()> {
        match self {
            ClosureType::Block => {
                let mut unnamed = vec![];
                for arg in arguments.drain(..) {
                    match arg.argument_type {
                        Some(name) => {
                            context.env.redeclare(name, arg.value)?;
                        }
                        None => {
                            unnamed.push(arg.value);
                        }
                    }
                }

                if !unnamed.is_empty() {
                    context.env.redeclare_reserved(
                        "__unnamed__",
                        Value::List(Arc::new(List::new_without_type(unnamed))),
                    )?;
                }
                Ok(())
            }
            ClosureType::Command { signature_data, .. } => {
                bind_arguments(
                    signature_data,
                    &self.name(),
                    source,
                    arguments,
                    context,
                    PositionalBinding::RequiredOnly,
                )
            }
        }
    }
}

/// Which parameters unnamed arguments are bound to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PositionalBinding {
    /// Only parameters without a default, in order: a closure's own rule.
    RequiredOnly,
    /// Every parameter not given by name, in order, defaults or not, a parameter
    /// keeping its default once the unnamed arguments run out: a builtin's
    /// `#[signature]` rule, which native commands follow too (`$dns.query NAME
    /// RECORD_TYPE` binds `record_type` even though it has a default).
    InOrder,
}

/// The error message for `value` not being accepted by the `expected` type of the
/// parameter `name` (`what` says which kind of parameter). A parameter holds its value,
/// so it is checked as stored (`ValueTypeExt::stores`): by type, not content, so a
/// `list $any` holding only integers isn't a `list $integer`. A struct value names the
/// first missing or mismatched field (`ValueTypeExt::store_mismatch`) rather than
/// spelling out both struct types in full.
fn wrong_type(
    closure_name: &AnyStr,
    what: &str,
    name: &str,
    expected: &ValueType,
    value: &Value,
) -> String {
    format!("`{}`: {}", closure_name, wrong_type_message(what, name, expected, value))
}

/// `wrong_type`'s message without the closure's name, for validation, which may not
/// know it.
pub(crate) fn wrong_type_message(what: &str, name: &str, expected: &ValueType, value: &Value) -> String {
    match (value, expected.store_mismatch(value)) {
        (Value::Struct(_), Some(reason)) => {
            format!("Wrong type for {} `{}`: {}.", what, name, reason)
        }
        _ => format!(
            "Wrong type `{}` for {} `{}`, expected `{}`.",
            value.value_type().brief(),
            what,
            name,
            expected.brief(),
        ),
    }
}

/// What `wrong_type` calls a parameter's default.
pub(crate) const DEFAULT_OF_PARAMETER: &str = "default of parameter";

/// Declares the parameter `name` bound to `value`. Its declared type, which a later
/// reassignment must fit, is its annotation, `$any` included, or, unannotated, the
/// value's type (see `ScopeData::declared_types`). An unannotated parameter's type is
/// `Any` too: `annotated` tells them apart (`Parameter::annotated`).
fn bind_parameter(
    context: &mut EvalContext,
    name: AnyStr,
    value: Value,
    annotation: &ValueType,
    annotated: bool,
) -> CrushResult<()> {
    if !annotated && *annotation == ValueType::Any {
        context.env.redeclare(name, value)
    } else {
        context.env.redeclare_typed(name, value, annotation.clone())
    }
}

pub(crate) fn bind_arguments(
    signature_data: &[Parameter],
    closure_name: &AnyStr,
    source: &Source,
    mut arguments: Vec<Argument>,
    context: &mut EvalContext,
    positional: PositionalBinding,
) -> CrushResult<()> {
    let mut named = None;
    let mut unnamed = VecDeque::new();
    let mut arg_data = OrderedMap::new();
    let mut unnamed_remainder = None;
    let mut named_remainder = None;
    for param in signature_data {
        if param.named {
            named = Some(OrderedMap::new());
            named_remainder = Some((param.name.clone(), param.value_type.clone()));
            continue;
        }
        if param.unnamed {
            unnamed_remainder = Some((param.name.clone(), param.value_type.clone()));
            continue;
        }
        arg_data.insert(
            param.name.clone(),
            ArgumentData {
                value: None,
                default: param.default.clone(),
                value_type: param.value_type.clone(),
                annotated: param.annotated,
                shared: false,
            },
        )
    }

    for arg in arguments.drain(..) {
        match arg.argument_type {
            Some(argument_name) => match arg_data.entry(argument_name.clone().into()) {
                Entry::Vacant(_) => {
                    if let Some(nn) = &mut named {
                        let (_, value_type) = named_remainder.as_ref().unwrap();
                        if value_type.stores(&arg.value) {
                            nn.insert(Value::from(argument_name.clone()), arg.value);
                        } else {
                            return argument_error(
                                wrong_type(closure_name, "named argument", &argument_name, value_type, &arg.value),
                                &arg.source,
                            );
                        }
                    } else {
                        return argument_error(
                            format!(
                                "`{}`: Unknown named argument `{}`.",
                                closure_name, argument_name
                            ),
                            &arg.source,
                        );
                    }
                }
                Entry::Occupied(mut e) => {
                    if let Some(subtype) = e.value().value_type.list_element().cloned() {
                        // The first list given by name is bound as it is, shared.
                        if e.value().value.is_none()
                            && matches!(arg.value, Value::List(_))
                            && e.value().value_type.stores(&arg.value)
                        {
                            let vt = e.value().value_type.clone();
                            e.insert(ArgumentData {
                                value: Some(arg.value),
                                value_type: vt,
                                annotated: e.value().annotated,
                                default: None,
                                shared: true,
                            });
                            continue;
                        }
                        let list = match &e.value().value {
                            // Given by name again: collect into a copy, not the caller's list.
                            Some(Value::List(l)) if e.value().shared => {
                                let l = Arc::new(l.copy());
                                e.insert(ArgumentData {
                                    value: Some(Value::List(l.clone())),
                                    value_type: e.value().value_type.clone(),
                                    annotated: e.value().annotated,
                                    default: None,
                                    shared: false,
                                });
                                l
                            }
                            Some(Value::List(l)) => l.clone(),
                            None => {
                                let l = Arc::new(List::new(subtype.clone(), vec![]));
                                e.insert(ArgumentData {
                                    value: Some(Value::List(l.clone())),
                                    value_type: e.value().value_type.clone(),
                                    annotated: e.value().annotated,
                                    default: None,
                                    shared: false,
                                });
                                l
                            }
                            _ => {
                                return argument_error(
                                    format!(
                                        "`{}`: Invalid state during argument parsing for named argument `{}`.",
                                        closure_name, argument_name
                                    ),
                                    source,
                                );
                            }
                        };
                        if let Value::List(arg_as_list) = &arg.value {
                            if list
                                .element_type()
                                .is_compatible_with(&arg_as_list.element_type())
                            {
                                list.append(&mut arg_as_list.iter().collect())?;
                            } else {
                                // The same message as for a list given positionally.
                                return argument_error(
                                    wrong_type(
                                        closure_name,
                                        "argument",
                                        &argument_name,
                                        &ValueType::list(list.element_type()),
                                        &arg.value,
                                    ),
                                    &arg.source,
                                );
                            }
                        } else {
                            if list.element_type().stores(&arg.value) {
                                list.append(&mut vec![arg.value])?;
                            } else {
                                return argument_error(
                                    format!(
                                        "`{}`: Wrong type for argument `{}`, expected `{}`, got `{}`.",
                                        closure_name,
                                        argument_name,
                                        list.element_type().brief(),
                                        arg.value.value_type().brief()
                                    ),
                                    &arg.source,
                                );
                            }
                        }
                    } else {
                        if e.value().value_type.stores(&arg.value) {
                            let vt = e.value().value_type.clone();
                            e.insert(ArgumentData {
                                value: Some(arg.value),
                                value_type: vt,
                                annotated: e.value().annotated,
                                default: None,
                                shared: false,
                            });
                        } else {
                            return argument_error(
                                wrong_type(closure_name, "argument", &argument_name, &e.value().value_type, &arg.value),
                                &arg.source,
                            );
                        }
                    }
                }
            },
            None => unnamed.push_back(arg),
        };
    }

    for data in arg_data {
        // In order, a positional argument, if any is left, takes precedence over the
        // default.
        let default = if positional == PositionalBinding::InOrder && !unnamed.is_empty() {
            None
        } else {
            data.1.default
        };
        match (data.1.value, default) {
            (Some(v), _) => {
                bind_parameter(context, data.0, v, &data.1.value_type, data.1.annotated)?;
            }
            (None, Some(default)) => {
                // Checked here, not only by validation, which knows a default's value
                // only when it is a literal or the like.
                if !data.1.value_type.stores(&default) {
                    return argument_error(
                        wrong_type(closure_name, DEFAULT_OF_PARAMETER, &data.0, &data.1.value_type, &default),
                        source,
                    );
                }
                bind_parameter(context, data.0, default, &data.1.value_type, data.1.annotated)?;
            }
            (None, None) => {
                if let Some(arg) = unnamed.pop_front() {
                    if data.1.value_type.stores(&arg.value) {
                        bind_parameter(context, data.0, arg.value, &data.1.value_type, data.1.annotated)?;
                    } else {
                        return argument_error(
                            wrong_type(closure_name, "argument", &data.0, &data.1.value_type, &arg.value),
                            &arg.source,
                        );
                    }
                } else {
                    return argument_error(
                        format!(
                            "`{}`: No argument supplied for parameter `{}`.",
                            closure_name, data.0
                        ),
                        source,
                    );
                }
            }
        }
    }

    match unnamed_remainder {
        None => {
            if let Some(argument) = &unnamed.pop_front() {
                return argument_error(
                    format!("`{}`: Stray unnamed argument.", closure_name),
                    &argument.source,
                );
            }
        }
        Some((name, value_type)) => {
            let mut values = Vec::with_capacity(unnamed.len());
            for a in unnamed.drain(..) {
                if value_type.stores(&a.value) {
                    values.push(a.value);
                } else {
                    return argument_error(
                        wrong_type(closure_name, "unnamed argument", &name, &value_type, &a.value),
                        &a.source,
                    );
                }
            }
            context.env.redeclare(name, List::new(value_type, values).into())?;
        }
    }

    match (named, named_remainder) {
        (None, None) => {}
        (Some(_), None) => {
            argument_error(
                format!("`{}`: Unknown named arguments.", closure_name),
                source,
            )?;
        }
        (None, Some((name, value_type))) => {
            context.env.redeclare(
                name,
                Dict::new(ValueType::String, value_type)?.into(),
            )?;
        }
        (Some(map), Some((name, value_type))) => {
            context.env.redeclare(
                name,
                Dict::new_with_data(ValueType::String, value_type, map)?.into(),
            )?;
        }
    }
    Ok(())
}

/// Binds `arguments` against `parameters` exactly as a call to a closure with that
/// signature binds them (`PositionalBinding::RequiredOnly`, defaults, type checks), in a
/// throwaway child scope of `parent_scope`, and returns each parameter's bound value, in
/// `parameters` order. Used by a class's `new` to bind its instance fields.
pub fn bind_parameter_values(
    parameters: &[Parameter],
    name: &AnyStr,
    source: &Source,
    arguments: Vec<Argument>,
    parent_scope: &Scope,
    global_state: &GlobalState,
) -> CrushResult<Vec<(AnyStr, Value)>> {
    let child_scope = parent_scope.create_child(parent_scope, ScopeType::Block);
    let mut context = EvalContext::new(child_scope, global_state.clone(), None);
    bind_arguments(
        parameters,
        name,
        source,
        arguments,
        &mut context,
        PositionalBinding::RequiredOnly,
    )?;
    parameters
        .iter()
        .map(|p| match context.env.get(&p.name)? {
            Some(value) => Ok((p.name.clone(), value)),
            None => error(format!(
                "`{}`: Internal error: parameter `{}` was not bound.",
                name, p.name
            )),
        })
        .collect()
}

pub struct Closure {
    jobs: Arc<[Job]>,
    parent_scope: Scope,
    closure_type: ClosureType,
    source: Source,
    /// Computed once, at creation time (see `return_type_of` and its call sites in
    /// `Closure::command`/`Closure::block`) -- never recomputed afterward, even if
    /// `parent_scope` later gains bindings that would resolve something this missed.
    return_type: Option<ValueType>,
    /// Whether this is a mixin's method: a closure literal in a mixin's body, or a method
    /// a mixin took over from one of its own mixins. Set when the mixin compiles its
    /// methods (`as_mixin_method`), and only then -- never inferred from where the
    /// closure was defined -- so that `bind` recompiles exactly these for the host
    /// class, never a closure that merely sees a variable named `self`.
    mixin_method: bool,
}

/// Whether `value_def` is the exact, hardcoded `$global.control.return` reference every
/// bare `return` keyword compiles to (see `Node::control_expr` in
/// `crush-lang/src/ast/node.rs`) -- never a generic bareword lookup, so this is a plain
/// structural match, the same technique `Node::is_val_ref` uses for `$global.types.val`.
/// `return` is a reserved word (`RESERVED_DECLARATION_NAMES`,
/// `crush-lang/src/state/scope.rs`) that can never be locally shadowed, so there's no need to
/// resolve this through `parent_scope` at all.
fn is_return_ref(value_def: &ValueDefinition) -> bool {
    match value_def {
        ValueDefinition::GetAttr(parent, entry) if entry.text().as_ref() == "return" => {
            match parent.as_ref() {
                ValueDefinition::GetAttr(grandparent, entry2)
                    if entry2.text().as_ref() == "control" =>
                {
                    matches!(
                        grandparent.as_ref(),
                        ValueDefinition::Identifier(name, _) if name.text().as_ref() == "global"
                    )
                }
                _ => false,
            }
        }
        _ => false,
    }
}

/// Recursively collects the statically-known type of every explicit `return`'s own
/// contribution, found anywhere in `jobs`, appending each to `types`. Descends into a
/// nested *block* (a `ClosureDefinition` with no `signature`, e.g. an `if`/`while`/
/// `for`/`match`/`try` body) and into a `$(...)`/`(...)` substitution's own job(s),
/// since neither introduces a new `return` target of its own -- but never into a
/// nested *command* closure (`signature: Some(...)`), whose own `return` belongs to it,
/// not to the closure this walk started from. A bare `return` with no argument
/// contributes `Empty`: `Scope::do_return(None)` leaves the calling statement's own job
/// result as the return value (see `Closure::eval_inner`'s own `take_return_value`
/// handling), and that statement is just the `return` invocation itself -- whose own
/// command body (`fn r#return`) always calls `context.output.empty()` regardless of
/// what value, if any, was passed to it.
/// The candidate return types `return_type_of` gathers: almost always zero to two of
/// them, so kept inline rather than in a fresh `Vec` -- `return_type_of` runs every
/// time a closure literal is evaluated, e.g. on every iteration of a loop that
/// creates one.
type ReturnTypes = smallvec::SmallVec<[ValueType; 2]>;

fn collect_return_value_types(
    jobs: &[Job],
    env: &Scope,
    seeds: &[(AnyStr, Option<ValueType>)],
    types: &mut ReturnTypes,
) {
    for job in jobs {
        for invocation in job.commands() {
            if is_return_ref(invocation.command()) {
                match invocation.arguments().first() {
                    Some(arg) => {
                        if let Some(t) = crate::lang::validate::static_type_of_in_scope(
                            &arg.value,
                            env,
                            seeds.to_vec(),
                        ) {
                            types.push(t);
                        }
                    }
                    None => types.push(ValueType::Empty),
                }
                continue;
            }
            for arg in invocation.arguments() {
                match &arg.value {
                    ValueDefinition::ClosureDefinition {
                        signature: None,
                        jobs: inner_jobs,
                        ..
                    } => collect_return_value_types(inner_jobs, env, seeds, types),
                    ValueDefinition::JobDefinition(inner_job) => collect_return_value_types(
                        std::slice::from_ref(inner_job.as_ref()),
                        env,
                        seeds,
                        types,
                    ),
                    ValueDefinition::JobListDefinition(inner_jobs, _) => {
                        collect_return_value_types(inner_jobs, env, seeds, types)
                    }
                    _ => {}
                }
            }
        }
    }
}

/// `t`, unless it's `ValueType::Any` -- every unannotated parameter's own default
/// (see `param_seeds`'s own doc comment), which is never treated as "known" for
/// seeding purposes: declaring it would make a genuinely untyped name look like a
/// real constraint instead of the "could be anything" it actually means.
fn known_or_none(t: &ValueType) -> Option<ValueType> {
    match t {
        ValueType::Any => None,
        t => Some(t.clone()),
    }
}

/// The `(name, type)` seeds a closure's own parameters contribute, for resolving its
/// body's own statically-known type at creation time: a parameter isn't bound in the
/// real `Scope` yet at this point (parameters only bind when the closure is actually
/// *called*, not when it's created), but a `: $type`-annotated one already has a
/// known type, right from `signature_data` -- already-compiled by `compile_signature`
/// (unlike `ParameterDefinition`, the raw, uncompiled AST this mirrors
/// `crate::lang::validate::mod::closure_param_seeds`'s own purpose for, there's no need
/// to re-derive anything here).
fn param_seeds(signature_data: &[Parameter]) -> Vec<(AnyStr, Option<ValueType>)> {
    signature_data
        .iter()
        .map(|p| (p.name.clone(), known_or_none(&p.value_type)))
        .collect()
}

/// The `(name, type)` seeds a row-binding caller's own column schema contributes --
/// `select`/`where`/`each`/`fold`/`any_match`/`all_match` all inject each of their
/// own input stream's columns as a plain named argument, by column name, into
/// whatever closure they're given (confirmed by `crush-lang/src/validate/mod.rs`'s own
/// `handle_row_binding_body` doc comment, which this mirrors for the same reason
/// that one exists: these names aren't declared parameters and aren't bound in the
/// real `Scope` either, so there's nothing to seed them from except the caller's own
/// already-known schema). Used by `Closure::output_type` to refine its answer when
/// `input` is table-shaped, since a plain `{($size + 1)}`-style row-binding closure's
/// own cached, construction-time `return_type` has no way to know these names at all.
fn column_seeds(columns: &[ColumnType]) -> Vec<(AnyStr, Option<ValueType>)> {
    columns
        .iter()
        .map(|c| (c.name_any().clone(), known_or_none(&c.cell_type)))
        .collect()
}

/// A closure/block body's own statically-known return type, computed once at creation
/// time (per the user's own request: "calculate and store the return type on initial
/// creation"). For a block, this is just the type of its own last command (its last
/// job's own last stage -- `jobs.last()` mirrors `ValueDefinition::eval`'s own
/// `JobListDefinition` arm, which runs every earlier job with its output discarded).
/// For a command closure, it's the union of that same last-command type and every
/// explicit `return <value>`'s own type found anywhere in the body (`collect_return_
/// value_types`) -- deduplicated, collapsed to the one type directly if only one
/// distinct type was ever found, or wrapped in `ValueType::one_of` otherwise. `None`
/// when nothing in the body resolved to a known type at all (never a guess). `seeds`
/// is `param_seeds`'s own output -- empty for a block, which has no `: $type`-
/// annotated parameters to offer at all.
fn return_type_of(
    jobs: &[Job],
    env: &Scope,
    seeds: &[(AnyStr, Option<ValueType>)],
    is_block: bool,
) -> Option<ValueType> {
    let mut types = ReturnTypes::new();
    if let Some(last_job) = jobs.last() {
        if let Some(t) =
            crate::lang::validate::job_output_type_in_scope(last_job, env, seeds.to_vec())
        {
            types.push(t);
        }
    }
    if !is_block {
        collect_return_value_types(jobs, env, seeds, &mut types);
    }

    let mut deduped = ReturnTypes::new();
    for t in types {
        if !deduped.contains(&t) {
            deduped.push(t);
        }
    }

    match deduped.len() {
        0 => None,
        1 => deduped.into_iter().next(),
        _ => Some(ValueType::one_of(deduped.into_vec())),
    }
}

impl Help for Closure {
    fn signature(&self) -> String {
        self.closure_type.signature()
    }

    fn short_help(&self) -> String {
        self.closure_type.short_help()
    }

    fn long_help(&self) -> Option<String> {
        // Mirrors `SimpleCommand::long_help`'s own combining of its description with
        // its output type's own "## Output signature" section exactly -- a closure/
        // block should show one the same way any other command does, whenever its
        // own `return_type` is known.
        let output = self
            .return_type
            .as_ref()
            .and_then(|t| OutputType::Known(t.clone()).format());
        match (self.closure_type.long_help(), output) {
            (Some(l), Some(o)) => Some(format!("{}\n\n{}", l, o)),
            (Some(l), None) => Some(l),
            (None, Some(o)) => Some(o),
            (None, None) => None,
        }
    }
}

impl CrushCommand for Closure {
    fn eval(&self, context: CommandContext) -> CrushResult<()> {
        let s = context.scope.clone();
        let source = context.source.clone();
        let res = self
            .eval_inner(context)
            .with_command(self.name())
            .with_trace(&s)
            .with_source_fallback(&source);
        res
    }

    fn might_block(&self, _arg: &[ArgumentDefinition]) -> bool {
        true
    }

    fn name(&self) -> AnyStr {
        self.closure_type.name()
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        ClosureSerializer::new(elements, state).closure(self)
    }

    fn discover(&self, discovery: &mut Discovery) -> CrushResult<()> {
        let mut refs = References::default();
        refs.jobs(&self.jobs, &self.parent_scope);
        if let ClosureType::Command { signature, signature_data, .. } = &self.closure_type {
            // Sent with the closure, so that the copy can be recompiled.
            refs.signature(signature, &self.parent_scope);
            for parameter in signature_data {
                refs.values.extend(parameter.default.iter().chain(parameter.allowed.iter().flatten()).cloned());
            }
        }
        for value in refs.values {
            discovery.push(value);
        }
        discovery.closure(self.id(), &self.parent_scope, refs.names, refs.dynamic)
    }

    fn output_type(&self, input: &OutputType) -> Option<ValueType> {
        // The cached, construction-time `return_type` already covers everything a
        // closure's own declared parameters can tell it -- but a row-binding caller
        // (`select`/`where`/`each`/`fold`/`any_match`/`all_match`) injects its own
        // input stream's columns as plain named arguments, by column name, which
        // aren't declared parameters at all (see `column_seeds`'s own doc comment).
        // Those names are invisible at construction time, so when `input` actually
        // carries that schema, re-resolve the body fresh with the column names
        // seeded in -- never worse than the cached answer (the column seeds are
        // added, not substituted, so a closure with its own typed parameters still
        // gets their type too), and sometimes strictly better.
        let columns = match input {
            OutputType::Known(
                ValueType::TableInputStream(c)
                | ValueType::TableOutputStream(c)
                | ValueType::Table(c),
            ) => c,
            _ => return self.return_type.clone(),
        };
        let (is_block, mut seeds) = match &self.closure_type {
            ClosureType::Block => (true, Vec::new()),
            ClosureType::Command { signature_data, .. } => (false, param_seeds(signature_data)),
        };
        seeds.extend(column_seeds(columns));
        return_type_of(&self.jobs, &self.parent_scope, &seeds, is_block)
    }

    fn completion_data(&self) -> &[Parameter] {
        &self.closure_type.completion_data()
    }

    fn definition(&self) -> Option<String> {
        Some(self.to_string())
    }

    fn jobs(&self) -> Option<&[Job]> {
        Some(&self.jobs)
    }

    fn definition_scope(&self) -> Option<Scope> {
        Some(self.parent_scope.clone())
    }

    fn is_mixin_method(&self) -> bool {
        self.mixin_method
    }

    fn as_mixin_method(&self) -> Option<Command> {
        Some(Arc::new(Closure {
            jobs: self.jobs.clone(),
            parent_scope: self.parent_scope.clone(),
            closure_type: self.closure_type.clone(),
            source: self.source.clone(),
            return_type: self.return_type.clone(),
            mixin_method: true,
        }))
    }

    fn recompile_with_self(
        &self,
        self_value: &Value,
        state: &GlobalState,
    ) -> Option<CrushResult<Command>> {
        let scope = self.parent_scope.create_child(&self.parent_scope, ScopeType::Block);
        if let Err(e) = scope.declare("self", self_value.clone()) {
            return Some(Err(e));
        }
        Some(match &self.closure_type {
            ClosureType::Block => Ok(Arc::new(Closure::block(self.jobs.clone(), &scope, self.source.clone()))),
            ClosureType::Command { name, signature, .. } => compile_signature(signature, &scope, state)
                .map(|signature_data| -> Command {
                    Arc::new(Closure::with_compiled_signature(
                        name.clone(),
                        signature.clone(),
                        signature_data,
                        self.jobs.clone(),
                        &scope,
                        self.source.clone(),
                    ))
                }),
        })
    }

    fn signature_parameters(&self) -> Option<&[Parameter]> {
        match &self.closure_type {
            ClosureType::Block => None,
            ClosureType::Command { signature_data, .. } => Some(signature_data),
        }
    }

    fn kind(&self) -> &'static str {
        "closure"
    }
}

/// The type a parameter's annotation (`value_type`, the `$float` in `|$x: $float|`)
/// evaluates to, read by `Value::as_type` -- the same reading `cast` gives its type
/// argument -- and whether it has one (`Parameter::annotated`). Unannotated, `Any`.
fn parameter_type(
    value_type: &Option<ValueDefinition>,
    name: &str,
    env: &Scope,
    state: &GlobalState,
) -> CrushResult<(ValueType, bool)> {
    let Some(value_type) = value_type else {
        return Ok((ValueType::Any, false));
    };
    let value = value_type
        .eval(&mut EvalContext::new(env.clone(), state.clone(), None))?
        .1;
    match value.as_type() {
        Ok(t) => Ok(((*t).clone(), true)),
        Err(e) => argument_error(
            format!("Invalid type for argument `{}`: {}", name, e.message()),
            value_type.source(),
        ),
    }
}

fn compile_signature(
    signature: &[ParameterDefinition],
    env: &Scope,
    state: &GlobalState,
) -> CrushResult<Vec<Parameter>> {
    let mut result = Vec::new();
    for p in signature {
        match p {
            ParameterDefinition::Normal(name, value_type, default, description) => {
                let default = match default {
                    None => None,
                    Some(definition) => Some(
                        definition
                            .eval(&mut EvalContext::new(env.clone(), state.clone(), None))?
                            .1,
                    ),
                };
                let (value_type, annotated) = parameter_type(value_type, &name.string, env, state)?;

                result.push(Parameter {
                    name: name.string.clone().into(),
                    value_type,
                    allowed: None,
                    description: description.as_ref().map(|s| AnyStr::from(s.string.clone())),
                    complete: None,
                    named: false,
                    unnamed: false,
                    default,
                    dirs_only: false,
                    file_completion: false,
                    executable: false,
                    annotated,
                })
            }
            ParameterDefinition::Named { name, value_type, description } => {
                let (value_type, annotated) = parameter_type(value_type, &name.string, env, state)?;
                result.push(Parameter {
                    name: name.string.clone().into(),
                    value_type,
                    allowed: None,
                    description: description.as_ref().map(|s| AnyStr::from(s.string.clone())),
                    complete: None,
                    named: true,
                    unnamed: false,
                    default: None,
                    dirs_only: false,
                    file_completion: false,
                    executable: false,
                    annotated,
                })
            }
            ParameterDefinition::Unnamed { name, value_type, description } => {
                let (value_type, annotated) = parameter_type(value_type, &name.string, env, state)?;
                result.push(Parameter {
                    name: name.string.clone().into(),
                    value_type,
                    allowed: None,
                    description: description.as_ref().map(|s| AnyStr::from(s.string.clone())),
                    complete: None,
                    named: false,
                    unnamed: true,
                    default: None,
                    dirs_only: false,
                    file_completion: false,
                    executable: false,
                    annotated,
                })
            }
            ParameterDefinition::Meta(_, _) => {}
        }
    }
    Ok(result)
}

/// `compile_signature`'s side-effect-free sibling, used by `Closure::command_pure`:
/// resolves each `Normal` parameter's own `value_type`/`default` via
/// `ValueDefinition::eval_pure` instead of a real, executing `.eval()` call. `None`
/// for the whole signature the moment any one of them doesn't resolve purely -- never
/// partial, since a `Closure` with some parameters' types known and others not isn't a
/// shape anything downstream (`param_seeds`, `return_type_of`) is built to represent.
/// An unannotated parameter's type is `Any`, `Parameter::annotated` false.
/// A bad type expression (something that evaluates purely but isn't a type or a class)
/// is treated the same as "didn't resolve" here, not as `compile_signature`'s own
/// `argument_error` -- this function only ever answers "do I know enough to type this
/// closure statically", never "is this closure well-formed", which running it for
/// real will always check regardless.
fn compile_signature_pure(signature: &[ParameterDefinition], env: &Scope) -> Option<Vec<Parameter>> {
    let mut result = Vec::new();
    for p in signature {
        match p {
            ParameterDefinition::Normal(name, value_type, default, description) => {
                let default = match default {
                    None => None,
                    Some(definition) => Some(definition.eval_pure(env)?),
                };
                let (value_type, annotated) = parameter_type_pure(value_type, env)?;
                result.push(Parameter {
                    name: name.string.clone().into(),
                    value_type,
                    allowed: None,
                    description: description.as_ref().map(|s| AnyStr::from(s.string.clone())),
                    complete: None,
                    named: false,
                    unnamed: false,
                    default,
                    dirs_only: false,
                    file_completion: false,
                    executable: false,
                    annotated,
                })
            }
            ParameterDefinition::Named { name, value_type, description } => {
                let (value_type, annotated) = parameter_type_pure(value_type, env)?;
                result.push(Parameter {
                    name: name.string.clone().into(),
                    value_type,
                    allowed: None,
                    description: description.as_ref().map(|s| AnyStr::from(s.string.clone())),
                    complete: None,
                    named: true,
                    unnamed: false,
                    default: None,
                    dirs_only: false,
                    file_completion: false,
                    executable: false,
                    annotated,
                })
            }
            ParameterDefinition::Unnamed { name, value_type, description } => {
                let (value_type, annotated) = parameter_type_pure(value_type, env)?;
                result.push(Parameter {
                    name: name.string.clone().into(),
                    value_type,
                    allowed: None,
                    description: description.as_ref().map(|s| AnyStr::from(s.string.clone())),
                    complete: None,
                    named: false,
                    unnamed: true,
                    default: None,
                    dirs_only: false,
                    file_completion: false,
                    executable: false,
                    annotated,
                })
            }
            ParameterDefinition::Meta(_, _) => {}
        }
    }
    Some(result)
}

/// `parameter_type`'s side-effect-free sibling, for `compile_signature_pure`.
fn parameter_type_pure(value_type: &Option<ValueDefinition>, env: &Scope) -> Option<(ValueType, bool)> {
    match value_type {
        None => Some((ValueType::Any, false)),
        Some(value_type) => Some(((*value_type.eval_pure(env)?.as_type().ok()?).clone(), true)),
    }
}

fn format_default(default: &Option<ValueDefinition>) -> String {
    match default {
        None => "".to_string(),
        Some(v) => format!("({}) ", v.to_string()),
    }
}

fn create_signature_string(name: &Option<AnyStr>, signature: &Vec<Parameter>) -> String {
    format!(
        "{} {}",
        name.as_deref().unwrap_or("<anonymous command>"),
        signature
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(" ")
    )
}

fn create_short_help(signature: &[ParameterDefinition]) -> String {
    signature
        .iter()
        .flat_map(|p| match p {
            ParameterDefinition::Meta(key, value) => {
                if key.string == "short_help" {
                    Some(unescape(&value.string).unwrap_or("<Invalid help string>".to_string()))
                } else {
                    None
                }
            }
            _ => None,
        })
        .collect()
}

fn create_long_help(signature: &[ParameterDefinition]) -> String {
    let mut long_help = Vec::new();
    let mut param_help = Vec::new();
    let mut example = Vec::new();

    for i in signature {
        match i {
            ParameterDefinition::Normal(name, _arg_type, default, doc) => {
                param_help.push(format!(
                    " * `{}` {}{}",
                    &name.string,
                    format_default(default),
                    doc.as_ref()
                        .map(|d| unescape(&d.string))
                        .unwrap_or(Ok("<Invalid help string>".to_string()))
                        .unwrap_or("".to_string())
                ));
            }
            // `@ $name`: collects every stray unnamed argument into a list, exactly
            // like a #[unnamed()] `Vec<T>` field on a regular command (e.g. `files`'s
            // `directory`) -- both have one fixed name of their own, so showing that
            // name plainly (the same as a Normal parameter) isn't misleading.
            ParameterDefinition::Unnamed { name, value_type: _, description } => {
                param_help.push(format!(
                    " * `{}` {}",
                    &name.string,
                    description
                        .as_ref()
                        .map(|d| unescape(&d.string))
                        .unwrap_or(Ok("<Invalid help string>".to_string()))
                        .unwrap_or("".to_string())
                ));
            }
            // `@@ $name`: collects every stray named argument into a dict, exactly
            // like a #[named()] `OrderedStringMap<T>` field on a regular command (e.g.
            // $csv.from's `columns`). Unlike `@` above, showing `name` here would be
            // actively misleading -- `name=value` isn't how you set this, any key not
            // otherwise bound is -- so it's rendered `<any>=$any` instead, the same
            // placeholder a regular command's own `<any>=$type` uses. This bullet
            // doesn't have access to the collected value's declared type (that's
            // `value_type`'s *unevaluated* expression, not the resolved `ValueType` --
            // only the signature line, built from the resolved `Parameter`, has that)
            // so it says `$any` here regardless; the real type is on the signature
            // line above.
            ParameterDefinition::Named { name: _, value_type: _, description } => {
                param_help.push(format!(
                    " * `<any>=$any` {}",
                    description
                        .as_ref()
                        .map(|d| unescape(&d.string))
                        .unwrap_or(Ok("<Invalid help string>".to_string()))
                        .unwrap_or("".to_string())
                ));
            }
            ParameterDefinition::Meta(key, value) => match key.string.as_ref() {
                "long_help" => {
                    long_help.push(
                        unescape(&value.string).unwrap_or("<Invalid help string>".to_string()),
                    );
                }
                "example" => {
                    example.push(format!(
                        "    {}",
                        unescape(&value.string).unwrap_or("<Invalid encoding>".to_string())
                    ));
                }
                _ => {}
            },
        }
    }

    if param_help.len() > 0 {
        long_help.push("".to_string());
        long_help.push("This command accepts the following arguments:".to_string());
        long_help.push("".to_string());
        long_help.append(&mut param_help);
    }

    if example.len() > 0 {
        long_help.push(format!("# Examples"));
        long_help.push("".to_string());
        long_help.append(&mut example);
    }

    long_help.join("\n")
}

/// Called right after a closure-body statement's own result has been forwarded
/// to `context.output.send(...)`, when that statement's value is also the
/// closure's own overall result (the `last`/bare-`return` branches of
/// `Closure::eval_inner`'s statement loop). `GlobalState::recv_job_result`, just
/// before that send, deliberately only `try_join`s a stream result's producer job
/// (see its own doc comment) -- waiting there could deadlock on the stream's own
/// bounded row channel, since nothing had started draining it yet.
///
/// Once the value has actually been handed to a real reader via that send,
/// though, waiting is safe: that reader is now free to drain the stream on its
/// own thread, relieving any backpressure concurrently with this wait -- the
/// same reasoning `Job::eval`'s own matching `!context.output.is_pipeline()`
/// branch already relies on for a bare (non-closure) job.
///
/// Only actually waits when `context.output.is_pipeline()` is false, i.e. this
/// closure's result is headed to a real destination (e.g. a bare top-level call)
/// rather than being captured for further lazy use (e.g. a `$(...)` substitution,
/// which must keep returning immediately even for a stream larger than memory) --
/// otherwise this is a no-op, same as `Job::eval`'s own check. Without this, a
/// closure called bare at the top level (unlike the exact same pipeline run
/// directly, with no closure in between) could finish -- and let the interactive
/// prompt redraw -- before a table it returned had actually finished printing,
/// since nothing was left to make the top-level job's own `join_job` call wait
/// for *this* closure's inner, already-`try_join`ed job.
fn join_now_if_not_pipeline(
    output: &ValueSender,
    global_state: &GlobalState,
    job: &JobHandle,
) -> CrushResult<()> {
    if !output.is_pipeline() {
        global_state.threads().join_job(job.id())?;
    }
    Ok(())
}

impl Closure {
    /// This closure's identity, for `serialization::capture`.
    fn id(&self) -> u64 {
        self as *const Closure as u64
    }

    pub fn command(
        name: Option<Source>,
        signature: Arc<[ParameterDefinition]>,
        job_definitions: Arc<[Job]>,
        parent_scope: &Scope,
        state: &GlobalState,
        source: Source,
    ) -> CrushResult<Closure> {
        let signature_data = compile_signature(&signature, parent_scope, state)?;
        Ok(Self::from_compiled_signature(
            name,
            signature,
            signature_data,
            job_definitions,
            parent_scope,
            source,
        ))
    }

    /// The common tail of `command` above and `command_pure` below -- everything that
    /// happens once `signature`'s own type/default expressions have already been
    /// turned into real `Parameter`s, by whichever means (a real `EvalContext`, or
    /// `compile_signature_pure`'s side-effect-free subset of one).
    pub(super) fn from_compiled_signature(
        name: Option<Source>,
        signature: Arc<[ParameterDefinition]>,
        signature_data: Vec<Parameter>,
        job_definitions: Arc<[Job]>,
        parent_scope: &Scope,
        source: Source,
    ) -> Closure {
        Self::with_compiled_signature(
            name.map(|n| n.text()),
            signature,
            signature_data,
            job_definitions,
            parent_scope,
            source,
        )
    }

    fn with_compiled_signature(
        name: Option<AnyStr>,
        signature: Arc<[ParameterDefinition]>,
        signature_data: Vec<Parameter>,
        job_definitions: Arc<[Job]>,
        parent_scope: &Scope,
        source: Source,
    ) -> Closure {
        let seeds = param_seeds(&signature_data);
        let return_type = return_type_of(&job_definitions, parent_scope, &seeds, false);
        Closure {
            jobs: job_definitions,
            parent_scope: parent_scope.clone(),
            closure_type: ClosureType::Command {
                signature_string: create_signature_string(&name, &signature_data),
                signature_data,
                short_help: create_short_help(&signature),
                long_help: create_long_help(&signature),
                signature,
                name,
            },
            source,
            return_type,
            mixin_method: false,
        }
    }

    /// `command`'s side-effect-free sibling: resolves `signature`'s own type/default
    /// expressions via `ValueDefinition::eval_pure` instead of a real `EvalContext`,
    /// succeeding only when every one of them is provably pure (see that method's own
    /// doc comment) -- `None`, not an error, the moment any of them isn't, so a caller
    /// can fall back to treating the whole closure as statically unresolvable instead
    /// of either running part of the script early or hard-failing a validation pass
    /// over something that would have run perfectly well. No `GlobalState` needed at
    /// all, unlike `command` -- the whole point, since the validator doesn't have one
    /// to give it (see `crate::lang::validate::checks::value_def_to_argument_value`,
    /// the caller this exists for).
    pub(super) fn command_pure(
        name: Option<Source>,
        signature: Arc<[ParameterDefinition]>,
        job_definitions: Arc<[Job]>,
        parent_scope: &Scope,
        source: Source,
    ) -> Option<Closure> {
        let signature_data = compile_signature_pure(&signature, parent_scope)?;
        Some(Self::from_compiled_signature(
            name,
            signature,
            signature_data,
            job_definitions,
            parent_scope,
            source,
        ))
    }

    pub fn block(job_definitions: Arc<[Job]>, parent_scope: &Scope, source: Source) -> Closure {
        let return_type = return_type_of(&job_definitions, parent_scope, &[], true);
        Closure {
            jobs: job_definitions,
            parent_scope: parent_scope.clone(),
            closure_type: ClosureType::Block,
            source,
            return_type,
            mixin_method: false,
        }
    }

    pub fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<Command> {
        ClosureDeserializer::new(elements, state).closure(id)
    }

    fn eval_inner(&self, context: CommandContext) -> CrushResult<()> {
        let enclosing_job_handle = context.command_handle().job_handle.clone();
        let parent_job_id = enclosing_job_handle.id();
        let job_definitions = self.jobs.clone();
        let parent_env = self.parent_scope.clone();

        let scope_type = self.closure_type.scope_type(&self.source);

        let env = parent_env.create_child(&context.scope, scope_type);

        let mut cc = EvalContext::from(&context.clone().with_output(black_hole())).with_scope(&env);
        if let Some(this) = context.this {
            env.redeclare("this", this)?;
        }

        self.closure_type
            .push_arguments_to_env(&context.source, context.arguments, &mut cc)?;

        if env.is_stopped() {
            return Ok(());
        }

        if job_definitions.len() == 0 {
            context.output.empty()?;
        } else {
            for (idx, job_definition) in job_definitions.iter().enumerate() {
                let first = idx == 0;
                let last = idx == job_definitions.len() - 1;
                // A `terminate` that lands on *this closure's own enclosing job*
                // squarely between two statements -- after the previous one's nested
                // job has already been reaped and before this one's has even been
                // created -- never reaches any nested job's own `JobControlData` at
                // all: `GlobalState::terminate`'s descendant walk only ever finds jobs
                // that already exist at the moment it runs. Checking the enclosing
                // job's own flag here catches that case too -- see `JobHandle::
                // termination_requested`'s own doc comment for why this flag (as
                // opposed to a join's return value) is the race-free way to ask.
                //
                // Deliberately `!first` -- never checked before the very first
                // statement. `while`/`loop` (`src/builtins/control/while.rs`/
                // `loop.rs`) dispatch their condition/body through `context.empty()`,
                // which reuses this *same* job handle rather than a fresh nested one
                // -- so a single-statement closure body like `{$true}` runs with
                // `enclosing_job_handle` pointing at the `while`/`loop` statement's own
                // job. Checking unconditionally (including before the first
                // statement) would make a `while`/`loop` whose own job was terminated
                // stop immediately on its very next condition check -- which sounds
                // like a strict improvement, but it's a real, cross-cutting behavior
                // change: it makes such a loop *stop ignoring* `terminate`, breaking
                // `tests/resume_after_terminate_shows_current_status.crush`, whose whole scenario depends on `while {$true} {}` specifically
                // staying unresponsive to `terminate` (to exercise a *different*
                // feature: a job marked `Terminated` that never actually dies, later
                // `resume`d, must show up again as `Running`). Confirmed directly by
                // toggling this condition. A single-statement or empty closure body
                // (exactly `while`/`loop`'s own condition/body shape) never reaches
                // this check at all with `!first`, since there's no "between
                // statements" for it to land in -- closing the actual
                // between-statements gap this exists for without touching
                // `while`/`loop` semantics. The resulting inconsistency -- whether a
                // backgrounded loop is actually interruptible by `terminate` ends up
                // depending on whether its body is one statement or several -- is
                // accepted as a pre-existing-in-spirit wrinkle, not something this fix
                // needs to resolve.
                if !first && enclosing_job_handle.termination_requested() {
                    return terminate();
                }
                let input = if first {
                    context.input.clone()
                } else {
                    empty_channel()
                };
                let (sender, receiver) = pipe();
                // Read now, while `enclosing_job_handle` (a live clone, held for this
                // whole loop) guarantees `parent_job_id`'s entry can't have been pruned
                // yet -- see `EvalContext::parent`'s own doc comment for the race this
                // avoids.
                let parent_backgrounded = context.global_state.is_backgrounded(parent_job_id);
                let job_context = JobContext::new_nested(
                    input,
                    sender,
                    env.clone(),
                    context.global_state.clone(),
                    context.job_type,
                    parent_job_id,
                    parent_backgrounded,
                );
                let job = job_context.handle.clone();
                let handles = job_definition.eval(job_context)?;

                if env.is_stopped() {
                    // A bare `return` (no explicit value) falls back to *this*
                    // statement's own output as the closure's result -- so, same as the
                    // `last` branch below, this can't wait for this statement's job (its
                    // threads, if any -- a single statement can itself be a multi-stage
                    // pipeline, see `ThreadStore::join_job`) to fully exit before
                    // receiving from `receiver`: a statement that streams more rows than
                    // its stream's own bounded row channel holds (see `streams()` in
                    // `crate::lang::pipe`) would otherwise deadlock the exact same way a
                    // `$(...)` substitution capturing a large stream does -- see
                    // GlobalState::recv_job_result's doc comment.
                    match env.take_return_value() {
                        None => {
                            let return_value =
                                context.global_state.recv_job_result(&job, &receiver, handles)?;
                            context.output.send(return_value)?;
                            join_now_if_not_pipeline(&context.output, &context.global_state, &job)?;
                        }
                        Some(v) => context.output.send(v)?,
                    };
                    return Ok(());
                } else if last {
                    // The closure's own final result -- same reasoning as above.
                    let v = context.global_state.recv_job_result(&job, &receiver, handles)?;
                    context.output.send(v)?;
                    join_now_if_not_pipeline(&context.output, &context.global_state, &job)?;
                } else if job_definition.is_background() {
                    // A backgrounded intermediate statement (`{sleep 2s &; ...}`): the
                    // whole point of `&` is not to wait for it, so it must not be joined
                    // here. `Job::eval` has already dispatched it, registered it as a
                    // background job and returned without waiting -- exactly what a
                    // top-level `&` statement gets, since `GlobalState::eval_statement`
                    // only joins the handles `Job::eval` returns, and a background job
                    // returns none. `join_job` below would instead wait for every
                    // thread of this job, i.e. for the background work itself
                    // (tests/closure_background_statement_runs_in_background.crush).
                    // Its eventual result or failure is left to `fg`, or to
                    // `ThreadStore::reap`'s courtesy reporting, same as at top level.
                } else {
                    // An intermediate statement whose value is simply discarded: ordinary
                    // sequential "the next statement doesn't start until this one's job
                    // has fully exited" semantics apply here, same as top-level script
                    // execution -- `receiver` is never read, matching the original
                    // behavior (dropping a stream unread here is the same benign
                    // SendError pattern used elsewhere, e.g. `head`/`take` truncating a
                    // stream early). join_job, not just the statement's own last stage,
                    // so an earlier stage of a multi-stage intermediate statement can't
                    // silently leak or lose a real error either.
                    let join_res = context.global_state.threads().join_job(job.id());
                    // `join_job`'s own success/failure isn't a reliable way to tell
                    // whether this statement was terminated -- see `JobHandle::
                    // termination_requested`'s own doc comment for the two independent
                    // races that can silently discard its real error before `join_job`
                    // here ever sees it. Checking the job's own flag directly is
                    // race-free, and must win over whatever `join_job` returned: an
                    // explicitly terminated statement must stop this closure from
                    // advancing to the next one regardless of how either race happened
                    // to resolve this time.
                    if job.termination_requested() {
                        return terminate();
                    }
                    join_res?;
                }
            }
        }
        Ok(())
    }
}

impl Display for Closure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("{ ")?;
        match &self.closure_type {
            ClosureType::Command { signature_data, .. } => {
                f.write_str("| ")?;
                for param in signature_data {
                    param.fmt(f)?;
                    f.write_str(" ")?;
                }
                f.write_str("| ")?;
            }
            _ => {}
        }
        let mut first = true;
        for j in self.jobs.iter() {
            if first {
                first = false;
            } else {
                f.write_str("; ")?;
            }
            j.fmt(f)?;
        }
        f.write_str("} ")?;
        Ok(())
    }
}

/// Names that are looked up by a string only known at runtime, not by a reference the
/// closure's body itself contains: the `var` namespace (`$var.get`, `$var.list`, ...),
/// `eval`, `source`, and a scope's `__current_scope__`.
const DYNAMIC_LOOKUP_NAMES: [&str; 4] = ["var", "eval", "source", "__current_scope__"];

/// What a closure's body may need from the scopes it captured, for
/// `Closure::discover`: a plain syntactic walk, with no scope resolution.
#[derive(Default)]
struct References {
    /// Every name it may look up: every reference anywhere in it -- in closures,
    /// blocks and substitutions nested inside, their parameters' types and defaults
    /// included -- and every variable it assigns to with `=` (`var.set`/
    /// `var.set_destructure`, which need the variable to already exist). Includes
    /// names it declares itself (a parameter, a loop variable, a `:=`), which only
    /// makes pup send a captured variable that happens to share the name.
    names: HashSet<AnyStr>,
    /// It mentions one of `DYNAMIC_LOOKUP_NAMES`, so may look up any name at all.
    dynamic: bool,
    /// The values written into it literally.
    values: Vec<Value>,
}

impl References {
    fn jobs(&mut self, jobs: &[Job], env: &Scope) {
        for invocation in jobs.iter().flat_map(|job| job.commands()) {
            match as_declaration(invocation, env) {
                Some(DeclarationKind::Set(pairs)) => self.names.extend(pairs.into_iter().map(|(name, _)| name)),
                Some(DeclarationKind::SetDestructure(targets, _)) => self.names.extend(targets),
                _ => {}
            }
            self.value(invocation.command(), env);
            for argument in invocation.arguments() {
                self.value(&argument.value, env);
            }
        }
    }

    fn value(&mut self, value: &ValueDefinition, env: &Scope) {
        match value {
            ValueDefinition::Value(value, _) | ValueDefinition::Path(value, _) => {
                self.values.push(value.clone())
            }
            ValueDefinition::Identifier(name, _) => {
                let name = name.text();
                self.dynamic |= DYNAMIC_LOOKUP_NAMES.contains(&name.as_ref());
                self.names.insert(name);
            }
            ValueDefinition::GetAttr(parent, member) => {
                self.dynamic |= DYNAMIC_LOOKUP_NAMES.contains(&member.text().as_ref());
                self.value(parent, env);
            }
            // Sent as the reference, see `value_definition_unguarded`.
            ValueDefinition::Bound { reference, .. } => self.value(reference, env),
            ValueDefinition::JobDefinition(job) => self.jobs(std::slice::from_ref(job.as_ref()), env),
            ValueDefinition::JobListDefinition(jobs, _) => self.jobs(jobs, env),
            ValueDefinition::ClosureDefinition { signature, jobs, .. } => {
                if let Some(signature) = signature {
                    self.signature(signature, env);
                }
                self.jobs(jobs, env);
            }
        }
    }

    /// The types and defaults of a parameter list.
    fn signature(&mut self, signature: &[ParameterDefinition], env: &Scope) {
        for parameter in signature {
            match parameter {
                ParameterDefinition::Normal(_, value_type, default, _) => {
                    if let Some(value_type) = value_type {
                        self.value(value_type, env);
                    }
                    if let Some(default) = default {
                        self.value(default, env);
                    }
                }
                ParameterDefinition::Named { value_type, .. }
                | ParameterDefinition::Unnamed { value_type, .. } => {
                    if let Some(value_type) = value_type {
                        self.value(value_type, env);
                    }
                }
                ParameterDefinition::Meta(..) => {}
            }
        }
    }
}

struct ClosureSerializer<'a> {
    elements: &'a mut Vec<Element>,
    state: &'a mut SerializationState,
}

impl<'a> ClosureSerializer<'a> {
    fn new(
        elements: &'a mut Vec<Element>,
        state: &'a mut SerializationState,
    ) -> ClosureSerializer<'a> {
        ClosureSerializer { elements, state }
    }

    fn closure(&mut self, closure: &Closure) -> CrushResult<usize> {
        self.state.capture.check_closure(closure.id())?;
        let mut serialized: model::Closure = model::Closure::default();

        // Fields are written in exactly the order `ClosureDeserializer::closure`
        // reads them -- env, jobs, signature, source -- so every element shared
        // between them is first reached along the same path on both sides, never
        // deeper on read than on write (see `MAX_SERIALIZATION_DEPTH`).
        serialized.env = closure.parent_scope.serialize(self.elements, self.state)? as u64;

        for j in closure.jobs.iter() {
            serialized.job_definitions.push(self.job(j)?)
        }

        match &closure.closure_type {
            ClosureType::Block => {
                serialized.closure_type = Some(model::closure::ClosureType::Block(true));
            }
            ClosureType::Command {
                signature,
                signature_data,
                name,
                signature_string,
                short_help,
                long_help,
            } => {
                let name = Some(match &name {
                    None => model::command_closure::Name::HasName(false),
                    Some(name) => model::command_closure::Name::NameValue(
                        name.serialize(self.elements, self.state)? as u64,
                    ),
                });

                serialized.closure_type = Some(model::closure::ClosureType::Command(
                    model::CommandClosure {
                        signature_data: signature_data
                            .iter()
                            .map(|p| self.parameter(p))
                            .collect::<CrushResult<Vec<_>>>()?,
                        signature_string: signature_string.serialize(self.elements, self.state)?
                            as u64,
                        short_help: short_help.serialize(self.elements, self.state)? as u64,
                        long_help: long_help.serialize(self.elements, self.state)? as u64,
                        signature_definition: Some(self.signature2(signature)?),
                        name,
                    },
                ));
            }
        }

        serialized.source = closure.source.serialize(self.elements, self.state)? as u64;
        serialized.mixin_method = closure.mixin_method;

        let idx = self.elements.len();
        self.elements.push(model::Element {
            element: Some(model::element::Element::Closure(serialized)),
        });
        Ok(idx)
    }

    fn parameter(&mut self, signature: &Parameter) -> CrushResult<model::Parameter> {
        Ok(model::Parameter {
            name: signature.name.to_string().serialize(self.elements, self.state)? as u64,
            value_type: signature.value_type.serialize(self.elements, self.state)? as u64,
            named: signature.named,
            unnamed: signature.unnamed,
            annotated: signature.annotated,
            default: Some(match &signature.default {
                None => model::parameter::Default::HasDefault(false),
                Some(default) => model::parameter::Default::DefaultValue(
                    default.serialize(self.elements, self.state)? as u64,
                ),
            }),
            allowed: Some(match &signature.allowed {
                None => model::parameter::Allowed::HasAllowed(false),
                Some(allowed) => model::parameter::Allowed::AllowedValues(self.values(allowed)?),
            }),
            description: Some(match &signature.description {
                None => model::parameter::Description::HasDescription(false),
                Some(description) => model::parameter::Description::DescriptionValue(
                    description.to_string().serialize(self.elements, self.state)? as u64,
                ),
            }),
        })
    }

    fn values(&mut self, values: &Vec<Value>) -> CrushResult<Values> {
        let mut vv = vec![];
        for v in values {
            vv.push(v.serialize(self.elements, self.state)? as u64);
        }
        Ok(Values { value: vv })
    }

    fn signature_definition(
        &mut self,
        signature: &Option<Arc<[ParameterDefinition]>>,
    ) -> CrushResult<Option<model::closure_definition::Signature>> {
        Ok(Some(if let Some(s) = signature {
            model::closure_definition::Signature::SignatureValue(self.signature2(s)?)
        } else {
            model::closure_definition::Signature::HasSignature(false)
        }))
    }

    fn signature2(
        &mut self,
        signature: &[ParameterDefinition],
    ) -> CrushResult<SignatureDefinition> {
        Ok(model::SignatureDefinition {
            parameter: signature
                .iter()
                .map(|p| self.parameter_definition(p))
                .collect::<CrushResult<Vec<_>>>()?,
        })
    }

    /// A parameter's annotation. A parameter without one is written the way it was
    /// before `ParameterDefinition` could tell it from an annotation of `$any`: as the
    /// literal value `any`, which an annotation never is (`$any` is a variable,
    /// written as one), so that a reader of either age reads what it always did, and
    /// `ClosureDeserializer::annotation` reads it back as none.
    fn annotation(
        &mut self,
        name: &TrackedString,
        value_type: &Option<ValueDefinition>,
    ) -> CrushResult<model::ValueDefinition> {
        match value_type {
            Some(value_type) => self.value_definition(value_type),
            None => self.value_definition(&ValueDefinition::Value(
                Value::Type(Arc::new(ValueType::Any)),
                Source::new(SourceType::Input, name.string.as_ref()),
            )),
        }
    }

    fn parameter_definition(
        &mut self,
        param: &ParameterDefinition,
    ) -> CrushResult<model::ParameterDefinition> {
        Ok(model::ParameterDefinition {
            parameter: Some(match param {
                ParameterDefinition::Normal(n, t, d, doc) => {
                    model::parameter_definition::Parameter::Normal(
                        model::NormalParameterDefinition {
                            name: n.serialize(self.elements, self.state)? as u64,

                            r#type: Some(self.annotation(n, t)?),

                            default: Some(match d {
                                None => {
                                    model::normal_parameter_definition::Default::HasDefault(false)
                                }
                                Some(dv) => {
                                    model::normal_parameter_definition::Default::DefaultValue(
                                        self.value_definition(dv)?,
                                    )
                                }
                            }),
                            doc: Some(match doc {
                                None => model::normal_parameter_definition::Doc::HasDoc(false),
                                Some(v) => model::normal_parameter_definition::Doc::DocValue(
                                    v.serialize(self.elements, self.state)? as u64,
                                ),
                            }),
                        },
                    )
                }
                ParameterDefinition::Named { name, value_type, description } => {
                    model::parameter_definition::Parameter::Named(model::VarArgDefinition {
                        name: name.serialize(self.elements, self.state)? as u64,
                        r#type: Some(self.annotation(name, value_type)?),
                        doc: match description {
                            None => Some(model::var_arg_definition::Doc::HasDoc(false)),
                            Some(d) => Some(model::var_arg_definition::Doc::DocValue(
                                d.serialize(self.elements, self.state)? as u64,
                            )),
                        },
                    })
                }
                ParameterDefinition::Unnamed { name, value_type, description } => {
                    model::parameter_definition::Parameter::Unnamed(model::VarArgDefinition {
                        name: name.serialize(self.elements, self.state)? as u64,
                        r#type: Some(self.annotation(name, value_type)?),
                        doc: match description {
                            None => Some(model::var_arg_definition::Doc::HasDoc(false)),
                            Some(d) => Some(model::var_arg_definition::Doc::DocValue(
                                d.serialize(self.elements, self.state)? as u64,
                            )),
                        },
                    })
                }
                ParameterDefinition::Meta(key, value) => {
                    model::parameter_definition::Parameter::Meta(model::MetaDefinition {
                        key: key.serialize(self.elements, self.state)? as u64,
                        value: value.serialize(self.elements, self.state)? as u64,
                    })
                }
            }),
        })
    }

    fn job(&mut self, job: &Job) -> CrushResult<model::Job> {
        let mut s: model::Job = model::Job::default();
        for c in job.commands() {
            s.commands.push(self.command(c)?);
        }
        s.source = job.source().serialize(self.elements, self.state)? as u64;
        s.is_background = job.is_background();
        Ok(s)
    }

    fn command(&mut self, cmd: &CommandInvocation) -> CrushResult<model::CommandInvocation> {
        let mut s: model::CommandInvocation = model::CommandInvocation::default();
        // Same order as `ClosureDeserializer::command` reads them in.
        s.command = Some(self.value_definition(cmd.command())?);
        s.source = cmd.source().serialize(self.elements, self.state)? as u64;
        s.arguments = cmd
            .arguments()
            .iter()
            .map(|a| self.argument(a))
            .collect::<CrushResult<Vec<_>>>()?;
        Ok(s)
    }

    fn argument(&mut self, a: &ArgumentDefinition) -> CrushResult<model::ArgumentDefinition> {
        let source = a.source.serialize(self.elements, self.state)? as u64;
        Ok(model::ArgumentDefinition {
            value: Some(self.value_definition(&a.value)?),
            argument_type: Some(self.argument_type(&a.argument_type)?),
            switch_style: a.switch_style.into(),
            source,
        })
    }

    fn argument_type(
        &mut self,
        a: &ArgumentType,
    ) -> CrushResult<model::argument_definition::ArgumentType> {
        Ok(match a {
            ArgumentType::Named(s) => model::argument_definition::ArgumentType::Some(
                s.serialize(self.elements, self.state)? as u64,
            ),
            ArgumentType::Unnamed => model::argument_definition::ArgumentType::None(false),
            ArgumentType::ArgumentList => {
                model::argument_definition::ArgumentType::ArgumentList(false)
            }
            ArgumentType::ArgumentDict => {
                model::argument_definition::ArgumentType::ArgumentDict(false)
            }
        })
    }

    /// Depth-guarded like `ClosureDeserializer::value_definition`, its reading
    /// counterpart.
    fn value_definition(&mut self, v: &ValueDefinition) -> CrushResult<model::ValueDefinition> {
        self.state.enter()?;
        let res = self.value_definition_unguarded(v);
        self.state.leave();
        res
    }

    fn value_definition_unguarded(&mut self, v: &ValueDefinition) -> CrushResult<model::ValueDefinition> {
        // An early-bound reference (see `ValueDefinition::Bound`'s own doc comment) is
        // sent as the original reference it replaced -- the far side resolves it
        // dynamically again, exactly as every closure crossing a process boundary did
        // before early binding existed.
        // Unguarded: the reader sees only the reference, one `value_definition`
        // level, not two (see `MAX_SERIALIZATION_DEPTH`).
        if let ValueDefinition::Bound { reference, .. } = v {
            return self.value_definition_unguarded(reference);
        }
        Ok(model::ValueDefinition {
            value_definition: Some(match v {
                ValueDefinition::Bound { .. } => unreachable!("handled above"),
                ValueDefinition::Value(v, source) => {
                    model::value_definition::ValueDefinition::Value(model::Value {
                        value: v.serialize(self.elements, self.state)? as u64,
                        source: source.serialize(self.elements, self.state)? as u64,
                    })
                }
                ValueDefinition::Path(v, source) => {
                    model::value_definition::ValueDefinition::Path(model::Value {
                        value: v.serialize(self.elements, self.state)? as u64,
                        source: source.serialize(self.elements, self.state)? as u64,
                    })
                }

                ValueDefinition::ClosureDefinition {
                    name,
                    signature,
                    jobs,
                    source,
                } => model::value_definition::ValueDefinition::ClosureDefinition(
                    // Same field order as `ClosureDeserializer` reads them in (struct
                    // literal fields are evaluated in the order written).
                    model::ClosureDefinition {
                        name: Some(match name {
                            None => model::closure_definition::Name::HasName(false),
                            Some(name) => model::closure_definition::Name::NameValue(
                                name.serialize(self.elements, self.state)? as u64,
                            ),
                        }),
                        signature: self.signature_definition(signature)?,
                        job_definitions: jobs
                            .iter()
                            .map(|j| self.job(j))
                            .collect::<CrushResult<Vec<_>>>()?,
                        source: source.serialize(self.elements, self.state)? as u64,
                    },
                ),

                ValueDefinition::JobDefinition(j) => {
                    model::value_definition::ValueDefinition::Job(self.job(j)?)
                }

                // The `explicit_sigil` flag (see its doc comment on
                // `ValueDefinition::Identifier`) deliberately isn't threaded through
                // serialization -- it only governs whether a *failed* command-head
                // lookup may fall back to an external process, a local, interactive/
                // script-parsing-time concern that doesn't carry meaningful semantics
                // across a process boundary (sudo/remote:exec). Deserializing always
                // produces `false` (the more permissive case), matching the historical,
                // unconditional-fallback behavior this flag didn't exist to restrict yet.
                ValueDefinition::Identifier(l, _) => {
                    model::value_definition::ValueDefinition::Identifier(
                        l.serialize(self.elements, self.state)? as u64,
                    )
                }

                ValueDefinition::GetAttr(parent, element) => {
                    model::value_definition::ValueDefinition::GetAttr(Box::from(model::Attr {
                        parent: Some(Box::from(self.value_definition(parent)?)),
                        element: element.serialize(self.elements, self.state)? as u64,
                    }))
                }
                ValueDefinition::JobListDefinition(jobs, source) => {
                    model::value_definition::ValueDefinition::JobList(model::JobList {
                        jobs: jobs
                            .iter()
                            .map(|j| self.job(j))
                            .collect::<CrushResult<Vec<_>>>()?,
                        source: source.serialize(self.elements, self.state)? as u64,
                    })
                }
            }),
        })
    }
}

struct ClosureDeserializer<'a> {
    elements: &'a [Element],
    state: &'a mut DeserializationState,
}

impl<'a> ClosureDeserializer<'a> {
    fn new(
        elements: &'a [Element],
        state: &'a mut DeserializationState,
    ) -> ClosureDeserializer<'a> {
        ClosureDeserializer { elements, state }
    }

    pub fn closure(&mut self, id: usize) -> CrushResult<Command> {
        match element_at(id, self.elements)? {
            element::Element::Closure(s) => {
                let env = Scope::deserialize(s.env as usize, self.elements, self.state)?;
                let jobs: Arc<[Job]> = s
                    .job_definitions
                    .iter()
                    .map(|j| self.job(j))
                    .collect::<CrushResult<Vec<_>>>()
                    .map(Arc::from)?;
                let closure_type = match &s.closure_type {
                    Some(model::closure::ClosureType::Block(_)) => ClosureType::Block,
                    Some(model::closure::ClosureType::Command(command_closure)) => {
                        ClosureType::Command {
                            name: match command_closure.name {
                                None | Some(model::command_closure::Name::HasName(_)) => None,
                                Some(model::command_closure::Name::NameValue(idx)) => {
                                    Some(AnyStr::deserialize(idx as usize, self.elements, self.state)?)
                                }
                            },
                            signature_data: self.signature(&command_closure.signature_data)?,
                            signature_string: String::deserialize(
                                command_closure.signature_string as usize,
                                self.elements,
                                self.state,
                            )?,
                            short_help: String::deserialize(
                                command_closure.short_help as usize,
                                self.elements,
                                self.state,
                            )?,
                            long_help: String::deserialize(
                                command_closure.long_help as usize,
                                self.elements,
                                self.state,
                            )?,
                            signature: Arc::from(self.signature_definition(
                                command_closure
                                    .signature_definition
                                    .as_ref()
                                    .ok_or("Missing closure signature definition")?,
                            )?),
                        }
                    }
                    None => return serialization_error("Invalid command signature"),
                };
                let (is_block, seeds) = match &closure_type {
                    ClosureType::Block => (true, Vec::new()),
                    ClosureType::Command { signature_data, .. } => {
                        (false, param_seeds(signature_data))
                    }
                };
                let return_type = return_type_of(&jobs, &env, &seeds, is_block);
                Ok(Arc::from(Closure {
                    jobs,
                    return_type,
                    closure_type,
                    parent_scope: env,
                    source: Source::deserialize(s.source as usize, self.elements, self.state)?,
                    mixin_method: s.mixin_method,
                }))
            }
            _ => error("Expected a closure"),
        }
    }

    fn signature(&mut self, signature: &Vec<model::Parameter>) -> CrushResult<Vec<Parameter>> {
        let mut res = vec![];
        for p in signature {
            res.push(self.parameter(p)?)
        }
        Ok(res)
    }

    fn parameter(&mut self, parameter: &model::Parameter) -> CrushResult<Parameter> {
        Ok(Parameter {
            name: String::deserialize(parameter.name as usize, self.elements, self.state)?.into(),
            value_type: ValueType::deserialize(
                parameter.value_type as usize,
                self.elements,
                self.state,
            )?,
            default: match &parameter.default {
                None => return serialization_error("Invalid default value for command parameter"),
                Some(model::parameter::Default::HasDefault(_)) => None,
                Some(model::parameter::Default::DefaultValue(value)) => Some(Value::deserialize(
                    *value as usize,
                    self.elements,
                    self.state,
                )?),
            },
            allowed: match &parameter.allowed {
                None => return serialization_error("Invalid allowed values for command parameter"),
                Some(model::parameter::Allowed::HasAllowed(_)) => None,
                Some(model::parameter::Allowed::AllowedValues(values)) => {
                    Some(self.values(values)?)
                }
            },
            description: match &parameter.description {
                None => return serialization_error("Invalid description for command parameter"),
                Some(model::parameter::Description::HasDescription(_)) => None,
                Some(model::parameter::Description::DescriptionValue(value)) => Some(
                    String::deserialize(*value as usize, self.elements, self.state)?.into(),
                ),
            },
            complete: None,
            named: parameter.named,
            unnamed: parameter.unnamed,
            // False in a file written before it existed: such a parameter annotated
            // `$any` was bound as an unannotated one then, and still is.
            annotated: parameter.annotated,
            // Not part of the pup wire format (see the serializer side): this is a
            // completion-time-only hint, never serialized, same treatment as `complete`
            // just above.
            dirs_only: false,
            file_completion: false,
            executable: false,
        })
    }

    fn values(&mut self, values: &Values) -> CrushResult<Vec<Value>> {
        values
            .value
            .iter()
            .map(|v| Value::deserialize(*v as usize, self.elements, self.state))
            .collect()
    }

    fn signature_definition(
        &mut self,
        signature: &model::SignatureDefinition,
    ) -> CrushResult<Vec<ParameterDefinition>> {
        Ok(signature
            .parameter
            .iter()
            .map(|p| self.parameter_definition(p))
            .collect::<CrushResult<Vec<_>>>()?)
    }

    fn doc(
        &mut self,
        doc: &Option<model::var_arg_definition::Doc>,
    ) -> CrushResult<Option<TrackedString>> {
        match doc {
            None | Some(model::var_arg_definition::Doc::HasDoc(_)) => Ok(None),
            Some(model::var_arg_definition::Doc::DocValue(idx)) => Ok(Some(
                TrackedString::deserialize(*idx as usize, self.elements, self.state)?,
            )),
        }
    }

    /// A parameter's annotation: none if it is the literal value `any`, the way
    /// `ClosureSerializer::annotation` writes a parameter without one.
    fn annotation(&mut self, value_type: &model::ValueDefinition) -> CrushResult<Option<ValueDefinition>> {
        Ok(match self.value_definition(value_type)? {
            ValueDefinition::Value(Value::Type(t), _) if *t == ValueType::Any => None,
            value_type => Some(value_type),
        })
    }

    fn parameter_definition(
        &mut self,
        parameter: &model::ParameterDefinition,
    ) -> CrushResult<ParameterDefinition> {
        match &parameter.parameter {
            None => error("Missing parameter"),
            Some(model::parameter_definition::Parameter::Normal(param)) => {
                Ok(ParameterDefinition::Normal(
                    TrackedString::deserialize(param.name as usize, self.elements, self.state)?,
                    self.annotation(param.r#type.as_ref().ok_or("Invalid parameter")?)?,
                    match &param.default {
                        None | Some(model::normal_parameter_definition::Default::HasDefault(_)) => {
                            None
                        }
                        Some(model::normal_parameter_definition::Default::DefaultValue(def)) => {
                            Some(self.value_definition(def)?)
                        }
                    },
                    match &param.doc {
                        None | Some(normal_parameter_definition::Doc::HasDoc(_)) => None,
                        Some(normal_parameter_definition::Doc::DocValue(id)) => Some(
                            TrackedString::deserialize(*id as usize, self.elements, self.state)?,
                        ),
                    },
                ))
            }
            Some(model::parameter_definition::Parameter::Named(param)) => {
                Ok(ParameterDefinition::Named {
                    name: TrackedString::deserialize(
                        param.name as usize,
                        self.elements,
                        self.state,
                    )?,
                    value_type: self.annotation(param.r#type.as_ref().ok_or("Invalid parameter")?)?,
                    description: self.doc(&param.doc)?,
                })
            }
            Some(model::parameter_definition::Parameter::Unnamed(param)) => {
                Ok(ParameterDefinition::Unnamed {
                    name: TrackedString::deserialize(
                        param.name as usize,
                        self.elements,
                        self.state,
                    )?,
                    value_type: self.annotation(param.r#type.as_ref().ok_or("Invalid parameter")?)?,
                    description: self.doc(&param.doc)?,
                })
            }
            Some(model::parameter_definition::Parameter::Meta(meta)) => {
                Ok(ParameterDefinition::Meta(
                    TrackedString::deserialize(meta.key as usize, self.elements, self.state)?,
                    TrackedString::deserialize(meta.value as usize, self.elements, self.state)?,
                ))
            }
        }
    }

    fn job(&mut self, s: &model::Job) -> CrushResult<Job> {
        Ok(Job::new(
            s.commands
                .iter()
                .map(|c| self.command(c))
                .collect::<CrushResult<Vec<_>>>()?,
            Source::deserialize(s.source as usize, self.elements, self.state)?,
            s.is_background,
        ))
    }

    fn command(&mut self, s: &model::CommandInvocation) -> CrushResult<CommandInvocation> {
        if let Some(command) = &s.command {
            let command_def = self.value_definition(command)?;
            let source = Source::deserialize(s.source as usize, self.elements, self.state)?;
            let arguments = s
                .arguments
                .iter()
                .map(|a| self.argument(a))
                .collect::<CrushResult<Vec<_>>>()?;
            // `can_block` is recomputed fresh here rather than carried over the wire:
            // it only ever resolves through read-only namespaces (see
            // `CommandInvocation::new`), which are intrinsic to the binary, not data --
            // the same answer `self.state.env` gives here as whatever scope the
            // *sending* process originally compiled this command against.
            let env = self.state.env.clone();
            Ok(CommandInvocation::new(command_def, source, arguments, &env))
        } else {
            error("Invalid job")
        }
    }

    fn argument(&mut self, s: &model::ArgumentDefinition) -> CrushResult<ArgumentDefinition> {
        let source = Source::deserialize(s.source as usize, self.elements, self.state)?;
        Ok(ArgumentDefinition {
            value: self.value_definition(s.value.as_ref().ok_or("Missing argument value")?)?,
            argument_type: match s.argument_type.as_ref().ok_or("Missing argument type")? {
                model::argument_definition::ArgumentType::Some(s) => ArgumentType::Named(
                    Source::deserialize(*s as usize, self.elements, self.state)?,
                ),
                model::argument_definition::ArgumentType::None(_) => ArgumentType::Unnamed,
                model::argument_definition::ArgumentType::ArgumentList(_) => {
                    ArgumentType::ArgumentList
                }
                model::argument_definition::ArgumentType::ArgumentDict(_) => {
                    ArgumentType::ArgumentDict
                }
            },
            switch_style: SwitchStyle::try_from(s.switch_style)?,
            source,
        })
    }

    /// Guarded by `DeserializationState::nested` like the element-level
    /// deserializers: every recursion through a closure's own AST (job ->
    /// command -> argument -> value definition -> job ...) passes through here.
    fn value_definition(&mut self, s: &model::ValueDefinition) -> CrushResult<ValueDefinition> {
        self.state.enter()?;
        let res = self.value_definition_unguarded(s);
        self.state.leave();
        res
    }

    fn value_definition_unguarded(&mut self, s: &model::ValueDefinition) -> CrushResult<ValueDefinition> {
        Ok(
            match s
                .value_definition
                .as_ref()
                .ok_or("Invalid value definition")?
            {
                model::value_definition::ValueDefinition::Value(val) => ValueDefinition::Value(
                    Value::deserialize(val.value as usize, self.elements, self.state)?,
                    Source::deserialize(val.source as usize, self.elements, self.state)?,
                ),
                model::value_definition::ValueDefinition::Path(val) => {
                    match Value::deserialize(val.value as usize, self.elements, self.state)? {
                        path @ Value::String(_) => ValueDefinition::Path(
                            path,
                            Source::deserialize(val.source as usize, self.elements, self.state)?,
                        ),
                        _ => return crate::lang::errors::data_error("A path literal must be a string"),
                    }
                }
                model::value_definition::ValueDefinition::ClosureDefinition(c) => {
                    ValueDefinition::ClosureDefinition {
                        name: match c.name {
                            None | Some(model::closure_definition::Name::HasName(_)) => None,
                            Some(model::closure_definition::Name::NameValue(id)) => {
                                Some(Source::deserialize(id as usize, self.elements, self.state)?)
                            }
                        },
                        signature: match &c.signature {
                            None | Some(model::closure_definition::Signature::HasSignature(_)) => {
                                None
                            }
                            Some(model::closure_definition::Signature::SignatureValue(sig)) => {
                                Some(Arc::from(self.signature_definition(sig)?))
                            }
                        },
                        jobs: c
                            .job_definitions
                            .iter()
                            .map(|j| self.job(j))
                            .collect::<CrushResult<Vec<_>>>()
                            .map(Arc::from)?,
                        source: Source::deserialize(c.source as usize, self.elements, self.state)?,
                    }
                }
                model::value_definition::ValueDefinition::Job(j) => {
                    ValueDefinition::JobDefinition(Arc::new(Job::new(
                        j.commands
                            .iter()
                            .map(|c| self.command(c))
                            .collect::<CrushResult<Vec<_>>>()?,
                        Source::deserialize(j.source as usize, self.elements, self.state)?,
                        j.is_background,
                    )))
                }
                model::value_definition::ValueDefinition::JobList(jobs) => {
                    let mut res = Vec::new();
                    for j in &jobs.jobs {
                        res.push(Job::new(
                            j.commands
                                .iter()
                                .map(|c| self.command(c))
                                .collect::<CrushResult<Vec<_>>>()?,
                            Source::deserialize(j.source as usize, self.elements, self.state)?,
                            j.is_background,
                        ));
                    }
                    ValueDefinition::JobListDefinition(Arc::from(res), Source::deserialize(
                        jobs.source as usize,
                        self.elements,
                        self.state,
                    )?)
                }

                model::value_definition::ValueDefinition::Identifier(s) => {
                    ValueDefinition::Identifier(
                        Source::deserialize(*s as usize, self.elements, self.state)?,
                        false,
                    )
                }
                model::value_definition::ValueDefinition::GetAttr(a) => {
                    ValueDefinition::GetAttr(
                        Arc::new(self.value_definition(
                            a.parent.as_ref().ok_or("Invalid value definition")?,
                        )?),
                        Source::deserialize(a.element as usize, self.elements, self.state)?,
                    )
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::ast::location::Location;
    use crate::lang::ast::source::SourceType;

    fn tracked(s: &'static str) -> TrackedString {
        TrackedString::new(s, Location::new(0, s.len()))
    }

    fn int_literal(i: i128) -> ValueDefinition {
        ValueDefinition::Value(
            Value::Integer(i),
            Source::new(SourceType::Input, Arc::from("")),
        )
    }

    fn string_literal(s: &'static str) -> ValueDefinition {
        ValueDefinition::Value(
            Value::String(s.into()),
            Source::new(SourceType::Input, Arc::from("")),
        )
    }

    /// The exact `$global.control.return` chain every bare `return` keyword compiles
    /// to (see `Node::control_expr`) -- what `is_return_ref` is matching against.
    fn return_ref() -> ValueDefinition {
        let src = |s: &'static str| Source::new(SourceType::Input, Arc::from(s));
        ValueDefinition::GetAttr(
            Arc::new(ValueDefinition::GetAttr(
                Arc::new(ValueDefinition::Identifier(src("global"), true)),
                src("control"),
            )),
            src("return"),
        )
    }

    fn unnamed_arg(value: ValueDefinition) -> ArgumentDefinition {
        ArgumentDefinition {
            argument_type: ArgumentType::Unnamed,
            switch_style: SwitchStyle::None,
            value,
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    fn invocation(
        command: ValueDefinition,
        args: Vec<ArgumentDefinition>,
        env: &Scope,
    ) -> CommandInvocation {
        CommandInvocation::new(
            command,
            Source::new(SourceType::Input, Arc::from("")),
            args,
            env,
        )
    }

    fn job(commands: Vec<CommandInvocation>) -> Job {
        Job::new(commands, Source::new(SourceType::Input, Arc::from("")), false)
    }

    #[test]
    fn is_return_ref_matches_only_the_global_control_return_chain() {
        assert!(is_return_ref(&return_ref()));
        assert!(!is_return_ref(&int_literal(5)));
    }

    #[test]
    fn block_return_type_is_the_last_commands_type() {
        let env = Scope::create_root();
        let jobs = vec![job(vec![invocation(int_literal(5), vec![], &env)])];
        assert_eq!(return_type_of(&jobs, &env, &[], true), Some(ValueType::Integer));
    }

    fn identifier(name: &'static str) -> ValueDefinition {
        ValueDefinition::Identifier(Source::new(SourceType::Input, Arc::from(name)), true)
    }

    fn get_attr(parent: ValueDefinition, member: &'static str) -> ValueDefinition {
        ValueDefinition::GetAttr(Arc::new(parent), Source::new(SourceType::Input, Arc::from(member)))
    }

    fn int_param(name: &'static str) -> Parameter {
        Parameter {
            name: AnyStr::from(name),
            value_type: ValueType::Integer,
            default: None,
            allowed: None,
            description: None,
            complete: None,
            named: false,
            unnamed: false,
            dirs_only: false,
            file_completion: false,
            executable: false,
            annotated: false,
        }
    }

    #[test]
    fn param_seeds_gives_a_known_type_for_an_annotated_parameter() {
        let seeds = param_seeds(&[int_param("sss")]);
        assert_eq!(seeds, vec![(AnyStr::from("sss"), Some(ValueType::Integer))]);
    }

    #[test]
    fn column_seeds_gives_a_known_type_for_a_column() {
        let seeds = column_seeds(&[ColumnType::new_from_string(
            "size".to_string(),
            ValueType::Integer,
            "".to_string(),
        )]);
        assert_eq!(seeds, vec![(AnyStr::from("size"), Some(ValueType::Integer))]);
    }

    #[test]
    fn column_seeds_gives_no_type_for_an_any_typed_column() {
        let seeds = column_seeds(&[ColumnType::new_from_string(
            "whatever".to_string(),
            ValueType::Any,
            "".to_string(),
        )]);
        assert_eq!(seeds, vec![(AnyStr::from("whatever"), None)]);
    }

    #[test]
    fn closure_output_type_resolves_via_input_columns_for_a_row_binding_body() {
        // Mirrors `select fnorp={($size + 1)}`'s own shape: `$size` is never a
        // declared parameter -- `select` injects it as a per-row named argument --
        // so the cached, construction-time `return_type` can't know it at all;
        // `output_type`'s own `input` parameter, carrying the preceding stage's
        // real column schema, is what makes this resolvable in the first place.
        //
        // Needs a real `integer.__add__` method-table entry to resolve through --
        // see `value_type::test_support`'s own doc comment for why this crate's own
        // standalone tests need a fake `FieldsResolver` installed for this at all.
        crate::lang::value::value_type::test_support::install_fake_fields_resolver();
        let env = Scope::create_root();
        let jobs: Arc<[Job]> = Arc::from(vec![job(vec![invocation(
            get_attr(identifier("size"), "__add__"),
            vec![unnamed_arg(int_literal(1))],
            &env,
        )])]);
        let closure = Closure::block(jobs, &env, Source::new(SourceType::Input, Arc::from("")));
        let input = OutputType::Known(ValueType::TableInputStream(vec![ColumnType::new_from_string(
            "size".to_string(),
            ValueType::Integer,
            "".to_string(),
        )].into()));
        assert_eq!(closure.output_type(&input), Some(ValueType::Integer));
    }

    #[test]
    fn closure_output_type_falls_back_to_the_cached_value_for_a_non_table_input() {
        let env = Scope::create_root();
        let jobs: Arc<[Job]> = Arc::from(vec![job(vec![invocation(int_literal(5), vec![], &env)])]);
        let closure = Closure::block(jobs, &env, Source::new(SourceType::Input, Arc::from("")));
        assert_eq!(closure.output_type(&OutputType::Unknown), Some(ValueType::Integer));
    }

    #[test]
    fn param_seeds_gives_no_type_for_an_unannotated_parameter() {
        let mut p = int_param("x");
        p.value_type = ValueType::Any;
        let seeds = param_seeds(&[p]);
        assert_eq!(seeds, vec![(AnyStr::from("x"), None)]);
    }

    #[test]
    fn closure_return_type_resolves_via_an_annotated_parameters_own_seed() {
        // Mirrors `{|$sss: $integer| $sss + 1}`'s own desugared shape -- `$sss + 1`
        // compiles to a `GetAttr($sss, "__add__")` invocation with `1` as its
        // argument (`operator_method`, `crush-lang/src/ast/mod.rs`). `$sss` isn't bound in
        // `env` at all (a closure's own parameters only bind when it's actually
        // called), so without its own seed from `param_seeds` this would resolve to
        // `None`, same as `closure_return_type_resolves_via_an_annotated_parameters_
        // own_seed`'s absence used to before parameter seeding existed.
        //
        // Needs a real `integer.__add__` method-table entry to resolve through --
        // see `value_type::test_support`'s own doc comment for why.
        crate::lang::value::value_type::test_support::install_fake_fields_resolver();
        let env = Scope::create_root();
        let seeds = param_seeds(&[int_param("sss")]);
        let jobs = vec![job(vec![invocation(
            get_attr(identifier("sss"), "__add__"),
            vec![unnamed_arg(int_literal(1))],
            &env,
        )])];
        assert_eq!(
            return_type_of(&jobs, &env, &seeds, false),
            Some(ValueType::Integer)
        );
    }

    #[test]
    fn closure_return_type_is_unknown_for_an_unannotated_parameter() {
        let env = Scope::create_root();
        let mut p = int_param("sss");
        p.value_type = ValueType::Any;
        let seeds = param_seeds(&[p]);
        let jobs = vec![job(vec![invocation(
            get_attr(identifier("sss"), "__add__"),
            vec![unnamed_arg(int_literal(1))],
            &env,
        )])];
        assert_eq!(return_type_of(&jobs, &env, &seeds, false), None);
    }

    #[test]
    fn block_return_type_ignores_return_statements() {
        let env = Scope::create_root();
        let jobs = vec![
            job(vec![invocation(
                return_ref(),
                vec![unnamed_arg(string_literal("hello"))],
                &env,
            )]),
            job(vec![invocation(int_literal(5), vec![], &env)]),
        ];
        // A block's own return type is only ever its last command's type -- the
        // return statement above is irrelevant to it, per the user's own spec.
        assert_eq!(return_type_of(&jobs, &env, &[], true), Some(ValueType::Integer));
    }

    #[test]
    fn closure_return_type_unions_last_command_and_return_statements() {
        let env = Scope::create_root();
        let jobs = vec![
            job(vec![invocation(
                return_ref(),
                vec![unnamed_arg(string_literal("hello"))],
                &env,
            )]),
            job(vec![invocation(int_literal(5), vec![], &env)]),
        ];
        match return_type_of(&jobs, &env, &[], false) {
            Some(ValueType::OneOf(types)) => {
                assert!(types.iter().any(|t| *t == ValueType::String));
                assert!(types.iter().any(|t| *t == ValueType::Integer));
                assert_eq!(types.len(), 2);
            }
            other => panic!("expected a two-way OneOf, got {:?}", other),
        }
    }

    #[test]
    fn closure_return_type_collapses_to_a_single_type_when_everything_agrees() {
        let env = Scope::create_root();
        let jobs = vec![
            job(vec![invocation(
                return_ref(),
                vec![unnamed_arg(int_literal(1))],
                &env,
            )]),
            job(vec![invocation(int_literal(5), vec![], &env)]),
        ];
        // Both the explicit `return` and the last command agree on `Integer` -- the
        // result is that one type directly, not a one-element OneOf wrapping it.
        assert_eq!(return_type_of(&jobs, &env, &[], false), Some(ValueType::Integer));
    }

    #[test]
    fn a_bare_return_with_no_value_contributes_empty() {
        let env = Scope::create_root();
        let jobs = vec![
            job(vec![invocation(return_ref(), vec![], &env)]),
            job(vec![invocation(int_literal(5), vec![], &env)]),
        ];
        // `fn r#return`'s own body always sends `Value::Empty`, regardless of
        // whether a value was passed to `return` -- so a bare `return` unions in
        // `Empty`, same as an explicit `return $()` would.
        match return_type_of(&jobs, &env, &[], false) {
            Some(ValueType::OneOf(types)) => {
                assert!(types.iter().any(|t| *t == ValueType::Empty));
                assert!(types.iter().any(|t| *t == ValueType::Integer));
                assert_eq!(types.len(), 2);
            }
            other => panic!("expected a two-way OneOf, got {:?}", other),
        }
    }

    #[test]
    fn collect_return_value_types_recurses_into_a_nested_block() {
        let env = Scope::create_root();
        let nested_block = ValueDefinition::ClosureDefinition {
            name: None,
            signature: None,
            jobs: Arc::from(vec![job(vec![invocation(
                return_ref(),
                vec![unnamed_arg(string_literal("deep"))],
                &env,
            )])]),
            source: Source::new(SourceType::Input, Arc::from("")),
        };
        let outer_jobs = vec![job(vec![invocation(
            int_literal(0),
            vec![unnamed_arg(nested_block)],
            &env,
        )])];
        let mut types = ReturnTypes::new();
        collect_return_value_types(&outer_jobs, &env, &[], &mut types);
        assert_eq!(types.as_slice(), [ValueType::String]);
    }

    #[test]
    fn collect_return_value_types_does_not_recurse_into_a_nested_command_closure() {
        let env = Scope::create_root();
        let nested_command = ValueDefinition::ClosureDefinition {
            name: None,
            signature: Some(Arc::from(Vec::new())),
            jobs: Arc::from(vec![job(vec![invocation(
                return_ref(),
                vec![unnamed_arg(string_literal("deep"))],
                &env,
            )])]),
            source: Source::new(SourceType::Input, Arc::from("")),
        };
        let outer_jobs = vec![job(vec![invocation(
            int_literal(0),
            vec![unnamed_arg(nested_command)],
            &env,
        )])];
        let mut types = ReturnTypes::new();
        collect_return_value_types(&outer_jobs, &env, &[], &mut types);
        assert!(types.is_empty());
    }

    #[test]
    fn format_default_with_no_default_is_empty() {
        assert_eq!(format_default(&None), "");
    }

    #[test]
    fn format_default_with_a_default_wraps_it_in_parens() {
        assert_eq!(format_default(&Some(int_literal(5))), "(5) ");
    }

    #[test]
    fn create_signature_string_with_no_name_uses_anonymous_placeholder() {
        assert_eq!(
            create_signature_string(&None, &vec![]),
            "<anonymous command> "
        );
    }

    #[test]
    fn create_signature_string_with_a_name_uses_it() {
        assert_eq!(
            create_signature_string(&Some(AnyStr::Borrowed("foo")), &vec![]),
            "foo "
        );
    }

    #[test]
    fn create_signature_string_shows_an_annotated_any_but_not_an_unannotated_parameter() {
        let any_param = |name: &'static str, annotated: bool| Parameter {
            value_type: ValueType::Any,
            annotated,
            ..int_param(name)
        };
        assert_eq!(
            create_signature_string(&Some(AnyStr::Borrowed("f")), &vec![any_param("a", true), any_param("b", false)]),
            "f $a: $any $b"
        );
    }

    #[test]
    fn create_short_help_extracts_the_short_help_meta_entry() {
        // unescape() strips the first/last char, assuming they're the quotes a real
        // quoted-string token's raw text would include -- e.g. `"does a thing"`.
        let signature = vec![ParameterDefinition::Meta(
            tracked("short_help"),
            tracked("\"does a thing\""),
        )];
        assert_eq!(create_short_help(&signature), "does a thing");
    }

    #[test]
    fn create_short_help_ignores_unrelated_meta_entries() {
        let signature = vec![ParameterDefinition::Meta(
            tracked("long_help"),
            tracked("more detail"),
        )];
        assert_eq!(create_short_help(&signature), "");
    }

    #[test]
    fn create_short_help_with_no_signature_is_empty() {
        assert_eq!(create_short_help(&vec![]), "");
    }

    fn global_state() -> GlobalState {
        let (printer, _handle) = crate::lang::printer::noop();
        GlobalState::new(
            printer,
            crate::lang::state::global_state::RunMode::NonInteractive,
            Scope::create_root(),
        )
        .unwrap()
    }

    /// `{|$o: $self|}`, created in a scope where `$self` is the type `integer`.
    fn closure_typed_by_self(state: &GlobalState) -> Command {
        let env = Scope::create_root();
        env.declare("self", Value::from(ValueType::Integer)).unwrap();
        let signature: Vec<ParameterDefinition> = vec![ParameterDefinition::Normal(
            tracked("o"),
            Some(ValueDefinition::Identifier(Source::new(SourceType::Input, Arc::from("self")), true)),
            None,
            None,
        )];
        Arc::new(
            Closure::command(
                None,
                Arc::from(signature),
                Arc::from(Vec::<Job>::new()),
                &env,
                state,
                Source::new(SourceType::Input, Arc::from("")),
            )
            .unwrap(),
        )
    }

    fn first_parameter_type(command: &Command) -> ValueType {
        command.completion_data()[0].value_type.clone()
    }

    #[test]
    fn recompiled_closure_sees_new_self() {
        let state = global_state();
        let closure = closure_typed_by_self(&state);
        assert_eq!(first_parameter_type(&closure), ValueType::Integer);
        let recompiled = closure
            .recompile_with_self(&Value::from(ValueType::String), &state)
            .unwrap()
            .unwrap();
        assert_eq!(first_parameter_type(&recompiled), ValueType::String);
        // The original is unchanged.
        assert_eq!(first_parameter_type(&closure), ValueType::Integer);
        // A bound closure recompiles its closure and stays bound.
        let bound = crate::lang::command::CommandBinder::bind(&closure, Value::Integer(7));
        let recompiled = bound
            .recompile_with_self(&Value::from(ValueType::Float), &state)
            .unwrap()
            .unwrap();
        assert_eq!(first_parameter_type(&recompiled), ValueType::Float);
    }

    #[test]
    fn closure_signature_definition_round_trips() {
        use crate::lang::serialization::{deserialize_reader_sync, serialize_writer_sync};
        let state = global_state();
        let closure = closure_typed_by_self(&state);
        let mut buf = Vec::new();
        serialize_writer_sync(Value::Command(closure), &mut buf).unwrap();
        let Value::Command(back) =
            deserialize_reader_sync(&mut std::io::Cursor::new(buf), &Scope::create_root()).unwrap()
        else {
            panic!("expected a command");
        };
        assert_eq!(first_parameter_type(&back), ValueType::Integer);
        // The copy still has its parameter list as written, so it can be recompiled.
        let recompiled = back
            .recompile_with_self(&Value::from(ValueType::String), &state)
            .unwrap()
            .unwrap();
        assert_eq!(first_parameter_type(&recompiled), ValueType::String);
    }
}
