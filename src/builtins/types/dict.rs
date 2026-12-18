use crate::lang::any_str::AnyStr;
use crate::data::table::ColumnVec;
use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::Command;
use crate::lang::command::OutputType::{Known, Unknown};
use crate::lang::command::{OutputType, PipeInputType};
use crate::lang::errors::{CrushResult, argument_error, command_error};
use crate::lang::ordered_string_map::OrderedStringMap;
use crate::lang::state::argument_vector::ArgumentVector;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::this::This;
use crate::lang::value::Value;
use crate::lang::value::value_type::ValueTypeExt;
use crate::lang::data::list::infer_element_type;
use crate::lang::{data::dict::Dict, value::ValueType};
use crate::util::replace::Replace;
use itertools::Itertools;
use ordered_map::{Entry, OrderedMap};
use signature::signature;
use std::collections::HashSet;
use std::sync::OnceLock;

use super::validation_argument::{argument_value_type, find_argument};

/// The receiver's own key/value types, when it's a statically-known, parametrized
/// `Dict(K, V)` -- `Dict(Any, Any)` (an untyped dict) is included too, since
/// `is_compatible_with` already treats `Any` as accepting anything, so there's no
/// need to special-case it away here.
fn receiver_dict_types(receiver: &Option<ArgumentValue>) -> Option<(ValueType, ValueType)> {
    match receiver {
        Some(ArgumentValue::Type(t @ ValueType::Dict(_))) => {
            t.dict_types().map(|(k, v)| (k.clone(), v.clone()))
        }
        Some(ArgumentValue::Value(Value::Dict(d))) => Some((d.key_type(), d.value_type())),
        _ => None,
    }
}

/// Checks one `key`-named/positional argument against the dict's own key type,
/// whenever both the receiver's key type and the argument's own type are statically
/// known. Shared by every method here that takes a `key` -- `__setitem__`,
/// `__getitem__`, `contains`, and `remove` -- none of which currently check the
/// key's type ahead of time; `get`/`contains`/`remove` don't even check it at
/// runtime (a wrong-typed key just silently never matches, rather than erroring),
/// so this closes a real, previously-silent gap for those three specifically, not
/// just an earlier version of `Dict::insert`'s own existing runtime check.
fn check_key_argument(
    key_type: &ValueType,
    arguments: &[ValidationArgument],
) -> CrushResult<()> {
    if let Some(key_arg) = find_argument(arguments, "key", 0) {
        if let Some(actual) = argument_value_type(&key_arg.value) {
            if !key_type.may_accept(&actual) {
                return key_arg.error(format!(
                    "Invalid key type, expected `{}`, got `{}`.",
                    key_type.brief(),
                    actual.brief()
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
        Call::declare_method(&mut res);
        CloneCmd::declare_method(&mut res);
        Clear::declare_method(&mut res);
        KeyType::declare_method(&mut res);
        ValueTypeMethod::declare_method(&mut res);
        Of::declare_method(&mut res);
        Join::declare_method(&mut res);
        New::declare_method(&mut res);
        Collect::declare_method(&mut res);
        Remove::declare_method(&mut res);
        Contains::declare_method(&mut res);
        SetItem::declare_method(&mut res);
        GetItem::declare_method(&mut res);

        res
    })
}

#[signature(
    types.dict.__call__,
    can_block = false,
    output = Known(ValueType::Type),
    short = "Returns a dict type parametrized with the specified key and value types.",
)]
struct Call {
    #[description("the type of the keys in the dict.")]
    key_type: ValueType,
    #[description("the type of the values in the dict.")]
    value_type: ValueType,
}

fn __call__(mut context: CommandContext) -> CrushResult<()> {
    match context.this.r#type()? {
        ValueType::Dict(types) => match types {
            None => {
                let cfg: Call =
                    Call::parse(context.remove_arguments(), &context.global_state.printer())?;
                if !cfg.key_type.is_hashable() {
                    return command_error(format!(
                        "Tried to create a `dict` subtype with the key type `{}`, which is not hashable.",
                        cfg.key_type
                    ));
                }
                context.output.send(
                    ValueType::dict(cfg.key_type, cfg.value_type).into(),
                )
            }
            Some(types) => {
                if context.arguments.is_empty() {
                    context
                        .output
                        .send(ValueType::Dict(Some(types)).into())
                } else {
                    command_error("Tried to set subtype on a `dict` that already has a subtype.")
                }
            }
        },
        _ => command_error("Invalid `this`, expected type `dict`."),
    }
}

#[signature(
    types.dict.new,
    can_block = false,
    output = Known(ValueType::dict(ValueType::Any, ValueType::Any)),
    dynamic_output = new_dynamic_output,
    short = "Create an empty new dict.",
    long = "This method takes no arguments, but must not be called on the unparametrized `$dict`,",
    long = "which names no key or value type. Call it on a parametrized dict type, like",
    long = "`$dict($string, $string)`; for an empty dict that can hold anything, use",
    long = "`$dict($any, $any).new()`.",
    example = "$my_dict := $dict($string, $integer).new()",
)]
struct New {}

