use crate::lang::any_str::AnyStr;
use crate::data::table::ColumnVec;
use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::OutputType::Known;
use crate::lang::command::OutputType::Unknown;
use crate::lang::command::{OutputType, PipeInputType};
use crate::lang::errors::{CrushResult, command_error, data_error};
use crate::lang::pipe::{Stream, ValueSender};
use crate::lang::state::argument_vector::ArgumentVector;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::this::This;
use crate::lang::value::Value;
use crate::lang::value::value_type::ValueTypeExt;
use crate::lang::{command::Command, data::list::List, value::ValueType};
use crate::util::replace::Replace;
use ordered_map::OrderedMap;
use signature::signature;
use std::clone::Clone;
use std::sync::OnceLock;

use super::validation_argument::{argument_value_type, find_argument};

/// The receiver's own element type, when it's a statically-known, parametrized
/// `List(T)` -- `List(Any)` (an untyped list) is included too, for the same reason
/// `receiver_dict_types` (`dict.rs`) includes `Dict(Any, Any)`.
fn receiver_list_element_type(receiver: &Option<ArgumentValue>) -> Option<ValueType> {
    match receiver {
        Some(ArgumentValue::Type(t @ ValueType::List(_))) => t.list_element().cloned(),
        Some(ArgumentValue::Value(Value::List(l))) => Some(l.element_type()),
        _ => None,
    }
}

/// Checks one `value`-named/positional argument against the list's own element
/// type, whenever both the receiver's element type and the argument's own type are
/// statically known. Shared by `__setitem__` and `insert`, whose runtime
/// counterparts (`List::set`/`List::insert`) already perform this same check --
/// this re-runs it ahead of time, same shape as `string.format`'s own
/// validation-time re-check of a runtime check that already exists.
fn check_value_argument(
    element_type: &ValueType,
    arguments: &[ValidationArgument],
    positional_index: usize,
) -> CrushResult<()> {
    if *element_type == ValueType::Any {
        return Ok(());
    }
    if let Some(value_arg) = find_argument(arguments, "value", positional_index) {
        if let Some(actual) = argument_value_type(&value_arg.value) {
            if !element_type.may_accept(&actual) {
                return value_arg.error(format!(
                    "Invalid argument type, tried to use a value of type `{}` in a list of `{}`.",
                    actual.brief(),
                    element_type.brief()
                ));
            }
        }
    }
    Ok(())
}

pub fn methods() -> &'static OrderedMap<AnyStr, Command> {
    static CELL: OnceLock<OrderedMap<AnyStr, Command>> = OnceLock::new();
    CELL.get_or_init(|| {
        let mut res: OrderedMap<AnyStr, Command> = OrderedMap::new();

        Len::declare_method(&mut res);
        Empty::declare_method(&mut res);
        Clear::declare_method(&mut res);
        Push::declare_method(&mut res);
        Pop::declare_method(&mut res);
        Peek::declare_method(&mut res);
        Remove::declare_method(&mut res);
        Insert::declare_method(&mut res);
        Truncate::declare_method(&mut res);
        CloneCmd::declare_method(&mut res);
        Of::declare_method(&mut res);
        Collect::declare_method(&mut res);
        New::declare_method(&mut res);
        GetItem::declare_method(&mut res);
        SetItem::declare_method(&mut res);
        Repeat::declare_method(&mut res);
        Call::declare_method(&mut res);
        Slice::declare_method(&mut res);

        res
    })
}

#[signature(
    types.list.repeat,
    can_block = false,
    dynamic_output = repeat_dynamic_output,
    short = "Create a list containing the same value multiple times.",
    long = "Called on the unparametrized `$list`, the list's element type is the item's type.",
    long = "Called on a parametrized list type, the list has exactly that type, and the item",
    long = "must fit it.",
    example = "$list.repeat(0, 3)",
    example = "$list($any).repeat(0, 3)",
)]
struct Repeat {
    #[description("the value to put into the list.")]
    item: Value,
    #[description("the number of times to put it in the list.")]
    times: usize,
}

