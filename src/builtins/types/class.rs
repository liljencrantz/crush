//! Classes: `class`, which declares a frozen class from a closure literal, and the root
//! mixin (`new`, `__setattr__`, `__getitem__`, `__setitem__`) every class includes first.

use crate::lang::any_sequence::AnySequence;
use crate::lang::any_str::AnyStr;
use crate::lang::argument::{ArgumentType, ArgumentValue, ValidationArgument};
use crate::lang::command::OutputType::Known;
use crate::lang::command::{
    Command, CrushCommand, OutputType, Parameter, PipeInputType, bind_parameter_values,
};
use crate::lang::data::r#struct::{Struct, StructKind};
use crate::lang::data::table::{ColumnFormat, ColumnType};
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::job::Job;
use crate::lang::pipe::black_hole;
use crate::lang::state::contexts::{CommandContext, EvalContext};
use crate::lang::state::scope::ScopeType;
use crate::lang::state::this::This;
use crate::lang::value::value_type::ValueTypeExt;
use crate::lang::value::{Value, ValueDefinition, ValueType};
use ordered_map::OrderedMap;
use signature::signature;
use std::sync::Arc;
use types::struct_type::StructType;

#[signature(
    types.class,
    can_block = true,
    dynamic_output = class_dynamic_output,
    short = "Create a new class.",
    long = "The argument is a closure literal. Its parameter list declares the fields every instance has, with their types, defaults and descriptions; only plain parameters are allowed (no `@` or `@@`).",
    long = "",
    long = "Its body is not run. Every statement in it declares one member of the class: a bare name followed by exactly one value. A closure literal becomes a method; any other expression is evaluated, in the scope the closure was written in, to a value shared by all instances. Inside a method, `$Self` is the class being declared and `$this` is the instance (or class) the method was called on.",
    long = "",
    long = "Every class starts out with the members of the root mixin, which its own members may override: `new` creates an instance (binding its arguments to the instance fields exactly like a closure call, then calling `__init__`, if the class has one, with no arguments), `__setattr__` and `__setitem__` assign a declared field of an instance (checking its type), and `__getitem__` reads a member by name.",
    long = "",
    long = "Classes are frozen: no member of a class can be assigned or added once it is created, and an instance can't gain members. There is no inheritance; reuse members through mixins.",
    example = "# Create a class that represents a point in 2D space",
    example = "$Point := $(class {",
    example = "    |$x: $float $y: $float = 0.0 \"the y coordinate\"|",
    example = "    __short_help__ \"A point in 2D space\"",
    example = "    # The distance from the origin",
    example = "    len {|| ($math.sqrt($this.x*$this.x + $this.y*$this.y))}",
    example = "    # Overload the `+` operator to add two points. (Only available in expression mode)",
    example = "    __add__ {|$other: $Self| $Self.new x=($this.x+$other.x) y=($this.y+$other.y)}",
    example = "    # A shared method, called on the class",
    example = "    from_polar {|$r: $float $theta: $float| $Self.new x=($r * $($math.cos $theta)) y=($r * $($math.sin $theta))}",
    example = "    dimensions 2",
    example = "})",
    example = "$p := $($Point.new x=1.0 y=2.0)",
    example = "$p.len",
    example = "$p2 := ($Point.new(x=-1.0))",
    example = "$p3 := ($p + $p2)",
    example = "$p.x = 3.0",
)]
struct Class {
    #[description("the mixins to include. Not supported yet: must be empty.")]
    mixins: Vec<Value>,
    #[description("a closure literal declaring the instance fields (its parameters) and the members (its body).")]
    body: Command,
}

/// The names of the root mixin's members (see `root_struct_value`), every one a command.
const ROOT_MEMBERS: [&str; 4] = ["new", "__setattr__", "__getitem__", "__setitem__"];

/// A member statement in a class body: `name value`.
struct MemberDefinition<'a> {
    name: AnyStr,
    value: &'a ValueDefinition,
}

