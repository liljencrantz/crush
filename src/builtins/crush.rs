use crate::builtins::term::{CYAN, GREEN, MAGENTA, RED, YELLOW};
use crate::data::list::List;
use crate::lang::ast::lexer::LanguageMode;
use crate::lang::command::Command;
use crate::lang::command::OutputType::Known;
use crate::lang::data::dict::Dict;
use crate::lang::data::table::{ColumnType, Row};
use crate::lang::errors::{command_error, error, CrushResult};
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::global_state::RunMode;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::signature::text::Text;
use crate::lang::value::{Value, ValueType};
use nix::unistd::Pid;
use signature::signature;

mod env {
    use crate::lang::command::OutputType::Known;
    use crate::lang::data::table::{ColumnType, Row};
    use crate::lang::errors::CrushResult;
    use crate::lang::state::contexts::CommandContext;
    use crate::lang::value::Value;
    use crate::lang::value::ValueType;
    use crate::lang::signature::text::Text;
    use signature::signature;
    use crate::util::env;

    #[signature(
    __getitem__,
    output = Known(ValueType::String),
    short = "Gets the variable with the given name.",
    can_block = false,
    )]
    pub(crate) struct GetItem {
        #[description("the name of the environment variable to get.")]
        name: String,
    }

    fn __getitem__(mut context: CommandContext) -> CrushResult<()> {
        let cfg: GetItem =
            GetItem::parse(context.remove_arguments(), &context.global_state.printer())?;
        context.output.send(Value::from(env::get(&cfg.name)?))
    }

    #[signature(
    __setitem__,
    output = Known(ValueType::Empty),
    short = "Sets the variable with the given name.",
    can_block = false,
    )]
    pub(crate) struct SetItem {
        #[description("the name of the environment variable to set.")]
        name: String,
        #[description("the value to set the environment variable to.")]
        value: Text,
    }

    fn __setitem__(mut context: CommandContext) -> CrushResult<()> {
        let cfg: SetItem =
            SetItem::parse(context.remove_arguments(), &context.global_state.printer())?;
        env::set(&cfg.name, &cfg.value.as_string()?)?;
        context.output.send(Value::Empty)
    }

    #[signature(
    unset,
    output = Known(ValueType::Empty),
    short = "Removes the environment variables with the given names.",
    example = "$crush.env.unset \"FOO\" \"BAR\"",
    can_block = false,
    )]
    pub(crate) struct Unset {
        #[description("the names of the environment variables to remove.")]
        #[unnamed()]
        name: Vec<String>,
    }

    fn unset(mut context: CommandContext) -> CrushResult<()> {
        let cfg: Unset =
            Unset::parse(context.remove_arguments(), &context.global_state.printer())?;
        for name in cfg.name {
            env::unset(&name)?;
        }
        context.output.send(Value::Empty)
    }

    static LIST_OUTPUT_TYPE: [ColumnType; 2] = [
        ColumnType::new("name", ValueType::String, "the environment variable's name."),
        ColumnType::new("value", ValueType::String, "the environment variable's value."),
    ];

    #[signature(
    list,
    output = Known(ValueType::table_input_stream(&LIST_OUTPUT_TYPE)),
    short = "Returns all environment variables and their values.",
    )]
    pub(crate) struct List {}

    fn list(context: CommandContext) -> CrushResult<()> {
        let output = context.initialize_output(&LIST_OUTPUT_TYPE)?;
        for (k, v) in env::list() {
            output.send(Row::new(vec![Value::from(k), Value::from(v)]))?;
        }
        Ok(())
    }
}

fn make_arguments() -> Value {
    List::new(
        ValueType::String,
        // Arguments that aren't valid UTF-8 keep their raw bytes (see `\y` in the
        // language reference).
        std::env::args_os()
            .map(|a| Value::from(pua_escape::from_os_string(a)))
            .collect::<Vec<_>>(),
    )
    .into()
}

static THREADS_OUTPUT_TYPE: [ColumnType; 4] = [
    ColumnType::new("job_id", ValueType::Integer, "the id of the job this thread is running as part of."),
    ColumnType::new("command_id", ValueType::Integer, "the id of the specific command invocation this thread is running."),
    ColumnType::new("created", ValueType::Time, "when this thread was created."),
    ColumnType::new("name", ValueType::String, "the thread's name."),
];

