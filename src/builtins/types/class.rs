//! Classes and mixins: `class`, which declares a frozen class from a closure literal,
//! `mixin`, which declares a frozen mixin the same way, and the root mixin (`new`,
//! `__setattr__`, `__getitem__`, `__setitem__`) every class includes first.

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
use crate::lang::state::scope::{Scope, ScopeType};
use crate::lang::state::this::This;
use crate::lang::value::value_type::ValueTypeExt;
use crate::lang::value::{Value, ValueDefinition, ValueType};
use ordered_map::OrderedMap;
use signature::signature;
use std::collections::HashMap;
use std::sync::Arc;
use types::struct_type::StructType;

#[signature(
    types.class,
    can_block = true,
    dynamic_output = class_dynamic_output,
    short = "Create a new class.",
    long = "The argument is a closure literal. Its parameter list declares the fields every instance has, with their types, defaults and descriptions; only plain parameters are allowed (no `@` or `@@`).",
    long = "",
    long = "Its body is not run. Every statement in it declares one member of the class: a bare name followed by exactly one value. A closure literal becomes a method; any other expression is evaluated, in the scope the closure was written in, to a value shared by all instances. Inside a method, `$self` is the class being declared and `$this` is the instance (or class) the method was called on.",
    long = "",
    long = "Every class starts out with the members of the root mixin, which its own members may override: `new` creates an instance (binding its arguments to the instance fields exactly like a closure call, then calling `__init__`, if the class has one, with no arguments), `__setattr__` and `__setitem__` assign a declared field of an instance (checking its type), and `__getitem__` reads a member by name.",
    long = "",
    long = "Classes are frozen: no member of a class can be assigned or added once it is created, and an instance can't gain members. There is no inheritance; reuse members through mixins.",
    long = "",
    long = "The members of `mixins` are copied into the class, in order, and the class's own members override them; two mixins defining the same member is an error unless the class defines it too. Inside a mixin's methods, `$self` is the class. The mixins' instance fields come first, in order, then the class's own; a field declared more than once must have a type the earlier declaration accepts. The class must have every member and field the mixins require.",
    example = "# Create a class that represents a point in 2D space",
    example = "$point := $(class {",
    example = "    |$x: $float $y: $float = 0.0 \"the y coordinate\"|",
    example = "    __short_help__ \"A point in 2D space\"",
    example = "    # The distance from the origin",
    example = "    len {|| ($math.sqrt($this.x*$this.x + $this.y*$this.y))}",
    example = "    # Overload the `+` operator to add two points. (Only available in expression mode)",
    example = "    __add__ {|$other: $self| $self.new x=($this.x+$other.x) y=($this.y+$other.y)}",
    example = "    # A shared method, called on the class",
    example = "    from_polar {|$r: $float $theta: $float| $self.new x=($r * $($math.cos $theta)) y=($r * $($math.sin $theta))}",
    example = "    dimensions 2",
    example = "})",
    example = "$p := $($point.new x=1.0 y=2.0)",
    example = "$p.len",
    example = "$p2 := ($point.new(x=-1.0))",
    example = "$p3 := ($p + $p2)",
    example = "$p.x = 3.0",
)]
struct Class {
    #[description("the mixins to include, in order.")]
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
    what: &str,
) -> CrushResult<Vec<MemberDefinition<'a>>> {
    let members = read_member_statements(jobs, what)?;
    check_member_names(members.iter().map(|m| &m.name), instance_fields, what)?;
    Ok(members)
}

/// Fails if one of `members` has the same name as one of `instance_fields`.
fn check_member_names<'a>(
    mut members: impl Iterator<Item = &'a AnyStr>,
    instance_fields: &[ColumnType],
    what: &str,
) -> CrushResult<()> {
    let fields: std::collections::HashSet<&AnyStr> =
        instance_fields.iter().map(|f| f.name_any()).collect();
    match members.find(|m| fields.contains(m)) {
        Some(member) => command_error(format!(
            "`{}`: member `{}` has the same name as an instance field.",
            what, member
        )),
        None => Ok(()),
    }
}

