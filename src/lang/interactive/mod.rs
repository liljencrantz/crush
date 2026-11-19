pub mod rustyline_helper;

use rustyline;
use std::{fs, thread};

use crate::lang::ast::lexer::LanguageMode;
use crate::lang::ast::source::{Source, SourceType};
use crate::lang::command::Command;
use crate::lang::command_invocation::CommandInvocation;
use crate::lang::errors::{CrushResult, data_error, error};
use crate::lang::execute;
use crate::lang::job::Job;
use crate::lang::pipe::{ValueSender, black_hole, empty_channel, pipe};
use crate::lang::state::contexts::JobContext;
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::handles::JobType::{Background, Interactive};
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueDefinition};
use crate::util::file::home;
use nix::libc::SIGTSTP;
use rustyline::error::ReadlineError;
use rustyline::{CompletionType, Config, EditMode, Editor};
use signal_hook::iterator::Handle;
use signal_hook::{consts::SIGINT, iterator::Signals};
use std::path::PathBuf;
use std::sync::Arc;
use crate::util::env;

const DEFAULT_PROMPT: &'static str = "crush# ";

pub fn config_dir() -> CrushResult<PathBuf> {
    env::get("XDG_CONFIG_HOME")
        .map(|s| PathBuf::from(s).join("crush"))
        .or_else(|_| match home() {
            Ok(home) => Ok(home.join(".config/crush")),
            Err(e) => Err(e),
        })
}

/// `CRUSH_SYSCONFDIR` is baked in at compile time by `build.rs` (defaulting to
/// `/etc`) -- the Cargo analog of autoconf's `--sysconfdir`, letting a packager
/// building for a nonstandard prefix override it without a runtime env var lookup.
pub fn sys_conf_dir() -> PathBuf {
    PathBuf::from(env!("CRUSH_SYSCONFDIR"))
}

fn crush_history_file() -> CrushResult<PathBuf> {
    Ok(config_dir()?.join("history"))
}

fn execute_command(
    prompt: Option<Command>,
    env: &Scope,
    global_state: &GlobalState,
) -> CrushResult<Option<String>> {
    match prompt {
        None => Ok(None),
        Some(prompt) => {
            let cmd = CommandInvocation::new(
                ValueDefinition::Value(
                    Value::Command(prompt),
                    Source::new(SourceType::Input, Arc::from("")),
                ),
                Source::new(SourceType::Input, Arc::from("")),
                vec![],
                env,
            );
            let (snd, recv) = pipe();
            let job = Job::new(vec![cmd], Source::new(SourceType::Input, Arc::from("")), false);
            let handles = job.eval(JobContext::new(
                empty_channel(),
                snd,
                env.clone(),
                global_state.clone(),
                Background,
            ))?;
            let v = recv.recv()?;
            // `handles` (kept alive through the `recv` above -- see `Job::eval`'s own
            // doc comment for why `snd` being a `pipe()` defers joining to here) is
            // joined explicitly rather than just dropped, so a real failure in the
            // prompt command surfaces here instead of being left for `ThreadStore::
            // reap`'s own, unrelated courtesy reporting.
            for handle in handles {
                global_state.threads().join_one(handle.id())?;
            }
            match v {
                Value::String(s) => Ok(Some(s.to_string())),
                _ => data_error("Wrong output type of prompt command"),
            }
        }
    }
}

pub fn load_init(env: &Scope, global_state: &GlobalState) -> CrushResult<()> {
    let sys_file = sys_conf_dir().join("config.crush");

    if sys_file.exists() {
        execute::file(env, &sys_file, &black_hole(), global_state, false)?;
    }

    let user_file = config_dir()?.join("config.crush");
    if user_file.exists() {
        execute::file(env, &user_file, &black_hole(), global_state, false)
    } else {
        Ok(())
    }
}

/// Real shells ignore SIGTTOU/SIGTTIN for themselves for exactly this reason: a
/// process that calls `tcsetpgrp()` to hand the controlling terminal to a *different*
/// process group -- exactly what `cmd`'s own foreground dispatch does (see cmd.rs) to
/// give a foreground external command the terminal and reclaim it afterwards -- gets
/// SIGTTOU'd for that call itself unless it ignores the signal first, regardless of
/// whether the caller happens to already be the terminal's current foreground group.
/// An interactive shell's own process group is also essentially always "orphaned" in
/// the POSIX sense (its parent -- typically a terminal emulator or multiplexer like
/// tmux -- isn't part of the shell's own session), and from an orphaned process group,
/// any terminal operation that would normally just stop a background process instead
/// fails outright with EIO -- so without this, any of crush's own tty reads/writes
/// while it's momentarily not the terminal's foreground group would fail with EIO
/// instead of working, observed directly as crush itself exiting right after a
/// foreground `cmd` like `emacs` exits normally.
///
/// Called unconditionally for every run mode, not just interactive sessions (see its
/// call site in `main.rs`): a `.crush` *script* that calls a bare, unpiped `cmd` is
/// just as capable of trying this same terminal handoff as a prompt is, and would get
/// SIGTTOU'd and stopped the exact same way if this were skipped -- confirmed directly
/// via a minimal repro, `crush script.crush | wc -l` where the script is nothing but
/// `cmd printf "hi\n"`, which stops the whole pipeline's shared process group
/// (reported by bash/zsh as "Stopped"/"suspended (tty output)") the moment that one
/// `cmd` call tries to claim the terminal for itself.
pub fn ignore_terminal_control_signals() {
    unsafe {
        let _ = nix::sys::signal::signal(
            nix::sys::signal::Signal::SIGTTOU,
            nix::sys::signal::SigHandler::SigIgn,
        );
        let _ = nix::sys::signal::signal(
            nix::sys::signal::Signal::SIGTTIN,
            nix::sys::signal::SigHandler::SigIgn,
        );
    }
}

