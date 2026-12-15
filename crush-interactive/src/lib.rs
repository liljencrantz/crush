//! Crush's interactive REPL -- the rustyline/reedline-based prompt loop,
//! completion/highlighting wiring, Ctrl-C/Ctrl-Z signal handling, and the
//! system/user `config.crush` init-file loading that goes with it.
//!
//! Physically split out of `crush-lang` for the same reason `native-procs`/
//! `native-threads` are -- a native-command binary, or any other lean
//! consumer of `crush-lang`, has no use for an interactive prompt at all,
//! and this crate pulls in `reedline`/`nu-ansi-term`/`signal-hook`, none of
//! which `crush-lang` itself needs once this moves out (confirmed directly:
//! `reedline` is still a real `crush-lang` dependency in its own right,
//! since `state::global_state::GlobalState` stores a live
//! `Option<reedline::Reedline>` editor handle independent of this crate --
//! see that field's own doc comment for why that residual coupling wasn't
//! also addressed here).
//!
//! `config_dir`/`cache_dir`/`sys_conf_dir` did *not* move here even though
//! they used to live in this same file: `crush-lang`'s own core module
//! discovery (`modules.rs`) and cache-path resolution (`util::whatis`) need
//! them too, non-interactively, so they live in `crush_lang::util::config_dirs`
//! now -- the one place both this crate and `crush-lang` itself can reach
//! them without `crush-lang` depending back on this crate.
pub mod reedline_helper;

use crush_lang as lang;
use std::{fs, thread};

use lang::ast::lexer::LanguageMode;
use lang::ast::source::{Source, SourceType};
use lang::command::Command;
use lang::command_invocation::CommandInvocation;
use lang::errors::{CrushResult, data_error};
use lang::execute;
use lang::helper::pool::{enable_session_helpers, session_pool, set_redraw_hook};
use lang::job::Job;
use lang::pipe::{ValueSender, black_hole, empty_channel, pipe};
use lang::state::contexts::JobContext;
use lang::state::global_state::GlobalState;
use lang::state::handles::JobType::{Background, Interactive};
use lang::state::scope::Scope;
use lang::state::warning::Warning;
use lang::util::config_dirs::{config_dir, sys_conf_dir};
use lang::value::{Value, ValueDefinition};
use nix::libc::SIGTSTP;
use reedline::{
    DefaultHinter, Emacs, FileBackedHistory, IdeMenu, InputMode, KeyCode, KeyModifiers,
    MenuBuilder, Prompt, PromptEditMode, PromptHistorySearch, Reedline, ReedlineEvent,
    ReedlineMenu, SearchDirection, SearchQuery, Signal, default_emacs_keybindings,
};
use signal_hook::iterator::Handle;
use signal_hook::{consts::SIGINT, iterator::Signals};
use std::path::PathBuf;
use std::sync::Arc;

/// `GlobalState::editor()`/`set_editor()` are type-erased (`Box<dyn Any +
/// Send>`) so crush-lang itself never has to name `reedline::Reedline` --
/// see that method's own doc comment. This crate is the only one that ever
/// constructs a real editor, so it's the one place the downcast back to the
/// concrete type happens, via this small extension trait -- every call site
/// below keeps the exact same `.editor().as_reedline_mut()/.as_reedline_ref()`
/// shape `.as_mut()`/`.as_ref()` used to have, just renamed.
trait ReedlineEditorExt {
    fn as_reedline_mut(&mut self) -> Option<&mut Reedline>;
    fn as_reedline_ref(&self) -> Option<&Reedline>;
}

impl ReedlineEditorExt for Option<Box<dyn std::any::Any + Send>> {
    fn as_reedline_mut(&mut self) -> Option<&mut Reedline> {
        self.as_mut().and_then(|b| b.downcast_mut::<Reedline>())
    }

    fn as_reedline_ref(&self) -> Option<&Reedline> {
        self.as_ref().and_then(|b| b.downcast_ref::<Reedline>())
    }
}

