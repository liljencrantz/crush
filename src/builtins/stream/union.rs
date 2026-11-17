use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::OutputType::Unknown;
use crate::lang::command::{OutputType, PipeInputType};
use crate::lang::data::table::ColumnType;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use signature::signature;

/// A stream argument's own statically-known column list, if any -- `ArgumentValue::
/// Type` is the shape a locally type-locked variable gives (see `value_def_to_
/// argument_value`); `ArgumentValue::Value` is included too even though a literal
/// stream value is rare in practice, for completeness.
fn stream_columns(value: &ArgumentValue) -> Option<Vec<ColumnType>> {
    let owned_type = match value {
        ArgumentValue::Type(t) => t.clone(),
        ArgumentValue::Value(v) => v.value_type(),
        ArgumentValue::Unknown => return None,
    };
    match owned_type {
        ValueType::TableInputStream(c) | ValueType::TableOutputStream(c) | ValueType::Table(c) => {
            Some(c)
        }
        _ => None,
    }
}

/// Computes `union`'s real output type: the first stream argument's own column list,
/// if statically known, since every stream must match it exactly. Checks ahead of
/// time what the runtime otherwise only discovers mid-stream: at least two stream
/// arguments are given, and every stream argument whose own type is statically known
/// has exactly the first one's column list -- mirroring the runtime's own `s.types()
/// != output_type.as_slice()` check. A stream argument whose type isn't statically
/// known is simply skipped, never flagged, since nothing can be ruled out about it yet.
fn union_dynamic_output(
    _receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    if arguments.len() < 2 {
        return command_error("Expected at least two streams to union.");
    }

    let mut first_known: Option<Vec<ColumnType>> = None;
    for (idx, arg) in arguments.iter().enumerate() {
        let Some(columns) = stream_columns(&arg.value) else {
            continue;
        };
        match &first_known {
            None => first_known = Some(columns),
            Some(expected) if &columns != expected => {
                return arg.error(format!(
                    "Stream {} has column types that differ from the first stream's.",
                    idx + 1
                ));
            }
            Some(_) => {}
        }
    }

    Ok(match first_known {
        Some(columns) => OutputType::Known(ValueType::TableInputStream(columns)),
        None => OutputType::Unknown,
    })
}

#[signature(
    stream.union,
    can_block = true,
    output = Unknown,
    dynamic_output = union_dynamic_output,
    short = "Concatenate two or more streams with identical column types into one.",
    long = "Every row of the first stream is output, in order, followed by every row of",
    long = "the second stream, and so on. All streams must have identical column types.",
    example = "union $(seq 0 3) $(seq 10 13)",
)]
pub struct Union {
    #[description("the streams to concatenate.")]
    #[unnamed()]
    streams: Vec<Value>,
}

pub fn union(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Union = Union::parse(context.remove_arguments(), &context.global_state.printer())?;
    if cfg.streams.len() < 2 {
        return command_error("Expected at least two streams to union.");
    }

    let mut streams = Vec::new();
    for s in cfg.streams {
        streams.push(s.stream(context.command_handle())?);
    }

    let output_type = streams[0].types().to_vec();
    for (idx, s) in streams.iter().enumerate().skip(1) {
        if s.types() != output_type.as_slice() {
            return command_error(format!(
                "Stream {} has column types that differ from the first stream's.",
                idx + 1
            ));
        }
    }

    let output = context.initialize_output(&output_type)?;
    for mut s in streams {
        while let Some(row) = s.next_row()? {
            output.send(row)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::argument::SwitchStyle;
    use crate::lang::ast::source::{Source, SourceType};
    use std::sync::Arc;

    fn columns() -> Vec<ColumnType> {
        vec![ColumnType::new_from_string(
            "value".to_string(),
            ValueType::Integer,
            "".to_string(),
        )]
    }

    fn other_columns() -> Vec<ColumnType> {
        vec![ColumnType::new_from_string(
            "name".to_string(),
            ValueType::String,
            "".to_string(),
        )]
    }

    fn typed_arg(t: ValueType) -> ValidationArgument {
        ValidationArgument {
            argument_type: None,
            switch_style: SwitchStyle::None,
            value: ArgumentValue::Type(t),
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    fn unknown_arg() -> ValidationArgument {
        ValidationArgument {
            argument_type: None,
            switch_style: SwitchStyle::None,
            value: ArgumentValue::Unknown,
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    #[test]
    fn errors_on_fewer_than_two_streams() {
        let args = vec![typed_arg(ValueType::TableInputStream(columns()))];
        assert!(union_dynamic_output(None, PipeInputType::None, &args).is_err());
    }

    #[test]
    fn matching_streams_give_known_output() {
        let args = vec![
            typed_arg(ValueType::TableInputStream(columns())),
            typed_arg(ValueType::TableInputStream(columns())),
        ];
        match union_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::TableInputStream(c)) => assert_eq!(c, columns()),
            other => panic!("expected Known(TableInputStream), got {:?}", other),
        }
    }

    #[test]
    fn mismatched_streams_are_an_error() {
        let args = vec![
            typed_arg(ValueType::TableInputStream(columns())),
            typed_arg(ValueType::TableInputStream(other_columns())),
        ];
        let err = union_dynamic_output(None, PipeInputType::None, &args).unwrap_err();
        assert!(err.message().contains("differ"));
    }

    #[test]
    fn an_unresolved_stream_is_never_flagged() {
        let args = vec![typed_arg(ValueType::TableInputStream(columns())), unknown_arg()];
        assert!(union_dynamic_output(None, PipeInputType::None, &args).is_ok());
    }
}