#[signature(
    crush.threads,
    needs_scope = false,
    output = Known(ValueType::table_input_stream(&THREADS_OUTPUT_TYPE)),
    short = "All the subthreads crush is currently running.",
    long = "Only lists threads tied to a specific job/command invocation. Crush also \
            runs a shared thread pool for can_block commands, which may be sitting on \
            additional idle threads this doesn't show, and a small number of other \
            static threads not tied to any job (e.g. the one that handles printing) \
            that this doesn't show either."
)]
struct Threads {}

fn threads(context: CommandContext) -> CrushResult<()> {
    let output = context.initialize_output(&THREADS_OUTPUT_TYPE)?;

    for t in context.global_state.threads().current_threads()? {
        output.send(Row::new(vec![
            Value::from(t.job_id),
            Value::from(t.command_id),
            Value::Time(t.creation_time),
            Value::from(t.name),
        ]))?;
    }
    Ok(())
}

mod prompt {
    use super::*;

    #[signature(
        crush.prompt.set,
        can_block = false,
        short = "Set a new prompt command.",
        output = Known(ValueType::Empty)
    )]
    pub struct Set {
        #[description("the new command to invoke in order to produce a prompt.")]
        prompt: Option<Command>,
    }

    fn set(mut context: CommandContext) -> CrushResult<()> {
        let cfg: Set = Set::parse(context.remove_arguments(), &context.global_state.printer())?;
        context.global_state.set_prompt(cfg.prompt);
        context.output.send(Value::Empty)
    }

    #[signature(
        crush.prompt.get,
        can_block = false,
        output = Known(ValueType::one_of(vec![ValueType::Command, ValueType::Empty])),
        short = "Get the current prompt command.")
    ]
    pub struct Get {}

    fn get(mut context: CommandContext) -> CrushResult<()> {
        Get::parse(context.remove_arguments(), &context.global_state.printer())?;
        context.output.send(
            context
                .global_state
                .prompt()
                .map(|cmd| Value::Command(cmd))
                .unwrap_or(Value::Empty),
        )
    }
}

#[signature(
    crush.language_mode,
    can_block = false,
    output = Known(ValueType::String),
    short = "Returns the current language mode, either `command` or `expression`.",
    long = "Command mode is the default mode.",
)]
pub struct LanguageModeArg {}

fn language_mode(context: CommandContext) -> CrushResult<()> {
    context
        .output
        .send(Value::from(match context.global_state.language_mode() {
            LanguageMode::Command => "command",
            LanguageMode::Expression => "expression",
        }))
}
#[signature(
    crush.run_mode,
    can_block = false,
    output = Known(ValueType::String),
    short = "Returns how crush is currently running, either `interactive` or `non-interactive`.",
    long = "In interactive mode, the prompt is shown and commands are entered interactively with access to history, keyboard shortcuts, etc. In non-interactive mode, no prompt is shown and commands are read from a file.",
    long = "The run mode can not be changed while crush is running. It is decided by how crush was started.",
)]
pub struct RunModeArg {}

fn run_mode(context: CommandContext) -> CrushResult<()> {
    context
        .output
        .send(Value::from(match context.global_state.run_mode() {
            RunMode::Interactive => "interactive",
            RunMode::NonInteractive => "non-interactive",
        }))
}

mod title {
    use super::*;

    #[signature(
        crush.title.set,
        can_block = false,
        short = "Set a new title command.",
        output = Known(ValueType::Empty)
    )]
    pub struct Set {
        #[description("the new command to invoke in order to produce a title.")]
        title: Option<Command>,
    }

    fn set(mut context: CommandContext) -> CrushResult<()> {
        let cfg: Set = Set::parse(context.remove_arguments(), &context.global_state.printer())?;
        context.global_state.set_title(cfg.title);
        context.output.send(Value::Empty)
    }

    #[signature(
        crush.title.get,
        can_block = false,
        output = Known(ValueType::one_of(vec![ValueType::Command, ValueType::Empty])),
        short = "Get the current title command")
    ]
    pub struct Get {}

    fn get(mut context: CommandContext) -> CrushResult<()> {
        Get::parse(context.remove_arguments(), &context.global_state.printer())?;
        context.output.send(
            context
                .global_state
                .title()
                .map(|cmd| Value::Command(cmd))
                .unwrap_or(Value::Empty),
        )
    }
}

