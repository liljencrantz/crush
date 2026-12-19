use crate::data::table::ColumnFormat;
use crate::lang::command::OutputType::Known;
use crate::lang::data::list::List;
use crate::lang::data::table::{ColumnType, Row, Table};
use crate::lang::errors::{CrushResult, command_error, error};
use crate::util::config_dirs::config_dir;
use crate::lang::pretty::PrettyPrinter;
use crate::lang::signature::text::{Text, optional_string};
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Scope;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use reedline::{FileBackedHistory, Reedline, Signal};
use signature::signature;
use std::collections::HashSet;
use std::path::PathBuf;

mod base64;
mod bin;
mod csv;
mod hex;
mod http;
pub mod json;
mod lines;
mod percent;
mod pup;
mod split;
mod toml;
mod words;
mod yaml;

/// Decides what an already-converted `Vec<Value>` (one codec's own elements, each
/// already turned into a `Value` by that codec's own recursive conversion) should
/// become as a whole: `Empty` if there were none, a homogeneously-typed `List` (or,
/// if every element is a `Struct` sharing the same column signature, a `Table`) if
/// every element shares one type, or an untyped `List` if the elements' types differ.
/// Format-independent -- `json.rs`, `yaml.rs`, and `toml.rs`'s own `from_*` functions
/// each reached this exact same decision, token-for-token, once their own array/
/// sequence variant had recursively converted its own elements.
pub(super) fn list_to_value(mut lst: Vec<Value>) -> CrushResult<Value> {
    let types: HashSet<ValueType> = lst.iter().map(|v| v.value_type()).collect();
    let struct_types: HashSet<Vec<ColumnType>> = lst
        .iter()
        .flat_map(|v| match v {
            Value::Struct(r) => vec![r.local_signature()],
            _ => vec![],
        })
        .collect();

    match types.len() {
        0 => Ok(Value::Empty),
        1 => {
            let list_type = types.iter().next().unwrap();
            match (list_type, struct_types.len()) {
                (ValueType::Struct(_), 1) => {
                    let row_list = lst
                        .drain(..)
                        .map(|v| match v {
                            Value::Struct(r) => Ok(r.to_row()),
                            _ => error("Impossible!"),
                        })
                        .collect::<CrushResult<Vec<Row>>>()?;
                    Ok(Table::from((struct_types.iter().next().unwrap().clone(), row_list)).into())
                }
                _ => Ok(List::new(list_type.clone(), lst).into()),
            }
        }
        _ => Ok(List::new(ValueType::Any, lst).into()),
    }
}

#[signature(
    io.echo,
    can_block = false,
    output = Known(ValueType::Empty),
    short = "Prints all arguments directly to standard output.",
    long = "If no arguments are passed to the `values` parameter, print the input pipeline value instead.",
    long = "",
    long = "This command may at first appear pointless, since values entered on the prompt are printed to standard output by default. But that is only true when running a command interactively. When executing a file or running a closure, results are either completely ignored or returned as the return value of the block. In these situations, the `echo` command is useful for making sure a given value is written to standard output.",
    example = "# These command invocations are equivalent",
    example = "echo \"Hello, world!\"",
    example = "\"Hello, world!\" | echo",
)]
struct Echo {
    #[description("the values to print.")]
    #[unnamed()]
    values: Vec<Value>,
    #[description("do not escape control characters in string values.")]
    #[default(false)]
    raw: bool,
}

fn echo(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Echo = Echo::parse(context.remove_arguments(), &context.global_state.printer())?;
    let pretty = PrettyPrinter::new_tracked(
        context.global_state.printer().clone(),
        context.global_state.format_data(),
        context.global_state.threads().clone(),
        context.command_handle().clone(),
        context.global_state.clone(),
    );
    if cfg.values.is_empty() {
        pretty.print_value(context.input.recv()?, &ColumnFormat::None);
    } else {
        for value in cfg.values {
            match (cfg.raw, &value) {
                (true, Value::String(s)) => context.global_state.printer().line(s),

                _ => pretty.print_value(value, &ColumnFormat::None),
            }
        }
    }
    context.output.empty()
}

