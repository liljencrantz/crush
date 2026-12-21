mod builtins;
#[cfg(test)]
mod lang_tests;
use crush_lang as lang;
use crush_lang::util;
use crush_lang::value_literal;

use crate::lang::errors::{CrushErrorType, CrushResult, command_error};
use crush_interactive as interactive;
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
use std::path::PathBuf;
use crate::util::env;

#[derive(PartialEq, Eq)]
enum Mode {
    Interactive,
    Pup,
    File(PathBuf),
    Help,
    NativeFixture(String),
}

struct Config {
    mode: Mode,
}

fn parse_args() -> CrushResult<Config> {
    // `args_os`, not `args`: the latter panics on an argument that isn't valid UTF-8,
    // e.g. a script whose file name isn't.
    let args = std::env::args_os().collect::<Vec<_>>();
    let mut mode = Mode::Interactive;
    let mut all_files = false;
    let mut native_fixture_next = false;
    for arg_os in &args[1..] {
        let decoded = pua_escape::from_os_str(arg_os);
        let arg = decoded.as_ref();
        if all_files {
            mode = Mode::File(PathBuf::from(arg_os))
        } else if native_fixture_next {
            mode = Mode::NativeFixture(arg.to_string());
            native_fixture_next = false;
        } else {
            match arg {
                "--pup" | "-p" => mode = Mode::Pup,
                "--interactive" | "-i" => mode = Mode::Interactive,
                "--help" | "-h" => mode = Mode::Help,
                "--native-test-fixture" => native_fixture_next = true,
                "--" => all_files = true,
                file => {
                    if file.starts_with("-") {
                        return command_error(format!("Unknown argument {}", file));
                    }
                    mode = Mode::File(PathBuf::from(arg_os))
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

/// The OS default disposition for SIGTERM already terminates the process -- this
/// doesn't change that outcome, only *how* it happens: routes it through
/// `std::process::exit` (which runs Rust's normal atexit machinery, including an
/// instrumented binary's own LLVM coverage-profile writer) instead of the kernel's raw
/// termination path, which runs none of that. Same pattern as `install_graceful_shutdown`
/// in dns-service/grpc-service/ssh-service's own `main.rs` -- needed here too because
/// `tests/pty_test_helpers.crush`-driven tests spawn real nested `crush` sessions and
/// tear them down by killing the whole process tree (see `kill_process_tree` in
/// src/builtins/pty/session.rs); a session that only ever receives SIGKILL there, never
/// SIGTERM, can never flush its own coverage data no matter what it ran, regardless of
/// anything this function does. Installed unconditionally, not just for interactive
/// sessions: a bare SIGTERM should just mean "stop", here exactly as it already did
/// before this existed.
///
/// In pup mode (see `install_pup_shutdown`) the same signal first terminates every
/// job this process is running.
fn install_graceful_shutdown() {
    std::thread::spawn(|| {
        let mut signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGTERM])
            .expect("failed to register SIGTERM handler");
        signals.forever().next();
        terminate_pup_jobs();
        std::process::exit(0);
    });
}

/// Set only in pup mode, by `install_pup_shutdown`.
static PUP_STATE: std::sync::OnceLock<GlobalState> = std::sync::OnceLock::new();
/// Set once `terminate_pup_jobs` has started: from then on, it alone ends the process.
/// Terminating the jobs also ends the closure pup's main thread is running, which
/// would otherwise go on to exit the process immediately -- before the jobs' own
/// control threads had acted on it (e.g. `cmd`'s `killpg` of its external process).
static PUP_SHUTTING_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The most a pup-mode process waits, after terminating its jobs, for them to
/// actually finish before exiting anyway -- comfortably under `do`'s own 2s SIGKILL
/// fallback (`TERMINATE_GRACE` in src/builtins/users.rs), so a nested `do` still
/// working through its SIGTERM retries gets most of its time without this process ever
/// outliving its own parent's patience.
const PUP_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_millis(1500);
const PUP_SHUTDOWN_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// A `crush --pup` process (what `$users.me.do`/`$remote.exec` run a closure in) is
/// asked to stop by its parent with SIGTERM (`do` sends it via sudo, see
/// `control_child` in src/builtins/users.rs), or gets SIGHUP when the sudo owning its
/// pty dies. Plain `exit` would leave every external process the closure had started
/// (`cmd ... &`, or a foreground `cmd` it is blocked in) running, orphaned -- `cmd`
/// gives each one its own process group, out of reach of any signal aimed at this
/// process's own. Confirmed directly: `cmd sleep 4471 &` inside a terminated `do`
/// survived under pid 1. So terminate every job first, through the same job-control
/// path `terminate` uses, then exit.
fn install_pup_shutdown(global_state: &GlobalState) {
    let _ = PUP_STATE.set(global_state.clone());
    std::thread::spawn(|| {
        let mut signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGHUP])
            .expect("failed to register SIGHUP handler");
        signals.forever().next();
        terminate_pup_jobs();
        std::process::exit(0);
    });
}

/// Terminates every job, then waits -- at most `PUP_SHUTDOWN_GRACE` -- until none is
/// left: each terminated job's own control thread has to act on it first (e.g. `cmd`'s
/// `killpg` of its external process, a nested `do`'s signals to its sudo), and a job is
/// only gone once its threads have finished. Finished threads are joined here
/// (`try_join_job`, which never blocks) so their jobs can actually go away. The
/// termination itself runs on a thread of its own: a controller's `terminate()` can
/// block (see `GlobalState::terminate`), and must not stall this past the deadline.
fn terminate_pup_jobs() {
    if let Some(state) = PUP_STATE.get() {
        PUP_SHUTTING_DOWN.store(true, std::sync::atomic::Ordering::SeqCst);
        let deadline = std::time::Instant::now() + PUP_SHUTDOWN_GRACE;
        let terminating = state.clone();
        std::thread::spawn(move || {
            for job in terminating.jobs() {
                let _ = terminating.terminate(job.id);
            }
        });
        while std::time::Instant::now() < deadline {
            let jobs = state.jobs();
            if jobs.is_empty() {
                break;
            }
            for job in jobs {
                let _ = state.threads().try_join_job(job.id);
            }
            std::thread::sleep(PUP_SHUTDOWN_POLL);
        }
    }
}

fn run() -> CrushResult<i32> {
    install_graceful_shutdown();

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

    let (printer, print_handle) = match &config.mode {
        Mode::Pup | Mode::NativeFixture(_) => printer::noop(),
        _ => printer::init(Some(root_scope.clone())),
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

    let global_state = GlobalState::new(printer, run_mode, root_scope.clone())?;

    set_initial_locale(&global_state);

    let pretty_printer = create_pretty_printer(global_state.printer().clone(), &global_state);

    declare(&root_scope, &global_state)?;

    match config.mode {
        Mode::Interactive => interactive::run(local_scope.clone(), &pretty_printer, &global_state)?,

        Mode::Pup => {
            install_pup_shutdown(&global_state);
            // Any failure has already been reported to the calling crush process as
            // pup's own top-level `error` frame (see `execute::pup_to`) -- printing it
            // here too would only reach the caller a second time, as an unstructured
            // line of stderr. Still exits nonzero, unless the closure already chose
            // its own status (`exit`).
            if execute::pup(local_scope.clone(), std::io::stdin(), &global_state).is_err()
                && global_state.exit_status().is_none()
            {
                global_state.set_exit_status(1);
            }
            // See `PUP_SHUTTING_DOWN`: the shutdown thread exits the process itself.
            while PUP_SHUTTING_DOWN.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::park();
            }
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

        Mode::NativeFixture(scenario) => {
            execute::native_fixture(&scenario, &global_state)?;
        }
    }
    let status = global_state.exit_status().unwrap_or(0);
    // Cleared before `threads().join()` below, not just before `print_handle.join()`
    // at the very end: a script-level result like `$r := $users.me.do {...}` can hold
    // a nested stream's local receiving end alive (e.g. `$r.x`, an unread/partially-read
    // stream) for as long as `local_scope` keeps it reachable. The background threads
    // serving it (`do`'s "sudo:control"/"sudo:relay", see src/builtins/users.rs) only
    // finish once that receiver is actually dropped -- releasing their own sender via an
    // ordinary local channel disconnect, which is what triggers the outgoing
    // `StreamControl{cancel}` that lets the remote side stop producing. With the clear
    // done only after `threads().join()` (as this used to read), nothing would ever
    // drop that receiver, so the join below waited forever for threads that were
    // themselves waiting on this clear to happen. Confirmed directly: a script
    // reading only a prefix of an unbounded `do`-returned nested stream hung here
    // indefinitely before this reordering, and returned promptly once moved earlier.
    //
    // `local_scope` specifically, not just `root_scope`: a namespace `$var.use`d at the
    // top level of a script lives on in `local_scope`'s own `uses` list, and a
    // crush-file module's namespace (`crush-lang/src/modules.rs`) keeps its loader --
    // which holds a `GlobalState` clone, and so the printer -- alive for as long as it
    // exists. Left uncleared, that would also keep the printer thread waiting forever
    // in `print_handle.join()` at the very end of this function.
    local_scope.clear()?;
    drop(local_scope);
    root_scope.clear()?;
    drop(root_scope);
    global_state.threads().join(global_state.printer());
    // Runs unconditionally, regardless of Mode or whether the script called `exit` --
    // a pty session a script forgot to :close (or errored out before reaching) must not
    // leave its spawned process running past the end of the crush process that created
    // it.
    crate::builtins::pty::close_all_sessions();
    drop(pretty_printer);
    drop(global_state);
    // Explicit, not just the drops above: `create_pretty_printer`'s own detached
    // output-formatting thread (see pretty.rs) has no `JoinHandle` to wait on here,
    // and can still be mid-`print_value` at this point -- keeping its own `Printer`
    // clone alive for as long as that takes. Without this, `print_handle.join()`
    // below would wait for that same, unbounded amount of time instead of actually
    // exiting promptly. See `Printer::shutdown`'s own doc comment.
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
