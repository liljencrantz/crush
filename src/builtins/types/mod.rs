use crate::lang::any_sequence::AnySequence;
use crate::lang::any_str::AnyStr;
use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::OutputType::Known;
use crate::lang::command::{Command, CrushCommand, OutputType, PipeInputType};
use crate::lang::data::list::List;
use crate::lang::data::table::{ColumnType, Row};
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::ordered_string_map::OrderedStringMap;
use crate::lang::pipe::black_hole;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::state::this::This;
use crate::lang::value::ValueType;
use crate::lang::value::value_type::ValueTypeExt;
use ordered_map::OrderedMap;
use crate::lang::{data::r#struct::Struct, value::Value};
use signature::signature;

pub mod binary;
pub mod dict;
pub mod duration;
pub mod file;
pub mod float;
pub mod glob;
pub mod integer;
pub mod list;
pub mod one_of;
pub mod re;
pub mod scope;
pub mod string;
pub mod r#struct;
pub mod table;
pub mod table_input_stream;
pub mod table_output_stream;
mod text_pattern_filter;
pub mod time;
pub mod r#type;
mod validation_argument;

/// Builds the standard "wrong argument type" error every arithmetic `__add__`/
/// `__sub__`/`__mul__`/... operator falls back to for an argument it doesn't know how
/// to combine with its own receiver -- shared by `integer.rs`, `duration.rs`, and
/// `time.rs`'s own arithmetic operators, which otherwise copy-pasted this same
/// message/format call at every one of their own match arms' fallback case.
pub(super) fn incompatible_arithmetic_type<T>(other: &Value) -> CrushResult<T> {
    command_error(format!(
        "Incompatible argument type `{}` for arithmetic operation.",
        other.value_type()
    ))
}

/// Computes `materialize`'s real output type by delegating straight to
/// `ValueType::materialize` -- the exact same conversion the real command applies to the
/// actual value, just performed on its type alone.
fn materialize_dynamic_output(
    _receiver: Option<crate::lang::argument::ArgumentValue>,
    input: PipeInputType,
    _arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    match input {
        PipeInputType::Known(t) => Ok(OutputType::Known(t.materialize()?)),
        PipeInputType::None | PipeInputType::Unknown => Ok(OutputType::Unknown),
    }
}

/// The `dynamic_output` of `table.__getitem__` and `table_input_stream.__getitem__`: a
/// struct with the receiver's columns as its fields (see `Row::into_struct`), or
/// `Unknown` when the receiver's type isn't known.
pub(super) fn row_struct_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    _arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let receiver_type = match receiver {
        Some(ArgumentValue::Type(t)) => t,
        Some(ArgumentValue::Value(v)) => v.value_type(),
        Some(ArgumentValue::Unknown) | None => return Ok(OutputType::Unknown),
    };
    match receiver_type {
        ValueType::Table(columns) | ValueType::TableInputStream(columns) => {
            Ok(Known(ValueType::struct_of(&columns)))
        }
        _ => Ok(OutputType::Unknown),
    }
}

#[signature(
    types.materialize,
    can_block = true,
    needs_scope = false,
    short = "Recursively convert all streams in io to materialized form.",
    example = "# Put a table of files in the current directory into the variable $f",
    example = "$f := $(files | materialize)",
    example = "# Because we materialized the table stream into a table, counting the elements is not a destructive operation.",
    example = "$f | count",
    dynamic_output = materialize_dynamic_output,
)]
struct Materialize {}

fn materialize(context: CommandContext) -> CrushResult<()> {
    context.output.send(context.input.recv()?.materialize()?)
}

#[signature(
    types.definition,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::String),
    short = "Returns the definition of the specified closure as a text string.",
    long = "Returns nothing if the command is not a closure.",
    long = "",
    long = "Note that the outputted of the `definition` builtin may reformatted, including switching code between expression mode and command mode.",
    example = "# returns { $files --recursive '/'}",
    example = "$all_the_files := {files --recursive /}",
    example = "definition $all_the_files",
)]
struct Definition {
    #[description("the closure to show the definition of.")]
    command: Command,
}