/// The error for `.new` called on the unparametrized `$dict`.
const NEW_ON_BARE_DICT: &str =
    "`$dict` has no key or value type, so it can't make a dict. Give them, e.g. `$dict($any, $any).new()`.";

fn new(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    let t = context.this.r#type()?;
    if let ValueType::Dict(None) = t {
        return command_error(NEW_ON_BARE_DICT);
    }
    if let ValueType::Dict(Some((key_type, value_type))) = t {
        if !key_type.is_hashable() {
            command_error(format!(
                "Tried to create a `dict` instance with the key type `{}`, which is not hashable.",
                key_type
            ))
        } else {
            context
                .output
                .send(Dict::new(*key_type, *value_type)?.into())
        }
    } else {
        command_error("Expected a dict type as this value.")
    }
}

/// `new`'s own `dynamic_output`: a dict of the receiver's key and value types, when the
/// receiver is a known dict type with a hashable key type (`$($(dict $string $integer).new)`).
fn new_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    _arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    Ok(match receiver {
        Some(ArgumentValue::Value(Value::Type(t))) => match &*t {
            ValueType::Dict(None) => return command_error(NEW_ON_BARE_DICT),
            ValueType::Dict(Some((k, _))) if k.is_hashable() => Known((*t).clone()),
            _ => OutputType::Unknown,
        },
        _ => OutputType::Unknown,
    })
}

/// What validation knows of the receiver of a method that builds a dict from a dict
/// type (`of`, `collect`).
enum StaticReceiver {
    /// Not a parametrized dict type (the bare `$dict`, or no receiver): the key and value
    /// types are inferred, as at run time.
    Inferring,
    /// The parametrized dict type of these key and value types.
    Declared(ValueType, ValueType),
    /// Not statically known, so it might be either.
    Unknown,
}

fn static_receiver(receiver: &Option<ArgumentValue>) -> StaticReceiver {
    match receiver {
        None => StaticReceiver::Inferring,
        Some(ArgumentValue::Value(this)) => match declared_dict_types(&Some(this.clone())) {
            Some((k, v)) => StaticReceiver::Declared(k, v),
            None => StaticReceiver::Inferring,
        },
        // A value of a known type other than `type` can't be a dict type.
        Some(ArgumentValue::Type(t)) if *t != ValueType::Type && !matches!(t, ValueType::Any | ValueType::OneOf(_)) => {
            StaticReceiver::Inferring
        }
        Some(_) => StaticReceiver::Unknown,
    }
}

/// `of`'s own `dynamic_output`: mirrors `fn of`'s own runtime parsing and type-
/// inference exactly -- named arguments (`a=1 b=2`) give a `Dict(String, V)`, with
/// `V` the single value type everyone agrees on or `Any` otherwise; unnamed
/// arguments (`1 a 2 b`) must come in an even count, alternating key/value, with the
/// key type required to agree (a real, statically-detectable error otherwise,
/// matching `fn of`'s own "Multiple key types specified in `dict`") and the value
/// type following the same agree-or-`Any` rule. Mixing both, or giving neither, is
/// also a real error here, matching `fn of`'s own checks. Falls back to `Unknown`
/// the moment any one argument's own type isn't statically known -- `of`'s own
/// arguments are overwhelmingly literals in practice, unlike most other dict/list
/// constructors this session, so this is expected to fire often, not just in tests.
///
/// Called on a known parametrized dict type, the output is exactly that type instead,
/// with every key and value whose type is statically known checked against it (see
/// `fn of`). Called on a receiver that might be either (not statically known), the
/// output is unknown.
fn dict_of_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let has_named = arguments.iter().any(|a| a.argument_type.is_some());
    let has_unnamed = arguments.iter().any(|a| a.argument_type.is_none());

    if has_named && has_unnamed {
        return command_error("Cannot specify both elements and values.");
    }

    match static_receiver(&receiver) {
        StaticReceiver::Inferring => {}
        StaticReceiver::Unknown => return Ok(Unknown),
        StaticReceiver::Declared(key_type, value_type) => {
            if arguments.len() % 2 == 1 && has_unnamed {
                return command_error("Expected an even number of arguments");
            }
            for (idx, arg) in arguments.iter().enumerate() {
                let (expected, what) = match &arg.argument_type {
                    Some(name) => {
                        if !key_type.may_accept(&ValueType::String) {
                            return arg.error(format!(
                                "Key `{}` doesn't fit the dict: expected `{}`, got `string`.",
                                name,
                                key_type.brief(),
                            ));
                        }
                        (&value_type, format!("Value `{}`", name))
                    }
                    None if idx % 2 == 0 => (&key_type, format!("Key {}", idx / 2)),
                    None => (&value_type, format!("Value {}", idx / 2)),
                };
                if let Some(actual) = argument_value_type(&arg.value) {
                    if !expected.may_accept(&actual) {
                        return arg.error(format!(
                            "{} doesn't fit the dict: expected `{}`, got `{}`.",
                            what,
                            expected.brief(),
                            actual.brief()
                        ));
                    }
                }
            }
            return Ok(Known(ValueType::dict(key_type, value_type)));
        }
    }

    if arguments.is_empty() {
        return command_error("No values specified.");
    }

    if has_named {
        let mut value_types: Vec<ValueType> = Vec::new();
        for arg in arguments {
            match argument_value_type(&arg.value) {
                Some(t) => {
                    if !value_types.contains(&t) {
                        value_types.push(t);
                    }
                }
                None => return Ok(Unknown),
            }
        }
        let value_type = if value_types.len() == 1 {
            value_types.into_iter().next().unwrap()
        } else {
            ValueType::Any
        };
        return Ok(Known(ValueType::dict(ValueType::String, value_type)));
    }

    if arguments.len() % 2 == 1 {
        return command_error("Expected an even number of arguments");
    }
    let mut key_types: Vec<ValueType> = Vec::new();
    let mut value_types: Vec<ValueType> = Vec::new();
    for (idx, arg) in arguments.iter().enumerate() {
        let t = match argument_value_type(&arg.value) {
            Some(t) => t,
            None => return Ok(Unknown),
        };
        let bucket = if idx % 2 == 0 { &mut key_types } else { &mut value_types };
        if !bucket.contains(&t) {
            bucket.push(t);
        }
    }
    if key_types.len() != 1 {
        return command_error("Multiple key types specified in `dict`.");
    }
    let key_type = key_types.into_iter().next().unwrap();
    let value_type = if value_types.len() == 1 {
        value_types.into_iter().next().unwrap()
    } else {
        ValueType::Any
    };
    Ok(Known(ValueType::dict(key_type, value_type)))
}