pub fn handle_signals(global_state: &GlobalState) -> CrushResult<Handle> {
    // `ignore_terminal_control_signals()` itself is called unconditionally in
    // `main.rs`, for every run mode -- not here, since SIGINT/SIGTSTP handling below
    // is interactive-only (there's no prompt for a script to return control to).
    let mut signals = Signals::new([SIGINT, SIGTSTP])?;
    let handle = signals.handle();
    let local_global_state = global_state.clone();
    thread::spawn(move || {
        for sig in signals.forever() {
            match sig {
                SIGINT => match local_global_state.current_job() {
                    None => {}
                    Some(job) => {
                        local_global_state
                            .printer()
                            .handle_error(local_global_state.terminate(job.id()));
                    }
                },
                SIGTSTP => match local_global_state.current_job() {
                    None => {}
                    Some(job) => {
                        local_global_state
                            .printer()
                            .handle_error(local_global_state.pause(job.id()));
                    }
                },
                _ => unreachable!(),
            }
        }
    });
    Ok(handle)
}

fn set_default_prompt(
    global_env: &Scope,
    global_state: &GlobalState,
) {
    let (send, recv) = pipe();

    global_state.printer().handle_error(execute::string(
        &global_env,
        r#"val {"{green}{user}{white}@{host}:{green}{cwd}{white}# ".format user=$(val $($users.me).username) host=$($host.name) cwd=$($fs.pwd) green=$term.green white=$term.white}"#,
        LanguageMode::Command,
        &send,
        global_state,
        Background,
        false,
    ));

    match recv.recv() {
        Ok(Value::Command(cmd)) => {
            global_state.set_prompt(Some(cmd));
        }
        _ => {
            global_state.printer().error("Failed to set prompt");
        }
    }

}

