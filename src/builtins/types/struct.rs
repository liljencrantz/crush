use crate::lang::any_str::AnyStr;
use crate::builtins::types::column_types;
use crate::lang::argument::{ArgumentValue, ValidationArgument, column_names};
use crate::lang::command::Command;
use crate::lang::command::{OutputType, PipeInputType};
use crate::lang::command::OutputType::Known;
use crate::lang::state::this::This;
use crate::lang::value::value_type::ValueTypeExt;
use types::struct_type::StructType;
use crate::lang::data::r#struct::Struct;
use crate::lang::data::table::{ColumnFormat, ColumnType, ColumnVec};
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::ordered_string_map::OrderedStringMap;
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::{Value, ValueType};
use ordered_map::OrderedMap;
use signature::signature;
use std::sync::{Arc, OnceLock};

pub fn methods() -> &'static OrderedMap<AnyStr, Command> {
    static CELL: OnceLock<OrderedMap<AnyStr, Command>> = OnceLock::new();
    CELL.get_or_init(|| {
        let mut res: OrderedMap<AnyStr, Command> = OrderedMap::new();

        Call::declare_method(&mut res);
        Of::declare_method(&mut res);
        Join::declare_method(&mut res);
        res
    })
}

#[signature(
    types.struct.of,
    can_block = false,
    dynamic_output = of_dynamic_output,
    short = "Construct a struct with the specified members.",
    long = "Unnamed arguments will be given the names _1, _2, _3, and so on.",
    long = "",
    long = "If called on a struct type with fields (e.g. `$($struct x=$float).of`), the new struct must have exactly those fields: unnamed arguments fill the fields positionally in order, then named arguments are matched by name. Each value must already be of the field's type; no conversion is done.",
    long = "",
    long = "Unlike an instance of a class created via the `class` command, a struct created via `$struct.of` has no class, and so no `__setattr__` method. The lack of a `__setattr__` method means that a \"data struct\" is immutable, though its members may potentially be modified, depending on their type.",
    example = "$struct.of foo=5 bar=\"baz\" false",
)]
#[allow(unused)]
struct Of {
    #[description("unnamed values.")]
    #[unnamed]
    unnamed: Vec<Value>,
    #[description("named values.")]
    #[named]
    named: OrderedStringMap<Value>,
}

fn of(mut context: CommandContext) -> CrushResult<()> {
    let struct_type = match context.this.take() {
        Some(Value::Type(t)) => match &*t {
            ValueType::Struct(st) if !st.is_empty() => Some(st.clone()),
            _ => None,
        },
        _ => None,
    };
    match struct_type {
        None => {
            let mut names = column_names(&context.arguments);
            let arr = names
                .drain(..)
                .zip(context.arguments)
                .map(|(name, arg)| (name, arg.value))
                .collect::<Vec<_>>();
            context.output.send(Value::Struct(Struct::new(arr, None)))
        }
        Some(st) => {
            let fields: Vec<&ColumnType> = st.fields.iter().collect();
            let mut values: Vec<Option<Value>> = vec![None; fields.len()];
            let mut next = 0;
            for arg in context.arguments {
                let idx = match &arg.argument_type {
                    None => {
                        if next >= fields.len() {
                            return command_error(format!(
                                "Too many unnamed arguments, the struct type only has {} fields",
                                fields.len()
                            ));
                        }
                        next += 1;
                        next - 1
                    }
                    Some(name) => match fields.iter().position(|f| f.name() == name) {
                        Some(i) => i,
                        None => {
                            return command_error(format!(
                                "The field `{}` is not part of the struct type",
                                name
                            ));
                        }
                    },
                };
                if values[idx].is_some() {
                    return command_error(format!(
                        "The field `{}` was given more than once",
                        fields[idx].name()
                    ));
                }
                // The result's type is derived from its values, so it is of this type
                // only if each value is stored by its field's type (`stores`: a list
                // by the element type it declares, not by what it holds right now).
                if !fields[idx].cell_type.stores(&arg.value) {
                    return command_error(format!(
                        "The field `{}` must be of type {}, but the value given was of type {}",
                        fields[idx].name(),
                        fields[idx].cell_type.brief(),
                        arg.value.value_type().brief()
                    ));
                }
                values[idx] = Some(arg.value);
            }
            let mut members = Vec::with_capacity(fields.len());
            for (field, value) in fields.iter().zip(values) {
                match value {
                    Some(v) => members.push((field.name_any().clone(), v)),
                    None => {
                        return command_error(format!(
                            "The field `{}` is missing",
                            field.name()
                        ));
                    }
                }
            }
            context.output.send(Value::Struct(Struct::new(members, None)))
        }
    }
}