#[signature(
    types.dict.of,
    can_block = false,
    output = Unknown,
    dynamic_output = dict_of_dynamic_output,
    short = "Create a new dict with the specified elements.",
    long = "If the keys are strings, you can provide the elements as named arguments. Otherwise, you must provide them as a list of alternating keys and values.",
    long = "",
    long = "You must not mix named and unnamed arguments.",
    long = "",
    long = "Called on the unparametrized `$dict`, the key and value types are inferred from the",
    long = "elements: the keys must all have the same type, and the value type is the type the",
    long = "values all share, or `$any` if they differ. A dict literal (`{a: 1, b: 2}`) is the",
    long = "same as this. Called on a parametrized dict type, the new dict has exactly that type,",
    long = "and every key and value must fit it (named arguments' keys are strings); there, no",
    long = "elements at all gives an empty dict.",
    example = "# Create a dict with the keys 1, 2, and 3, and the corresponding values a, b, and c.",
    example = "$by_number := $($dict.of 1 a 2 b 3 c)",
    example = "# Create a dict with the keys a, b, and c, and the corresponding values 1, 2, and 3.",
    example = "$by_name := $($dict.of a=1 b=2 c=3)",
    example = "# Create a dict of type `dict $string $any`, though every value is an integer.",
    example = "$d := $dict($string, $any).of(a, 1, b, 2)",
)]
struct Of {
    #[unnamed()]
    #[description("alternating keys and values, for non-string keys. Must not be combined with `values`.")]
    elements: Vec<Value>,
    #[named()]
    #[description("named key/value pairs, for string keys. Must not be combined with `elements`.")]
    values: OrderedStringMap<Value>,
}

/// The key and value types of the parametrized dict type `.of` was called on, if it
/// was: then the new dict has exactly those types, rather than ones inferred from its
/// elements.
fn declared_dict_types(this: &Option<Value>) -> Option<(ValueType, ValueType)> {
    match this {
        Some(Value::Type(t)) => match &**t {
            ValueType::Dict(Some((k, v))) => Some(((**k).clone(), (**v).clone())),
            _ => None,
        },
        _ => None,
    }
}

/// `of` on a parametrized dict type: a dict of exactly `key_type` and `value_type`, every
/// key and value of which must fit them (see `ValueTypeExt::stores`). An entry is named
/// in an error by its key if `named` (given as a named argument), else by its position.
fn typed_of(
    key_type: ValueType,
    value_type: ValueType,
    pairs: impl Iterator<Item = (Value, Value)>,
    named: bool,
) -> CrushResult<Dict> {
    if !key_type.is_hashable() {
        return command_error(format!(
            "Tried to create a `dict` instance with the key type `{}`, which is not hashable.",
            key_type.brief()
        ));
    }
    let mut entries = OrderedMap::new();
    for (idx, (key, value)) in pairs.enumerate() {
        let entry = if named { format!("`{}`", key) } else { idx.to_string() };
        if let Some(reason) = key_type.store_mismatch(&key) {
            return command_error(format!("Key {} doesn't fit the dict: {}.", entry, reason));
        }
        if let Some(reason) = value_type.store_mismatch(&value) {
            return command_error(format!("Value {} doesn't fit the dict: {}.", entry, reason));
        }
        entries.insert(key, value);
    }
    Dict::new_with_data(key_type, value_type, entries)
}