fn definition(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Definition::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.output.send(
        cfg.command
            .definition()
            .map(|s| Value::from(s))
            .unwrap_or(Value::Empty),
    )
}

fn new(mut context: CommandContext) -> CrushResult<()> {
    let class = context.this.clone().r#struct()?;
    let res = Struct::new_instance(Vec::new(), class)?;
    let o = context.output;

    // Call constructor if one exists. Propagate a failure rather than warning and
    // returning the struct anyway -- a half-initialized instance (with whatever fields
    // __init__ managed to set before failing) is worse than no instance at all, and
    // every other command's failure already halts the calling script, so `new` should
    // behave the same way instead of being the one place a failure is fully absorbed.
    if let Some(Value::Command(c)) = res.get("__init__") {
        context.output = black_hole();
        context.this = Some(Value::Struct(res.clone()));
        c.eval(context)?;
    }
    o.send(Value::Struct(res))
}

#[signature(
    types.class,
    can_block = false,
    output = Known(ValueType::empty_struct()),
    short = "Create an empty new class.",
    example = "# Create a class that represents a point in 2D space",
    example = "$Point := $(class)",
    example = "$Point.__short_help__ = \"A point in 2D space\"",
    example = "$Point.__signature__ = \"class Point\"",
    example = "$Point.__long_help__ = \"Uses floating point numbers to represent the x and y coordinates\"",
    example = "$Point.__example__ = \"$p := ($Point.new(1.0, 2.0))\"",
    example = "# Constructor takes two arguments, x and y",
    example = "$Point.__init__ = {",
    example = "  |$x:$float $y:$float|",
    example = "  $this.x = $x",
    example = "  $this.y = $y",
    example = "}",
    example = "",
    example = "$Point.len = {",
    example = "  |",
    example = "  short_help = \"Returns the distance from the origin\"",
    example = "  |",
    example = "  ($math.sqrt($this.x*$this.x + $this.y*$this.y))",
    example = "}",
    example = "# Overload the `+` operator to add two points. (Only available in expression mode)",
    example = "$Point.__add__ = {",
    example = "  |",
    example = "  short_help = \"Add two points together\"",
    example = "  $other : $struct \"the other point.\"",
    example = "  |",
    example = "  ($Point.new(x=($this.x+$other.x), y=($this.y+$other.y)))",
    example = "}",
    example = "$p := $($Point.new x=1.0 y=2.0)",
    example = "$p.len",
    example = "$p2 := ($Point.new(x=-1.0, y=2.0))",
    example = "$p3 := ($p + $p2)",
)]
struct Class {
    #[description("the parent type to inherit members from (if any).")]
    parent: Option<Struct>,
}

fn class(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Class = Class::parse(context.remove_arguments(), &context.global_state.printer())?;
    if cfg.parent.is_some() {
        return command_error("class: classes can no longer inherit from a parent class");
    }
    // Until `class` is replaced by the declarative form, a class starts out with a copy
    // of the root object's members, since classes no longer have a parent to inherit
    // them through. Members assigned afterwards aren't part of its (stored) pattern.
    let root = context.scope.root_object();
    let pattern = Struct::new(root.local_elements(), None).struct_type();
    let res = Struct::new_class(root.local_elements(), Vec::new(), pattern);
    context.output.send(Value::Struct(res))
}

pub fn column_types(columns: &OrderedStringMap<ValueType>) -> Vec<ColumnType> {
    columns
        .iter()
        .map(|(key, value)| {
            ColumnType::new_from_string(key.clone(), value.clone(), "a column defined by the caller.".to_string())
        })
        .collect()
}

#[signature(
    types.convert,
    can_block = false,
    dynamic_output = convert_dynamic_output,
    short = "Convert the value to the specified type.",
    long = "Converting a value to the type it already holds always works and returns the original value. Most other conversions take the input value, convert it to a string and then attempt to parse that string as the desired type.",
    long = "",
    long = "The following short cut conversions exist that do not go via a string representation:",
    long = "* `$float` to `$integer` the value is truncated to its integer part.",
    long = "* `$integer` to `$bool` 0 is false, all other values are true.",
    long = "",
    long = "If `convert`'s input is a pipeline, `convert` converts the value in the",
    long = "pipeline. Otherwise, `convert` requires a value to be provided as an",
    long = "argument, and converts that value instead.",
    example = "convert $integer 1.8",
)]
struct Convert {
    #[description("the type to convert the value to.")]
    target_type: ValueType,
    #[description("the value to convert.")]
    value: Option<Value>,
}