fn repeat(mut context: CommandContext) -> CrushResult<()> {
    let declared = declared_list_type(&context.this);
    let cfg: Repeat = Repeat::parse(context.remove_arguments(), &context.global_state.printer())?;
    let element_type = match declared {
        Some(t) => {
            if let Some(reason) = t.store_mismatch(&cfg.item) {
                return command_error(format!("The item doesn't fit the list: {}.", reason));
            }
            t
        }
        None => cfg.item.value_type(),
    };
    let mut l = Vec::with_capacity(cfg.times as usize);
    for _i in 0..cfg.times {
        l.push(cfg.item.clone());
    }
    context.output.send(List::new(element_type, l).into())
}

/// `repeat`'s own `dynamic_output`: called on a known parametrized list type, a list of
/// exactly that type, with the item checked against it when its type is statically
/// known; otherwise unknown, as before.
fn repeat_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let StaticReceiver::Declared(element_type) = static_receiver(&receiver) else {
        return Ok(Unknown);
    };
    if let Some(item) = find_argument(arguments, "item", 0) {
        if let Some(actual) = argument_value_type(&item.value) {
            if !element_type.may_accept(&actual) {
                return item.error(format!(
                    "The item doesn't fit the list: expected `{}`, got `{}`.",
                    element_type.brief(),
                    actual.brief()
                ));
            }
        }
    }
    Ok(Known(ValueType::list(element_type)))
}

#[signature(
    types.list.__call__,
    can_block = false,
    output = Known(ValueType::Type),
    short = "Returns a list type with the specified value type.",
)]
struct Call {
    #[description("the type of the values in the list.")]
    value_type: ValueType,
}

fn __call__(mut context: CommandContext) -> CrushResult<()> {
    match context.this.r#type()? {
        ValueType::List(c) => match c {
            None => {
                let cfg: Call =
                    Call::parse(context.remove_arguments(), &context.global_state.printer())?;
                context
                    .output
                    .send(ValueType::list(cfg.value_type).into())
            }
            Some(c) => {
                if context.arguments.is_empty() {
                    context
                        .output
                        .send(ValueType::List(Some(c)).into())
                } else {
                    command_error(format!(
                        "Tried to set subtype on a `list` that already has the subtype `{}`.",
                        c
                    ))
                }
            }
        },
        _ => command_error("Invalid `this`, expected type list."),
    }
}
#[signature(
    types.list.of,
    can_block = false,
    output = Known(ValueType::list(ValueType::Any)),
    dynamic_output = of_dynamic_output,
    short = "Create a new list containing the supplied elements.",
    long = "Called on the unparametrized `$list`, the element type is inferred from the elements: the",
    long = "type they all share, or `$any` if they differ. A list literal (`[1, 2, 3]`) is the same as",
    long = "this. Called on a parametrized list type, the new list has exactly that type, and every",
    long = "element must fit it; there, no elements at all gives an empty list.",
    example = "$list.of 1 2 3",
    example = "$list($any).of(1, 2)",
    example = "$list($one_of($integer, $float)).of(2, 3.5)",
)]
struct Of {
    #[description("the elements of the new list.")]
    #[unnamed()]
    values: Vec<Value>,
}

/// The parametrized list type `.of` was called on, if it was: then the new list has
/// exactly that type, rather than one inferred from its elements.
fn declared_list_type(this: &Option<Value>) -> Option<ValueType> {
    match this {
        Some(Value::Type(t)) => match &**t {
            ValueType::List(Some(e)) => Some((**e).clone()),
            _ => None,
        },
        _ => None,
    }
}

/// What validation knows of the receiver of a method that builds a list from a list
/// type (`of`, `repeat`, `collect`).
enum StaticReceiver {
    /// Not a parametrized list type (the bare `$list`, or no receiver): the element
    /// type is inferred, as at run time.
    Inferring,
    /// The parametrized list type of this element type.
    Declared(ValueType),
    /// Not statically known, so it might be either.
    Unknown,
}