pub fn run(
    global_env: Scope,
    pretty_printer: &ValueSender,
    global_state: &GlobalState,
) -> CrushResult<()> {
    let printer = global_state.printer().clone();

    set_default_prompt(&global_env, global_state);

    printer.handle_error(load_init(&global_env, global_state));

    let signal_handle = handle_signals(global_state)?;

    global_state.printer().line("Welcome to Crush");
    global_state.printer().line(r#"Type "help" for... help."#);

    let editor_config = Config::builder()
        .history_ignore_space(true)
        .completion_type(CompletionType::List)
        .edit_mode(EditMode::Emacs)
        .enable_signals(true)
        .build();

    let h = rustyline_helper::RustylineHelper::new(global_state.clone(), global_env.clone());

    let mut editor = Editor::with_config(editor_config)?;
    editor.set_helper(Some(h));
    global_state.set_editor(Some(editor));

    if let Ok(file) = crush_history_file() {
        let _ = global_state
            .editor()
            .as_mut()
            .map(|rl| rl.load_history(&file));
    }
    // Set when Ctrl-D is pressed while jobs are still running, instead of exiting right
    // away (which would otherwise leave `main`'s final `threads().join(...)` blocked
    // forever waiting on them). Cleared by any other input, so only a Ctrl-D pressed
    // again as the very next thing confirms the exit and terminates those jobs.
    let mut pending_exit_confirmation = false;

    loop {
        if let Ok(Some(title)) = execute_command(global_state.title(), &global_env, global_state) {
            println!("\x1b]0;{}\x07", title);
        }

        let prompt = match execute_command(global_state.prompt(), &global_env, global_state) {
            Ok(s) => s,
            Err(e) => {
                global_state.printer().crush_error(e);
                None
            }
        }
        .unwrap_or_else(|| DEFAULT_PROMPT.to_string());
        let readline = global_state
            .editor()
            .as_mut()
            .map(|rl| rl.readline(&prompt));

        match readline {
            Some(Ok(mut cmd)) => {
                pending_exit_confirmation = false;
                if cmd.is_empty() {
                    global_state.threads().reap(global_state.printer())
                } else {
                    match (cmd.trim(), global_state.language_mode()) {
                        ("!!", _) => {
                            cmd = global_state
                                .editor()
                                .as_mut()
                                .map(|rl| rl.history().into_iter().last().map(|s| s.to_string()))
                                .unwrap_or(None)
                                .unwrap_or(cmd);
                        }
                        ("(", LanguageMode::Command) => {
                            global_state.set_language_mode(LanguageMode::Expression);
                            continue;
                        }
                        (")", LanguageMode::Expression) => {
                            global_state.set_language_mode(LanguageMode::Command);
                            continue;
                        }
                        _ => {}
                    }
                    global_state
                        .editor()
                        .as_mut()
                        .map(|rl| rl.add_history_entry(&cmd));
                    global_state.threads().reap(global_state.printer());
                    global_state.printer().handle_error(execute::string(
                        &global_env,
                        &cmd,
                        global_state.language_mode(),
                        pretty_printer,
                        global_state,
                        Interactive,
                        false,
                    ));
                    global_state.threads().reap(global_state.printer());
                    if global_state.exit_status().is_some() {
                        break;
                    }
                    global_state.printer().ping();
                }
            }
            Some(Err(ReadlineError::Interrupted)) => {
                pending_exit_confirmation = false;
                global_state.printer().line("^C");
            }
            Some(Err(ReadlineError::Eof)) => {
                // Delegates to exit (exit --force on a confirmed second
                // press) rather than duplicating its "are there other jobs running"
                // check and force-terminate-with-timeout loop here. On success it sets
                // global_state's exit_status, which is what actually ends this loop --
                // just like typing "exit" at the prompt would.
                let exit_cmd = if pending_exit_confirmation {
                    "exit --force"
                } else {
                    "exit"
                };
                global_state.threads().reap(global_state.printer());
                let result = execute::string(
                    &global_env,
                    exit_cmd,
                    LanguageMode::Command,
                    pretty_printer,
                    global_state,
                    Interactive,
                    false,
                );
                global_state.threads().reap(global_state.printer());
                if global_state.exit_status().is_some() {
                    global_state.printer().line("exit");
                    break;
                } else {
                    global_state.printer().handle_error(result);
                    pending_exit_confirmation = true;
                }
            }
            Some(Err(ref err)) if is_retryable_readline_error(err) => {
                // See `is_retryable_readline_error`: this is the expected EIO from
                // momentarily not being the terminal's foreground process group, not a
                // real error -- wait briefly for that to resolve and try again rather
                // than exiting the whole session.
                thread::sleep(std::time::Duration::from_millis(10));
            }
            Some(Err(err)) => {
                global_state.printer().handle_error::<()>(Err(err.into()));
                break;
            }
            None => {
                global_state.printer().line("no editor!");
                break;
            }
        }

        if let Ok(file) = crush_history_file() {
            if ensure_parent_exists(&file).is_ok() {
                match global_state
                    .editor()
                    .as_mut()
                    .map(|rl| rl.save_history(&file))
                {
                    Some(Err(err)) => global_state.printer().line(&format!(
                        "Error: Failed to save history to {}: {}",
                        file.as_os_str().to_str().unwrap_or("???"),
                        err
                    )),
                    None => {
                        global_state.printer().line("no editor!");
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    if let Ok(file) = crush_history_file() {
        if let Some(Err(err)) = global_state
            .editor()
            .as_mut()
            .map(|rl| rl.save_history(&file))
        {
            global_state
                .printer()
                .line(&format!("Error: Failed to save history: {}", err))
        }
    }
    global_state.set_editor(None);
    signal_handle.close();
    Ok(())
}

fn ensure_parent_exists(file: &PathBuf) -> CrushResult<()> {
    if let Some(dir) = file.parent() {
        Ok(fs::create_dir_all(dir)?)
    } else {
        error("Missing parent directory")
    }
}

/// Whether a `readline()` error is a transient condition worth retrying rather than
/// exiting the whole interactive session. `ignore_terminal_control_signals()` deliberately
/// ignores SIGTTOU/SIGTTIN for crush's own process, which means a terminal read made while
/// crush is momentarily not the terminal's foreground process group (e.g. during a
/// Ctrl-Z/`bg` handoff) fails with `EIO` instead of suspending -- that EIO is the expected,
/// designed-for signal of that condition, not a real fatal error.
fn is_retryable_readline_error(err: &ReadlineError) -> bool {
    match err {
        ReadlineError::Io(io_err) => io_err.raw_os_error() == Some(nix::libc::EIO),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::is_retryable_readline_error;
    use rustyline::error::ReadlineError;
    use std::io;

    #[test]
    fn retries_on_eio() {
        let err = ReadlineError::Io(io::Error::from_raw_os_error(nix::libc::EIO));
        assert!(is_retryable_readline_error(&err));
    }

    #[test]
    fn does_not_retry_on_other_io_errors() {
        let err = ReadlineError::Io(io::Error::from_raw_os_error(nix::libc::ENOENT));
        assert!(!is_retryable_readline_error(&err));
    }

    #[test]
    fn does_not_retry_on_non_io_errors() {
        assert!(!is_retryable_readline_error(&ReadlineError::Eof));
        assert!(!is_retryable_readline_error(&ReadlineError::Interrupted));
    }
}
