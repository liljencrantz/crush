use crate::lang::any_str::AnyStr;
use crate::lang::command::OutputType::{Known, Unknown};
use crate::lang::data::table::{ColumnType, Row};
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::ordered_string_map::OrderedStringMap;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueType};
use signature::signature;

#[signature(
    var.r#let,
    can_block = false,
    output = Known(ValueType::Empty),
    short = "Declare new variables in the current scope.",
    long = "No variable can exist in the local scope, or an error will result.",
    long = "",
    long = "The let builtin is not normally called directly, but via the syntactic sugar of the := operator.",
    example = "# These two lines are equivalent",
    example = "$x := 2",
    example = "$var.let x=2",
)]
struct Let {
    #[description(
        "the variables to declare. The value you supply will be the initial value of the variable."
    )]
    #[named()]
    variables: OrderedStringMap<Value>,
}

/// Declares the variable `name`, and names an unnamed class or mixin it holds after it:
/// a class or mixin is named by the first variable it is declared to, and only by a
/// declaration (`:=`), never by a later assignment (`=`) or alias.
fn declare_naming(scope: &Scope, name: String, value: Value) -> CrushResult<()> {
    let class = match &value {
        Value::Struct(s) => Some(s.clone()),
        _ => None,
    };
    scope.declare(name.clone(), value)?;
    if let Some(class) = class {
        class.propose_name(name);
    }
    Ok(())
}

pub fn r#let(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Let::parse(context.remove_arguments(), context.global_state.printer())?;
    for (name, value) in cfg.variables {
        declare_naming(&context.scope, name, value)?;
    }
    context.output.send(Value::Empty)
}

#[signature(
    var.set,
    can_block = false,
    output = Known(ValueType::Empty),
    short = "Reassign existing variables.",
    long = "A variable by the specified name must already exist in some visible scope before calling 
    the `set` builtin, or an error will result.",
    long = "",
    long = "The set builtin is not normally called directly, but via the syntactic sugar of the = 
    operator.",
    example = "$x := 1",
    example = "# These two lines are equivalent",
    example = "$x = 2",
    example = "$var.set x=2",
)]
struct Set {
    #[description(
        "the variables to reassign. The value you supply will be the new value of the variable."
    )]
    #[named()]
    variables: OrderedStringMap<Value>,
}

pub fn set(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Set::parse(context.remove_arguments(), context.global_state.printer())?;
    for arg in cfg.variables {
        context.scope.set(arg.0, arg.1)?;
    }
    context.output.send(Value::Empty)
}

/// Splits `value` into exactly `expected` values, in order: a list's elements, or a
/// struct's/dict's values in insertion order (both are backed by an order-preserving
/// map, so "insertion order" is well defined). Used by `let_destructure`/`set_destructure`.
fn destructure(value: Value, expected: usize) -> CrushResult<Vec<Value>> {
    let values = match value {
        Value::List(l) => {
            let mut values = Vec::new();
            l.dump_value(&mut values)?;
            values
        }
        Value::Struct(s) => s
            .local_elements()
            .into_iter()
            .map(|(_, v)| v)
            .collect::<Vec<_>>(),
        Value::Dict(d) => d
            .elements()
            .into_iter()
            .map(|(_, v)| v)
            .collect::<Vec<_>>(),
        v => {
            return command_error(format!(
                "Can't destructure a value of type `{}`. Expected `list`, `struct`, or `dict`.",
                v.value_type().brief()
            ));
        }
    };
    if values.len() != expected {
        return command_error(format!(
            "Wrong number of elements to destructure: expected {}, got {}.",
            expected,
            values.len()
        ));
    }
    Ok(values)
}

#[signature(
    var.let_destructure,
    can_block = false,
    output = Known(ValueType::Empty),
    short = "Declare new variables in the current scope by destructuring a list, struct, or dict.",
    long = "Not normally called directly, but via the syntactic sugar of the := operator applied",
    long = "to a bracketed list of names, e.g. `[$a, $b] := $pair`. `value`'s elements -- a",
    long = "list's elements, or a struct's/dict's values in insertion order -- are declared",
    long = "positionally into `names`, in order. The number of elements must exactly match the",
    long = "number of names, or an error results.",
    example = "# These two lines are equivalent",
    example = "[$a $b] := $($list.of 1 2)",
    example = "$var.let_destructure a b value=$($list.of 1 2)",
)]
struct LetDestructure {
    #[description("the names of the variables to declare, in order.")]
    #[unnamed()]
    names: Vec<String>,
    #[description("the list, struct, or dict to destructure.")]
    value: Value,
}