fn of(mut context: CommandContext) -> CrushResult<()> {
    let declared = declared_dict_types(&context.this);
    let cfg = Of::parse(context.remove_arguments(), &context.global_state.printer())?;

    if let Some((key_type, value_type)) = declared {
        if !cfg.elements.is_empty() && !cfg.values.is_empty() {
            return command_error("Cannot specify both elements and values.");
        }
        if cfg.elements.len() % 2 == 1 {
            return command_error("Expected an even number of arguments");
        }
        let dict = if cfg.values.is_empty() {
            typed_of(key_type, value_type, cfg.elements.into_iter().tuples(), false)?
        } else {
            typed_of(
                key_type,
                value_type,
                cfg.values.into_iter().map(|(k, v)| (Value::from(k), v)),
                true,
            )?
        };
        return context.output.send(dict.into());
    }

    match (cfg.elements.is_empty(), cfg.values.is_empty()) {
        (false, false) => command_error("Cannot specify both elements and values."),
        (true, true) => command_error("No values specified."),
        (true, false) => {
            let mut entries = OrderedMap::new();
            for (key, value) in cfg.values.into_iter() {
                entries.insert(Value::from(key), value);
            }
            let value_type = infer_element_type(entries.iter().map(|(_, v)| v.value_type()));

            context
                .output
                .send(Dict::new_with_data(ValueType::String, value_type, entries)?.into())
        }
        (false, true) => {
            if cfg.elements.len() % 2 == 1 {
                command_error("Expected an even number of arguments")
            } else {
                let Some((key_type, value_type)) = Dict::infer_types(cfg.elements.iter().tuples()) else {
                    return command_error("Multiple key types specified in `dict`.");
                };
                let mut entries = OrderedMap::new();
                for (key, value) in cfg.elements.into_iter().tuples() {
                    entries.insert(key, value);
                }

                context
                    .output
                    .send(Dict::new_with_data(key_type, value_type, entries)?.into())
            }
        }
    }
}

/// `__setitem__`'s own `dynamic_output`: the output type is always `Empty`, so this
/// exists purely for the side effect of checking `key`/`value` ahead of time --
/// mirrors `Dict::insert`'s own two runtime checks.
fn setitem_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    if let Some((key_type, value_type)) = receiver_dict_types(&receiver) {
        check_key_argument(&key_type, arguments)?;
        if let Some(value_arg) = find_argument(arguments, "value", 1) {
            if let Some(actual) = argument_value_type(&value_arg.value) {
                if !value_type.may_accept(&actual) {
                    return value_arg.error(format!(
                        "Invalid value type, expected `{}`, got `{}`.",
                        value_type.brief(),
                        actual.brief()
                    ));
                }
            }
        }
    }
    Ok(Known(ValueType::Empty))
}

#[signature(
    types.dict.__setitem__,
    can_block = false,
    output = Known(ValueType::Empty),
    dynamic_output = setitem_dynamic_output,
    short = "Create a new mapping or replace an existing one.",
    example = "# Create a new dict",
    example = "$d := $($dict.of a=1 b=2)",
    example = "# Insert a new mapping",
    example = "$d[c]=3",
    example = "# Replace an existing mapping",
    example = "$d[b]=22",
)]
struct SetItem {
    #[description("the key of the value to set. Must be of the key type of this dict.")]
    key: Value,
    #[description("the new value. Must be of the value type of this dict.")]
    value: Value,
}

fn __setitem__(mut context: CommandContext) -> CrushResult<()> {
    let dict = context.this.dict()?;
    let cfg: SetItem = SetItem::parse(context.remove_arguments(), &context.global_state.printer())?;
    dict.insert(cfg.key, cfg.value)?;
    context.output.empty()
}

/// `__getitem__`'s own `dynamic_output`: checks `key` ahead of time, same as
/// `setitem_dynamic_output`. The output type stays `Any`, not `Known(V)`, even when
/// `V` is statically known -- unlike `remove`, a missing key here doesn't produce
/// nothing, it produces `Value::Empty` (see `fn __getitem__`'s own `.unwrap_or
/// (Value::Empty)`), which wouldn't actually be a `V` for most `V`, so claiming
/// `Known(V)` would be a real, if narrow, lie.
fn getitem_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    if let Some((key_type, _value_type)) = receiver_dict_types(&receiver) {
        check_key_argument(&key_type, arguments)?;
    }
    Ok(Known(ValueType::Any))
}

#[signature(
    types.dict.__getitem__,
    can_block = false,
    output = Known(ValueType::Any),
    dynamic_output = getitem_dynamic_output,
    short = "Return the value mapped to the specified key of the dict.",
    example = "# Create a new dict",
    example = "$d := $($dict.of a=1 b=2)",
    example = "# Return the value mapped to the key \"b\", which is 2",
    example = "$d[b]",
)]
struct GetItem {
    #[description("the key of the value to get. Must be of the key type of this dict.")]
    key: Value,
}