fn argument_type(value: &ArgumentValue) -> ValueType {
    match value {
        ArgumentValue::Value(v) => v.value_type(),
        ArgumentValue::Type(t) => t.clone(),
        ArgumentValue::Unknown => ValueType::Any,
    }
}

fn of_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    if let Some(ArgumentValue::Value(Value::Type(t))) = &receiver {
        if let ValueType::Struct(st) = &**t {
            if !st.is_empty() {
                return Ok(Known(ValueType::Struct(st.clone())));
            }
        }
    }
    let mut taken = std::collections::HashSet::new();
    taken.insert("_".to_string());
    let mut fields = Vec::new();
    for arg in arguments {
        let base = arg.argument_type.clone().unwrap_or_else(|| "_".to_string());
        let mut name = base.clone();
        let mut idx = 1;
        while taken.contains(&name) {
            name = format!("{}{}", base, idx);
            idx += 1;
        }
        taken.insert(name.clone());
        fields.push(ColumnType::new_from_string(
            name,
            argument_type(&arg.value),
            "a member of the struct.".to_string(),
        ));
    }
    Ok(Known(ValueType::Struct(Arc::new(StructType::new(fields)))))
}

#[signature(
    types.struct.__call__,
    can_block = false,
    output = Known(ValueType::Type),
    short = "Return the struct type with the specified fields.",
    example = "$struct foo=$integer bar=$string",
)]
struct Call {
    #[description("the fields of the struct type, by name.")]
    #[named()]
    fields: OrderedStringMap<ValueType>,
}

fn __call__(mut context: CommandContext) -> CrushResult<()> {
    match context.this.r#type()? {
        ValueType::Struct(st) => {
            let cfg: Call =
                Call::parse(context.remove_arguments(), &context.global_state.printer())?;
            if cfg.fields.is_empty() {
                context.output.send(ValueType::Struct(st).into())
            } else if st.is_empty() {
                context
                    .output
                    .send(ValueType::Struct(Arc::new(StructType::new(column_types(&cfg.fields)))).into())
            } else {
                command_error("Tried to set fields on a struct type that already has fields")
            }
        }
        _ => command_error("Invalid `this`, expected type struct"),
    }
}

#[signature(
    types.struct.join,
    can_block = false,
    dynamic_output = join_dynamic_output,
    short = "Combine any number of structs into one containing all of their members.",
    long = "On a name collision between two of the given structs, the later one's member is",
    long = "renamed by appending `_2`, `_3`, and so on (repeating until the generated name is",
    long = "unique) -- the same renaming `join`, `zip` and `group` already use when combining",
    long = "columns from more than one source, applied here to struct members instead.",
    long = "",
    long = "Only each struct's own local members are used, not any inherited from a parent",
    long = "(e.g. via `class`) -- the same \"data struct\" semantics `$struct.of` itself uses.",
    example = "$struct.join $($struct.of a=1 b=2) $($struct.of b=3 c=4)",
)]
#[allow(unused)]
struct Join {
    #[description("the structs to combine.")]
    #[unnamed]
    structs: Vec<Struct>,
}

fn join_dynamic_output(
    _receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let mut columns: Vec<ColumnType> = Vec::new();
    for arg in arguments {
        match &arg.value {
            ArgumentValue::Value(Value::Struct(s)) => {
                for (name, value) in s.local_elements() {
                    columns.push(ColumnType::with_any(
                        name,
                        ColumnFormat::None,
                        value.value_type(),
                        AnyStr::Borrowed("a field from one of the joined structs."),
                    ));
                }
            }
            ArgumentValue::Type(ValueType::Struct(st)) => columns.extend(st.fields.iter().cloned()),
            _ => return Ok(OutputType::Unknown),
        }
    }
    let deduped = columns.as_slice().deduplicate_names();
    Ok(Known(ValueType::Struct(Arc::new(StructType::new(deduped)))))
}

fn join(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Join = Join::parse(context.remove_arguments(), &context.global_state.printer())?;
    let elements: Vec<(AnyStr, Value)> = cfg
        .structs
        .iter()
        .flat_map(|s| s.local_elements())
        .collect();
    let columns: Vec<ColumnType> = elements
        .iter()
        .map(|(name, value)| {
            ColumnType::with_any(
                name.clone(),
                ColumnFormat::None,
                value.value_type(),
                AnyStr::Borrowed("a field from one of the joined structs."),
            )
        })
        .collect();
    let deduped = columns
        .as_slice()
        .deduplicate_names()
        .into_iter()
        .zip(elements)
        .map(|(column, (_, value))| (column.name_any().clone(), value))
        .collect::<Vec<_>>();
    context
        .output
        .send(Value::Struct(Struct::new(deduped, None)))
}