/// The bare word a member statement starts with, if it does. A reference the static
/// validator baked in (`Bound`) still counts as the bare word it was written as.
fn bare_name(value: &ValueDefinition) -> Option<AnyStr> {
    match value {
        ValueDefinition::Identifier(name, false) => Some(name.text()),
        ValueDefinition::Bound { reference, .. } => bare_name(reference),
        _ => None,
    }
}

/// Reads the member statements of a class body (see `read_member_statements`), none of
/// which may share a name with one of the class's `instance_fields`: a class's pattern
/// lists both, so a clash would require two types of one field, and the class's own
/// instances wouldn't match it.
fn read_members<'a>(
    jobs: &'a [Job],
    instance_fields: &[ColumnType],
) -> CrushResult<Vec<MemberDefinition<'a>>> {
    let members = read_member_statements(jobs)?;
    if let Some(member) = members
        .iter()
        .find(|m| instance_fields.iter().any(|f| f.name_any() == &m.name))
    {
        return command_error(format!(
            "`class`: member `{}` has the same name as an instance field.",
            member.name
        ));
    }
    Ok(members)
}

/// Reads the member statements of a class body off its AST, without running it, the way
/// `match` reads its arms: every statement must be a bare name followed by exactly one
/// (unnamed) value, and no name may be given twice.
fn read_member_statements(jobs: &[Job]) -> CrushResult<Vec<MemberDefinition<'_>>> {
    let mut members: Vec<MemberDefinition> = Vec::new();
    for job in jobs {
        let statement = || {
            format!(
                "`class`: every statement in a class body must be a member name followed by exactly one value, e.g. `len {{|| ...}}`, found `{}`.",
                job
            )
        };
        let [invocation] = job.commands() else {
            return command_error(statement());
        };
        let Some(name) = bare_name(invocation.command()) else {
            return command_error(statement());
        };
        let argument = match invocation.arguments() {
            [argument] if matches!(argument.argument_type, ArgumentType::Unnamed) => argument,
            _ => {
                return command_error(format!(
                    "`class`: member `{}` must be followed by exactly one value, found `{}`.",
                    name, job
                ));
            }
        };
        if members.iter().any(|m| m.name == name) {
            return command_error(format!("`class`: member `{}` is declared twice.", name));
        }
        members.push(MemberDefinition {
            name,
            value: &argument.value,
        });
    }
    Ok(members)
}

/// The instance fields a class body's parameters declare, and the defaults of those
/// that have one.
fn instance_fields(parameters: &[Parameter]) -> CrushResult<(Vec<ColumnType>, Vec<(AnyStr, Value)>)> {
    let mut fields = Vec::with_capacity(parameters.len());
    let mut defaults = Vec::new();
    for p in parameters {
        if p.named || p.unnamed {
            return command_error(format!(
                "`class`: instance field `{}` must be a plain parameter, not an `@` or `@@` one.",
                p.name
            ));
        }
        fields.push(ColumnType::with_any(
            p.name.clone(),
            ColumnFormat::None,
            p.value_type.clone(),
            p.description.clone().unwrap_or(AnyStr::Borrowed("an instance field.")),
        ));
        if let Some(default) = &p.default {
            defaults.push((p.name.clone(), default.clone()));
        }
    }
    Ok((fields, defaults))
}

fn member_column(name: AnyStr, value_type: ValueType) -> ColumnType {
    ColumnType::with_any(
        name,
        ColumnFormat::None,
        value_type,
        AnyStr::Borrowed("a member of this class."),
    )
}

/// A class's pattern: one field per member, in order, plus its instance fields.
fn pattern(members: Vec<ColumnType>, instance_fields: Vec<ColumnType>) -> StructType {
    StructType {
        fields: Arc::new(members),
        instance_fields: Arc::new(instance_fields),
    }
}

