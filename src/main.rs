#[macro_use]
extern crate lalrpop_util;

mod builtins;
mod lang;
mod util;

use crate::lang::errors::{CrushErrorType, CrushResult, command_error};
use crate::lang::interactive;
use crate::lang::pipe::black_hole;
use crate::lang::pretty::create_pretty_printer;
use crate::lang::printer::Printer;
use crate::lang::state::global_state::RunMode;
use crate::lang::state::scope::ScopeType::Namespace;
use crate::lang::{execute, printer};
use builtins::declare;
use lang::state::global_state::GlobalState;
use lang::{data, state};
use num_format::SystemLocale;
use std::io::Read;
use std::path::PathBuf;
use crate::util::env;

#[derive(PartialEq, Eq)]
enum Mode {
    Interactive,
    Pup,
    File(PathBuf),
    Help,
}

struct Config {
    mode: Mode,
}

fn parse_args() -> CrushResult<Config> {
    let args = std::env::args().collect::<Vec<_>>();
    let mut mode = Mode::Interactive;
    let mut all_files = false;
    for arg in &args[1..] {
        if all_files {
            mode = Mode::File(PathBuf::from(arg))
        } else {
            match arg.as_str() {
                "--pup" | "-p" => mode = Mode::Pup,
                "--interactive" | "-i" => mode = Mode::Interactive,
                "--help" | "-h" => mode = Mode::Help,
                "--" => all_files = true,
                file => {
                    if file.starts_with("-") {
                        return command_error(format!("Unknown argument {}", file));
                    }
                    mode = Mode::File(PathBuf::from(file))
                }
            }
        }
    }
    Ok(Config { mode })
}

fn print_help(printer: &Printer) {
    printer.line("Usage: crush [OPTION]... [FILE]...");
    printer.line("Run the Crush shell");
    printer.line("");
    printer.line("  -h, --help        Print this message and exit");
    printer.line("  -i --interactive  Run in interactive mode (this is the default)");
    printer.line("  -p --pup          Read a pup-serialized closure from standard input,");
    printer.line("                    execute it, serialize the output to pup-format,");
    printer.line("                    and write it to standard output");
    printer.line("");
    printer.line("Crush can be run in three modes.");
    printer.line("");
    printer.line(
        "- With no arguments, Crush starts in interactive mode, and commands will be read from",
    );
    printer.line("  standard input.");
    printer.line(
        "- With a filename as the only argument, that file will be executed in non-interactive",
    );
    printer.line("  mode.");
    printer.line(
        "- With the argument \"--pup\", a closure serialized to pup format will be read from",
    );
    printer.line(
        "  standard input, and executed. The output of the closure will be written in pup-format",
    );
    printer
        .line("  to standard output. This third mode is used by e.g. sudo and $remote.exec to run");
    printer.line("  closures in a different process.");
}