fn __getitem__(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(1)?;
    let dict = context.this.dict()?;
    let cfg: GetItem = GetItem::parse(context.remove_arguments(), &context.global_state.printer())?;
    context
        .output
        .send(dict.get(&cfg.key).unwrap_or(Value::Empty))
}

/// `contains`'s own `dynamic_output`: the output type is always `Bool`, so this
/// exists purely for the side effect of checking `key` ahead of time -- same as
/// `getitem_dynamic_output`.
fn contains_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    if let Some((key_type, _value_type)) = receiver_dict_types(&receiver) {
        check_key_argument(&key_type, arguments)?;
    }
    Ok(Known(ValueType::Bool))
}

#[signature(
    types.dict.contains,
    can_block = false,
    output = Known(ValueType::Bool),
    dynamic_output = contains_dynamic_output,
    short = "Returns whether the given key is in the dict.",
)]
struct Contains {
    #[description("the value to check. Must be of the key type of this dict.")]
    key: Value,
}

fn contains(mut context: CommandContext) -> CrushResult<()> {
    let dict = context.this.dict()?;
    let cfg: Contains =
        Contains::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.output.send(Value::Bool(dict.contains(&cfg.key)))
}

/// `remove`'s own `dynamic_output`: checks `key` ahead of time, and -- unlike
/// `__getitem__` -- can safely specialize the output type to the dict's own `V`
/// when it's statically known, since `fn remove`'s own `.map(|c| o.send(c))` sends
/// nothing at all on a miss (never a wrongly-typed `Value::Empty`).
fn remove_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    match receiver_dict_types(&receiver) {
        Some((key_type, value_type)) => {
            check_key_argument(&key_type, arguments)?;
            Ok(Known(value_type))
        }
        None => Ok(Unknown),
    }
}

#[signature(
    types.dict.remove,
    can_block = false,
    output = Unknown,
    dynamic_output = remove_dynamic_output,
    short = "Remove a mapping from the dict and return the value, or nothing if there was no value in the dict.",
)]
struct Remove {
    #[description("the value to remove. Must be of the key type of this dict.")]
    key: Value,
}

fn remove(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(1)?;
    let dict = context.this.dict()?;
    let cfg: Remove = Remove::parse(context.remove_arguments(), &context.global_state.printer())?;
    let o = context.output;
    dict.remove(&cfg.key).map(|c| o.send(c));
    Ok(())
}

#[signature(
    types.dict.len,
    can_block = false,
    output = Known(ValueType::Integer),
    short = "The number of mappings in the dict.",
)]
struct Len {}

fn len(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    context
        .output
        .send(Value::Integer(context.this.dict()?.len() as i128))
}

/// Shared by `clear`/`clone`'s own `dynamic_output`: both simply send the receiver
/// itself (`clear`) or a copy of it (`clone`), so the output is always exactly the
/// receiver's own `Dict(K, V)` when it's statically known.
fn echo_receiver_dict_type(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    _arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    Ok(match receiver_dict_types(&receiver) {
        Some((key_type, value_type)) => {
            Known(ValueType::dict(key_type, value_type))
        }
        None => Unknown,
    })
}

#[signature(
    types.dict.clear,
    can_block = false,
    output = Unknown,
    dynamic_output = echo_receiver_dict_type,
    short = "Remove all mappings from this dict.",
)]
struct Clear {}

fn clear(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    let d = context.this.dict()?;
    d.clear();
    context.output.send(d.into())
}

#[signature(
    types.dict.clone,
    can_block = false,
    output = Unknown,
    dynamic_output = echo_receiver_dict_type,
    short = "Create a new dict with the same set of mappings as this one.",
)]
struct CloneCmd {}

fn clone(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    let d = context.this.dict()?;
    context.output.send(d.copy().into())
}

#[signature(
    types.dict.empty,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "True if there are no mappings in the dict.",
)]
struct Empty {}

fn empty(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    context
        .output
        .send(Value::Bool(context.this.dict()?.len() == 0))
}

#[signature(
    types.dict.key_type,
    can_block = false,
    output = Known(ValueType::Type),
    short = "The type of the keys in this dict.",
)]
struct KeyType {}

fn key_type(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    context
        .output
        .send(context.this.dict()?.key_type().into())
}

#[signature(
    types.dict.value_type,
    can_block = false,
    output = Known(ValueType::Type),
    short = "The type of the values in this dict.",
)]
struct ValueTypeMethod {}

fn value_type(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    context
        .output
        .send(context.this.dict()?.value_type().into())
}