pub fn let_destructure(mut context: CommandContext) -> CrushResult<()> {
    let cfg = LetDestructure::parse(context.remove_arguments(), context.global_state.printer())?;
    let values = destructure(cfg.value, cfg.names.len())?;
    for (name, value) in cfg.names.into_iter().zip(values) {
        declare_naming(&context.scope, name, value)?;
    }
    context.output.send(Value::Empty)
}

#[signature(
    var.set_destructure,
    can_block = false,
    output = Known(ValueType::Empty),
    short = "Reassign existing variables by destructuring a list, struct, or dict.",
    long = "Not normally called directly, but via the syntactic sugar of the = operator applied",
    long = "to a bracketed list of names, e.g. `[$a, $b] = $pair`. Every name must already exist",
    long = "in some visible scope, exactly like `set`. `value`'s elements -- a list's elements,",
    long = "or a struct's/dict's values in insertion order -- are assigned positionally into",
    long = "`names`, in order. The number of elements must exactly match the number of names,",
    long = "or an error results.",
    example = "[$a $b] := $($list.of 0 0)",
    example = "# These two lines are equivalent",
    example = "[$a $b] = $($list.of 1 2)",
    example = "$var.set_destructure a b value=$($list.of 1 2)",
)]
struct SetDestructure {
    #[description("the names of the variables to reassign, in order.")]
    #[unnamed()]
    names: Vec<String>,
    #[description("the list, struct, or dict to destructure.")]
    value: Value,
}

pub fn set_destructure(mut context: CommandContext) -> CrushResult<()> {
    let cfg = SetDestructure::parse(context.remove_arguments(), context.global_state.printer())?;
    let values = destructure(cfg.value, cfg.names.len())?;
    for (name, value) in cfg.names.into_iter().zip(values) {
        context.scope.set(name, value)?;
    }
    context.output.send(Value::Empty)
}

#[signature(
    var.get,
    can_block = false,
    output = Unknown,
    short = "Returns the current value of a variable.",
    long = "A variable by the specified name must already exist in some visible scope before calling
     the `get` builtin, or an error will result.",
    long = "",
    long = "The get builtin is not normally called directly, simply prefix the `$` sigil with the 
    name of the variable you want to get.",
    example = "$x := 2",
    example = "# These two lines are equivalent",
    example = "$x",
    example = "$var.get x",
    long = "",
    long = "`$self` is not a real scoped variable, so it can't be read this way: `$var.get self`
    is an error.",
)]
struct Get {
    #[description("the name of the variable to return the value of.")]
    name: String,
}

pub fn get(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Get::parse(context.remove_arguments(), context.global_state.printer())?;
    if cfg.name == "self" {
        // `$self` is resolved where it's written, not looked up by name at run time:
        // while a class is being created it isn't the finished class yet, so a lookup
        // by name could see the wrong value.
        return command_error(
            "`$self` is not a real scoped variable and can't be read with `$var.get`.",
        );
    }
    match context.scope.get(&cfg.name)? {
        None => command_error(format!("Unknown variable `{}`.", &cfg.name)),
        Some(value) => context.output.send(value),
    }
}

#[signature(
    var.unset,
    can_block = false,
    output = Known(ValueType::Empty),
    short = "Removes variables from the namespace.",
    example = "# Remove the variable x",
    example = "$var.unset x",
)]
struct Unset {
    #[description("the name of the variables to unset.")]
    #[unnamed()]
    name: Vec<String>,
}

pub fn unset(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Unset::parse(context.remove_arguments(), context.global_state.printer())?;
    for s in cfg.name {
        if s.len() == 0 {
            return command_error(format!("Illegal variable name {}.", &s));
        } else {
            context.scope.remove_str(&s)?;
        }
    }
    context.output.send(Value::Empty)
}

