//! Classes and mixins: `class`, which declares a frozen class from a closure literal,
//! `mixin`, which declares a frozen mixin the same way, and the root mixin (`new`,
//! `__setattr__`, `__getitem__`, `__setitem__`) every class includes first.

use crate::lang::any_sequence::AnySequence;
use crate::lang::any_str::AnyStr;
use crate::lang::argument::{ArgumentType, ArgumentValue, ValidationArgument};
use crate::lang::command::OutputType::Known;
use crate::lang::command::{
    Command, CrushCommand, OutputType, Parameter, ParameterDefinition, PipeInputType,
    bind_parameter_values,
};
use crate::lang::data::r#struct::Struct;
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
    long = "A class is named by the first variable it is declared to (`$point := $(class ...)` names it `point`); later aliases and assignments don't rename it. An instance displays as the call that creates it, `$point.new x=1.0 y=2.0`, and an instance of a class that was never declared to a variable as `<anonymous class>.new x=1.0`.",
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

/// A class's pattern, the type of its instances: one field per member, in order, then
/// its instance fields.
fn pattern(mut members: Vec<ColumnType>, instance_fields: Vec<ColumnType>) -> Arc<StructType> {
    members.extend(instance_fields);
    Arc::new(StructType::new(members))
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
        let mixin = match mixin {
            Value::Struct(s) => match s.as_mixin() {
                Some(mixin) => mixin,
                None => {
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
        for (name, value) in mixin.members().iter() {
            if let Some((_, other, _)) = res.members.get(name) {
                if !own_members.iter().any(|m| &m.name == name) {
                    return command_error(format!(
                        "`{}`: member `{}` is defined by both mixin {} and mixin {} of `mixins`; define it in the {} itself to choose.",
                        what, name, other, position, what
                    ));
                }
                continue;
            }
            let is_method = mixin.methods().contains(name);
            res.members.insert(name.clone(), (value.clone(), position, is_method));
        }
        res.fields.add_all(mixin.instance_fields().to_vec(), mixin.defaults(), what)?;
        res.requires.extend(mixin.requires().iter().map(|r| (r.clone(), position)));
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

/// Pass 2: the methods of the class or mixin being declared, and the scopes in which
/// they see `$self`, bound to `placeholder` for now: every inherited method is
/// recompiled, and every own closure literal created. An inherited member that isn't a
/// method is left as it is, even if it holds a command (a method of some other class,
/// say, whose `$self` is that class). For a mixin (`for_mixin`), every method is marked
/// as a mixin's method, which `bind` compiles again for its host.
///
/// Classes and mixins are immutable, so the real one can only be created once its
/// methods exist, and the methods need `$self` while they are created: a parameter typed
/// `|$o: $self|` is evaluated then. So they are created with `$self` bound to a
/// placeholder -- the class or mixin with every member but its methods, and the same
/// pattern type, which is all creating them can look at -- and the caller rebinds
/// `$self` in the returned scopes to the real one (`bind_self`) before anything else can
/// see them.
fn create_methods(
    declaration: &Declaration,
    placeholder: &Struct,
    for_mixin: bool,
    context: &CommandContext,
) -> CrushResult<(Vec<(AnyStr, Value)>, Vec<Scope>)> {
    let self_value = Value::Struct(placeholder.clone());
    let mark = |command: Command| -> Value {
        Value::Command(match for_mixin {
            true => command.as_mixin_method().unwrap_or(command),
            false => command,
        })
    };
    let mut methods = Vec::new();
    let mut self_scopes = Vec::new();
    for (name, (value, _, is_method)) in declaration.inherited.iter() {
        if !is_method || declaration.members.iter().any(|m| &m.name == name) {
            continue;
        }
        if let Value::Command(command) = value {
            if let Some(recompiled) = command.recompile_with_self(&self_value, &context.global_state) {
                let recompiled = recompiled?;
                // The child scope `$self` was declared in.
                self_scopes.extend(recompiled.definition_scope());
                methods.push((name.clone(), mark(recompiled)));
            }
        }
    }
    for member in &declaration.members {
        check_defaults_dont_use_self(&member.name, &member.value, if for_mixin { "mixin" } else { "class" })?;
    }
    let self_scope = declaration.scope.create_child(&declaration.scope, ScopeType::Block);
    self_scope.declare("self", self_value)?;
    self_scopes.push(self_scope.clone());
    let mut eval_context = EvalContext::from(context).with_scope(&self_scope);
    for member in &declaration.members {
        if let ValueDefinition::ClosureDefinition { .. } = member.value {
            let method = match member.value.eval_and_bind(&mut eval_context)? {
                Value::Command(command) => mark(command),
                other => other,
            };
            methods.push((member.name.clone(), method));
        }
    }
    Ok((methods, self_scopes))
}

/// A method's parameter defaults can't use `$self`: they are evaluated while the
/// methods are created, before the class or mixin exists, so `$self` would be the
/// placeholder standing in for it, whose methods are all stand-ins. Parameter types can,
/// since they only need its pattern, which the placeholder has. Checked on the code,
/// before anything is evaluated. A method inherited from a class or mixin was checked
/// when that one was created.
fn check_defaults_dont_use_self(name: &AnyStr, value: &ValueDefinition, what: &str) -> CrushResult<()> {
    if let ValueDefinition::ClosureDefinition { signature: Some(parameters), .. } = value {
        if let Some(parameter) = parameters.iter().find_map(|p| match p {
            ParameterDefinition::Normal(parameter, _, Some(default), _) if default.refers_to("self") => {
                Some(parameter)
            }
            _ => None,
        }) {
            return command_error(format!(
                "`{}`: `$self` can't be used in a parameter default (`${}` of method `{}`): defaults are evaluated before the {} exists.",
                what, parameter.string, name, what
            ));
        }
    }
    Ok(())
}

/// Binds `$self` to `target` in every scope `create_methods` bound it to a placeholder in.
fn bind_self(scopes: Vec<Scope>, target: &Struct) -> CrushResult<()> {
    for scope in scopes {
        scope.redeclare("self", Value::Struct(target.clone()))?;
    }
    Ok(())
}

fn class(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Class = Class::parse(context.remove_arguments(), &context.global_state.printer())?;
    let declaration = read_declaration(&cfg.body, &cfg.mixins, "class")?;

    // A method's placeholder is a command, the type the class's pattern gives it: a
    // class's members must be of their types in its pattern, the placeholder's too.
    let mut values = evaluate_members(&declaration, &Value::Command(cfg.body.clone()), &context)?;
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
    let instance = ValueType::Struct(pattern.clone());
    for (requirement, position) in &declaration.requires {
        if !ValueType::struct_of(std::slice::from_ref(requirement)).is_compatible_with(&instance) {
            return command_error(format!(
                "`class`: mixin {} of `mixins` requires `{}` of type `{}`, which the class doesn't have.",
                position,
                requirement.name(),
                requirement.cell_type.brief()
            ));
        }
    }

    let defaults = declaration.fields.defaults.clone();
    let placeholder = Struct::new_class_with_defaults(
        values.iter().map(|(n, v)| (n.clone(), v.clone())).collect::<Vec<_>>(),
        fields.clone(),
        defaults.clone(),
        pattern.clone(),
    )?;
    let (methods, self_scopes) = create_methods(&declaration, &placeholder, false, &context)?;
    for (name, method) in methods {
        values.insert(name, method);
    }
    let class = Struct::new_class_with_defaults(values.into_iter().collect::<Vec<_>>(), fields, defaults, pattern)?;
    bind_self(self_scopes, &class)?;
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
    long = "A mixin is frozen, and can't be instantiated. A parameter typed with a mixin accepts an instance of any class that includes it. Like a class, it is named by the first variable it is declared to.",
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
    let mut values = evaluate_members(&declaration, &Value::Command(cfg.body.clone()), &context)?;
    let requires = declaration
        .requires
        .iter()
        .map(|(r, _)| r.clone())
        .chain(own_requires)
        .collect();
    let requires: Vec<ColumnType> = requires;
    let placeholder = Struct::new_mixin_with_defaults(
        values.iter().map(|(n, v)| (n.clone(), v.clone())).collect::<Vec<_>>(),
        declaration.fields.fields.clone(),
        declaration.fields.defaults.clone(),
        requires.clone(),
        method_names(&declaration),
    )?;
    let (methods, self_scopes) = create_methods(&declaration, &placeholder, true, &context)?;
    for (name, method) in methods {
        values.insert(name, method);
    }
    let mixin = Struct::new_mixin_with_defaults(
        values.into_iter().collect::<Vec<_>>(),
        declaration.fields.fields.clone(),
        declaration.fields.defaults.clone(),
        requires,
        method_names(&declaration),
    )?;
    bind_self(self_scopes, &mixin)?;
    context.output.send(Value::Struct(mixin))
}

/// The static type of the members a closure literal `body` declares, after those of
/// `mixins`, if every one of them is known (and its instance fields are consistent). A
/// class's or mixin's own type is its members only: the fields are its instances'. A member's type is `command`
/// for a closure literal, a literal value's own type, or `any` for anything else (which
/// isn't evaluated here).
fn declared_type(
    arguments: &[ValidationArgument],
    what: &str,
) -> Option<OrderedMap<AnyStr, ValueType>> {
    declared_members_and_fields(arguments, what).map(|(types, _)| types)
}

/// `declared_type`, and the instance fields, from `mixins` and the body.
fn declared_members_and_fields(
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
            let mixin = mixin.as_mixin()?;
            for (name, value) in mixin.members().iter() {
                if !types.contains_key(name) {
                    types.insert(name.clone(), value.value_type());
                }
            }
            fields.add_all(mixin.instance_fields().to_vec(), &[], what).ok()?;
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

fn struct_type_output(types: OrderedMap<AnyStr, ValueType>) -> OutputType {
    let columns = types
        .into_iter()
        .map(|(name, value_type)| member_column(name, value_type))
        .collect();
    Known(ValueType::Struct(Arc::new(StructType::new(columns))))
}

/// `class`'s output: the type of the class its closure literal (and mixins) declare --
/// its members -- when they are known statically.
fn class_dynamic_output(
    _receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let Some(mut types) = declared_type(arguments, "class") else {
        return Ok(OutputType::Unknown);
    };
    for name in ROOT_MEMBERS {
        if !types.contains_key(name) {
            types.insert(AnyStr::Borrowed(name), ValueType::Command);
        }
    }
    Ok(struct_type_output(types))
}

/// The type of the instances of the class a `class` invocation with these arguments
/// creates, its pattern -- its members, the root mixin's included, then its instance
/// fields -- when it is known statically, for the validator (see
/// `validate::set_class_instance_type_resolver`). Not known if the class or one of its
/// mixins defines its own `new`, which may return anything.
pub fn class_instance_type(arguments: &[ValidationArgument]) -> Option<ValueType> {
    let (mut types, fields) = declared_members_and_fields(arguments, "class")?;
    if types.contains_key("new") {
        return None;
    }
    for name in ROOT_MEMBERS {
        if !types.contains_key(name) {
            types.insert(AnyStr::Borrowed(name), ValueType::Command);
        }
    }
    let members = types
        .into_iter()
        .map(|(name, value_type)| member_column(name, value_type))
        .collect();
    Some(ValueType::Struct(pattern(members, fields)))
}

/// `mixin`'s output: the type of the mixin its closure literal (and mixins) declare, when
/// they are known statically.
fn mixin_dynamic_output(
    _receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    Ok(match declared_type(arguments, "mixin") {
        Some(types) => struct_type_output(types),
        None => OutputType::Unknown,
    })
}

/// The root mixin's `new` (`this` is the class): binds its arguments to the class's
/// instance fields exactly as a closure call binds them, creates the instance, then calls
/// the class's `__init__`, if any, with no arguments and the instance as `this`.
fn new(mut context: CommandContext) -> CrushResult<()> {
    let class = context.this.clone().r#struct()?;
    let Some(class_data) = class.as_class().cloned() else {
        return command_error("`new`: only a class can be instantiated.");
    };
    let defaults: HashMap<&AnyStr, &Value> = class_data.defaults().iter().map(|(n, v)| (n, v)).collect();
    let parameters = class_data
        .instance_fields()
        .iter()
        .map(|field| Parameter {
            name: field.name_any().clone(),
            value_type: field.cell_type.clone(),
            default: defaults.get(field.name_any()).map(|v| (*v).clone()),
            allowed: None,
            description: None,
            complete: None,
            named: false,
            unnamed: false,
            dirs_only: false,
            file_completion: false,
            executable: false,
            annotated: false,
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

/// `new`'s output: an instance of the receiver, i.e. its pattern type, when the receiver
/// itself is known. A class's own type lists only its members, not the fields its
/// instances have, so a receiver known only by type gives no output type.
fn new_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    _arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    Ok(match receiver {
        Some(ArgumentValue::Value(Value::Struct(s))) => Known(ValueType::Struct(s.pattern_type())),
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
    let Some(cell_type) = target.declared_field_type(name) else {
        // Only on this error path are all the class's fields listed.
        let fields = class
            .as_class()
            .map(|c| c.instance_fields().to_vec())
            .unwrap_or_default();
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
    // The rule `new` applies too (see `Struct::new_instance`): a list or dict must
    // declare compatible element types, not merely hold compatible elements right now.
    if let Some(reason) = cell_type.store_mismatch(&value) {
        return command_error(format!("Can't set field `{}`: {}.", name, reason));
    }
    target.set(name, value)?;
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
    )
    .expect("the root mixin is a valid mixin");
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

    #[test]
    fn new_outputs_nothing_for_a_receiver_known_only_by_type() {
        // A class's type lists its members only, not its instances' fields.
        let class = Arc::new(StructType::new(vec![member_column("len".into(), ValueType::Command)]));
        assert!(matches!(
            new_dynamic_output(
                Some(ArgumentValue::Type(ValueType::Struct(class))),
                PipeInputType::None,
                &[],
            )
            .unwrap(),
            OutputType::Unknown
        ));
        assert!(matches!(
            new_dynamic_output(Some(ArgumentValue::Unknown), PipeInputType::None, &[]).unwrap(),
            OutputType::Unknown
        ));
    }

    /// The members of the class body `code` (`class {|| ...}`), as `class` reads them.
    fn members(code: &str) -> Vec<(AnyStr, ValueDefinition)> {
        let source = Source::new(SourceType::Input, Arc::from(code));
        let jobs = crate::lang::parser::Parser::new()
            .parse(&source, &Scope::create_root(), crate::lang::ast::lexer::LanguageMode::Command)
            .unwrap();
        let ValueDefinition::ClosureDefinition { jobs: body, .. } = &jobs[0].commands()[0].arguments()[0].value
        else {
            panic!("not a closure literal")
        };
        body.iter()
            .map(|job| {
                let member = &job.commands()[0];
                (AnyStr::from(member.command().to_string()), member.arguments()[0].value.clone())
            })
            .collect()
    }

    #[test]
    fn self_in_a_parameter_default_is_rejected() {
        for code in [
            "class {|| m {|$f = $self| $f}}",
            "class {|| m {|$f = $self.same| $f}}",
            "class {|| m {|$f = $(typeof $self)| $f}}",
            "class {|| m {|$f = {$self}| $f}}",
        ] {
            let (name, value) = members(code).remove(0);
            let err = check_defaults_dont_use_self(&name, &value, "class").expect_err(code);
            assert!(err.message().contains("`$self` can't be used in a parameter default"), "{}", code);
            assert!(err.message().contains("`$f` of method `m`"), "{}", err.message());
        }
    }

    #[test]
    fn self_elsewhere_in_a_method_is_allowed() {
        for code in [
            "class {|| m {|$o: $self| $o}}",
            "class {|| m {|$o: $self $f = 1| $self}}",
            "class {|| m {|$f = $selfish| $f}}",
        ] {
            let (name, value) = members(code).remove(0);
            assert!(check_defaults_dont_use_self(&name, &value, "class").is_ok(), "{}", code);
        }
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