static HISTORY_OUTPUT_TYPE: [ColumnType; 2] = [
    ColumnType::new("idx", ValueType::Integer, "the command's position in the history, counting back from the most recent."),
    ColumnType::new("command", ValueType::String, "the command line as it was entered."),
];

#[signature(
    crush.history,
    can_block = true,
    needs_scope = false,
    short = "List previous commands.",
    output = Known(ValueType::table_input_stream(&HISTORY_OUTPUT_TYPE)),
    long = "All previous invocation")]
struct HistoryCommand {}

fn history(context: CommandContext) -> CrushResult<()> {
    let output = context.initialize_output(&HISTORY_OUTPUT_TYPE)?;
    // `SearchQuery::everything(Backward, None)` returns items most-recent-first,
    // matching rustyline's own `SearchDirection::Reverse` loop this replaces --
    // `idx` below is still "position counting back from the most recent", just
    // derived from the `Vec`'s own position instead of a second explicit index.
    let res: Vec<String> = context
        .global_state
        .editor()
        .as_mut()
        .and_then(|editor| editor.downcast_mut::<reedline::Reedline>())
        .map(|editor| {
            editor
                .history()
                .search(reedline::SearchQuery::everything(
                    reedline::SearchDirection::Backward,
                    None,
                ))
                .map(|items| items.into_iter().map(|item| item.command_line).collect())
                .unwrap_or_default()
        })
        .unwrap_or_default();
    let len = res.len();
    for (idx, c) in res.into_iter().enumerate() {
        output.send(Row::new(vec![Value::from(len - idx), Value::from(c)]))?;
    }
    Ok(())
}

mod warn {
    use super::*;

    static LIST_OUTPUT_TYPE: [ColumnType; 5] = [
        ColumnType::new("timestamp", ValueType::Time, "when the warning was recorded."),
        ColumnType::new("command", ValueType::OneOf(std::borrow::Cow::Borrowed(&[ValueType::String, ValueType::Empty])), "the name of the command that reported the warning, if known."),
        ColumnType::new("message", ValueType::String, "the warning message."),
        ColumnType::new("file", ValueType::OneOf(std::borrow::Cow::Borrowed(&[ValueType::String, ValueType::Empty])), "the source file the warning was reported from, if known."),
        ColumnType::new("location", ValueType::OneOf(std::borrow::Cow::Borrowed(&[ValueType::String, ValueType::Empty])), "the location within the source file the warning was reported from, if known."),
    ];