fn static_receiver(receiver: &Option<ArgumentValue>) -> StaticReceiver {
    match receiver {
        None => StaticReceiver::Inferring,
        Some(ArgumentValue::Value(this)) => match declared_list_type(&Some(this.clone())) {
            Some(t) => StaticReceiver::Declared(t),
            None => StaticReceiver::Inferring,
        },
        // A value of a known type other than `type` can't be a list type.
        Some(ArgumentValue::Type(t)) if *t != ValueType::Type && !matches!(t, ValueType::Any | ValueType::OneOf(_)) => {
            StaticReceiver::Inferring
        }
        Some(_) => StaticReceiver::Unknown,
    }
}

/// The error for an element that doesn't fit a list's declared element type: `reason` as
/// `ValueTypeExt::store_mismatch` gives it.
fn element_error<T>(idx: usize, reason: &str) -> CrushResult<T> {
    command_error(format!("Element {} doesn't fit the list: {}.", idx, reason))
}

fn of(mut context: CommandContext) -> CrushResult<()> {
    let declared = declared_list_type(&context.this);
    let cfg: Of = Of::parse(context.remove_arguments(), &context.global_state.printer())?;
    match declared {
        Some(element_type) => {
            for (idx, value) in cfg.values.iter().enumerate() {
                if let Some(reason) = element_type.store_mismatch(value) {
                    return element_error(idx, &reason);
                }
            }
            context.output.send(List::new(element_type, cfg.values).into())
        }
        None => match cfg.values.len() {
            0 => command_error("Expected at least one argument."),
            _ => context
                .output
                .send(List::new_without_type(cfg.values).into()),
        },
    }
}

/// `of`'s own `dynamic_output`: called on a known parametrized list type, a list of
/// exactly that type, with every element whose type is statically known checked
/// against it; called on the bare `$list`, a list of some element type; on a receiver
/// that isn't statically known, unknown.
fn of_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let element_type = match static_receiver(&receiver) {
        StaticReceiver::Inferring => return Ok(Known(ValueType::list(ValueType::Any))),
        StaticReceiver::Unknown => return Ok(Unknown),
        StaticReceiver::Declared(t) => t,
    };
    for (idx, arg) in arguments.iter().enumerate() {
        if let Some(actual) = argument_value_type(&arg.value) {
            if !element_type.may_accept(&actual) {
                return arg.error(format!(
                    "Element {} doesn't fit the list: expected `{}`, got `{}`.",
                    idx,
                    element_type.brief(),
                    actual.brief()
                ));
            }
        }
    }
    Ok(Known(ValueType::list(element_type)))
}

#[signature(
    types.list.collect,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::list(ValueType::Any)),
    dynamic_output = collect_dynamic_output,
    short = "Create a new list by reading a column from the input.",
    long = "Input must be a table stream (or table) piped in. `column` picks which column",
    long = "becomes the list's elements, so it works directly on a multi-column table with no",
    long = "need to `select` the column out first. If `column` is omitted, the input must",
    long = "have exactly one column, which is then used.",
    long = "",
    long = "Called on the unparametrized `$list`, the list's element type is the column's type.",
    long = "Called on a parametrized list type, the list has exactly that type, and every value",
    long = "must fit it.",
    example = "seq 1 4 | select id={$value} name={\"item-{}\".format ($value)} | $list.collect column=name",
    example = "seq 1 4 | select name={\"item-{}\".format ($value)} | $list.collect",
)]
struct Collect {
    #[description("the name of the column to read from the input; required unless the input has exactly one column.")]
    column: Option<String>,
}