/// `convert`'s output is always exactly `target_type` -- the one thing it can't predict
/// is whether the actual conversion will succeed at runtime, which doesn't change the
/// *type* either way.
fn convert_dynamic_output(
    _receiver: Option<crate::lang::argument::ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let mut seen = 0usize;
    for arg in arguments {
        let is_target_type = match &arg.argument_type {
            Some(name) => name == "target_type",
            None => {
                let matched = seen == 0;
                seen += 1;
                matched
            }
        };
        if !is_target_type {
            continue;
        }
        return match &arg.value {
            ArgumentValue::Value(Value::Type(t)) => Ok(OutputType::Known((**t).clone())),
            ArgumentValue::Unknown | ArgumentValue::Type(_) => Ok(OutputType::Unknown),
            _ => arg.error("`target_type` must be given a type"),
        };
    }
    Ok(OutputType::Unknown)
}

pub fn convert(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Convert = Convert::parse(context.remove_arguments(), &context.global_state.printer())?;
    let value = context.input.recv_or(cfg.value)?;
    context.output.send(value.convert(cfg.target_type)?)
}

#[signature(
    types.r#typeof,
    can_block = false,
    output = Known(ValueType::Type),
    short = "Return the type of the specified value.",
    long = "If `typeof`'s input is a pipeline, `typeof` returns the type of the value in",
    long = "the pipeline. Otherwise, `typeof` requires a value to be provided as an",
    long = "argument, and returns the type of that value instead.",
    example = "# Returns float",
    example = "typeof 1.8",
)]
struct TypeOf {
    #[description("the value to provide the type of.")]
    value: Option<Value>,
}

pub fn r#typeof(mut context: CommandContext) -> CrushResult<()> {
    let cfg: TypeOf = TypeOf::parse(context.remove_arguments(), &context.global_state.printer())?;
    let value = context.input.recv_or(cfg.value)?;
    context.output.send(value.value_type().into())
}

#[signature(
    types.root.__setitem__,
    can_block = false,
    output = Known(ValueType::Empty),
    short = "Modify the specified field to hold the specified value.",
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
    this.set(&cfg.name, cfg.value);
    context.output.send(Value::Empty)
}

#[signature(
    types.root.__setattr__,
    can_block = false,
    output = Known(ValueType::Empty),
    short = "Modify the specified field to hold the specified value.",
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
    this.set(&cfg.name, cfg.value);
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

#[signature(
    types.like,
    can_block = true,
    output = Known(ValueType::Bool),
    short = "Check if the specified value matches one or more patterns.",
    long = "A pattern can be a string (exact match), a glob, a regular expression, a type",
    long = "(checks `value`'s type), or any other value that implements an `__is__`",
    long = "method -- `like` simply calls it. If multiple patterns are given, they're",
    long = "checked in order and `like` returns true as soon as one of them matches.",
    long = "",
    long = "In expression mode, a single pattern can also be checked via the `=~`",
    long = "operator (or `!~` for the negation).",
    example = "# Match the string \"fooo\" against the regex ^(ooo)",
    example = "like fooo ^(ooo)",
    example = "# Same, in expression mode",
    example = "(fooo =~ ^(ooo))",
    example = "# A value matches if it equals any of several patterns",
    example = "like fooo ^(ooo) *.txt \"fooo\"",
)]
struct Like {
    #[description("the value to test.")]
    value: Value,
    #[description("the pattern(s) to test the value against.")]
    #[unnamed()]
    pattern: Vec<Value>,
}

fn like(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Like::parse(context.remove_arguments(), context.global_state.printer())?;
    if cfg.pattern.is_empty() {
        return command_error("Expected at least one pattern.");
    }
    for pattern in &cfg.pattern {
        if pattern.is(&cfg.value, &context)? {
            return context.output.send(Value::from(true));
        }
    }
    context.output.send(Value::from(false))
}