    #[signature(
        crush.warn.list,
        can_block = false,
        short = "List recent warnings reported by commands that experienced a partial failure.",
        output = Known(ValueType::table_input_stream(&LIST_OUTPUT_TYPE)),
        long = "Commands that continue past a partial failure (e.g. one bad row out of a",
        long = "stream) report it as a warning rather than aborting. A bounded number of the",
        long = "most recent warnings are kept here (see `$crush.warn.limit`); in interactive",
        long = "mode, they are also printed as soon as they happen, unless disabled (see",
        long = "`$crush.warn.print`).",
    )]
    pub struct List {}

    fn list(context: CommandContext) -> CrushResult<()> {
        let output = context.initialize_output(&LIST_OUTPUT_TYPE)?;
        for w in context.global_state.warnings() {
            let (file, location) = match w.source() {
                Some(s) => (
                    s.file()
                        .map(|f| Value::from(pua_escape::from_path(f).into_owned()))
                        .unwrap_or(Value::Empty),
                    Value::from(format!("{}-{}", s.location().start, s.location().end)),
                ),
                None => (Value::Empty, Value::Empty),
            };
            output.send(Row::new(vec![
                Value::Time(w.timestamp()),
                w.command().clone().map(Value::from).unwrap_or(Value::Empty),
                Value::from(w.message()),
                file,
                location,
            ]))?;
        }
        Ok(())
    }

    #[signature(
        crush.warn.new,
        can_block = false,
        output = Known(ValueType::Empty),
        short = "Report a warning to the bounded log $crush.warn.list keeps.",
        long = "Every builtin that presses on past a partial failure (each/where/group/files,",
        long = "and others) reports it through this exact same mechanism instead of aborting;",
        long = "this is that mechanism made directly callable, for a script or closure that",
        long = "wants to flag something without stopping.",
        example = "$crush.warn.new \"something looked off, continuing anyway\"",
    )]
    pub struct New {
        #[description("the warning message to report.")]
        message: Text,
    }

    fn new(mut context: CommandContext) -> CrushResult<()> {
        let cfg: New = New::parse(context.remove_arguments(), &context.global_state.printer())?;
        context
            .global_state
            .warn(&error::<()>(cfg.message.as_string()?).unwrap_err());
        context.output.send(Value::Empty)
    }

    pub mod limit {
        use super::*;

        #[signature(
            crush.warn.limit.set,
            output = Known(ValueType::Empty),
            short = "Set how many warnings $crush.warn.list keeps before evicting the oldest."
        )]
        pub struct Set {
            #[description("the new warning limit.")]
            limit: i128,
        }

        fn set(mut context: CommandContext) -> CrushResult<()> {
            let config: Set =
                Set::parse(context.remove_arguments(), &context.global_state.printer())?;
            if config.limit < 0 {
                return command_error("The warning limit can't be negative.");
            }
            context.global_state.set_warning_limit(config.limit as usize);
            context.output.send(Value::Empty)
        }

        #[signature(
            crush.warn.limit.get,
            output = Known(ValueType::Integer),
            short = "Get how many warnings $crush.warn.list keeps before evicting the oldest."
        )]
        pub struct Get {}

        fn get(context: CommandContext) -> CrushResult<()> {
            context
                .output
                .send(Value::from(context.global_state.warning_limit() as i128))
        }
    }

    pub mod print {
        use super::*;

        #[signature(
            crush.warn.print.set,
            output = Known(ValueType::Empty),
            short = "Set whether warnings are printed to the screen as they happen.",
            long = "Only takes effect in interactive mode -- a warning is always recorded in",
            long = "`$crush.warn.list` either way, this only controls whether it's also printed",
            long = "immediately. Defaults to `true`.",
            example = "$crush.warn.print.set $false",
        )]
        pub struct Set {
            #[description("whether to print warnings to the screen as they happen.")]
            print: bool,
        }

        fn set(mut context: CommandContext) -> CrushResult<()> {
            let config: Set =
                Set::parse(context.remove_arguments(), &context.global_state.printer())?;
            context.global_state.set_warn_print(config.print);
            context.output.send(Value::Empty)
        }

        #[signature(
            crush.warn.print.get,
            output = Known(ValueType::Bool),
            short = "Get whether warnings are printed to the screen as they happen."
        )]
        pub struct Get {}

        fn get(context: CommandContext) -> CrushResult<()> {
            context
                .output
                .send(Value::Bool(context.global_state.warn_print()))
        }
    }
}

mod locale {
    use super::*;
    use crate::lang::completion::Completion;
    use crate::lang::completion::parse::{LastArgument, PartialCommandResult};
    use crate::lang::errors::{CrushError, CrushResultExtra};
    use crate::util::escape::{escape, escape_without_quotes};
    use num_format::SystemLocale;

    static LIST_OUTPUT_TYPE: [ColumnType; 1] = [ColumnType::new("name", ValueType::String, "the locale's name.")];