/// Collects column `idx` of `input` into a list of the element type `declared`, every
/// value of which must fit it, or, if `None`, of the column's type `column_type`.
fn collect_internal(
    mut input: Stream,
    idx: usize,
    column_type: ValueType,
    declared: Option<ValueType>,
    output: ValueSender,
) -> CrushResult<()> {
    let mut lst = Vec::new();
    while let Some(row) = input.next_row()? {
        let value = Vec::from(row).replace(idx, Value::Empty);
        if let Some(t) = &declared {
            if let Some(reason) = t.store_mismatch(&value) {
                return element_error(lst.len(), &reason);
            }
        }
        lst.push(value);
    }

    output.send(List::new(declared.unwrap_or(column_type), lst).into())
}

/// `collect`'s own `dynamic_output`: called on a known parametrized list type, a list of
/// exactly that type; on the bare `$list`, a list of some element type; on a receiver
/// that isn't statically known, unknown.
fn collect_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    _arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    Ok(match static_receiver(&receiver) {
        StaticReceiver::Inferring => Known(ValueType::list(ValueType::Any)),
        StaticReceiver::Declared(t) => Known(ValueType::list(t)),
        StaticReceiver::Unknown => Unknown,
    })
}

fn collect(mut context: CommandContext) -> CrushResult<()> {
    let declared = declared_list_type(&context.this);
    let cfg: Collect = Collect::parse(context.remove_arguments(), &context.global_state.printer())?;
    let input = context.input_stream()?;
    let input_type = input.types().to_vec();
    match (input_type.len(), cfg.column) {
        (_, Some(name)) => match input_type.as_slice().find(&name) {
            Ok(idx) => collect_internal(
                input,
                idx,
                input_type[idx].cell_type.clone(),
                declared,
                context.output,
            ),
            _ => data_error(format!("No column named `{}` could be found.", name)),
        },

        (1, None) => collect_internal(input, 0, input_type[0].cell_type.clone(), declared, context.output),

        _ => data_error(
            "Expected either input with exactly one column or an argument specifying which column to pick.",
        ),
    }
}

#[signature(
    types.list.new,
    can_block = false,
    output = Known(ValueType::list(ValueType::Any)),
    dynamic_output = new_dynamic_output,
    short = "Create a new, empty list with the specified element type.",
    long = "Must be called on a parametrized list type, like `$list($string)`; the unparametrized",
    long = "`$list` names no element type. For an empty list that can hold anything, use",
    long = "`$list($any).new()`.",
    example = "$l := $list($string).new()",
)]
struct New {}

/// The error for `.new` called on the unparametrized `$list`.
const NEW_ON_BARE_LIST: &str =
    "`$list` has no element type, so it can't make a list. Give one, e.g. `$list($any).new()`.";

fn new(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    match context.this.r#type()? {
        ValueType::List(Some(t)) => context.output.send(List::new(*t, []).into()),
        ValueType::List(None) => command_error(NEW_ON_BARE_LIST),
        _ => command_error("Expected `this` to be a list type."),
    }
}

/// `new`'s own `dynamic_output`: a list of the receiver's element type, when the
/// receiver is a known list type (`$list($integer).new()`), and an error when it is
/// known to be the unparametrized `$list`.
fn new_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    _arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    Ok(match receiver {
        Some(ArgumentValue::Value(Value::Type(t))) => match &*t {
            ValueType::List(Some(_)) => Known((*t).clone()),
            ValueType::List(None) => return command_error(NEW_ON_BARE_LIST),
            _ => OutputType::Unknown,
        },
        _ => OutputType::Unknown,
    })
}

#[signature(
    types.list.len,
    can_block = false,
    output = Known(ValueType::Integer),
    short = "The number of values in the list.",
)]
struct Len {}

fn len(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    context
        .output
        .send(Value::Integer(context.this.list()?.len() as i128))
}

#[signature(
    types.list.empty,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "True if there are no values in the list.",
)]
struct Empty {}

fn empty(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    context
        .output
        .send(Value::Bool(context.this.list()?.len() == 0))
}