/// `val`'s own `dynamic_output`: `fn val`'s own runtime body sends `cfg.value`
/// straight through, unchanged, so the real output type is always exactly the
/// `value` argument's own type -- echoed back here whenever it's statically known,
/// falling back to the previous, always-correct-but-imprecise `Any` otherwise.
/// Matters well beyond a literal `val` invocation written by hand: expression
/// mode's parser desugars *every* bare value used as a standalone job (`(1 + 1)`,
/// `(1h)`, any parenthesized expression -- see `Node::val`'s own doc comment in
/// `crush-lang/src/ast/node.rs`) into a synthetic call to this exact command, so without
/// this, the validator could never see through an expression-mode value at all --
/// every one of them resolved to `Any`, not just an unresolvable `Unknown`.
fn val_dynamic_output(
    _receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    Ok(match arguments.first() {
        Some(arg) => match &arg.value {
            ArgumentValue::Value(v) => Known(v.value_type()),
            ArgumentValue::Type(t) => Known(t.clone()),
            ArgumentValue::Unknown => Known(ValueType::Any),
        },
        None => Known(ValueType::Any),
    })
}

#[signature(
    types.val,
    can_block = false,
    short = "Return value.",
    output = Known(ValueType::Any),
    dynamic_output = val_dynamic_output,
    long = "This command is useful if you want to pass a command as input in a pipeline instead of executing it. It is different from the echo command in that val sends the value through the pipeline, whereas echo prints it to screen.",
    example = "val $val",
)]
struct Val {
    #[description("the value to pass as output.")]
    value: Value,
}

pub fn val(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Val = Val::parse(context.remove_arguments(), &context.global_state.printer())?;
    let res = context.output.send(cfg.value);
    res
}

#[signature(
    types.dir,
    can_block = false,
    short = "List the member names of a value.",
    output = Known(ValueType::List(Box::from(ValueType::String))),
    long = "Works on any value -- a struct's own fields, a scope's local variables, or",
    long = "(for anything else, including a type value like `$float`) the methods its",
    long = "type declares.",
    long = "",
    long = "If `dir`'s input is a pipeline, `dir` lists the members of the value in the",
    long = "pipeline. Otherwise, `dir` requires a value to be provided as an argument,",
    long = "and lists the members of that value instead.",
    long = "",
    long = "Pair with `member` to fetch one of the listed names -- `member`'s own name",
    long = "argument, unlike the `.` operator, can be a runtime value instead of a fixed",
    long = "word in the source, so the two together let you enumerate and read members",
    long = "whose names aren't known ahead of time.",
    example = "dir .",
    example = "# The full help text of every method float has",
    example = "dir $float | each {|$name| help $($float | member $name)}",
)]
struct Dir {
    #[description("the value to list the members of.")]
    value: Option<Value>,
}

pub fn dir(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Dir = Dir::parse(context.remove_arguments(), &context.global_state.printer())?;
    let value = context.input.recv_or(cfg.value)?;
    context.output.send(
        List::new(
            ValueType::String,
            value
                .fields()
                .drain(..)
                .map(|n| Value::from(n))
                .collect::<Vec<_>>(),
        )
        .into(),
    )
}

#[signature(
    types.member,
    can_block = false,
    short = "Extract one named member from a value.",
    long = "Works like the `.` member operator, except the member name is a runtime",
    long = "value (e.g. a variable) rather than a fixed word in the source -- use this",
    long = "when the name to look up isn't known until the script runs. Pair with `dir`",
    long = "to discover a value's member names first.",
    long = "",
    long = "If `member`'s input is a pipeline, `member` extracts the named member from",
    long = "the value in the pipeline. Otherwise, `member` requires a value to be",
    long = "provided as an argument, and extracts the named member from that value",
    long = "instead.",
    example = "$uri := \"https://raw.githubusercontent.com/liljencrantz/crush/refs/heads/master/example_data/dinosaurs.json\"",
    example = "http $uri | member body | $json.from",
    example = "# member also takes its value as an argument instead of a pipe",
    example = "member __neg__ 5",
    example = "# dir lists a value's member names; member fetches one by name -- together",
    example = "# they let you enumerate members whose names aren't known ahead of time",
    example = "for name=$(dir 5) { echo $(member $name 5) }",
)]
struct Member {
    #[description("the member to extract.")]
    field: String,
    #[description("the value to extract the member from.")]
    value: Option<Value>,
}