    #[signature(
        crush.locale.list,
        needs_scope = false,
        output = Known(ValueType::table_input_stream(&LIST_OUTPUT_TYPE)),
        short = "List all available locales."
    )]
    pub struct List {}

    fn list(context: CommandContext) -> CrushResult<()> {
        let output = context.initialize_output(&LIST_OUTPUT_TYPE)?;
        let available = SystemLocale::available_names()?;

        for name in available {
            output.send(Row::new(vec![Value::from(name)]))?;
        }
        Ok(())
    }

    fn locale_complete(
        cmd: &PartialCommandResult,
        _cursor: usize,
        _scope: &Scope,
        res: &mut Vec<Completion>,
    ) -> CrushResult<()> {
        for name in SystemLocale::available_names()? {
            match &cmd.last_argument {
                LastArgument::Unknown => res.push(Completion::new(escape(&name), name, 0)),

                LastArgument::QuotedString(stripped_prefix) => {
                    if name.starts_with(stripped_prefix) && name.len() > 0 {
                        res.push(Completion::new(
                            format!(
                                "{}\" ",
                                escape_without_quotes(&name[stripped_prefix.len()..])
                            ),
                            name,
                            0,
                        ));
                    }
                }

                _ => {}
            }
        }
        Ok(())
    }

    #[signature(
        crush.locale.set, needs_scope = false, output = Known(ValueType::Empty), short = "Set the current locale."
    )]
    pub struct Set {
        #[custom_completion(locale_complete)]
        #[description("the new locale.")]
        locale: String,
    }

    fn set(mut context: CommandContext) -> CrushResult<()> {
        let config: Set = Set::parse(context.remove_arguments(), &context.global_state.printer())?;
        // A requested locale that isn't actually installed on this machine (e.g.
        // `en_US.UTF-8` on a bare-bones container with no locale data generated) is
        // reported as a warning and otherwise ignored, leaving whatever locale was
        // already in effect unchanged, rather than aborting the whole script --
        // "which locales happen to be installed" is environment, not something a
        // script's own correctness should hinge on.
        match SystemLocale::from_name(&config.locale) {
            Ok(new_locale) => context.global_state.set_locale(new_locale),
            Err(err) => context.global_state.warn(
                &Err::<(), CrushError>(err.into())
                    .with_command("locale.set")
                    .with_source_fallback(&context.source)
                    .err()
                    .unwrap(),
            ),
        }
        context.output.send(Value::Empty)
    }

    #[signature(
        crush.locale.get, needs_scope = false, output = Known(ValueType::String), short = "Get the current locale."
    )]
    pub struct Get {}

    fn get(context: CommandContext) -> CrushResult<()> {
        context.output.send(Value::from(
            context.global_state.format_data().locale().name(),
        ))
    }
}

mod cmdcache {
    use super::*;

    #[signature(
        crush.cmdcache.evict,
        needs_scope = false,
        output = Known(ValueType::Empty),
        short = "Forget the cached list of runnable external $PATH commands.",
        long = "The list of runnable $PATH entries is scanned from disk once and cached for the",
        long = "rest of this session, the same way a real shell's own command hash table works --",
        long = "avoiding a full $PATH rescan (real filesystem I/O) every time it's needed is the",
        long = "reason this cache exists; whatever currently reads it (right now, only \"did you",
        long = "mean\" suggestions for an unknown command) would otherwise pay that cost every",
        long = "single time instead of once per session. The tradeoff this evicts: an executable",
        long = "installed into $PATH after this session started won't show up in the cache until",
        long = "either this is called or the process restarts. Has no effect on how commands are",
        long = "actually resolved or run -- only on this cached list.",
        example = "$crush.cmdcache.evict",
    )]
    pub struct Evict {}

    fn evict(context: CommandContext) -> CrushResult<()> {
        crate::lang::command_invocation::evict_external_command_names_cache();
        context.output.send(Value::Empty)
    }

    #[signature(
        crush.cmdcache.list,
        needs_scope = false,
        output = Known(ValueType::dict(ValueType::String, ValueType::String)),
        short = "Every external command name currently cached, mapped to its resolved full path.",
        long = "This is the same cache $crush.cmdcache.evict clears and both",
        long = "resolve_external_command (actually running an external command) and \"did you",
        long = "mean\" suggestions read -- populated with a fresh $PATH scan first if it's",
        long = "currently missing or stale, the same population any other reader triggers, so",
        long = "this always reflects what this session would currently resolve or suggest, never",
        long = "a stale or empty result.",
        example = "$crush.cmdcache.list",
    )]
    pub struct List {}

    fn list(context: CommandContext) -> CrushResult<()> {
        let mut entries = ordered_map::OrderedMap::new();
        for (name, path) in crate::lang::command_invocation::cached_external_commands() {
            entries.insert(Value::from(name), Value::from(path));
        }
        context.output.send(
            crate::data::dict::Dict::new_with_data(ValueType::String, ValueType::String, entries)?
                .into(),
        )
    }
}

