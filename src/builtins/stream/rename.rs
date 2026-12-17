use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::OutputType::Passthrough;
use crate::lang::command::{OutputType, PipeInputType};
use crate::lang::data::table::ColumnType;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::ordered_string_map::OrderedStringMap;
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use signature::signature;

/// Computes `rename`'s real output type: the input's own columns, renamed wherever a
/// named argument's own *name* (not its value -- unlike most other stream commands,
/// the argument's name is the existing column, its value is the new name) matches one.
/// Checks ahead of time what the runtime otherwise only discovers mid-stream: every
/// named argument actually names a real input column, mirroring the runtime's own "No
/// column named ... to rename" check. Falls back to `Passthrough` whenever the input
/// type isn't statically known, since nothing can be ruled out yet.
fn rename_dynamic_output(
    _receiver: Option<ArgumentValue>,
    input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let t = match input {
        PipeInputType::Known(t) => t,
        PipeInputType::Unknown => return Ok(OutputType::Passthrough),
        PipeInputType::None => return command_error("Expected a stream as input."),
    };

    let columns: &[ColumnType] = match &t {
        ValueType::TableInputStream(columns)
        | ValueType::TableOutputStream(columns)
        | ValueType::Table(columns) => columns,
        _ => return command_error("Expected a stream as input."),
    };

    let mut output_columns = columns.to_vec();
    let mut unknown: Vec<&str> = Vec::new();
    for arg in arguments {
        let Some(old_name) = arg.argument_type.as_deref() else {
            continue;
        };
        match columns.iter().position(|c| c.name() == old_name) {
            Some(idx) => {
                if let ArgumentValue::Value(Value::String(new_name)) = &arg.value {
                    let old = &output_columns[idx];
                    output_columns[idx] = ColumnType::new_with_format_from_string(
                        new_name.to_string(),
                        old.format,
                        old.cell_type.clone(),
                        old.help().to_string(),
                    );
                }
            }
            None => unknown.push(old_name),
        }
    }

    if !unknown.is_empty() {
        return command_error(format!("No column named `{}` to rename.", unknown.join("`, `")));
    }

    Ok(OutputType::Known(ValueType::TableInputStream(output_columns.into())))
}

#[signature(
    stream.rename,
    can_block = true,
    needs_scope = false,
    output = Passthrough,
    dynamic_output = rename_dynamic_output,
    short = "Rename one or more columns of a stream.",
    long = "Every argument name is the current name of a column, and its value is the",
    long = "new name to give it. Columns not mentioned pass through unchanged.",
    example = "files | rename file=path",
)]
pub struct Rename {
    #[description("mapping from current column name to new column name.")]
    #[named()]
    renames: OrderedStringMap<String>,
}

pub fn rename(mut context: CommandContext) -> CrushResult<()> {
    let mut cfg: Rename =
        Rename::parse(context.remove_arguments(), &context.global_state.printer())?;
    let mut input = context.input_stream()?;

    let mut output_type: Vec<ColumnType> = Vec::with_capacity(input.types().len());
    for ct in input.types() {
        match cfg.renames.remove(ct.name()) {
            Some(new_name) => output_type.push(ColumnType::new_with_format_from_string(
                new_name,
                ct.format,
                ct.cell_type.clone(),
                ct.help().to_string(),
            )),
            None => output_type.push(ct.clone()),
        }
    }

    if !cfg.renames.is_empty() {
        let unknown: Vec<&String> = cfg.renames.keys().collect();
        return command_error(format!(
            "No column named `{}` to rename.",
            unknown
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("`, `")
        ));
    }

    let output = context.initialize_output(&output_type)?;
    while let Some(row) = input.next_row()? {
        output.send(row)?;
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
        vec![
            ColumnType::new_from_string("file".to_string(), ValueType::String, "".to_string()),
            ColumnType::new_from_string("size".to_string(), ValueType::Integer, "".to_string()),
        ]
    }

    fn rename_arg(old_name: &str, new_name: &str) -> ValidationArgument {
        ValidationArgument {
            argument_type: Some(old_name.to_string()),
            switch_style: SwitchStyle::None,
            value: ArgumentValue::Value(Value::String(new_name.into())),
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    #[test]
    fn renames_the_matching_column() {
        let args = vec![rename_arg("file", "path")];
        match rename_dynamic_output(None, PipeInputType::Known(ValueType::TableInputStream(columns().into())), &args)
            .unwrap()
        {
            OutputType::Known(ValueType::TableInputStream(c)) => {
                assert_eq!(c[0].name(), "path");
                assert_eq!(c[1].name(), "size");
            }
            other => panic!("expected Known(TableInputStream), got {:?}", other),
        }
    }

    #[test]
    fn errors_on_unknown_column_name() {
        let args = vec![rename_arg("nonexistent", "path")];
        let err = rename_dynamic_output(
            None,
            PipeInputType::Known(ValueType::TableInputStream(columns().into())),
            &args,
        )
        .unwrap_err();
        assert!(err.message().contains("No column named"));
    }

    #[test]
    fn unknown_input_type_is_passthrough() {
        let args = vec![rename_arg("file", "path")];
        match rename_dynamic_output(None, PipeInputType::Unknown, &args).unwrap() {
            OutputType::Passthrough => {}
            other => panic!("expected Passthrough, got {:?}", other),
        }
    }
}