/// Reads the member statements of a class body off its AST, without running it, the way
/// `match` reads its arms: every statement must be a bare name followed by exactly one
/// (unnamed) value, and no name may be given twice.
fn read_member_statements<'a>(jobs: &'a [Job], what: &str) -> CrushResult<Vec<MemberDefinition<'a>>> {
    let mut members: Vec<MemberDefinition> = Vec::new();
    for job in jobs {
        let statement = || {
            format!(
                "`{0}`: every statement in a {0} body must be a member name followed by exactly one value, e.g. `len {{|| ...}}`, found `{1}`.",
                what, job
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
                    "`{}`: member `{}` must be followed by exactly one value, found `{}`.",
                    what, name, job
                ));
            }
        };
        if members.iter().any(|m| m.name == name) {
            return command_error(format!("`{}`: member `{}` is declared twice.", what, name));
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
fn instance_fields(
    parameters: &[Parameter],
    what: &str,
) -> CrushResult<(Vec<ColumnType>, Vec<(AnyStr, Value)>)> {
    let mut fields = Vec::with_capacity(parameters.len());
    let mut defaults = Vec::new();
    for p in parameters {
        if p.named || p.unnamed {
            return command_error(format!(
                "`{}`: instance field `{}` must be a plain parameter, not an `@` or `@@` one.",
                what, p.name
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

/// The instance fields of a class or mixin as they're assembled from its mixins and its
/// own declarations, with the defaults of those that have one.
#[derive(Default)]
struct Fields {
    fields: Vec<ColumnType>,
    defaults: Vec<(AnyStr, Value)>,
    /// The position of each field in `fields`, by name, so that adding a field is O(1).
    index: HashMap<AnyStr, usize>,
}

impl Fields {
    /// Adds `field`, with its default if it has one. A field declared again keeps its
    /// first position, but takes the later declaration's type, which the earlier one
    /// must accept, and its default (or lack of one).
    fn add(&mut self, field: ColumnType, default: Option<Value>, what: &str) -> CrushResult<()> {
        let name = field.name_any().clone();
        match self.index.get(&name).map(|idx| &mut self.fields[*idx]) {
            None => {
                self.index.insert(name.clone(), self.fields.len());
                self.fields.push(field);
            }
            Some(earlier) => {
                if !earlier.cell_type.is_compatible_with(&field.cell_type) {
                    return command_error(format!(
                        "`{}`: field `{}` is declared as `{}` and again as `{}`, which the earlier declaration doesn't accept.",
                        what, name, earlier.cell_type, field.cell_type
                    ));
                }
                *earlier = field;
                self.defaults.retain(|(n, _)| n != &name);
            }
        }
        if let Some(default) = default {
            self.defaults.push((name, default));
        }
        Ok(())
    }

    /// Adds `fields`, each with its default from `defaults`, if any.
    fn add_all(
        &mut self,
        fields: Vec<ColumnType>,
        defaults: &[(AnyStr, Value)],
        what: &str,
    ) -> CrushResult<()> {
        let defaults: HashMap<&AnyStr, &Value> = defaults.iter().map(|(n, v)| (n, v)).collect();
        for field in fields {
            let default = defaults.get(field.name_any()).map(|v| (*v).clone());
            self.add(field, default, what)?;
        }
        Ok(())
    }
}

/// The mixins `mixins=` names: its values, with the elements of a list (as in
/// `mixins=$($list.of $a_mixin $b_mixin)`) in its place.
fn mixin_list(mixins: &[Value]) -> Vec<Value> {
    mixins
        .iter()
        .flat_map(|m| match m {
            Value::List(l) => l.iter().collect(),
            other => vec![other.clone()],
        })
        .collect()
}

/// What a class or mixin takes over from its `mixins`.
#[derive(Default)]
struct Inherited {
    /// The mixins' members, in order, each with the position in `mixins` (from 1) of
    /// the mixin it comes from, and whether it is one of that mixin's methods.
    members: OrderedMap<AnyStr, (Value, usize, bool)>,
    fields: Fields,
    /// Every requirement of the mixins, each with the position in `mixins` (from 1) of
    /// the mixin it comes from.
    requires: Vec<(ColumnType, usize)>,
}

/// Collects the members, instance fields and requirements of `mixins`, in order. A
/// member defined by two of them is an error unless `own_members` (the members the
/// class or mixin being declared defines itself) has it too.
fn inherit(mixins: &[Value], own_members: &[MemberDefinition], what: &str) -> CrushResult<Inherited> {
    let mut res = Inherited::default();
    for (idx, mixin) in mixin_list(mixins).iter().enumerate() {
        let position = idx + 1;
        let (mixin, instance_fields, requires, methods) = match mixin {
            Value::Struct(s) => match s.kind() {
                StructKind::Mixin { instance_fields, requires, methods } => {
                    (s, instance_fields, requires, methods)
                }
                _ => {
                    return command_error(format!(
                        "`{}`: `mixins` must hold only mixins, but its element {} is a struct that isn't a mixin.",
                        what, position
                    ));
                }
            },
            other => {
                return command_error(format!(
                    "`{}`: `mixins` must hold only mixins, but its element {} is of type `{}`.",
                    what,
                    position,
                    other.value_type().brief()
                ));
            }
        };
        for (name, value) in mixin.local_elements() {
            if let Some((_, other, _)) = res.members.get(&name) {
                if !own_members.iter().any(|m| m.name == name) {
                    return command_error(format!(
                        "`{}`: member `{}` is defined by both mixin {} and mixin {} of `mixins`; define it in the {} itself to choose.",
                        what, name, other, position, what
                    ));
                }
                continue;
            }
            let is_method = methods.contains(&name);
            res.members.insert(name, (value, position, is_method));
        }
        res.fields.add_all(instance_fields, &mixin.field_defaults(), what)?;
        res.requires.extend(requires.into_iter().map(|r| (r, position)));
    }
    Ok(res)
}

/// The parts of a class or mixin declaration both `class` and `mixin` read the same way:
/// its own members, and everything assembled from its mixins and its own parameters.
struct Declaration<'a> {
    members: Vec<MemberDefinition<'a>>,
    inherited: OrderedMap<AnyStr, (Value, usize, bool)>,
    fields: Fields,
    requires: Vec<(ColumnType, usize)>,
    scope: Scope,
}

/// Reads the body and mixins of a class or mixin. A class body must be a closure literal
/// with a signature, even an empty one; a mixin that contributes no instance fields may
/// leave it out.
fn read_declaration<'a>(body: &'a Command, mixins: &[Value], what: &str) -> CrushResult<Declaration<'a>> {
    let parameters = match body.signature_parameters() {
        None if what == "mixin" => Some(&[][..]),
        parameters => parameters,
    };
    let (Some(parameters), Some(jobs), Some(scope)) = (parameters, body.jobs(), body.definition_scope())
    else {
        return command_error(format!(
            "`{0}`: the argument must be a closure literal with a signature, e.g. `{0} {{|$x: $float| ...}}`.",
            what
        ));
    };
    let (own_fields, own_defaults) = instance_fields(parameters, what)?;
    let members = read_members(jobs, &own_fields, what)?;
    let Inherited { members: inherited, mut fields, requires } = inherit(mixins, &members, what)?;
    fields.add_all(own_fields, &own_defaults, what)?;
    check_member_names(
        members.iter().map(|m| &m.name).chain(inherited.keys()),
        &fields.fields,
        what,
    )?;
    Ok(Declaration { members, inherited, fields, requires, scope })
}

/// Pass 1: the members of `declaration`, in order: the mixins' (unless the declaration
/// overrides them) then its own. An own member that isn't a closure literal is evaluated
/// in the scope the body was written in; a closure literal gets `placeholder`, until
/// pass 2 creates it.
fn evaluate_members(
    declaration: &Declaration,
    placeholder: &Value,
    context: &CommandContext,
) -> CrushResult<OrderedMap<AnyStr, Value>> {
    let mut values: OrderedMap<AnyStr, Value> = OrderedMap::new();
    for (name, (value, _, _)) in declaration.inherited.iter() {
        values.insert(name.clone(), value.clone());
    }
    let mut eval_context = EvalContext::from(context).with_scope(&declaration.scope);
    for member in &declaration.members {
        let value = match member.value {
            ValueDefinition::ClosureDefinition { .. } => placeholder.clone(),
            definition => definition.eval_and_bind(&mut eval_context)?,
        };
        values.insert(member.name.clone(), value);
    }
    Ok(values)
}

/// Pass 2: the methods of `target`, which `$self` is in them: every inherited method is
/// recompiled, and every own closure literal created, with `$self` bound to `target`. An
/// inherited member that isn't a method is left as it is, even if it holds a command (a
/// method of some other class, say, whose `$self` is that class).
fn create_methods(declaration: &Declaration, target: &Struct, context: &CommandContext) -> CrushResult<()> {
    let self_value = Value::Struct(target.clone());
    for (name, (value, _, is_method)) in declaration.inherited.iter() {
        if !is_method || declaration.members.iter().any(|m| &m.name == name) {
            continue;
        }
        if let Value::Command(command) = value {
            if let Some(recompiled) = command.recompile_with_self(&self_value, &context.global_state) {
                target.set(name, Value::Command(recompiled?));
            }
        }
    }
    let self_scope = declaration.scope.create_child(&declaration.scope, ScopeType::Block);
    self_scope.declare("self", self_value)?;
    let mut eval_context = EvalContext::from(context).with_scope(&self_scope);
    for member in &declaration.members {
        if let ValueDefinition::ClosureDefinition { .. } = member.value {
            let method = member.value.eval_and_bind(&mut eval_context)?;
            target.set(&member.name, method);
        }
    }
    Ok(())
}

fn class(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Class = Class::parse(context.remove_arguments(), &context.global_state.printer())?;
    let declaration = read_declaration(&cfg.body, &cfg.mixins, "class")?;

    let mut values = evaluate_members(&declaration, &Value::Empty, &context)?;
    // Then the root mixin's members, unless the class or a mixin declares its own.
    // They're listed last, so the class's type (and `dir`, and the first missing member
    // an error names) leads with what's particular to this class.
    for (name, value) in context.scope.root_object().local_elements() {
        if !values.contains_key(&name) {
            values.insert(name, value);
        }
    }

    let columns = values
        .iter()
        .map(|(name, value)| {
            let is_method = declaration.members.iter().any(|m| {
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
    let fields = declaration.fields.fields.clone();
    let pattern = pattern(columns, fields.clone());

    // The class must have what its mixins require.
    let instance = ValueType::Struct(pattern.instance_type());
    for (requirement, position) in &declaration.requires {
        if !ValueType::Struct(StructType::new(vec![requirement.clone()])).is_compatible_with(&instance) {
            return command_error(format!(
                "`class`: mixin {} of `mixins` requires `{}` of type `{}`, which the class doesn't have.",
                position,
                requirement.name(),
                requirement.cell_type.brief()
            ));
        }
    }

    let class = Struct::new_class_with_defaults(
        values.into_iter().collect::<Vec<_>>(),
        fields,
        declaration.fields.defaults.clone(),
        pattern,
    );
    create_methods(&declaration, &class, &context)?;
    context.output.send(Value::Struct(class))
}

#[signature(
    types.mixin,
    can_block = true,
    dynamic_output = mixin_dynamic_output,
    short = "Create a new mixin: members and instance fields a class can include.",
    long = "The last argument is a closure literal, read exactly as `class` reads its argument: its parameter list declares the instance fields the mixin contributes, and every statement in its body declares one member.",
    long = "",
    long = "Inside a mixin's methods, `$self` is the class that includes the mixin. Called directly on the mixin, a method has the mixin as both `$self` and `$this`, so it is only useful through `bind`, e.g. `$($ordered.max.bind $this) $other` in a class that overrides `max`.",
    long = "",
    long = "`requires` declares what a class including the mixin must have, as a closure literal with an empty body whose parameters name members or instance fields and their types. The members, instance fields and requirements of `mixins` become this mixin's own.",
    long = "",
    long = "A mixin is frozen, and can't be instantiated. A parameter typed with a mixin accepts an instance of any class that includes it.",
    example = "$ordered := $(mixin requires={|$cmp: $command|} {",
    example = "    max {|$o: $self| if ($($this.cmp $o) >= 0) {$this} else {$o}}",
    example = "    between {|$lo $hi| and ($($this.cmp $lo) >= 0) ($($this.cmp $hi) <= 0)}",
    example = "})",
    example = "$version := $(class mixins=$($list.of $ordered) {",
    example = "    |$major: $integer $minor: $integer|",
    example = "    cmp {|$o| ($this.major - $o.major) * 100 + ($this.minor - $o.minor)}",
    example = "})",
    example = "$($version.new 1 2).max $($version.new 1 4)",
)]
struct Mixin {
    // First, so that the one unnamed argument is the body even when `requires` isn't given.
    #[description("a closure literal declaring the instance fields (its parameters, if any) and the members (its body).")]
    body: Command,
    #[description("what a class including this mixin must have: a closure literal with an empty body, whose parameters (without defaults) name the members or instance fields required, and their types.")]
    requires: Option<Command>,
    #[description("the mixins to include in this one, in order.")]
    mixins: Vec<Value>,
}

/// The requirements a `requires=` closure literal declares.
fn read_requires(requires: &Command) -> CrushResult<Vec<ColumnType>> {
    let (Some(parameters), Some(jobs)) = (requires.signature_parameters(), requires.jobs()) else {
        return command_error(
            "`mixin`: `requires` must be a closure literal with a signature, e.g. `requires={|$cmp: $command|}`.",
        );
    };
    if !jobs.is_empty() {
        return command_error("`mixin`: the closure literal given as `requires` must have an empty body.");
    }
    if let Some(p) = parameters.iter().find(|p| p.default.is_some()) {
        return command_error(format!(
            "`mixin`: requirement `{}` can't have a default.",
            p.name
        ));
    }
    let (fields, _) = instance_fields(parameters, "mixin")?;
    Ok(fields)
}

/// The members of a mixin being declared that are methods: those inherited as methods
/// and not overridden, then its own closure literals.
fn method_names(declaration: &Declaration) -> Vec<AnyStr> {
    let own = |name: &AnyStr| declaration.members.iter().any(|m| &m.name == name);
    declaration
        .inherited
        .iter()
        .filter(|(name, (_, _, is_method))| *is_method && !own(name))
        .map(|(name, _)| name.clone())
        .chain(
            declaration
                .members
                .iter()
                .filter(|m| matches!(m.value, ValueDefinition::ClosureDefinition { .. }))
                .map(|m| m.name.clone()),
        )
        .collect()
}

fn mixin(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Mixin = Mixin::parse(context.remove_arguments(), &context.global_state.printer())?;
    let own_requires = match &cfg.requires {
        Some(requires) => read_requires(requires)?,
        None => Vec::new(),
    };
    let declaration = read_declaration(&cfg.body, &cfg.mixins, "mixin")?;
    // A mixin's type is derived from its members, so a method's placeholder is a command
    // too, keeping the type that `$self` has while the methods are being created right.
    let values = evaluate_members(&declaration, &Value::Command(cfg.body.clone()), &context)?;
    let requires = declaration
        .requires
        .iter()
        .map(|(r, _)| r.clone())
        .chain(own_requires)
        .collect();
    let mixin = Struct::new_mixin_with_defaults(
        values.into_iter().collect::<Vec<_>>(),
        declaration.fields.fields.clone(),
        declaration.fields.defaults.clone(),
        requires,
        method_names(&declaration),
    );
    create_methods(&declaration, &mixin, &context)?;
    context.output.send(Value::Struct(mixin))
}

/// The static type of the members and instance fields a closure literal `body` declares,
/// after those of `mixins`, if every one of them is known. A member's type is `command`
/// for a closure literal, a literal value's own type, or `any` for anything else (which
/// isn't evaluated here).
fn declared_type(
    arguments: &[ValidationArgument],
    what: &str,
) -> Option<(OrderedMap<AnyStr, ValueType>, Vec<ColumnType>)> {
    let body = arguments.iter().find_map(|arg| match (&arg.argument_type, &arg.value) {
        (None, ArgumentValue::Value(Value::Command(c))) => Some(c),
        _ => None,
    })?;
    let mut types: OrderedMap<AnyStr, ValueType> = OrderedMap::new();
    let mut fields = Fields::default();
    for arg in arguments.iter().filter(|a| a.argument_type.as_deref() == Some("mixins")) {
        let ArgumentValue::Value(Value::List(mixins)) = &arg.value else {
            return None;
        };
        for mixin in mixins.iter() {
            let Value::Struct(mixin) = mixin else {
                return None;
            };
            let StructKind::Mixin { instance_fields, .. } = mixin.kind() else {
                return None;
            };
            for column in mixin.struct_type().fields.iter() {
                if !types.contains_key(column.name_any()) {
                    types.insert(column.name_any().clone(), column.cell_type.clone());
                }
            }
            fields.add_all(instance_fields, &[], what).ok()?;
        }
    }
    let parameters = match body.signature_parameters() {
        None if what == "mixin" => &[][..],
        parameters => parameters?,
    };
    let jobs = body.jobs()?;
    let (own_fields, _) = instance_fields(parameters, what).ok()?;
    let members = read_members(jobs, &own_fields, what).ok()?;
    fields.add_all(own_fields, &[], what).ok()?;
    for member in members {
        let value_type = match member.value {
            ValueDefinition::ClosureDefinition { .. } => ValueType::Command,
            ValueDefinition::Value(v, _) | ValueDefinition::Bound { value: v, .. } => v.value_type(),
            _ => ValueType::Any,
        };
        types.insert(member.name, value_type);
    }
    Some((types, fields.fields))
}

fn struct_type_output(types: OrderedMap<AnyStr, ValueType>, fields: Vec<ColumnType>) -> OutputType {
    let columns = types
        .into_iter()
        .map(|(name, value_type)| member_column(name, value_type))
        .collect();
    Known(ValueType::Struct(pattern(columns, fields)))
}

/// `class`'s output: the pattern of the class its closure literal (and mixins) declare,
/// when they are known statically.
fn class_dynamic_output(
    _receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let Some((mut types, fields)) = declared_type(arguments, "class") else {
        return Ok(OutputType::Unknown);
    };
    for name in ROOT_MEMBERS {
        if !types.contains_key(name) {
            types.insert(AnyStr::Borrowed(name), ValueType::Command);
        }
    }
    Ok(struct_type_output(types, fields))
}

/// `mixin`'s output: the type of the mixin its closure literal (and mixins) declare, when
/// they are known statically.
fn mixin_dynamic_output(
    _receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    Ok(match declared_type(arguments, "mixin") {
        Some((types, fields)) => struct_type_output(types, fields),
        None => OutputType::Unknown,
    })
}

/// The root mixin's `new` (`this` is the class): binds its arguments to the class's
/// instance fields exactly as a closure call binds them, creates the instance, then calls
/// the class's `__init__`, if any, with no arguments and the instance as `this`.
fn new(mut context: CommandContext) -> CrushResult<()> {
    let class = context.this.clone().r#struct()?;
    let StructKind::Class { instance_fields, .. } = class.kind() else {
        return command_error("`new`: only a class can be instantiated.");
    };
    let defaults: HashMap<AnyStr, Value> = class.field_defaults().into_iter().collect();
    let parameters = instance_fields
        .iter()
        .map(|field| Parameter {
            name: field.name_any().clone(),
            value_type: field.cell_type.clone(),
            default: defaults.get(field.name_any()).cloned(),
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
    // The class's own `__init__` member, never an instance field that happens to share
    // its name.
    let init = class.get("__init__");
    let instance = Struct::new_instance(fields, class)?;
    let output = context.output;

    // A failing `__init__` fails `new`: a half-initialized instance is worse than none.
    if let Some(Value::Command(init)) = init {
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
    let Some(class) = target.class() else {
        return command_error(format!(
            "Can't set `{}`: only a declared field of an instance of a class can be assigned.",
            name
        ));
    };
    let Some(cell_type) = target.declared_field_types().and_then(|d| d.get(name).cloned()) else {
        // Only on this error path are all the class's fields listed.
        let fields = match class.kind() {
            StructKind::Class { instance_fields, .. } => instance_fields,
            _ => Vec::new(),
        };
        return command_error(format!(
            "Can't set `{}`: it isn't a field of this instance's class, whose fields are {}.",
            name,
            fields
                .iter()
                .map(|f| format!("`{}`", f.name()))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    };
    if let Some(reason) = cell_type.mismatch(&value) {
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

pub(super) fn mixin_command() -> Command {
    Mixin::create_command()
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