mod byte_unit {
    use super::*;
    use crate::util::byte_unit::ByteUnit;

    static LIST_OUTPUT_TYPE: [ColumnType; 1] = [ColumnType::new("name", ValueType::String, "the byte unit's name.")];

    #[signature(
        crush.byte_unit.list,
        needs_scope = false,
        output = Known(ValueType::table_input_stream(&LIST_OUTPUT_TYPE)),
        short = "List all available byte units."
    )]
    pub struct List {}

    fn list(context: CommandContext) -> CrushResult<()> {
        let output = context.initialize_output(&LIST_OUTPUT_TYPE)?;

        for name in ByteUnit::units() {
            output.send(Row::new(vec![Value::from(name.to_string())]))?;
        }
        Ok(())
    }

    #[signature(
        crush.byte_unit.set, needs_scope = false, output = Known(ValueType::Empty), short = "Set the current byte unit."
    )]
    pub struct Set {
        #[description("the new byte unit.")]
        byte_unit: String,
    }

    fn set(mut context: CommandContext) -> CrushResult<()> {
        let config: Set = Set::parse(context.remove_arguments(), &context.global_state.printer())?;
        let new = ByteUnit::try_from(config.byte_unit.as_str())?;
        context.global_state.set_byte_unit(new);
        context.output.send(Value::Empty)
    }

    #[signature(
        crush.byte_unit.get, needs_scope = false, output = Known(ValueType::String), short = "Get the current byte unit."
    )]
    pub struct Get {}

    fn get(context: CommandContext) -> CrushResult<()> {
        context.output.send(Value::from(
            context.global_state.format_data().byte_unit().to_string(),
        ))
    }
}

fn highlight_value() -> CrushResult<Value> {
    let highlight = Dict::new(ValueType::String, ValueType::String)?;
    highlight.insert(crate::value_literal!("operator"), Value::from(CYAN))?;
    highlight.insert(crate::value_literal!("string_literal"), Value::from(CYAN))?;
    highlight.insert(crate::value_literal!("file_literal"), Value::from(CYAN))?;
    highlight.insert(crate::value_literal!("identifier"), Value::from(CYAN))?;
    highlight.insert(crate::value_literal!("numeric_literal"), Value::from(CYAN))?;
    highlight.insert(crate::value_literal!("glob_literal"), Value::from(CYAN))?;
    highlight.insert(crate::value_literal!("regex_literal"), Value::from(CYAN))?;
    highlight.insert(crate::value_literal!("command"), Value::from(GREEN))?;
    highlight.insert(crate::value_literal!("keyword"), Value::from(MAGENTA))?;
    highlight.insert(crate::value_literal!("error"), Value::from(RED))?;
    highlight.insert(crate::value_literal!("warning"), Value::from(YELLOW))?;
    highlight.insert(crate::value_literal!("comment"), Value::from(YELLOW))?;
    Ok(highlight.into())
}

static PROMPT_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "set" => Entry::Value(|| Ok(Value::Command(prompt::Set::create_command()))),
    "get" => Entry::Value(|| Ok(Value::Command(prompt::Get::create_command()))),
};

static TITLE_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "set" => Entry::Value(|| Ok(Value::Command(title::Set::create_command()))),
    "get" => Entry::Value(|| Ok(Value::Command(title::Get::create_command()))),
};

static WARN_LIMIT_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "get" => Entry::Value(|| Ok(Value::Command(warn::limit::Get::create_command()))),
    "set" => Entry::Value(|| Ok(Value::Command(warn::limit::Set::create_command()))),
};

static WARN_PRINT_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "get" => Entry::Value(|| Ok(Value::Command(warn::print::Get::create_command()))),
    "set" => Entry::Value(|| Ok(Value::Command(warn::print::Set::create_command()))),
};