/// `push`'s own `dynamic_output`: checks every pushed element against the list's
/// own element type ahead of time, mirroring `List::append`'s own runtime check --
/// `values` is an unnamed `Vec<Value>`, so every argument here is one pushed
/// element, not one argument named `values` holding the whole vector (same shape
/// as `glob.rs`'s own `filter_dynamic_output` iterating its own `columns`). Also
/// specializes the output to the receiver's own real `List(T)`, instead of the
/// hardcoded `List(Any)` placeholder, whenever `T` is known.
fn push_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let element_type = receiver_list_element_type(&receiver);
    if let Some(t) = &element_type {
        if *t != ValueType::Any {
            for arg in arguments {
                if let Some(actual) = argument_value_type(&arg.value) {
                    if !t.may_accept(&actual) {
                        return arg.error(format!(
                            "Invalid element type, tried to push en element of type `{}` into a list of `{}`.",
                            actual.brief(),
                            t.brief()
                        ));
                    }
                }
            }
        }
    }
    Ok(Known(ValueType::list(
        element_type.unwrap_or(ValueType::Any),
    )))
}

#[signature(
    types.list.push,
    can_block = false,
    output = Known(ValueType::list(ValueType::Any)),
    dynamic_output = push_dynamic_output,
    short = "Push elements to the end of the list.",
)]
struct Push {
    #[unnamed()]
    #[description("the values to push.")]
    values: Vec<Value>,
}

fn push(mut context: CommandContext) -> CrushResult<()> {
    let l = context.this.list()?;
    let mut cfg: Push = Push::parse(context.remove_arguments(), &context.global_state.printer())?;

    // Each element is stored, so checked by `stores`: a list by the element type it
    // declares, never by what it holds right now (`List::append` checks the same).
    for el in &cfg.values {
        if !l.element_type().stores(el) {
            return command_error(format!(
                "Invalid element type, tried to push en element of type `{}` into a list of `{}`.",
                el.value_type().brief(),
                l.element_type().brief()
            ));
        }
    }
    if !cfg.values.is_empty() {
        l.append(&mut cfg.values)?;
    }
    context.output.send(l.into())
}

/// `pop`/`peek`'s own shared `dynamic_output`: both were previously declared as
/// `output = Known(ValueType::Empty)`, which is actually wrong whenever the list is
/// non-empty -- `fn pop`/`fn peek` both send the real popped/peeked element itself
/// (of the list's own element type), never an `Empty` value; they only ever send
/// nothing at all (on an empty list), never a wrongly-typed placeholder, so
/// specializing to the receiver's own element type is always safe.
fn pop_or_peek_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    _arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    match receiver_list_element_type(&receiver) {
        Some(t) => Ok(Known(t)),
        None => Ok(Unknown),
    }
}

#[signature(
    types.list.pop,
    can_block = false,
    output = Unknown,
    dynamic_output = pop_or_peek_dynamic_output,
    short = "Remove the last element from the list.",
)]
struct Pop {}

fn pop(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    let o = context.output;
    context.this.list()?.pop().map(|c| o.send(c));
    Ok(())
}

#[signature(
    types.list.peek,
    can_block = false,
    output = Unknown,
    dynamic_output = pop_or_peek_dynamic_output,
    short = "Return the last element from the list without removing it.",
)]
struct Peek {}

fn peek(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    let o = context.output;
    context.this.list()?.peek().map(|c| o.send(c));
    Ok(())
}

/// `clear`'s own `dynamic_output`: it simply sends the receiver itself, so the
/// output is always exactly the receiver's own `List(T)` when it's statically known.
fn clear_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    _arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    Ok(match receiver_list_element_type(&receiver) {
        Some(t) => Known(ValueType::list(t)),
        None => Unknown,
    })
}

#[signature(
    types.list.clear,
    can_block = false,
    output = Unknown,
    dynamic_output = clear_dynamic_output,
    short = "Remove all values from this list.",
)]
struct Clear {}