#[signature(
    types.dict.collect,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::dict(ValueType::Any, ValueType::Any)),
    dynamic_output = collect_dynamic_output,
    short = "Create a new dict by reading the specified columns from the input.",
    long = "Input must be a table stream (or table) piped in, with at least the two named",
    long = "columns. Every row becomes one key/value pair: `key_column`'s value in that row",
    long = "becomes the dict key, `value_column`'s value becomes the value mapped to it. If",
    long = "the same key appears in more than one row, the last row wins.",
    long = "",
    long = "Called on the unparametrized `$dict`, the key and value types are the columns' types.",
    long = "Called on a parametrized dict type, the dict has exactly that type, and every key and",
    long = "value must fit it.",
    example = "seq 1 4 | select id={$value} name={\"item-{}\".format ($value)} | $dict.collect key_column=id value_column=name",
)]
struct Collect {
    #[description("the name of the column to use as key.")]
    key_column: String,
    #[description("the name of the column to use as value.")]
    value_column: String,
}

/// `collect`'s own `dynamic_output`: called on a known parametrized dict type, a dict of
/// exactly that type; on the bare `$dict`, a dict of some key and value types; on a
/// receiver that isn't statically known, unknown.
fn collect_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    _arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    Ok(match static_receiver(&receiver) {
        StaticReceiver::Inferring => Known(ValueType::dict(ValueType::Any, ValueType::Any)),
        StaticReceiver::Declared(k, v) => Known(ValueType::dict(k, v)),
        StaticReceiver::Unknown => Unknown,
    })
}

fn collect(mut context: CommandContext) -> CrushResult<()> {
    let declared = declared_dict_types(&context.this);
    let cfg: Collect = Collect::parse(context.remove_arguments(), context.global_state.printer())?;
    let mut input = context.input_stream()?;
    let input_type = input.types().to_vec();
    let mut res = OrderedMap::new();
    match (
        input_type.as_slice().find(&cfg.key_column),
        input_type.as_slice().find(&cfg.value_column),
    ) {
        (Ok(key_idx), Ok(value_idx)) => {
            let mut pairs = Vec::new();
            while let Some(row) = input.next_row()? {
                let mut row = Vec::from(row);
                pairs.push((row.replace(key_idx, Value::Empty), row.replace(value_idx, Value::Empty)));
            }
            let dict = match declared {
                Some((key_type, value_type)) => typed_of(key_type, value_type, pairs.into_iter(), false)?,
                None => {
                    for (key, value) in pairs {
                        res.insert(key, value);
                    }
                    Dict::new_with_data(
                        input_type[key_idx].cell_type.clone(),
                        input_type[value_idx].cell_type.clone(),
                        res,
                    )?
                }
            };
            context.output.send(dict.into())
        }
        _ => argument_error("Columns not found", &context.arguments[0].source),
    }
}

/// `join`'s own `dynamic_output`: mirrors `fn join`'s own runtime schema-agreement
/// check exactly (same shape as `union`'s own dynamic_output) -- the receiver (if
/// any) plus every `dicts` argument must all statically resolve to a real `Dict`
/// type (falling back to `Unknown` the moment any one doesn't, or when there's
/// nothing to join at all), then every key type found must agree (a real,
/// statically-detectable error otherwise, matching `fn join`'s own "Multiple key
/// types specified in dict"), while the value type falls back to `Any` when they
/// don't all agree -- `fn join` already tolerates mismatched value types at runtime.
fn dict_join_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let mut types: Vec<(ValueType, ValueType)> = Vec::new();
    if let Some(t) = receiver_dict_types(&receiver) {
        types.push(t);
    }
    for arg in arguments {
        match receiver_dict_types(&Some(arg.value.clone())) {
            Some(t) => types.push(t),
            None => return Ok(Unknown),
        }
    }
    if types.is_empty() {
        return Ok(Unknown);
    }

    let mut key_types: Vec<ValueType> = Vec::new();
    let mut value_types: Vec<ValueType> = Vec::new();
    for (k, v) in types {
        if !key_types.contains(&k) {
            key_types.push(k);
        }
        if !value_types.contains(&v) {
            value_types.push(v);
        }
    }

    if key_types.len() != 1 {
        return command_error("Multiple key types specified in dict");
    }
    let key_type = key_types.into_iter().next().unwrap();
    let value_type = if value_types.len() == 1 {
        value_types.into_iter().next().unwrap()
    } else {
        ValueType::Any
    };
    Ok(Known(ValueType::dict(key_type, value_type)))
}

#[signature(
    types.dict.join,
    can_block = false,
    output = Unknown,
    dynamic_output = dict_join_dynamic_output,
    short = "Create a new dict by merging this dict with the given dicts, keeping the first value seen for any duplicate key.",
)]
struct Join {
    #[description("the dict instances to join.")]
    #[unnamed()]
    dicts: Vec<Dict>,
}