const DEFAULT_PROMPT: &'static str = "crush# ";
/// Opaque tag bound to Alt-H's `ReedlineEvent::ExecuteHostCommand` (see `run`'s
/// own keybinding setup) -- there's only one host command today, but matching
/// on the tag rather than treating `Signal::HostCommand(_)` as unconditionally
/// meaning "show help" keeps room for more without an awkward refactor later.
const SHOW_HELP_HOST_COMMAND: &str = "show_help";

/// Thin `reedline::Prompt` wrapper around crush's own, dynamically computed prompt
/// string (see `execute_command`/`global_state.prompt()` below) -- rustyline just
/// took a plain `&str` per `readline()` call; reedline wants a long-lived `&dyn
/// Prompt` trait object instead, recomputed fresh each loop iteration since crush's
/// prompt can run arbitrary user-defined closure code and so may differ every time.
struct CrushPrompt {
    left: String,
}

impl Prompt for CrushPrompt {
    fn render_prompt_left(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.left)
    }

    fn render_prompt_right(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed("")
    }

    fn render_prompt_indicator(&self, _prompt_mode: PromptEditMode) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed("")
    }

    fn render_prompt_multiline_indicator(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed("")
    }

    fn render_prompt_history_search_indicator(
        &self,
        _history_search: PromptHistorySearch,
    ) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed("")
    }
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

    // reedline loads/persists history via the `History` object itself (passed in
    // at construction, below), not via separate `load_history`/`save_history`
    // calls on the editor the way rustyline did -- `FileBackedHistory::with_file`
    // reads any existing file immediately, so this is the one place loading
    // happens at all.
    let history: Box<dyn reedline::History> = match crush_history_file() {
        Ok(file) => {
            if let Some(dir) = file.parent() {
                let _ = fs::create_dir_all(dir);
            }
            match FileBackedHistory::with_file(1000, file) {
                Ok(h) => Box::new(h),
                Err(_) => Box::new(FileBackedHistory::new(1000).expect("in-memory history")),
            }
        }
        Err(_) => Box::new(FileBackedHistory::new(1000).expect("in-memory history")),
    };

    // A background thread (crush's own single print
    // thread, see printer.rs) writing straight to the terminal while reedline's
    // `read_line` has it in raw mode and is tracking its own idea of what's on
    // screen is exactly what corrupted rendering and hung the next prompt in
    // scenarios involving a backgrounded job (confirmed directly via a minimal
    // repro). `ExternalPrinter` is reedline's own answer to this: other threads
    // send it lines, and reedline itself drains and displays them -- safely
    // interleaved with its own rendering -- on a ~100ms poll between key events,
    // rather than a foreign writer racing it.
    //
    // Wired to the print thread via `Printer::set_external_sender` only around
    // each individual `read_line` call below (enabled right before, disabled
    // right after), not for the whole session: `ExternalPrinter`'s own channel
    // is small and bounded (reedline's own default, 20 lines) and is only ever
    // drained by `read_line`'s own ~100ms poll -- so anything printed while
    // `read_line` isn't actually running (e.g. a foreground statement's own
    // result still being formatted/printed on its own thread after this
    // session's main thread has already moved on to wait for it some other
    // way) could fill that bound and block the printer thread forever, with
    // nothing left able to drain it until the *next* `read_line` call, which
    // this exact deadlock prevents from ever starting. Confirmed directly as a
    // real, deterministic hang this way. Outside an active `read_line` call,
    // there's no raw-mode screen state to corrupt in the first place -- the
    // plain, direct write `external_sender`'s own doc comment warns against is
    // only actually unsafe *during* one.
    let external_printer = reedline::ExternalPrinter::<String>::default();
    // Captured before `external_printer` itself is moved into the editor below --
    // `sender()` returns a cheaply cloneable handle onto the same channel, which is
    // all `set_external_sender` ever needed anyway.
    let external_printer_sender = external_printer.sender();

    // Unlike rustyline, reedline doesn't bind Tab to completion by default --
    // its own docs' own "integrate with custom tab completion" example does
    // exactly this: build a named menu, then explicitly bind a key to it.
    // `IdeMenu` (rather than e.g. `ColumnarMenu` or `DescriptionMenu`) is the one
    // that shows each candidate's own description (from `Completion::description`,
    // see `reedline_helper::CrushCompleter`) *and* actually supports quick/partial
    // completion below -- `DescriptionMenu` hardcodes `can_quick_complete`/
    // `can_partially_complete` to `false` unconditionally (its own doc comment:
    // "the menu stays active even with one record"), overriding the engine-level
    // flags entirely regardless of how they're set. `IdeMenu` implements both for
    // real, so it's the one that gives both behaviors: a visible description panel
    // for a real menu while still being able to shortcut past it entirely.
    const COMPLETION_MENU_NAME: &str = "completion_menu";
    // `IdeMenu::default()` defaults to `InputMode::Diff`: the completer only ever
    // sees the text typed *since the menu last activated*, diffed against a
    // snapshot taken at that point -- a convention some completers want (e.g. to
    // avoid re-querying on every keystroke), but not one crush's own
    // `complete(line, cursor, ...)` can use, since it re-parses the whole command
    // from `line[..cursor]` every time and has no notion of "since activation."
    // Confirmed directly: left at the default, pressing Tab a second time with an
    // unchanged buffer handed the completer an empty line with the real (now
    // out-of-bounds) cursor position, panicking the whole session. `CursorPrefix`
    // is the one that actually matches what crush's completer already expects:
    // `buffer[..cursor]` and the real cursor, the same shape rustyline always
    // passed.
    let completion_menu = Box::new(
        IdeMenu::default()
            .with_name(COMPLETION_MENU_NAME)
            .with_input_mode(InputMode::CursorPrefix),
    );
    let mut keybindings = default_emacs_keybindings();
    keybindings.add_binding(
        KeyModifiers::NONE,
        KeyCode::Tab,
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::Menu(COMPLETION_MENU_NAME.to_string()),
            ReedlineEvent::MenuNext,
        ]),
    );
    // Alt-H: show the signature and short help of the command the current
    // buffer is already invoking -- mirrors both fish's own default Alt-H
    // ("show man page for the current command") and the older zsh/ksh
    // `run-help` convention, so this is the binding users coming from either
    // shell already reach for. Confirmed free in `default_emacs_keybindings`:
    // the only `h`/`H` binding it sets up at all is plain Ctrl-H (backspace,
    // the classic ASCII-BS convention), which doesn't collide since Ctrl and
    // Alt are distinct modifiers. `ExecuteHostCommand`'s payload is an opaque
    // tag reedline never inspects, not a way to pass the buffer itself (see
    // `show_help_for_current_command`'s own doc comment for how the buffer
    // is actually read); a fixed tag is all that's needed since there's only
    // one host command so far.
    keybindings.add_binding(
        KeyModifiers::ALT,
        KeyCode::Char('h'),
        ReedlineEvent::ExecuteHostCommand(SHOW_HELP_HOST_COMMAND.to_string()),
    );

    // Highlighting asks native commands' helpers for output types through the
    // session's own pool (see `HelperPool::highlight_lookup`). Its warnings go
    // through the printer -- which routes them through reedline while `read_line`
    // runs -- rather than its default `eprintln!` into a raw-mode terminal.
    enable_session_helpers();
    if let Some(pool) = session_pool() {
        let warning_printer = printer.clone();
        pool.set_warning_sink(Box::new(move |message| {
            warning_printer.warning(Warning::new(message, None, None))
        }));
    }

    let mut editor = Reedline::create()
        .with_completer(Box::new(reedline_helper::CrushCompleter::new(
            global_state.clone(),
            global_env.clone(),
        )))
        .with_highlighter(Box::new(reedline_helper::CrushHighlighter::new(
            global_state.clone(),
            global_env.clone(),
        )))
        .with_hinter(Box::new(DefaultHinter::default()))
        .with_validator(Box::new(reedline_helper::CrushValidator))
        .with_history(history)
        .with_external_printer(external_printer)
        .with_menu(ReedlineMenu::EngineCompleter(completion_menu))
        .with_edit_mode(Box::new(Emacs::new(keybindings)))
        // "Quick": if the completer ever narrows to exactly one candidate, accept
        // it immediately instead of opening/keeping a one-item menu open.
        // "Partial": when there's more than one candidate but they share a common
        // prefix longer than what's typed, splice that shared prefix into the
        // buffer -- fish/bash-style "fill in what's unambiguous" -- before (or
        // instead of) showing the menu for the remaining ambiguity.
        .with_quick_completions(true)
        .with_partial_completions(true);
    // A helper's reply arrives on its client's reader thread after the line was
    // highlighted without it; this asks reedline to repaint (re-running the
    // highlighter) on its next poll, without printing anything. A request made while
    // `read_line` isn't running is dropped by reedline itself at the next
    // `read_line`, which paints fresh anyway.
    let repaint = editor.repaint_signal();
    set_redraw_hook(Box::new(move || repaint.request_repaint()));
    global_state.set_editor(Some(Box::new(editor)));
    // Set when Ctrl-D is pressed while jobs are still running, instead of exiting right
    // away (which would otherwise leave `main`'s final `threads().join(...)` blocked
    // forever waiting on them). Cleared by any other input, so only a Ctrl-D pressed
    // again as the very next thing confirms the exit and terminates those jobs.
    let mut pending_exit_confirmation = false;
    // The exact text last shown by Alt-H (see `show_help_for_current_command`),
    // so a second press that resolves to the same command doesn't stack a
    // duplicate copy below the first -- reset whenever the line it was shown
    // for stops being the one still being edited (submitted or aborted),
    // since a later press for the same command on a fresh line should show
    // the help again rather than silently no-op against a stale match.
    let mut last_shown_help: Option<String> = None;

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
        let crush_prompt = CrushPrompt { left: prompt };
        // See the comment where `external_printer` is built: only safe to route
        // background output through it while `read_line` is actually the one
        // draining it, i.e. for the exact duration of this one call.
        global_state
            .printer()
            .set_external_sender(Some(external_printer_sender.clone()));
        let readline = global_state
            .editor()
            .as_reedline_mut()
            .map(|rl| rl.read_line(&crush_prompt));
        global_state.printer().set_external_sender(None);

        match readline {
            Some(Ok(Signal::Success(mut cmd))) => {
                pending_exit_confirmation = false;
                last_shown_help = None;
                if cmd.is_empty() {
                    global_state.threads().reap(global_state.printer())
                } else {
                    match (cmd.trim(), global_state.language_mode()) {
                        ("!!", _) => {
                            // reedline already saved *this* "!!" line to history as
                            // its own entry (`read_line` does that unconditionally
                            // for any non-empty submitted buffer, see engine.rs) --
                            // searching backward and skipping that just-added entry
                            // (hence `.nth(1)`, not `.next()`) is what actually
                            // reaches the real previous command, matching
                            // rustyline's own `history().into_iter().last()`, which
                            // rustyline's `add_history_entry` call used to run
                            // *after* this branch, not before.
                            cmd = global_state
                                .editor()
                                .as_reedline_mut()
                                .and_then(|rl| {
                                    rl.history()
                                        .search(SearchQuery::everything(SearchDirection::Backward, None))
                                        .ok()
                                })
                                .and_then(|items| items.into_iter().nth(1))
                                .map(|item| item.command_line)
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
            Some(Ok(Signal::CtrlC(_))) => {
                pending_exit_confirmation = false;
                last_shown_help = None;
                global_state.printer().line("^C");
            }
            Some(Ok(Signal::CtrlD)) => {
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
            Some(Ok(Signal::HostCommand(tag))) => {
                pending_exit_confirmation = false;
                if tag == SHOW_HELP_HOST_COMMAND {
                    show_help_for_current_command(&global_env, global_state, &mut last_shown_help);
                }
                // `read_line`'s own next call resumes the suspended buffer/cursor
                // exactly as left (see `ExecuteHostCommand`'s doc comment and
                // `show_help_for_current_command`'s own) -- nothing to do here to
                // get the prompt back.
            }
            Some(Ok(Signal::ExternalBreak(_))) => {
                // crush never configures `with_break_signal`, so this is never
                // expected to actually occur -- `Signal` is `#[non_exhaustive]`,
                // so this arm exists to satisfy the match, not because it's a
                // real, reachable case here.
            }
            Some(Ok(_)) => {
                // Catch-all for any future non-exhaustive `Signal` variant.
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

        match global_state.editor().as_reedline_mut().map(|rl| rl.sync_history()) {
            Some(Err(err)) => global_state
                .printer()
                .line(&format!("Error: Failed to save history: {}", err)),
            None => {
                global_state.printer().line("no editor!");
                break;
            }
            _ => {}
        }
    }

    if let Some(Err(err)) = global_state.editor().as_reedline_mut().map(|rl| rl.sync_history()) {
        global_state
            .printer()
            .line(&format!("Error: Failed to save history: {}", err))
    }
    global_state.set_editor(None);
    global_state.printer().set_external_sender(None);
    // The session pool is a never-dropped static, so its helpers would otherwise
    // outlive the interactive loop. This also closes it, so a background start still
    // under way can't install a helper afterwards.
    if let Some(pool) = session_pool() {
        pool.shutdown_all();
    }
    signal_handle.close();
    Ok(())
}

/// Whether a `read_line()` error is a transient condition worth retrying rather than
/// exiting the whole interactive session. `ignore_terminal_control_signals()` deliberately
/// ignores SIGTTOU/SIGTTIN for crush's own process, which means a terminal read made while
/// crush is momentarily not the terminal's foreground process group (e.g. during a
/// Ctrl-Z/`bg` handoff) fails with `EIO` instead of suspending -- that EIO is the expected,
/// designed-for signal of that condition, not a real fatal error.
///
/// `read_line` returns a plain `std::io::Result<Signal>`, not `reedline::Result`
/// -- reedline's own doc comment on `read_line` calls out this exact distinction.
/// Whether reedline's own read path (crossterm-based event reading under the
/// hood, rather than rustyline's direct termios `read()`) actually surfaces this
/// same EIO condition is confirmed indirectly by the pty job-control test suite
/// passing (the Ctrl-Z/terminal-handoff scenarios this exists for), not verified
/// by a dedicated test of this function against a live terminal.
fn is_retryable_readline_error(err: &std::io::Error) -> bool {
    err.raw_os_error() == Some(nix::libc::EIO)
}

/// Alt-H's handler (see `run`'s own keybinding setup and the `HostCommand`
/// match arm). Only internal commands -- builtins and user-defined closures,
/// both of which are a `Value::Command`/`CompletionCommand::Known` -- are
/// supported so far; external commands need their own lookup (`man`, `--help`,
/// ...) and are left for later.
///
/// `Signal::HostCommand`'s own payload is just the fixed tag the keybinding
/// was bound with (see `ExecuteHostCommand`'s doc comment) -- not the buffer,
/// since reedline treats it as an opaque instruction, not a carrier for
/// editor state. The buffer/cursor are read directly off the suspended
/// `Reedline` editor instead, via `current_buffer_contents`/
/// `current_insertion_point` -- both still valid at this point because
/// `ExecuteHostCommand`, unlike a real submit, never clears them: reedline's
/// own test suite confirms the painter resumes this exact suspended state on
/// the very next `read_line` call, so whatever's printed here appears above
/// the user's still-intact, still-being-edited line once the loop comes back
/// around.
///
/// `last_shown` is the raw (pre-render) text shown by the previous call within
/// this same still-being-edited line (see `run`'s own reset points) -- a
/// repeat press that resolves to the exact same command is a no-op rather
/// than stacking a second, identical copy below the first. There's no way to
/// reliably erase/replace terminal output already committed as scrollback
/// (reedline has no "undo the last print" primitive, and the arithmetic to
/// hand-roll it would have to track exactly how many rows both the old help
/// block and the possibly-since-rewrapped prompt occupy -- fragile, and
/// wrong the moment anything else prints in between), so a genuinely
/// different command on a second press still prints a new block below the
/// first rather than overwriting it.
fn show_help_for_current_command(
    global_env: &Scope,
    global_state: &GlobalState,
    last_shown: &mut Option<String>,
) {
    let Some((line, cursor)) = global_state
        .editor()
        .as_reedline_ref()
        .map(|rl| (rl.current_buffer_contents().to_string(), rl.current_insertion_point()))
    else {
        return;
    };
    let Ok(lang::completion::parse::ParseResult::PartialArgument(result)) =
        lang::completion::parse::parse(&line, cursor, global_env, global_state.parser())
    else {
        // Either the cursor is still inside the command-name token itself (no
        // command resolved yet to show help for) or the line doesn't parse as
        // a command invocation at all -- both are "nothing to show", not errors.
        return;
    };
    match result.command {
        lang::completion::parse::CompletionCommand::Known(cmd) => {
            let text = format!("    {}\n\n{}", cmd.signature(), cmd.short_help());
            if last_shown.as_deref() == Some(text.as_str()) {
                return;
            }
            let colors = crush_lang::util::highlight::highlight_colors(global_env);
            let width = global_state.printer().width();
            if let Ok(rendered) = crush_lang::util::md::render(&text, width, colors) {
                global_state.printer().line(&rendered);
            }
            *last_shown = Some(text);
        }
        lang::completion::parse::CompletionCommand::Unknown => {
            let Some(text) = show_help_for_external_command(result.command_name.as_deref())
            else {
                return;
            };
            if last_shown.as_deref() == Some(text.as_str()) {
                return;
            }
            // Deliberately not run through `util::md::render` the way the
            // `Known` branch's `text` is -- `render`'s own code-block
            // handling runs the block's content through crush's *own*
            // syntax highlighter (exactly right for a `cmd.signature()`,
            // which really is crush source), but a man page's SYNOPSIS is
            // POSIX usage syntax, not crush's -- confirmed directly: doing
            // that colored `<path>` in git's own synopsis as a syntax
            // error, since crush's parser doesn't recognize angle-bracket
            // placeholders at all. `printer().line` already accepts and
            // correctly displays a preformatted multi-line string as-is
            // (the `Known` branch's own `rendered` is one too), so printing
            // `text` straight is both simpler and the actually-correct
            // choice here, not a shortcut.
            global_state.printer().line(&text);
            *last_shown = Some(text);
        }
    }
}

/// The external-command counterpart of `show_help_for_current_command`'s own
/// `Known` branch -- `name` is the bareword text of an unresolved command
/// position (`None` for anything that isn't a plain, unquoted identifier,
/// e.g. a quoted string or substitution, which can't be a real `$PATH` entry
/// either). Returns the already-assembled, ready-to-print (not markdown-
/// rendered -- see the `Unknown` match arm above) help text, or `None` if
/// `name` isn't actually a real external command, or `util::man::lookup`
/// found nothing to show for it.
fn show_help_for_external_command(name: Option<&str>) -> Option<String> {
    let name = name?;
    if !matches!(
        lang::command_invocation::resolve_external_command(name),
        Ok(Some(_))
    ) {
        return None;
    }
    let info = crush_lang::util::man::lookup(name)?;
    let synopsis = info
        .synopsis
        .lines()
        .map(|l| format!("    {}", l))
        .collect::<Vec<_>>()
        .join("\n");
    Some(match (synopsis.is_empty(), info.description.is_empty()) {
        (true, true) => return None,
        (true, false) => info.description,
        (false, true) => synopsis,
        (false, false) => format!("{}\n\n{}", synopsis, info.description),
    })
}

#[cfg(test)]
mod tests {
    use super::is_retryable_readline_error;
    use std::io;

    #[test]
    fn retries_on_eio() {
        let err = io::Error::from_raw_os_error(nix::libc::EIO);
        assert!(is_retryable_readline_error(&err));
    }

    #[test]
    fn does_not_retry_on_other_io_errors() {
        let err = io::Error::from_raw_os_error(nix::libc::ENOENT);
        assert!(!is_retryable_readline_error(&err));
    }
}