fn member(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Member = Member::parse(context.remove_arguments(), &context.global_state.printer())?;
    let value = context.input.recv_or(cfg.value)?;
    let result = value.field(&cfg.field)?.ok_or_else(|| {
        format!(
            "Missing field `{}` in value of type `{}`",
            cfg.field,
            value.value_type()
        )
    })?;
    context.output.send(result)
}

static MEMBERS_OUTPUT_TYPE: [ColumnType; 2] = [
    ColumnType::new("name", ValueType::String, "the column's name."),
    ColumnType::new("type", ValueType::Type, "the column's type."),
];

#[signature(
    types.members,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::table_input_stream(&MEMBERS_OUTPUT_TYPE)),
    short = "List the columns of any streamable input value as name/type pairs.",
    long = "Works on anything that can be read as a stream of rows -- a table, a list, a",
    long = "dict, a struct, a scope -- and reports that stream's shape without consuming",
    long = "any of its actual rows.",
    example = "$my_dict := $($dict.of a=1 b=2)",
    example = "$my_dict | members",
)]
struct Members {}

fn members(mut context: CommandContext) -> CrushResult<()> {
    Members::parse(context.remove_arguments(), &context.global_state.printer())?;
    let input = context.input_stream()?;
    let output = context.initialize_output(&MEMBERS_OUTPUT_TYPE)?;
    for ct in input.types() {
        output.send(Row::new(vec![
            Value::from(ct.name().to_string()),
            ct.cell_type.clone().into(),
        ]))?;
    }
    Ok(())
}

fn root_struct_value() -> Value {
    let root =
        Struct::new(vec![
            ("__setattr__", Value::Command(SetAttr::create_command())),
            ("__getitem__", Value::Command(GetItem::create_command())),
            ("__setitem__", Value::Command(SetItem::create_command())),
            ("new", Value::Command(<dyn CrushCommand>::command(
                new, true, true,
                AnySequence::Borrowed(&[
                    AnyStr::Borrowed("global"),
                    AnyStr::Borrowed("types"),
                    AnyStr::Borrowed("root"),
                    AnyStr::Borrowed("new"),
                ]),
                "root.new @unnamed @@named",
                "Create a new instance of the specified type.",
                Some("The `new` method ignores any arguments and returns a new instance of the type. If there parent struct has a `__init__` method, it will be called with all the named and unnnamed arguments passed in."),
                Known(ValueType::empty_struct()),
                AnySequence::Borrowed(&[]),
                None,
                None,
            ))),
        ], None);
    Value::Struct(root)
}