fn clear(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    let l = context.this.list()?;
    l.clear();
    context.output.send(l.into())
}

/// `__setitem__`'s own `dynamic_output`: the output type is always `Empty`, so this
/// exists purely for the side effect of checking `value` ahead of time.
fn setitem_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    if let Some(t) = receiver_list_element_type(&receiver) {
        check_value_argument(&t, arguments, 1)?;
    }
    Ok(Known(ValueType::Empty))
}

#[signature(
    types.list.__setitem__,
    can_block = false,
    output = Known(ValueType::Empty),
    dynamic_output = setitem_dynamic_output,
    short = "Assign a new value to the element at the specified index.",
)]
struct SetItem {
    #[description("the index of the item to set.")]
    idx: usize,
    #[description("the new value.")]
    value: Value,
}

fn __setitem__(mut context: CommandContext) -> CrushResult<()> {
    let list = context.this.list()?;
    let cfg: SetItem = SetItem::parse(context.remove_arguments(), &context.global_state.printer())?;
    list.set(cfg.idx, cfg.value)?;
    context.output.empty()
}

/// `remove`'s own `dynamic_output`: specializes the output type to the receiver's
/// own real element type, instead of the hardcoded `Any` placeholder, whenever it's
/// statically known. Safe to always substitute (unlike `dict`'s own `__getitem__`):
/// `fn remove`'s own `?` errors out-of-bounds rather than silently sending a
/// wrongly-typed placeholder value.
fn remove_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    _arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    Ok(Known(
        receiver_list_element_type(&receiver).unwrap_or(ValueType::Any),
    ))
}

#[signature(
    types.list.remove,
    can_block = false,
    output = Known(ValueType::Any),
    dynamic_output = remove_dynamic_output,
    short = "Remove the element at the specified index and return it.",
)]
struct Remove {
    #[description("the index of the item to remove.")]
    idx: usize,
}

fn remove(mut context: CommandContext) -> CrushResult<()> {
    let list = context.this.list()?;
    let cfg: Remove = Remove::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.output.send(list.remove(cfg.idx)?)
}

/// `insert`'s own `dynamic_output`: checks `value` ahead of time, same shape as
/// `setitem_dynamic_output`, mirroring `List::insert`'s own existing runtime check.
fn insert_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    if let Some(t) = receiver_list_element_type(&receiver) {
        check_value_argument(&t, arguments, 1)?;
    }
    Ok(Unknown)
}

#[signature(
    types.list.insert,
    can_block = false,
    output = Unknown,
    dynamic_output = insert_dynamic_output,
    short = "Insert a new element at the specified index. Following values will be shifted forward.",
)]
struct Insert {
    #[description("the index to insert the new value at.")]
    idx: usize,
    #[description("the value to insert.")]
    value: Value,
}

fn insert(mut context: CommandContext) -> CrushResult<()> {
    let list = context.this.list()?;
    let cfg: Insert = Insert::parse(context.remove_arguments(), &context.global_state.printer())?;
    list.insert(cfg.idx, cfg.value)?;
    Ok(())
}

#[signature(
    types.list.truncate,
    can_block = false,
    output = Unknown,
    short = "Remove all elements past the specified index.",
)]
struct Truncate {
    #[description("the index to truncate the list to. If unspecified, removes all elements.")]
    idx: Option<usize>,
}

fn truncate(mut context: CommandContext) -> CrushResult<()> {
    let list = context.this.list()?;
    let cfg: Truncate =
        Truncate::parse(context.remove_arguments(), &context.global_state.printer())?;
    list.truncate(cfg.idx.unwrap_or_default());
    Ok(())
}

#[signature(
    types.list.clone,
    can_block = false,
    output = Known(ValueType::list(ValueType::Any)),
    short = "Create a duplicate of the list.",
)]
struct CloneCmd {}

fn clone(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    context.output.send(context.this.list()?.copy().into())
}

