use std::sync::Arc;
use crate::lang::any_str::AnyStr;
use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::OutputType::Known;
use crate::lang::command::{Command, OutputType, PipeInputType};
use crate::lang::data::list::List;
use crate::lang::data::table::{ColumnType, Row};
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::ordered_string_map::OrderedStringMap;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::value::ValueType;
use crate::lang::value::value_type::ValueTypeExt;
use ordered_map::OrderedMap;
use crate::lang::value::Value;
use signature::signature;

pub mod binary;
mod class;
pub mod command;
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
        other.value_type().brief()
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
    long = "Lists, dicts, tables, data structs and instances are copied, with every stream in them read: a stream becomes a table, or a binary, and a data struct's field holding one becomes a field of that type.",
    long = "",
    long = "An instance of a class is copied as an instance of the same class holding its materialized field values, as long as each field's declared type still accepts its value: an instance's fields can't change type. A field declared `$any` holding a stream holds a table afterwards; one declared `$table_input_stream` can't hold a table, so materializing an instance with a stream there is an error that lists every such field.",
    long = "",
    long = "A class or a mixin is never materialized: materializing a value that holds one anywhere is an error, naming where it is.",
    long = "",
    long = "A list, dict, struct or instance met more than once is copied once, so the copy keeps the sharing. Materializing a value that contains itself is an error.",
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
            ArgumentValue::Value(v) => match v.as_type() {
                Ok(t) => Ok(OutputType::Known((*t).clone())),
                Err(e) => arg.error(format!("`target_type`: {}", e.message())),
            },
            ArgumentValue::Unknown | ArgumentValue::Type(_) => Ok(OutputType::Unknown),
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
    types.cast,
    can_block = false,
    dynamic_output = cast_dynamic_output,
    short = "Check that a value is of the specified type, and return it unchanged.",
    long = "`target` is read exactly as a closure parameter's type annotation is: a type (`$integer`, `$($struct x=$float)`, ...), or a class, meaning the type of its instances -- its members and its instance fields. A mixin stands for the type of an instance of any class that includes it. A plain data struct is a value, not a type, and is rejected; use `typeof` to get its type.",
    long = "",
    long = "If `value` is of that type, `cast` returns `value` itself: the same value, not a copy or a conversion. Otherwise it fails, naming the first missing or mismatched field of a struct. Its only other effect is on what the static checker knows: the result's type is `target`'s, so code after it can rely on that, e.g. for the output of `$json.from`.",
    example = "# Fails unless $p has every member and field of the class $point",
    example = "$q := $(cast $p $point)",
    example = "$config := $(cast $($json.from config.json) $($struct name=$string port=$integer))",
)]
struct Cast {
    #[description("the value to check.")]
    value: Value,
    #[description("the type to check the value against: a type, a class or a mixin.")]
    target: Value,
}

/// `cast`'s output is `target`'s type whenever `target` is known statically.
fn cast_dynamic_output(
    _receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let mut seen = 0usize;
    for arg in arguments {
        let is_target = match &arg.argument_type {
            Some(name) => name == "target",
            None => {
                seen += 1;
                seen == 2
            }
        };
        if is_target {
            return Ok(match &arg.value {
                ArgumentValue::Value(v) => v.as_type().map(|t| Known((*t).clone())).unwrap_or(OutputType::Unknown),
                _ => OutputType::Unknown,
            });
        }
    }
    Ok(OutputType::Unknown)
}

fn cast(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Cast = Cast::parse(context.remove_arguments(), &context.global_state.printer())?;
    let target = match cfg.target.as_type() {
        Ok(t) => t,
        Err(e) => return command_error(format!("`cast`: `target`: {}", e.message())),
    };
    match target.mismatch(&cfg.value) {
        None => context.output.send(cfg.value),
        Some(reason) => command_error(format!("`cast`: the value isn't of the specified type: {}.", reason)),
    }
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
    types.repr,
    can_block = false,
    output = Known(ValueType::String),
    short = "Return code that, pasted back in, gives the identical value.",
    long = "The representation of a value: a string, bare if it is a plain word that pastes back as itself (`abc`), otherwise quoted and escaped; a number, with a float always written with a fractional part (`1.0`, never `1`, which would paste back as an integer) and a negative one in parentheses; a file, a duration, a bool, a glob, a regex or a type (`$integer`, `$(list $integer)`).",
    long = "",
    long = "Values with no such representation -- the empty value, times, lists, dicts, structs, binaries, tables, streams, scopes, struct and table types, and commands -- make `repr` fail rather than return text that would paste back as something else. Use `echo` or string formatting to show a value for reading instead.",
    long = "",
    long = "If `repr`'s input is a pipeline, `repr` returns the representation of the value in",
    long = "the pipeline. Otherwise, `repr` requires a value to be provided as an",
    long = "argument, and returns the representation of that value instead.",
    example = "# Returns abc, a plain word, bare",
    example = "repr \"abc\"",
    example = "# Returns \"a\\\"b\", with the quote escaped",
    example = "repr \"a\\\"b\"",
    example = "# Returns 1.0, not 1",
    example = "repr 1.0",
    example = "# Returns $(list $integer)",
    example = "repr $(list $integer)",
)]
struct Repr {
    #[description("the value to return the representation of.")]
    value: Option<Value>,
}

pub fn repr(mut context: CommandContext) -> CrushResult<()> {
    use crate::lang::util::repr::Repr as _;
    let cfg: Repr = Repr::parse(context.remove_arguments(), &context.global_state.printer())?;
    let value = context.input.recv_or(cfg.value)?;
    match value.repr() {
        Ok(code) => context.output.send(Value::from(code)),
        Err(e) => Err(e.with_message_prefix("`repr`: ")),
    }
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
            value.value_type().brief()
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

static TYPES_ENTRIES: phf::Map<&'static str, Entry> = phf::phf_map! {
    "root" => Entry::Value(|| Ok(class::root_struct_value())),
    "class" => Entry::Value(|| Ok(Value::Command(class::class_command()))),
    "mixin" => Entry::Value(|| Ok(Value::Command(class::mixin_command()))),
    "convert" => Entry::Value(|| Ok(Value::Command(Convert::create_command()))),
    "cast" => Entry::Value(|| Ok(Value::Command(Cast::create_command()))),
    "typeof" => Entry::Value(|| Ok(Value::Command(TypeOf::create_command()))),
    "repr" => Entry::Value(|| Ok(Value::Command(Repr::create_command()))),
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

    "table" => Entry::Value(|| Ok(ValueType::Table(Arc::from([])).into())),
    "table_input_stream" => Entry::Value(|| Ok(ValueType::TableInputStream(Arc::from([])).into())),
    "table_output_stream" => Entry::Value(|| Ok(ValueType::TableOutputStream(Arc::from([])).into())),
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
        ValueType::Command => command::methods(),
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

/// Installs `class::class_instance_type` for the validator, for the same reasons (and
/// in the same way) `install_fields_resolver` installs `resolve_fields`.
#[ctor::ctor]
fn install_class_instance_type_resolver() {
    crate::lang::validate::set_class_instance_type_resolver(class::class_instance_type);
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
             cross-cutting machinery: `class` (defining new types), `convert`, `typeof`, `repr`, \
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
            PipeInputType::Known(ValueType::TableInputStream(vec![].into())),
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