fn join(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Join = Join::parse(context.remove_arguments(), context.global_state.printer())?;
    let mut dicts = cfg.dicts;

    if let Some(Value::Dict(this)) = context.this {
        dicts.insert(0, this.copy());
    }
    let mut key_types = HashSet::new();
    let mut value_types = HashSet::new();

    let mut out = OrderedMap::new();

    for d in dicts.into_iter() {
        key_types.insert(d.key_type());
        value_types.insert(d.value_type());
        for e in d.elements() {
            match out.entry(e.0) {
                Entry::Occupied(_) => {}
                Entry::Vacant(v) => v.insert(e.1),
            }
        }
    }

    if key_types.len() != 1 {
        command_error("Multiple key types specified in dict")
    } else {
        let key_type = key_types.drain().next().unwrap();
        let value_type = if value_types.len() == 1 {
            value_types.drain().next().unwrap()
        } else {
            ValueType::Any
        };

        context
            .output
            .send(Dict::new_with_data(key_type, value_type, out)?.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::argument::SwitchStyle;
    use crate::lang::ast::source::{Source, SourceType};
    use std::sync::Arc;

    fn dict_receiver(key_type: ValueType, value_type: ValueType) -> Option<ArgumentValue> {
        Some(ArgumentValue::Type(ValueType::dict(key_type, value_type)))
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
    fn setitem_accepts_a_matching_key_and_value() {
        let args = vec![
            named_arg("key", ArgumentValue::Type(ValueType::String)),
            named_arg("value", ArgumentValue::Type(ValueType::Integer)),
        ];
        assert!(
            setitem_dynamic_output(
                dict_receiver(ValueType::String, ValueType::Integer),
                PipeInputType::None,
                &args
            )
            .is_ok()
        );
    }

    #[test]
    fn setitem_rejects_a_mismatched_key() {
        let args = vec![
            named_arg("key", ArgumentValue::Type(ValueType::Integer)),
            named_arg("value", ArgumentValue::Type(ValueType::Integer)),
        ];
        assert!(
            setitem_dynamic_output(
                dict_receiver(ValueType::String, ValueType::Integer),
                PipeInputType::None,
                &args
            )
            .is_err()
        );
    }

    #[test]
    fn setitem_rejects_a_mismatched_value() {
        let args = vec![
            named_arg("key", ArgumentValue::Type(ValueType::String)),
            named_arg("value", ArgumentValue::Type(ValueType::String)),
        ];
        assert!(
            setitem_dynamic_output(
                dict_receiver(ValueType::String, ValueType::Integer),
                PipeInputType::None,
                &args
            )
            .is_err()
        );
    }

    #[test]
    fn setitem_on_an_untyped_dict_accepts_anything() {
        let args = vec![
            named_arg("key", ArgumentValue::Type(ValueType::Integer)),
            named_arg("value", ArgumentValue::Type(ValueType::String)),
        ];
        assert!(
            setitem_dynamic_output(
                dict_receiver(ValueType::Any, ValueType::Any),
                PipeInputType::None,
                &args
            )
            .is_ok()
        );
    }

    #[test]
    fn getitem_rejects_a_mismatched_key_positionally() {
        let args = vec![typed_arg(ValueType::Integer)];
        assert!(
            getitem_dynamic_output(
                dict_receiver(ValueType::String, ValueType::Integer),
                PipeInputType::None,
                &args
            )
            .is_err()
        );
    }

    #[test]
    fn getitem_output_stays_any_even_when_value_type_is_known() {
        let args = vec![typed_arg(ValueType::String)];
        match getitem_dynamic_output(
            dict_receiver(ValueType::String, ValueType::Integer),
            PipeInputType::None,
            &args,
        )
        .unwrap()
        {
            OutputType::Known(ValueType::Any) => {}
            other => panic!("expected Known(Any), got {:?}", other),
        }
    }

    #[test]
    fn contains_rejects_a_mismatched_key() {
        let args = vec![typed_arg(ValueType::Integer)];
        assert!(
            contains_dynamic_output(
                dict_receiver(ValueType::String, ValueType::Integer),
                PipeInputType::None,
                &args
            )
            .is_err()
        );
    }

    #[test]
    fn remove_rejects_a_mismatched_key() {
        let args = vec![typed_arg(ValueType::Integer)];
        assert!(
            remove_dynamic_output(
                dict_receiver(ValueType::String, ValueType::Integer),
                PipeInputType::None,
                &args
            )
            .is_err()
        );
    }

    #[test]
    fn remove_specializes_output_to_the_value_type() {
        let args = vec![typed_arg(ValueType::String)];
        match remove_dynamic_output(
            dict_receiver(ValueType::String, ValueType::Integer),
            PipeInputType::None,
            &args,
        )
        .unwrap()
        {
            OutputType::Known(ValueType::Integer) => {}
            other => panic!("expected Known(Integer), got {:?}", other),
        }
    }

    #[test]
    fn remove_is_unknown_when_the_receiver_is_unresolved() {
        let args = vec![typed_arg(ValueType::String)];
        match remove_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Unknown => {}
            other => panic!("expected Unknown, got {:?}", other),
        }
    }

    fn dict_type(k: ValueType, v: ValueType) -> ValueType {
        ValueType::dict(k, v)
    }

    #[test]
    fn join_resolves_schema_agreement() {
        let receiver = dict_receiver(ValueType::String, ValueType::Integer);
        let args = vec![typed_arg(dict_type(ValueType::String, ValueType::Integer))];
        match dict_join_dynamic_output(receiver, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::Dict(Some((k, v)))) => {
                assert_eq!(*k, ValueType::String);
                assert_eq!(*v, ValueType::Integer);
            }
            other => panic!("expected Known(Dict), got {:?}", other),
        }
    }

    #[test]
    fn join_rejects_mismatched_key_types() {
        let receiver = dict_receiver(ValueType::String, ValueType::Integer);
        let args = vec![typed_arg(dict_type(ValueType::Integer, ValueType::Integer))];
        assert!(dict_join_dynamic_output(receiver, PipeInputType::None, &args).is_err());
    }

    #[test]
    fn join_falls_back_to_any_value_type_on_mismatch() {
        let receiver = dict_receiver(ValueType::String, ValueType::Integer);
        let args = vec![typed_arg(dict_type(ValueType::String, ValueType::String))];
        match dict_join_dynamic_output(receiver, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::Dict(Some((k, v)))) => {
                assert_eq!(*k, ValueType::String);
                assert_eq!(*v, ValueType::Any);
            }
            other => panic!("expected Known(Dict), got {:?}", other),
        }
    }

    #[test]
    fn join_is_unknown_when_an_argument_is_unresolved() {
        let receiver = dict_receiver(ValueType::String, ValueType::Integer);
        let args = vec![ValidationArgument {
            argument_type: None,
            switch_style: SwitchStyle::None,
            value: ArgumentValue::Unknown,
            source: Source::new(SourceType::Input, Arc::from("")),
        }];
        match dict_join_dynamic_output(receiver, PipeInputType::None, &args).unwrap() {
            OutputType::Unknown => {}
            other => panic!("expected Unknown, got {:?}", other),
        }
    }

    #[test]
    fn of_named_args_give_string_keyed_dict() {
        let args = vec![
            named_arg("a", ArgumentValue::Type(ValueType::Integer)),
            named_arg("b", ArgumentValue::Type(ValueType::Integer)),
        ];
        match dict_of_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::Dict(Some((k, v)))) => {
                assert_eq!(*k, ValueType::String);
                assert_eq!(*v, ValueType::Integer);
            }
            other => panic!("expected Known(Dict), got {:?}", other),
        }
    }

    #[test]
    fn of_named_args_fall_back_to_any_value_type_on_mismatch() {
        let args = vec![
            named_arg("a", ArgumentValue::Type(ValueType::Integer)),
            named_arg("b", ArgumentValue::Type(ValueType::String)),
        ];
        match dict_of_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::Dict(Some((k, v)))) => {
                assert_eq!(*k, ValueType::String);
                assert_eq!(*v, ValueType::Any);
            }
            other => panic!("expected Known(Dict), got {:?}", other),
        }
    }

    #[test]
    fn of_unnamed_args_alternate_key_value() {
        let args = vec![
            typed_arg(ValueType::Integer),
            typed_arg(ValueType::String),
            typed_arg(ValueType::Integer),
            typed_arg(ValueType::String),
        ];
        match dict_of_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::Dict(Some((k, v)))) => {
                assert_eq!(*k, ValueType::Integer);
                assert_eq!(*v, ValueType::String);
            }
            other => panic!("expected Known(Dict), got {:?}", other),
        }
    }

    #[test]
    fn of_rejects_mismatched_key_types_in_unnamed_form() {
        let args = vec![
            typed_arg(ValueType::Integer),
            typed_arg(ValueType::String),
            typed_arg(ValueType::String),
            typed_arg(ValueType::String),
        ];
        assert!(dict_of_dynamic_output(None, PipeInputType::None, &args).is_err());
    }

    #[test]
    fn of_rejects_odd_unnamed_argument_count() {
        let args = vec![
            typed_arg(ValueType::Integer),
            typed_arg(ValueType::String),
            typed_arg(ValueType::Integer),
        ];
        assert!(dict_of_dynamic_output(None, PipeInputType::None, &args).is_err());
    }

    #[test]
    fn of_rejects_mixed_named_and_unnamed() {
        let args = vec![
            typed_arg(ValueType::Integer),
            named_arg("a", ArgumentValue::Type(ValueType::Integer)),
        ];
        assert!(dict_of_dynamic_output(None, PipeInputType::None, &args).is_err());
    }

    #[test]
    fn of_rejects_no_arguments() {
        let args: Vec<ValidationArgument> = vec![];
        assert!(dict_of_dynamic_output(None, PipeInputType::None, &args).is_err());
    }

    #[test]
    fn of_is_unknown_when_an_argument_is_unresolved() {
        let args = vec![
            named_arg("a", ArgumentValue::Unknown),
        ];
        match dict_of_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Unknown => {}
            other => panic!("expected Unknown, got {:?}", other),
        }
    }
}