fn class(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Class = Class::parse(context.remove_arguments(), &context.global_state.printer())?;
    if !cfg.mixins.is_empty() {
        return command_error("`class`: mixins are not supported yet.");
    }
    let (Some(parameters), Some(jobs), Some(scope)) = (
        cfg.body.signature_parameters(),
        cfg.body.jobs(),
        cfg.body.definition_scope(),
    ) else {
        return command_error(
            "`class`: the argument must be a closure literal with a signature, e.g. `class {|$x: $float| ...}`.",
        );
    };
    let (instance_fields, defaults) = instance_fields(parameters)?;
    let members = read_members(jobs, &instance_fields)?;

    // Pass 1: every member that isn't a closure literal, in the scope the body was
    // written in. A closure literal gets a placeholder, filled in by pass 2.
    let mut values: OrderedMap<AnyStr, Value> = OrderedMap::new();
    let mut eval_context = EvalContext::from(&context).with_scope(&scope);
    for member in &members {
        let value = match member.value {
            ValueDefinition::ClosureDefinition { .. } => Value::Empty,
            definition => definition.eval_and_bind(&mut eval_context)?,
        };
        values.insert(member.name.clone(), value);
    }
    // Then the root mixin's members, unless the class declares its own. They're listed
    // after the class's own members, so the class's type (and `dir`, and the first
    // missing member an error names) leads with what's particular to this class.
    for (name, value) in context.scope.root_object().local_elements() {
        if !values.contains_key(&name) {
            values.insert(name, value);
        }
    }

    let columns = values
        .iter()
        .map(|(name, value)| {
            let is_method = members.iter().any(|m| {
                m.name == *name && matches!(m.value, ValueDefinition::ClosureDefinition { .. })
            });
            let value_type = if is_method {
                ValueType::Command
            } else {
                value.value_type()
            };
            member_column(name.clone(), value_type)
        })
        .collect();
    let class = Struct::new_class_with_defaults(
        values.into_iter().collect::<Vec<_>>(),
        instance_fields.clone(),
        defaults,
        pattern(columns, instance_fields),
    );

    // Pass 2: the methods, in a child of the body's scope where `$Self` is the class.
    let self_scope = scope.create_child(&scope, ScopeType::Block);
    self_scope.declare("Self", Value::Struct(class.clone()))?;
    let mut eval_context = EvalContext::from(&context).with_scope(&self_scope);
    for member in &members {
        if let ValueDefinition::ClosureDefinition { .. } = member.value {
            let method = member.value.eval_and_bind(&mut eval_context)?;
            class.set(&member.name, method);
        }
    }
    context.output.send(Value::Struct(class))
}

/// `class`'s output: the pattern of the class its closure literal declares, when the
/// literal is known statically. A member's type is `command` for a closure literal, a
/// literal value's own type, or `any` for anything else (which isn't evaluated here).
fn class_dynamic_output(
    _receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let body = arguments.iter().find_map(|arg| match (&arg.argument_type, &arg.value) {
        (None, ArgumentValue::Value(Value::Command(c))) => Some(c),
        _ => None,
    });
    let Some(body) = body else {
        return Ok(OutputType::Unknown);
    };
    let (Some(parameters), Some(jobs)) = (body.signature_parameters(), body.jobs()) else {
        return Ok(OutputType::Unknown);
    };
    let Ok((instance_fields, _)) = instance_fields(parameters) else {
        return Ok(OutputType::Unknown);
    };
    let Ok(members) = read_members(jobs, &instance_fields) else {
        return Ok(OutputType::Unknown);
    };
    let mut types: OrderedMap<AnyStr, ValueType> = OrderedMap::new();
    for member in members {
        let value_type = match member.value {
            ValueDefinition::ClosureDefinition { .. } => ValueType::Command,
            ValueDefinition::Value(v, _) | ValueDefinition::Bound { value: v, .. } => v.value_type(),
            _ => ValueType::Any,
        };
        types.insert(member.name, value_type);
    }
    for name in ROOT_MEMBERS {
        if !types.contains_key(name) {
            types.insert(AnyStr::Borrowed(name), ValueType::Command);
        }
    }
    let columns = types
        .into_iter()
        .map(|(name, value_type)| member_column(name, value_type))
        .collect();
    Ok(Known(ValueType::Struct(pattern(columns, instance_fields))))
}