fn run() -> CrushResult<i32> {
    // Every run mode can dispatch a foreground external command (`cmd`'s own
    // use_tty branch, see cmd.rs), which hands the terminal to that command's own
    // process group via `tcsetpgrp()` -- a call that gets the caller SIGTTOU'd unless
    // it ignores that signal first, regardless of whether a real human is at a
    // prompt. See `ignore_terminal_control_signals`'s own doc comment for the full
    // explanation and a minimal repro.
    interactive::ignore_terminal_control_signals();

    let config = parse_args()?;

    let root_scope = state::scope::Scope::create_root();
    let local_scope = root_scope.create_child(&root_scope, Namespace);

    let (printer, print_handle) = if config.mode == Mode::Pup {
        printer::noop()
    } else {
        printer::init(Some(root_scope.clone()))
    };
    // Kept separate from `printer` itself (moved into `GlobalState::new` below,
    // without a clone) specifically so `shutdown()` can still be called on it at the
    // very end of this function, after `global_state` -- the only other thing that
    // could otherwise reach the same printer -- has already been dropped.
    let shutdown_printer = printer.clone();

    let run_mode = match config.mode {
        Mode::Interactive => RunMode::Interactive,
        _ => RunMode::NonInteractive,
    };

    let global_state = GlobalState::new(printer, run_mode)?;

    set_initial_locale(&global_state);

    let pretty_printer = create_pretty_printer(global_state.printer().clone(), &global_state);

    declare(&root_scope, &global_state)?;

    match config.mode {
        Mode::Interactive => interactive::run(local_scope.clone(), &pretty_printer, &global_state)?,

        Mode::Pup => {
            let mut buff = Vec::new();
            std::io::stdin().read_to_end(&mut buff)?;
            execute::pup(local_scope.clone(), &buff, &global_state)?;
        }

        Mode::File(f) => {
            let result = execute::file(&local_scope, f.as_path(), &black_hole(), &global_state, false);
            // An error that escapes all the way to the top of the script should make
            // the process exit non-zero, so a caller can detect failure via $?. Don't
            // override an exit status the script already set explicitly (e.g. via
            // exit) -- though in practice execute::file only returns Err here
            // when nothing already did that, since exit itself doesn't error.
            // A unit of code the static validation pass rejected before running any of
            // it exits 2 rather than 1, so a caller (most importantly this project's own
            // tests) can tell "rejected up front" apart from "failed while running".
            if let Err(err) = &result {
                if global_state.exit_status().is_none() {
                    global_state.set_exit_status(match err.error_type() {
                        CrushErrorType::ValidationError(_) => 2,
                        _ => 1,
                    });
                }
            }
            global_state.printer().handle_error(result);
        }

        Mode::Help => print_help(&global_state.printer()),
    }
    let status = global_state.exit_status().unwrap_or(0);
    global_state.threads().join(global_state.printer());
    // Runs unconditionally, regardless of Mode or whether the script called `exit` --
    // a pty session a script forgot to :close (or errored out before reaching) must not
    // leave its spawned process running past the end of the crush process that created
    // it.
    crate::builtins::pty::close_all_sessions();
    drop(pretty_printer);
    drop(global_state);
    // `local_scope` too, not just `root_scope`: a namespace `$var.use`d at the top level
    // of a script lives on in `local_scope`'s own `uses` list, and a crush-file module's
    // namespace (`src/lang/modules.rs`) keeps its loader -- which holds a `GlobalState`
    // clone, and so the printer -- alive for as long as it exists. Left uncleared, that
    // keeps the printer thread waiting forever in `print_handle.join()` below.
    local_scope.clear()?;
    drop(local_scope);
    root_scope.clear()?;
    drop(root_scope);
    // Explicit, not just the drops above: a detached thread (`ThreadStore::detach`,
    // see `threads().join()` above) can still be running at this point -- draining an
    // external command's stdout that an orphaned descendant is still holding open,
    // say -- and it keeps its own `Printer` clone (via its own `GlobalState` clone)
    // alive for as long as it does, however long that turns out to be. Without this,
    // `print_handle.join()` below would wait for that same, indefinite amount of time
    // instead of actually exiting promptly. See `Printer::shutdown`'s own doc comment.
    shutdown_printer.shutdown();
    let _ = print_handle.join();
    Ok(status)
}

fn set_initial_locale(global_state: &GlobalState) {
    if let Ok(lang) = env::get("LANG") {
        match SystemLocale::from_name(&lang) {
            Ok(new_locale) => global_state.set_locale(new_locale),
            Err(_) => global_state
                .printer()
                .error(&format!("Invalid locale {}", lang)),
        }
    }
}

fn main() {
    let status = run().unwrap_or_else(|err| match &err.error_type() {
        CrushErrorType::SendError(_) => 0,
        _ => {
            eprintln!("Error during initialization or shutdown: {}", err.message());
            1
        }
    });
    std::process::exit(status);
}