/// `__getitem__`'s own `dynamic_output`: same specialization as `remove`'s own --
/// `fn __getitem__`'s own `?` errors out-of-bounds rather than sending a wrongly-
/// typed placeholder, so always substituting the receiver's own element type is
/// safe.
fn getitem_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    _arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    Ok(Known(
        receiver_list_element_type(&receiver).unwrap_or(ValueType::Any),
    ))
}

#[signature(
    types.list.__getitem__,
    can_block = false,
    output = Known(ValueType::Any),
    dynamic_output = getitem_dynamic_output,
    short = "Return the value at the specified index of the list.",
)]
struct GetItem {
    #[description("the index of the item to get.")]
    idx: usize,
}

fn __getitem__(mut context: CommandContext) -> CrushResult<()> {
    let list = context.this.list()?;
    let cfg: GetItem = GetItem::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.output.send(list.get(cfg.idx)?)
}

#[signature(
    types.list.slice,
    can_block = false,
    output=Unknown,
    short = "Extract a slice from this list.",
)]
struct Slice {
    #[description("starting index (inclusive). If unspecified, from start of list.")]
    #[default(0usize)]
    from: usize,
    #[description("ending index (exclusive). If unspecified, to end of list.")]
    to: Option<usize>,
}

fn slice(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Slice = Slice::parse(context.remove_arguments(), &context.global_state.printer())?;
    let s = context.this.list()?;
    let to = cfg.to.unwrap_or(s.len());

    if to < cfg.from {
        return command_error("From larger than to.");
    }
    if to > s.len() {
        return command_error("Tried to slice beyond end of `list`.");
    }
    context.output.send(s.slice(cfg.from, to)?.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::argument::SwitchStyle;
    use crate::lang::ast::source::{Source, SourceType};
    use std::sync::Arc;

    fn list_receiver(element_type: ValueType) -> Option<ArgumentValue> {
        Some(ArgumentValue::Type(ValueType::list(
            element_type,
        )))
    }

    fn named_arg(name: &'static str, value: ArgumentValue) -> ValidationArgument {
        ValidationArgument {
            argument_type: Some(name.to_string()),
            switch_style: SwitchStyle::None,
            value,
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    fn typed_arg(t: ValueType) -> ValidationArgument {
        ValidationArgument {
            argument_type: None,
            switch_style: SwitchStyle::None,
            value: ArgumentValue::Type(t),
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    fn type_receiver(t: ValueType) -> Option<ArgumentValue> {
        Some(ArgumentValue::Value(Value::Type(Arc::new(t))))
    }

    /// A receiver that might or might not be a parametrized list type gives an unknown
    /// output: it might have any element type.
    #[test]
    fn building_on_an_unknown_receiver_is_unknown() {
        for receiver in [Some(ArgumentValue::Unknown), Some(ArgumentValue::Type(ValueType::Type))] {
            let args = vec![typed_arg(ValueType::Integer)];
            assert!(matches!(of_dynamic_output(receiver.clone(), PipeInputType::None, &args).unwrap(), Unknown));
            assert!(matches!(repeat_dynamic_output(receiver.clone(), PipeInputType::None, &args).unwrap(), Unknown));
            assert!(matches!(collect_dynamic_output(receiver, PipeInputType::None, &[]).unwrap(), Unknown));
        }
    }

    #[test]
    fn building_on_a_parametrized_or_bare_list_type() {
        let args = vec![typed_arg(ValueType::Integer), typed_arg(ValueType::Integer)];
        let strings = type_receiver(ValueType::list(ValueType::String));
        let anys = type_receiver(ValueType::list(ValueType::Any));
        let bare = type_receiver(ValueType::List(None));
        assert!(of_dynamic_output(strings.clone(), PipeInputType::None, &args).is_err());
        assert!(repeat_dynamic_output(strings.clone(), PipeInputType::None, &args).is_err());
        match collect_dynamic_output(strings, PipeInputType::None, &[]).unwrap() {
            Known(t) => assert_eq!(t, ValueType::list(ValueType::String)),
            other => panic!("expected Known, got {:?}", other),
        }
        match repeat_dynamic_output(anys, PipeInputType::None, &args).unwrap() {
            Known(t) => assert_eq!(t, ValueType::list(ValueType::Any)),
            other => panic!("expected Known, got {:?}", other),
        }
        match of_dynamic_output(bare.clone(), PipeInputType::None, &args).unwrap() {
            Known(t) => assert_eq!(t, ValueType::list(ValueType::Any)),
            other => panic!("expected Known, got {:?}", other),
        }
        assert!(matches!(repeat_dynamic_output(bare, PipeInputType::None, &args).unwrap(), Unknown));
    }

    #[test]
    fn push_accepts_matching_elements() {
        let args = vec![typed_arg(ValueType::Integer), typed_arg(ValueType::Integer)];
        match push_dynamic_output(list_receiver(ValueType::Integer), PipeInputType::None, &args)
            .unwrap()
        {
            OutputType::Known(ValueType::List(Some(t))) => assert_eq!(*t, ValueType::Integer),
            other => panic!("expected Known(List(Integer)), got {:?}", other),
        }
    }

    #[test]
    fn push_rejects_a_mismatched_element() {
        let args = vec![typed_arg(ValueType::Integer), typed_arg(ValueType::String)];
        assert!(
            push_dynamic_output(list_receiver(ValueType::Integer), PipeInputType::None, &args)
                .is_err()
        );
    }

    #[test]
    fn push_on_an_untyped_list_accepts_anything() {
        let args = vec![typed_arg(ValueType::Integer), typed_arg(ValueType::String)];
        assert!(
            push_dynamic_output(list_receiver(ValueType::Any), PipeInputType::None, &args).is_ok()
        );
    }

    #[test]
    fn setitem_rejects_a_mismatched_value() {
        let args = vec![
            typed_arg(ValueType::Integer),
            named_arg("value", ArgumentValue::Type(ValueType::String)),
        ];
        assert!(
            setitem_dynamic_output(list_receiver(ValueType::Integer), PipeInputType::None, &args)
                .is_err()
        );
    }

    #[test]
    fn insert_rejects_a_mismatched_value() {
        let args = vec![
            typed_arg(ValueType::Integer),
            named_arg("value", ArgumentValue::Type(ValueType::String)),
        ];
        assert!(
            insert_dynamic_output(list_receiver(ValueType::Integer), PipeInputType::None, &args)
                .is_err()
        );
    }

    #[test]
    fn remove_specializes_output_to_the_element_type() {
        match remove_dynamic_output(list_receiver(ValueType::String), PipeInputType::None, &[])
            .unwrap()
        {
            OutputType::Known(ValueType::String) => {}
            other => panic!("expected Known(String), got {:?}", other),
        }
    }

    #[test]
    fn getitem_specializes_output_to_the_element_type() {
        match getitem_dynamic_output(list_receiver(ValueType::String), PipeInputType::None, &[])
            .unwrap()
        {
            OutputType::Known(ValueType::String) => {}
            other => panic!("expected Known(String), got {:?}", other),
        }
    }

    #[test]
    fn pop_and_peek_specialize_output_to_the_element_type() {
        match pop_or_peek_dynamic_output(list_receiver(ValueType::Float), PipeInputType::None, &[])
            .unwrap()
        {
            OutputType::Known(ValueType::Float) => {}
            other => panic!("expected Known(Float), got {:?}", other),
        }
    }

    #[test]
    fn pop_and_peek_are_unknown_when_the_receiver_is_unresolved() {
        match pop_or_peek_dynamic_output(None, PipeInputType::None, &[]).unwrap() {
            OutputType::Unknown => {}
            other => panic!("expected Unknown, got {:?}", other),
        }
    }
}