static TYPES_ENTRIES: phf::Map<&'static str, Entry> = phf::phf_map! {
    "root" => Entry::Value(|| Ok(root_struct_value())),
    "class" => Entry::Value(|| Ok(Value::Command(Class::create_command()))),
    "convert" => Entry::Value(|| Ok(Value::Command(Convert::create_command()))),
    "typeof" => Entry::Value(|| Ok(Value::Command(TypeOf::create_command()))),
    "like" => Entry::Value(|| Ok(Value::Command(Like::create_command()))),
    "materialize" => Entry::Value(|| Ok(Value::Command(Materialize::create_command()))),
    "definition" => Entry::Value(|| Ok(Value::Command(Definition::create_command()))),
    "val" => Entry::Value(|| Ok(Value::Command(Val::create_command()))),
    "dir" => Entry::Value(|| Ok(Value::Command(Dir::create_command()))),
    "member" => Entry::Value(|| Ok(Value::Command(Member::create_command()))),
    "members" => Entry::Value(|| Ok(Value::Command(Members::create_command()))),

    "file" => Entry::Value(|| Ok(ValueType::File.into())),
    "type" => Entry::Value(|| Ok(ValueType::Type.into())),
    "any" => Entry::Value(|| Ok(ValueType::Any.into())),
    "bool" => Entry::Value(|| Ok(ValueType::Bool.into())),
    "command" => Entry::Value(|| Ok(ValueType::Command.into())),
    "scope" => Entry::Value(|| Ok(ValueType::Scope.into())),
    "binary" => Entry::Value(|| Ok(ValueType::Binary.into())),
    "binary_stream" => Entry::Value(|| Ok(ValueType::BinaryInputStream.into())),
    "empty" => Entry::Value(|| Ok(ValueType::Empty.into())),
    "float" => Entry::Value(|| Ok(ValueType::Float.into())),
    "integer" => Entry::Value(|| Ok(ValueType::Integer.into())),
    "list" => Entry::Value(|| Ok(ValueType::List(Box::from(ValueType::Any)).into())),
    "string" => Entry::Value(|| Ok(ValueType::String.into())),
    "glob" => Entry::Value(|| Ok(ValueType::Glob.into())),
    "re" => Entry::Value(|| Ok(ValueType::Regex.into())),
    "duration" => Entry::Value(|| Ok(ValueType::Duration.into())),
    "time" => Entry::Value(|| Ok(ValueType::Time.into())),
    "dict" => Entry::Value(|| Ok(ValueType::Dict(
        Box::from(ValueType::Empty),
        Box::from(ValueType::Empty)).into())),

    "table" => Entry::Value(|| Ok(ValueType::Table(vec![]).into())),
    "table_input_stream" => Entry::Value(|| Ok(ValueType::TableInputStream(vec![]).into())),
    "table_output_stream" => Entry::Value(|| Ok(ValueType::TableOutputStream(vec![]).into())),
    "struct" => Entry::Value(|| Ok(ValueType::empty_struct().into())),
    "one_of" => Entry::Value(|| Ok(ValueType::OneOf(std::borrow::Cow::Borrowed(&[])).into())),
};

/// The real per-`ValueType` builtin method table dispatcher -- see
/// `crate::lang::value::value_type::set_fields_resolver`'s own doc comment for why
/// `ValueType::fields()` can't just `match` into these functions directly any more
/// (it did, before the `lang`/`builtins` crate split). Exactly the same match this
/// crate's own `ValueTypeExt::fields()` used to contain.
fn resolve_fields(value_type: &ValueType) -> &'static OrderedMap<AnyStr, Command> {
    match value_type {
        ValueType::List(_) => list::methods(),
        ValueType::Dict(_, _) => dict::methods(),
        ValueType::String => string::methods(),
        ValueType::File => file::methods(),
        ValueType::Regex => re::methods(),
        ValueType::Glob => glob::methods(),
        ValueType::Integer => integer::methods(),
        ValueType::Float => float::methods(),
        ValueType::Duration => duration::methods(),
        ValueType::Time => time::methods(),
        ValueType::Table(_) => table::methods(),
        ValueType::TableInputStream(_) => table_input_stream::methods(),
        ValueType::TableOutputStream(_) => table_output_stream::methods(),
        ValueType::Binary => binary::methods(),
        ValueType::Scope => scope::methods(),
        ValueType::Struct(_) => r#struct::methods(),
        ValueType::OneOf(_) => one_of::methods(),
        ValueType::Type => r#type::methods(),
        _ => crate::lang::value::value_type::empty_methods(),
    }
}