static WARN_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "new" => Entry::Value(|| Ok(Value::Command(warn::New::create_command()))),
    "list" => Entry::Value(|| Ok(Value::Command(warn::List::create_command()))),
    "limit" => Entry::Namespace {
        description: "How many warnings $crush.warn.list keeps before evicting the oldest.",
        long_help: "",
        table: &WARN_LIMIT_COMMANDS,
    },
    "print" => Entry::Namespace {
        description: "Whether warnings are printed to the screen as they happen.",
        long_help: "",
        table: &WARN_PRINT_COMMANDS,
    },
};

static LOCALE_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "list" => Entry::Value(|| Ok(Value::Command(locale::List::create_command()))),
    "get" => Entry::Value(|| Ok(Value::Command(locale::Get::create_command()))),
    "set" => Entry::Value(|| Ok(Value::Command(locale::Set::create_command()))),
};

static ENV_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "__getitem__" => Entry::Value(|| Ok(Value::Command(env::GetItem::create_command()))),
    "__setitem__" => Entry::Value(|| Ok(Value::Command(env::SetItem::create_command()))),
    "list" => Entry::Value(|| Ok(Value::Command(env::List::create_command()))),
    "unset" => Entry::Value(|| Ok(Value::Command(env::Unset::create_command()))),
};

static CMDCACHE_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "evict" => Entry::Value(|| Ok(Value::Command(cmdcache::Evict::create_command()))),
    "list" => Entry::Value(|| Ok(Value::Command(cmdcache::List::create_command()))),
};

static BYTE_UNIT_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "list" => Entry::Value(|| Ok(Value::Command(byte_unit::List::create_command()))),
    "get" => Entry::Value(|| Ok(Value::Command(byte_unit::Get::create_command()))),
    "set" => Entry::Value(|| Ok(Value::Command(byte_unit::Set::create_command()))),
};

static CRUSH_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "pid" => Entry::Value(|| Ok(Value::Integer(Pid::this().as_raw() as i128))),
    "ppid" => Entry::Value(|| Ok(Value::Integer(Pid::parent().as_raw() as i128))),
    "highlight" => Entry::Value(highlight_value),
    "arguments" => Entry::Value(|| Ok(make_arguments())),
    "prompt" => Entry::Namespace {
        description: "Prompt data for Crush.",
        long_help: "",
        table: &PROMPT_COMMANDS,
    },
    "run_mode" => Entry::Value(|| Ok(Value::Command(RunModeArg::create_command()))),
    "language_mode" => Entry::Value(|| Ok(Value::Command(LanguageModeArg::create_command()))),
    "title" => Entry::Namespace {
        description: "Title data for Crush.",
        long_help: "",
        table: &TITLE_COMMANDS,
    },
    "threads" => Entry::Value(|| Ok(Value::Command(Threads::create_command()))),
    "history" => Entry::Value(|| Ok(Value::Command(HistoryCommand::create_command()))),
    "warn" => Entry::Namespace {
        description: "Warnings reported by commands that experienced a partial failure.",
        long_help: "",
        table: &WARN_COMMANDS,
    },
    "locale" => Entry::Namespace {
        description: "Locale data for Crush.",
        long_help: "",
        table: &LOCALE_COMMANDS,
    },
    "env" => Entry::Namespace {
        description: "Environment variables.",
        long_help: "",
        table: &ENV_COMMANDS,
    },
    "byte_unit" => Entry::Namespace {
        description: "Formatting style for table columns containing byte sizes.",
        long_help: "",
        table: &BYTE_UNIT_COMMANDS,
    },
    "cmdcache" => Entry::Namespace {
        description: "The cached list of runnable external $PATH commands, kept to avoid rescanning $PATH repeatedly.",
        long_help: "",
        table: &CMDCACHE_COMMANDS,
    },
};

pub fn declare(root: &Scope) -> CrushResult<()> {
    root.create_lazy_namespace(
        "crush",
        "Information about this Crush session.",
        Some(
            "The `crush` namespace holds information about this particular Crush process,
as distinct from state about the external world (which lives in the `host` namespace)
or the data flowing through a pipeline. This is where you configure the prompt and title,
where you emit or read warning, configure syntax highlighting, read and write OS environment
variables, and inspect running threads. See `docs/config.md` for a guided tour of what's
configurable here."
                .into(),
        ),
        &CRUSH_COMMANDS,
    )?;
    Ok(())
}