/// The root mixin's `new` (`this` is the class): binds its arguments to the class's
/// instance fields exactly as a closure call binds them, creates the instance, then calls
/// the class's `__init__`, if any, with no arguments and the instance as `this`.
fn new(mut context: CommandContext) -> CrushResult<()> {
    let class = context.this.clone().r#struct()?;
    let StructKind::Class { instance_fields, .. } = class.kind() else {
        return command_error("`new`: only a class can be instantiated.");
    };
    let defaults = class.field_defaults();
    let parameters = instance_fields
        .iter()
        .map(|field| Parameter {
            name: field.name_any().clone(),
            value_type: field.cell_type.clone(),
            default: defaults
                .iter()
                .find(|(name, _)| name == field.name_any())
                .map(|(_, value)| value.clone()),
            allowed: None,
            description: None,
            complete: None,
            named: false,
            unnamed: false,
            dirs_only: false,
        })
        .collect::<Vec<_>>();
    let arguments = context.remove_arguments();
    let fields = bind_parameter_values(
        &parameters,
        &AnyStr::Borrowed("new"),
        &context.source,
        arguments,
        &context.scope,
        &context.global_state,
    )?;
    let instance = Struct::new_instance(fields, class)?;
    let output = context.output;

    // A failing `__init__` fails `new`: a half-initialized instance is worse than none.
    if let Some(Value::Command(init)) = instance.get("__init__") {
        context.output = black_hole();
        context.this = Some(Value::Struct(instance.clone()));
        init.eval(context)?;
    }
    output.send(Value::Struct(instance))
}

/// `new`'s output: an instance of the receiver, i.e. its instance type.
fn new_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    _arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    Ok(match receiver {
        Some(ArgumentValue::Type(ValueType::Struct(t))) => Known(ValueType::Struct(t.instance_type())),
        Some(ArgumentValue::Value(Value::Struct(s))) => {
            Known(ValueType::Struct(s.struct_type().instance_type()))
        }
        _ => OutputType::Unknown,
    })
}

/// Assigns the declared field `name` of the instance `target`, checking `value` against
/// the field's type. Classes and mixins are frozen, and an instance can't gain members.
fn set_field(target: &Struct, name: &str, value: Value) -> CrushResult<()> {
    if target.is_frozen() {
        return command_error(format!(
            "Can't set `{}`: classes and mixins are frozen.",
            name
        ));
    }
    let instance_fields = match target.class().map(|c| c.kind()) {
        Some(StructKind::Class { instance_fields, .. }) => instance_fields,
        _ => {
            return command_error(format!(
                "Can't set `{}`: only a declared field of an instance of a class can be assigned.",
                name
            ));
        }
    };
    let Some(field) = instance_fields.iter().find(|f| f.name() == name) else {
        return command_error(format!(
            "Can't set `{}`: it isn't a field of this instance's class, whose fields are {}.",
            name,
            instance_fields
                .iter()
                .map(|f| format!("`{}`", f.name()))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    };
    if let Some(reason) = field.cell_type.mismatch(&value) {
        return command_error(format!("Can't set field `{}`: {}.", name, reason));
    }
    target.set(name, value);
    Ok(())
}

#[signature(
    types.root.__setitem__,
    can_block = false,
    output = Known(ValueType::Empty),
    short = "Assign the specified declared field of an instance.",
    long = "The value must be of the field's declared type. Classes are frozen, and an instance can't gain fields.",
)]
struct SetItem {
    #[description("the name of the field to set the value of.")]
    name: String,
    #[description("the new value for the field.")]
    value: Value,
}

fn __setitem__(mut context: CommandContext) -> CrushResult<()> {
    let cfg = SetItem::parse(context.remove_arguments(), context.global_state.printer())?;
    let this = context.this.r#struct()?;
    set_field(&this, &cfg.name, cfg.value)?;
    context.output.send(Value::Empty)
}

#[signature(
    types.root.__setattr__,
    can_block = false,
    output = Known(ValueType::Empty),
    short = "Assign the specified declared field of an instance.",
    long = "The value must be of the field's declared type. Classes are frozen, and an instance can't gain fields.",
)]
struct SetAttr {
    #[description("the name of the field to set the value of.")]
    name: String,
    #[description("the new value for the field.")]
    value: Value,
}