#[signature(
    var.r#use,
    can_block = false,
    output = Known(ValueType::Empty),
    short = "Make specified scopes searched by default during scope resolution.",
    example = "# Import the math scope",
    example = "$var.use $math",
    example = "sqrt 2",
)]
struct Use {
    #[description("the scopes to use.")]
    #[unnamed()]
    name: Vec<Scope>,
}

pub fn r#use(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Use::parse(context.remove_arguments(), context.global_state.printer())?;
    for e in cfg.name {
        context.scope.r#use(&e);
    }
    context.output.send(Value::Empty)
}

#[signature(
    var.unuse,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "Make specified scopes not searched by default during scope resolution.",
    long = "The unuse builtin will recursively go through all parent scopes and remove all uses of 
    the provided scopes through the entire chain.",
    example = "$var.use $math",
    example = "sqrt 2",
    example = "# Stop using the math scope",
    example = "$var.unuse $math",
    example = "# This command will now fail, because math.sqrt is no longer in scope",
    example = "sqrt 2",
)]
struct Unuse {
    #[description("the scopes to unuse.")]
    #[unnamed()]
    name: Vec<Scope>,
}

pub fn unuse(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Unuse::parse(context.remove_arguments(), context.global_state.printer())?;
    for e in cfg.name {
        context.scope.unuse(&e);
    }
    context.output.send(Value::Empty)
}

static LIST_OUTPUT_TYPE: [ColumnType; 2] = [
    ColumnType::new("name", ValueType::String, "the variable's name."),
    ColumnType::new("type", ValueType::String, "the variable's type."),
];

#[signature(
    var.list,
    can_block = false,
    output = Known(ValueType::table_input_stream(&LIST_OUTPUT_TYPE)),
    short = "Returns a table containing all variable names currently in scope and their types.",
    long = "A variable is in scope if it exists in the current scope, any of its parents, or any of
     the scopes used in any of those scopes.",
)]
struct List {}

pub fn list(context: CommandContext) -> CrushResult<()> {
    let output = context.initialize_output(&LIST_OUTPUT_TYPE)?;
    let values = context.scope.dump()?;
    let mut keys = values.keys().collect::<Vec<&AnyStr>>();
    keys.sort();

    for k in keys {
        output.send(Row::new(vec![
            Value::from(k),
            Value::from(values[k].to_string()),
        ]))?;
    }
    Ok(())
}

#[signature(
    var.local,
    can_block = false,
    output = Known(ValueType::Scope),
    short = "Returns the current scope.",
)]
struct Local {}

pub fn local(context: CommandContext) -> CrushResult<()> {
    context.output.send(Value::Scope(context.scope))
}

static VAR_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "let" => Entry::Value(|| Ok(Value::Command(Let::create_command()))),
    "set" => Entry::Value(|| Ok(Value::Command(Set::create_command()))),
    "let_destructure" => Entry::Value(|| Ok(Value::Command(LetDestructure::create_command()))),
    "set_destructure" => Entry::Value(|| Ok(Value::Command(SetDestructure::create_command()))),
    "get" => Entry::Value(|| Ok(Value::Command(Get::create_command()))),
    "unset" => Entry::Value(|| Ok(Value::Command(Unset::create_command()))),
    "use" => Entry::Value(|| Ok(Value::Command(Use::create_command()))),
    "unuse" => Entry::Value(|| Ok(Value::Command(Unuse::create_command()))),
    "list" => Entry::Value(|| Ok(Value::Command(List::create_command()))),
    "local" => Entry::Value(|| Ok(Value::Command(Local::create_command()))),
};

pub fn declare(root: &Scope) -> CrushResult<()> {
    root.create_lazy_namespace(
        "var",
        "Commands related to variables.",
        Some(
            "Commands for working with variables and scopes directly, as values rather than \
             through `$name`/`:=`/`=` syntax: declaring, setting, unsetting, reading, and \
             destructuring, plus `$var.use`/`$var.unuse` for importing a scope's contents into \
             the current one and `$var.list`/`$var.local` for introspecting what's currently in \
             scope. Unlike most other builtin namespaces, `var` is not imported into the global \
             scope -- its commands always need the `$var.` prefix, e.g. `$var.let`, never bare \
             `let`."
                .into(),
        ),
        &VAR_COMMANDS,
    )?;
    Ok(())
}