/// Installs `resolve_fields` as the real dispatcher `ValueType::fields()` (in
/// `crush-lang`) calls through -- see `set_fields_resolver`'s own doc comment.
///
/// A `#[ctor]` static initializer, not a call from `declare()`: before the
/// `lang`/`builtins` crate split, `ValueType::fields()` dispatched straight into
/// `crate::builtins::types::*::methods()`, each independently lazily initialized on
/// first access (its own `OnceLock`) -- so it worked correctly in *any* process that
/// merely linked this code, including a narrow unit test that calls `.fields()`
/// directly and never calls `builtins::declare()` at all (e.g.
/// `src/builtins/control/if.rs`'s own tests). Installing the resolver from
/// `declare()` instead would silently break exactly that case: a `.fields()` call
/// in a test (or any future caller) that runs before any test in the same process
/// happens to call `declare()` would see `empty_methods()`, by test-ordering luck,
/// not the real method tables.
///
/// `#[ctor]` preserves the old guarantee instead: it is woven into every binary
/// that links this module's object file -- `crush` itself, each of its test
/// binaries (`cargo test --lib`/`--bin`), and later a real `procs` binary that
/// links `crush`'s `builtins` only to re-run its own fixtures -- and runs before
/// that binary's own `main` (and so before any `#[test]`), regardless of whether
/// `declare()` is ever called at all.
#[ctor::ctor]
fn install_fields_resolver() {
    crate::lang::value::value_type::set_fields_resolver(resolve_fields);
}

pub fn declare(root: &Scope) -> CrushResult<()> {
    let e = root.create_lazy_namespace(
        "types",
        "Crush built in types and type related builtins.",
        Some(
            "Every value type Crush knows about, and the methods you can call on instances of \
             it -- `string`, `integer`, `list`, `dict`, `time`, `duration`, `table`, `re`, \
             `glob`, and the rest, each its own sub-namespace of methods (e.g. \
             `\"hello\".upper`, `$my_list.push value`). Also home to the type system's own \
             cross-cutting machinery: `class` (defining new types), `convert`, `typeof`, \
             `like` (pattern matching), `materialize`, and `dir`/`member`/`members` (generic \
             value introspection). Imported into the global scope, so both `$types.string` and \
             bare `string` refer to the same type."
                .into(),
        ),
        &TYPES_ENTRIES,
    )?;
    root.r#use(&e);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::argument::SwitchStyle;
    use crate::lang::ast::source::{Source, SourceType};
    use std::sync::Arc;

    fn unnamed_arg(value: ArgumentValue) -> ValidationArgument {
        ValidationArgument {
            argument_type: None,
            switch_style: SwitchStyle::None,
            value,
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    fn named_arg(name: &str, value: ArgumentValue) -> ValidationArgument {
        ValidationArgument {
            argument_type: Some(name.to_string()),
            switch_style: SwitchStyle::None,
            value,
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    #[test]
    fn convert_with_positional_target_type_is_known() {
        let args = [
            unnamed_arg(ArgumentValue::Value(ValueType::Integer.into())),
            unnamed_arg(ArgumentValue::Value(crate::value_literal!("1.8"))),
        ];
        let out = convert_dynamic_output(None, PipeInputType::None, &args).unwrap();
        assert!(matches!(out, OutputType::Known(ValueType::Integer)));
    }

    #[test]
    fn convert_with_named_target_type_is_known() {
        let args = [named_arg(
            "target_type",
            ArgumentValue::Value(ValueType::String.into()),
        )];
        let out = convert_dynamic_output(None, PipeInputType::None, &args).unwrap();
        assert!(matches!(out, OutputType::Known(ValueType::String)));
    }

    #[test]
    fn convert_with_non_type_target_is_an_error() {
        let args = [unnamed_arg(ArgumentValue::Value(crate::value_literal!("oops")))];
        assert!(convert_dynamic_output(None, PipeInputType::None, &args).is_err());
    }

    #[test]
    fn convert_with_no_target_type_is_unknown() {
        let out = convert_dynamic_output(None, PipeInputType::None, &[]).unwrap();
        assert!(matches!(out, OutputType::Unknown));
    }

    #[test]
    fn materialize_resolves_table_input_stream_to_table() {
        let out = materialize_dynamic_output(None, 
            PipeInputType::Known(ValueType::TableInputStream(vec![])),
            &[],
        )
        .unwrap();
        assert!(matches!(out, OutputType::Known(ValueType::Table(_))));
    }

    #[test]
    fn materialize_of_unknown_input_is_unknown() {
        let out = materialize_dynamic_output(None, PipeInputType::Unknown, &[]).unwrap();
        assert!(matches!(out, OutputType::Unknown));
    }
}