fn __setattr__(mut context: CommandContext) -> CrushResult<()> {
    let cfg = SetAttr::parse(context.remove_arguments(), context.global_state.printer())?;
    let this = context.this.r#struct()?;
    set_field(&this, &cfg.name, cfg.value)?;
    context.output.send(Value::Empty)
}

#[signature(
    types.root.__getitem__,
    can_block = false,
    output = Known(ValueType::Any),
    short = "Return the value of the specified field.",
)]
struct GetItem {
    #[description("the name of the field to get the value of.")]
    name: String,
}

fn __getitem__(mut context: CommandContext) -> CrushResult<()> {
    let cfg = GetItem::parse(context.remove_arguments(), context.global_state.printer())?;
    let this = context.this.r#struct()?;
    context.output.send(
        this.get(&cfg.name)
            .ok_or(format!("Unknown field {}", cfg.name).as_str())?,
    )
}

/// The root mixin, every class's implicit first mixin.
pub(super) fn root_struct_value() -> Value {
    let root = Struct::new_mixin(
        vec![
            ("new", Value::Command(<dyn CrushCommand>::command(
                new, true, true,
                AnySequence::Borrowed(&[
                    AnyStr::Borrowed("global"),
                    AnyStr::Borrowed("types"),
                    AnyStr::Borrowed("root"),
                    AnyStr::Borrowed("new"),
                ]),
                "new @unnamed @@named",
                "Create a new instance of the class.",
                Some("Binds the arguments to the class's instance fields exactly as a closure call binds its arguments to its parameters (positionally to the fields without a default, by name to any of them, using the defaults for the rest), creates the instance, then calls the class's `__init__` member, if it has one, with no arguments and the new instance as `$this`."),
                Known(ValueType::empty_struct()),
                AnySequence::Borrowed(&[]),
                Some(new_dynamic_output),
                None,
            ))),
            ("__setattr__", Value::Command(SetAttr::create_command())),
            ("__getitem__", Value::Command(GetItem::create_command())),
            ("__setitem__", Value::Command(SetItem::create_command())),
        ],
        Vec::new(),
        Vec::new(),
    );
    debug_assert!(root.keys().iter().map(|k| k.as_ref()).eq(ROOT_MEMBERS.iter().copied()));
    Value::Struct(root)
}

pub(super) fn class_command() -> Command {
    Class::create_command()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::argument::SwitchStyle;
    use crate::lang::ast::source::{Source, SourceType};

    fn names(t: &[ColumnType]) -> Vec<(String, ValueType)> {
        t.iter().map(|c| (c.name().to_string(), c.cell_type.clone())).collect()
    }

    #[test]
    fn new_outputs_the_instance_type_of_its_receiver() {
        let class = StructType {
            fields: Arc::new(vec![member_column("len".into(), ValueType::Command)]),
            instance_fields: Arc::new(vec![member_column("x".into(), ValueType::Float)]),
        };
        let out = new_dynamic_output(
            Some(ArgumentValue::Type(ValueType::Struct(class))),
            PipeInputType::None,
            &[],
        )
        .unwrap();
        match out {
            Known(ValueType::Struct(t)) => {
                assert_eq!(
                    names(&t.fields),
                    vec![("len".to_string(), ValueType::Command), ("x".to_string(), ValueType::Float)]
                );
                assert!(t.instance_fields.is_empty());
            }
            _ => panic!("expected a struct type"),
        }
        assert!(matches!(
            new_dynamic_output(Some(ArgumentValue::Unknown), PipeInputType::None, &[]).unwrap(),
            OutputType::Unknown
        ));
    }

    #[test]
    fn class_output_is_unknown_without_a_literal() {
        let arg = ValidationArgument {
            argument_type: None,
            switch_style: SwitchStyle::None,
            value: ArgumentValue::Unknown,
            source: Source::new(SourceType::Input, Arc::from("")),
        };
        assert!(matches!(
            class_dynamic_output(None, PipeInputType::None, &[arg]).unwrap(),
            OutputType::Unknown
        ));
    }
}