fn history_file(name: &str) -> CrushResult<PathBuf> {
    Ok(config_dir()?.join(&format!("{}_history", name)))
}

#[signature(
    io.readline,
    needs_scope = false,
    short = "Read a string of input from the user.",
    long = "The readline command uses the same keyboard shortcuts as crush itself uses internally.",
    example = "# Ask the user for their name",
    example = "echo \"What is your name?\"",
    example = "$name := $(readline prompt=\"name: \")",
    example = "echo $(\"Hello, {}!\".format $name)",
    output = Known(ValueType::String),
)]
struct Readline {
    #[description("the prompt to show the user.")]
    #[default("crush# ")]
    prompt: Text,

    #[description("load and save history under specified name.")]
    history: Option<Text>,
}

/// Minimal `reedline::Prompt` for a one-shot `$io.readline` call -- unlike the main
/// interactive session's own `CrushPrompt` (interactive/mod.rs), this never shows a
/// right prompt, indicator, or multiline/history-search text, matching what
/// rustyline's own bare `rl.readline(&cfg.prompt)` rendered here before.
struct SimplePrompt(String);

impl reedline::Prompt for SimplePrompt {
    fn render_prompt_left(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.0)
    }
    fn render_prompt_right(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed("")
    }
    fn render_prompt_indicator(&self, _prompt_mode: reedline::PromptEditMode) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed("")
    }
    fn render_prompt_multiline_indicator(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed("")
    }
    fn render_prompt_history_search_indicator(
        &self,
        _history_search: reedline::PromptHistorySearch,
    ) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed("")
    }
}

fn readline(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Readline =
        Readline::parse(context.remove_arguments(), &context.global_state.printer())?;

    let history_name = optional_string(&cfg.history)?;
    let history: Box<dyn reedline::History> = match &history_name {
        Some(name) => {
            let file = history_file(name)?;
            if let Some(dir) = file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            match FileBackedHistory::with_file(1000, file) {
                Ok(h) => Box::new(h),
                Err(_) => Box::new(FileBackedHistory::new(1000).expect("in-memory history")),
            }
        }
        None => Box::new(FileBackedHistory::new(1000).expect("in-memory history")),
    };
    let mut rl = Reedline::create().with_history(history);

    let signal = rl.read_line(&SimplePrompt(cfg.prompt.as_string()?))?;
    let line = match signal {
        Signal::Success(line) => line,
        _ => return command_error("Input aborted"),
    };

    if history_name.is_some() {
        // `read_line` already saved `line` into the in-memory history above on
        // `Signal::Success` -- this just flushes that to the backing file, the
        // equivalent of rustyline's separate, explicit `save_history` call.
        if let Err(err) = rl.sync_history() {
            context
                .global_state
                .printer()
                .line(&format!("Failed to save history: {}", err))
        }
    }

    context.output.send(Value::from(line))
}

pub fn declare(root: &Scope) -> CrushResult<()> {
    let e = root.create_namespace(
        "io",
        "Data serialization I/O.",
        Some(
            "Reading and writing structured data in specific wire formats -- `json`, `yaml`, \
             `toml`, `csv`, `hex`, `base64`, and `percent` encoding, and Crush's own native \
             `pup` format, each its own `to`/`from` pair. Also home to a few general-purpose \
             I/O commands that don't belong to any one format: `http`, `echo`, and \
             `readline`. Imported into the global scope, so e.g. `$io.json.from` and bare \
             `$json.from` are the same command."
                .into(),
        ),
        Box::new(move |env| {
            bin::declare(env)?;
            csv::declare(env)?;
            pup::declare(env)?;
            toml::declare(env)?;
            json::declare(env)?;
            lines::declare(env)?;
            split::declare(env)?;
            words::declare(env)?;
            yaml::declare(env)?;
            hex::declare(env)?;
            base64::declare(env)?;
            percent::declare(env)?;

            http::Http::declare(env)?;
            Echo::declare(env)?;
            Readline::declare(env)?;
            Ok(())
        }),
    )?;
    root.r#use(&e);
    Ok(())
}
