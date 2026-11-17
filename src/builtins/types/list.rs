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
use crate::lang::{command::Command, data::list::List, value::ValueType};
use crate::util::replace::Replace;
use ordered_map::OrderedMap;
use signature::signature;
use std::clone::Clone;
use std::sync::OnceLock;

/// The receiver's own element type, when it's a statically-known, parametrized
/// `List(T)` -- `List(Any)` (an untyped list) is included too, for the same reason
/// `receiver_dict_types` (`dict.rs`) includes `Dict(Any, Any)`.
fn receiver_list_element_type(receiver: &Option<ArgumentValue>) -> Option<ValueType> {
    match receiver {
        Some(ArgumentValue::Type(ValueType::List(t))) => Some(t.as_ref().clone()),
        Some(ArgumentValue::Value(Value::List(l))) => Some(l.element_type()),
        _ => None,
    }
}

/// One `ValidationArgument`'s own statically-known type, if any -- same shape as
/// `dict::argument_value_type`.
fn argument_value_type(value: &ArgumentValue) -> Option<ValueType> {
    match value {
        ArgumentValue::Value(v) => Some(v.value_type()),
        ArgumentValue::Type(t) => Some(t.clone()),
        ArgumentValue::Unknown => None,
    }
}

/// Resolves one argument, by name or by its position among unnamed arguments --
/// same shape as `dict::find_argument`.
fn find_argument<'a>(
    arguments: &'a [ValidationArgument],
    field_name: &str,
    positional_index: usize,
) -> Option<&'a ValidationArgument> {
    let mut seen = 0usize;
    for arg in arguments {
        let is_this_one = match &arg.argument_type {
            Some(name) => name == field_name,
            None => {
                let matched = seen == positional_index;
                seen += 1;
                matched
            }
        };
        if is_this_one {
            return Some(arg);
        }
    }
    None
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
            if !element_type.is_compatible_with(&actual) {
                return value_arg.error(format!(
                    "Invalid argument type, tried to use a value of type `{}` in a list of `{}`.",
                    actual, element_type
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
    short = "Create a list containing the same value multiple times.",
)]
struct Repeat {
    #[description("the value to put into the list.")]
    item: Value,
    #[description("the number of times to put it in the list.")]
    times: usize,
}

fn repeat(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Repeat = Repeat::parse(context.remove_arguments(), &context.global_state.printer())?;
    let mut l = Vec::with_capacity(cfg.times as usize);
    for _i in 0..cfg.times {
        l.push(cfg.item.clone());
    }
    context
        .output
        .send(List::new(cfg.item.value_type(), l).into())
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
        ValueType::List(c) => match *c {
            ValueType::Any => {
                let cfg: Call =
                    Call::parse(context.remove_arguments(), &context.global_state.printer())?;
                context
                    .output
                    .send(ValueType::List(Box::new(cfg.value_type)).into())
            }
            c => {
                if context.arguments.is_empty() {
                    context
                        .output
                        .send(ValueType::List(Box::from(c)).into())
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
    output = Known(ValueType::List(Box::from(ValueType::Any))),
    short = "Create a new list containing the supplied elements.",
)]
struct Of {
    #[description("the elements of the new list.")]
    #[unnamed()]
    values: Vec<Value>,
}

fn of(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Of = Of::parse(context.remove_arguments(), &context.global_state.printer())?;
    match cfg.values.len() {
        0 => command_error("Expected at least one argument."),
        _ => context
            .output
            .send(List::new_without_type(cfg.values).into()),
    }
}

#[signature(
    types.list.collect,
    can_block = true,
    output = Known(ValueType::List(Box::from(ValueType::Any))),
    short = "Create a new list by reading a column from the input.",
    long = "Input must be a table stream (or table) piped in. `column` picks which column",
    long = "becomes the list's elements, so it works directly on a multi-column table with no",
    long = "need to `select` the column out first. If `column` is omitted, the input must",
    long = "have exactly one column, which is then used.",
    example = "seq 1 4 | select id={$value} name={\"item-{}\".format ($value)} | $list.collect column=name",
    example = "seq 1 4 | select name={\"item-{}\".format ($value)} | $list.collect",
)]
struct Collect {
    #[description("the name of the column to read from the input; required unless the input has exactly one column.")]
    column: Option<String>,
}

fn collect_internal(
    mut input: Stream,
    idx: usize,
    value_type: ValueType,
    output: ValueSender,
) -> CrushResult<()> {
    let mut lst = Vec::new();
    while let Some(row) = input.next_row()? {
        lst.push(Vec::from(row).replace(idx, Value::Empty));
    }

    output.send(List::new(value_type, lst).into())
}

fn collect(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Collect = Collect::parse(context.remove_arguments(), &context.global_state.printer())?;
    let input = context.input_stream()?;
    let input_type = input.types().to_vec();
    match (input_type.len(), cfg.column) {
        (_, Some(name)) => match input_type.as_slice().find(&name) {
            Ok(idx) => collect_internal(
                input,
                idx,
                input_type[idx].cell_type.clone(),
                context.output,
            ),
            _ => data_error(format!("No column named `{}` could be found.", name)),
        },

        (1, None) => collect_internal(input, 0, input_type[0].cell_type.clone(), context.output),

        _ => data_error(
            "Expected either input with exactly one column or an argument specifying which column to pick.",
        ),
    }
}

#[signature(
    types.list.new,
    can_block = false,
    output = Known(ValueType::List(Box::from(ValueType::Any))),
    short = "Create a new list with the specified element type.",
    example = "l := ((list string).new)",
)]
struct New {}

fn new(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    match context.this.r#type()? {
        ValueType::List(t) => context.output.send(List::new(*t, []).into()),
        _ => command_error("Expected `this` to be a list type."),
    }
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
                    if !t.is_compatible_with(&actual) {
                        return arg.error(format!(
                            "Invalid element type, tried to push en element of type `{}` into a list of `{}`.",
                            actual, t
                        ));
                    }
                }
            }
        }
    }
    Ok(Known(ValueType::List(Box::new(
        element_type.unwrap_or(ValueType::Any),
    ))))
}

#[signature(
    types.list.push,
    can_block = false,
    output = Known(ValueType::List(Box::from(ValueType::Any))),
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

    for el in &cfg.values {
        if el.value_type() != l.element_type() && l.element_type() != ValueType::Any {
            return command_error(format!(
                "Invalid element type, tried to push en element of type `{}` into a list of `{}`.",
                el.value_type().to_string(),
                l.element_type().to_string()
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
        Some(t) => Known(ValueType::List(Box::new(t))),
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
    output = Known(ValueType::List(Box::from(ValueType::Any))),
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
        Some(ArgumentValue::Type(ValueType::List(Box::new(
            element_type,
        ))))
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

    #[test]
    fn push_accepts_matching_elements() {
        let args = vec![typed_arg(ValueType::Integer), typed_arg(ValueType::Integer)];
        match push_dynamic_output(list_receiver(ValueType::Integer), PipeInputType::None, &args)
            .unwrap()
        {
            OutputType::Known(ValueType::List(t)) => assert_eq!(*t, ValueType::Integer),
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
