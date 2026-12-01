use crate::lang::any_sequence::AnySequence;
use crate::lang::any_str::AnyStr;
use crate::lang::command::OutputType::Known;
use crate::lang::command::OutputType::Unknown;
use crate::lang::command::{Command, CrushCommand};
use crate::lang::data::r#struct::Struct;
use crate::lang::errors::{CrushResult, command_error, terminate};
use crate::lang::job_control::{ChannelBasedController, StreamControlMessage};
use crate::lang::serialization::{
    ExitStatusCheck, ResponseContext, apply_exit_status_backstop, check_exit_status,
    read_pup_response, serialize_writer, write_pup_command,
};
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::state::this::This;
use crate::lang::value::{Value, ValueType};
use crate::lang::{data::table::ColumnType, data::table::Row};
use crate::util::logins;
use crate::util::user_map::{get_all_users, get_user};
use crossbeam::channel::{Receiver, RecvTimeoutError, bounded, select};
use nix::sys::signal;
use nix::unistd::{Pid, getuid};
use signature::signature;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[signature(
    users.me,
    can_block = false,
    output = Known(ValueType::Struct),
    short = "Current user.",
    example = "# Show my own uid",
    example = "$users.me.uid",
)]
struct Me {}

fn me(context: CommandContext) -> CrushResult<()> {
    context.output.send(get_user_by_uid(getuid())?)
}

static CURRENT_OUTPUT_TYPE: [ColumnType; 5] = [
    ColumnType::new("name", ValueType::String, "the username."),
    ColumnType::new("tty", ValueType::String, "the terminal the session is connected to."),
    ColumnType::new("host", ValueType::OneOf(std::borrow::Cow::Borrowed(&[ValueType::String, ValueType::Empty])), "the remote host the session originated from, if known."),
    ColumnType::new("time", ValueType::Time, "when the session began."),
    ColumnType::new("pid", ValueType::Integer, "the id of the session's login process."),
];

#[signature(
    users.current,
    can_block = true,
    output = Known(ValueType::TableInputStream(CURRENT_OUTPUT_TYPE.to_vec())),
    short = "List all currently logged in users with their tty, login time, etc.",
    example = "# Find the username of the latest user to login in to this system",
    example = "$($users.current | sort time --reverse)[0] | member name",
)]
struct Current {}

fn current(context: CommandContext) -> CrushResult<()> {
    let output = context.initialize_output(&CURRENT_OUTPUT_TYPE)?;

    for l in logins::list()? {
        output.send(Row::new(vec![
            Value::from(l.user),
            Value::from(l.tty),
            l.host.map(Value::from).unwrap_or(Value::Empty),
            Value::Time(l.time),
            Value::from(l.pid),
        ]))?;
    }
    Ok(())
}

static LIST_OUTPUT_TYPE: [ColumnType; 6] = [
    ColumnType::new("name", ValueType::String, "the username."),
    ColumnType::new("home", ValueType::File, "the user's home directory."),
    ColumnType::new("shell", ValueType::File, "the user's login shell."),
    ColumnType::new("information", ValueType::String, "the user's full name or other descriptive information (the GECOS field)."),
    ColumnType::new("uid", ValueType::Integer, "the user's id."),
    ColumnType::new("gid", ValueType::Integer, "the id of the user's primary group."),
];

pub fn user_struct() -> &'static Struct {
    static CELL: OnceLock<Struct> = OnceLock::new();
    CELL.get_or_init(|| {
        let do_cmd = <dyn CrushCommand>::command(
            r#do,
            true,
            AnySequence::Borrowed(&[
                AnyStr::Borrowed("global"),
                AnyStr::Borrowed("user"),
            ]),
            "users[USERNAME].do command=command",
            "Run specified closure or command as another user.",
            Some("# Example\
    # Calculate what root thinks 1+1 is
    users[root].do {(1+1)}"),
            Unknown,
            AnySequence::Borrowed(&[]),
            None,
            None,
        );
        Struct::new(vec![("do", Value::Command(do_cmd))], None)
    })
}

#[signature(
    users.r#do,
    can_block = true,
    short = "Execute a lambda as another user.",
)]
pub struct Do {
    #[description("the command to run as another user.")]
    command: Command,
}

/**
Current implementation is crude and grossly inefficient.

Firstly, it just shells out to the sudo command - which leads to potential visual problems with
the terminal.

Secondly, it creates 3 separate subthreads just to deal with stdin, stdout and stderr without
blocking while the main thread waits for the command to exit. It is easy to do this much more
efficiently, but this was the most straight forward implementation and the sudo command should
never be run in a loop regardless.
 */
fn r#do(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Do = Do::parse(context.remove_arguments(), &context.global_state.printer())?;
    let this = context.this.r#struct()?;
    if let Some(Value::String(username)) = this.get("username") {
        let mut cmd = process::Command::new("sudo");
        let printer = context.global_state.printer().clone();

        let exe = std::env::current_exe()?.to_str().ok_or("crush")?.to_string();

        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        // Registered before anything is spawned, the same as `cmd_internal`: a
        // terminate/pause/resume arriving any time after this point lands in
        // `control_receiver` and is acted on by the "sudo:control" thread below once
        // it starts, rather than being broadcast to nobody. Without this, terminating
        // a `do` job only stopped crush *waiting* on it -- the sudo and `crush --pup`
        // processes kept running, orphaned, forever (confirmed directly: `timeout 3s {
        // ... | $users.me.do {...} }` timed out promptly and left both spinning).
        let (control_sender, control_receiver) = bounded(1);
        context
            .command_handle()
            .register(Arc::from(ChannelBasedController::new(control_sender)));
        // A terminate that already happened before the line above was broadcast to
        // every controller registered *at that time* and will never be re-sent (see
        // `cmd_internal`'s identical check, and `remote.rs`'s `run_remote`, for the
        // race in full). Checked before spawning, so there is nothing to clean up yet.
        if context.command_handle().job_handle.termination_requested() {
            return terminate();
        }

        // Whether sudo gets a process group of its own, as `cmd` gives every external
        // command: only then do job-control signals reach the command sudo runs (see
        // `control_child`). But a sudo outside the terminal's foreground group can't
        // read a password from it -- confirmed directly, via a real pty session, that
        // `users[root].do {...}` then just printed "Password:" over and over instead
        // of prompting. So with a controlling terminal, it only gets one when a
        // `sudo -n` probe shows no password is needed (cached credentials, NOPASSWD,
        // or the target being the current user), and then runs with `-n` itself, so
        // credentials expiring in between fail cleanly instead of reviving that loop.
        // Without a terminal, sudo can't prompt on one anyway.
        let terminal = has_controlling_terminal();
        let own_group = !terminal || sudo_needs_no_password(&username.to_string());
        if own_group {
            cmd.process_group(0);
            if terminal {
                cmd.arg("--non-interactive");
            }
        }
        cmd.arg("--user").arg(&username.to_string());
        cmd.arg("--").arg(exe).arg("--pup");

        let mut child = cmd.spawn()?;
        let child_pid = Pid::from_raw(child.id() as i32);
        // Disconnected (by dropping the sender) by the "sudo:stderr" thread right after
        // `child.wait()` reaps the child, so the "sudo:control" thread stops signaling
        // a pid (and process group) the OS is now free to reuse.
        let (exited_sender, exited_receiver) = bounded::<()>(0);
        if let Err(err) = context.global_state.threads().spawn(
            "sudo:control",
            &context.next_command_handle(),
            move || {
                control_child(child_pid, own_group, terminal, &control_receiver, &exited_receiver);
                Ok(())
            },
        ) {
            // Nothing would ever be able to stop the child otherwise.
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
        let mut stdin = child.stdin.take().ok_or("Expected stdin stream")?;
        let input = context.input.clone();
        let command = cfg.command;
        let stdin_job = context.command_handle().job_handle.clone();

        context.global_state.threads().spawn(
            "sudo:stdin",
            &context.next_command_handle(),
            move || {
                // Only forwarding our own pipeline input at all (not
                // `context.input`'s own placeholder `Value::Empty` for a
                // non-pipeline `do`) keeps a closure run remotely seeing
                // `context.input.is_pipeline()` the same way it would have
                // locally (e.g. `schedule`'s own heartbeat-vs-piped check).
                let has_input = input.is_pipeline();
                let result = write_pup_command(Value::Command(command), has_input, &mut stdin)
                    .and_then(|()| match has_input {
                        true => serialize_writer(input.recv()?, stdin)?.join(),
                        false => Ok(()),
                    });
                // Writing to a child killed by a terminate fails (broken pipe) as
                // expected, not as an error worth printing -- see "sudo:stdout" below.
                if result.is_err() && stdin_job.termination_requested() {
                    return Ok(());
                }
                result
            },
        )?;

        // The child's exit status, for the exit-status backstop (see
        // `apply_exit_status_backstop` for the policy, shared with native commands):
        // sent by the "sudo:stderr" thread below once `child.wait()` returns, and
        // polled -- never blocked on -- by exactly one of two places: the
        // "sudo:stdout" thread itself for an atomic value or a failed read, or a
        // streamed value's own completion step (`stream_exit_check`) once that
        // stream has been read to its own end. Deliberately a poll
        // (`try_recv`), not a wait (`recv`): `do`'s reported `$status` must not
        // depend on the child having already exited, since it may legitimately
        // still be running -- most commonly because it's still serving a nested
        // stream the caller hasn't read yet -- in which case there is nothing to
        // judge yet, and the override is skipped in favor of trusting the result
        // already in hand. A real `sudo` (or equivalent) failure that happens
        // after relaying an apparently-ok result, while the caller hasn't yet
        // polled this, is accepted as uncaught: narrower coverage than blocking
        // would give, in exchange for never hanging `do` on an unread stream or
        // force-cancelling one a caller still wants. See
        // `ResponseContext::finish_exchange`'s doc comment for where
        // unconditional cancellation (the alternative that was tried and
        // reverted) actually belongs instead -- explicit job termination, not
        // this ordinary-completion path.
        let (exit_sender, exit_receiver) = crossbeam::channel::bounded::<process::ExitStatus>(1);
        let exit_check = move |receiver: &crossbeam::channel::Receiver<process::ExitStatus>| {
            match receiver.try_recv() {
                Ok(status) => check_exit_status("do", status),
                // Not yet known (the child may still legitimately be running) or
                // never will be (the "sudo:stderr" thread failed before sending) --
                // either way, no status to judge, so no override.
                Err(_) => Ok(()),
            }
        };
        let stream_receiver = exit_receiver.clone();
        let stream_exit_check: ExitStatusCheck = Box::new(move || exit_check(&stream_receiver));

        // Warnings the closure reported remotely (`log` frames) are attributed to this
        // call site, and the shared flag records whether a structured `Error` frame
        // arrived anywhere in the response.
        let response_context = ResponseContext::new(
            context.global_state.clone(),
            Some("do".to_string()),
            Some(context.source.clone()),
        );

        let stdout = child.stdout.take().ok_or("Expected output stream")?;
        let env = context.scope.clone();
        let my_context = context.clone();
        context.global_state.threads().spawn(
            "sudo:stdout",
            &context.next_command_handle(),
            move || {
                // The structured-error flag's writer for the top-level outcome and an
                // atomic value is this very thread (inside `read_pup_response`), so
                // reading it below is race-free; a streamed value's own reader thread
                // writes it for the stream, read only by the stream's completion step.
                let result = match read_pup_response(stdout, &env, &response_context, Some(stream_exit_check)) {
                    Ok(value) => {
                        let is_stream =
                            matches!(value, Value::TableInputStream(_) | Value::BinaryInputStream(_));
                        // Forwarded immediately, before the child need have exited --
                        // see the `child.wait()` comment below for why that matters.
                        my_context.output.send(value)?;
                        if is_stream {
                            // The stream's own completion step runs the backstop.
                            Ok(())
                        } else {
                            // The value just sent downstream may itself hold a
                            // nested stream (e.g. a struct field) the caller hasn't
                            // read yet -- or ever will. There is no way to tell
                            // which from here, so nothing is cancelled: the child
                            // may legitimately still be running (still serving
                            // that stream), which is exactly why `exit_check`
                            // (above) polls rather than blocks. Overrides the
                            // value already sent downstream, exactly like a
                            // native command's atomic response, but only if a
                            // status is already known.
                            apply_exit_status_backstop(Ok(()), &response_context, || {
                                exit_check(&exit_receiver)
                            })
                        }
                    }
                    Err(err) => apply_exit_status_backstop(Err(err), &response_context, || {
                        exit_check(&exit_receiver)
                    }),
                };
                // A terminated job's child was killed on purpose (see `control_child`):
                // the truncated response or kill-signal exit status that follows is
                // the expected consequence, not an error worth printing.
                if result.is_err() && my_context.command_handle().job_handle.termination_requested() {
                    return Ok(());
                }
                result
            },
        )?;

        let mut stderr = child.stderr.take().ok_or("Expected error stream")?;
        context.global_state.threads().spawn(
            "sudo:stderr",
            &context.next_command_handle(),
            move || {
                // Neither a read error nor non-UTF-8 output returns early: the
                // `child.wait()` below must always run, both to reap the child and to
                // keep the "sudo:control" thread able to signal it until it has.
                let mut buff = Vec::new();
                let read_result = stderr.read_to_end(&mut buff);
                let errors = String::from_utf8_lossy(&buff);
                for e in errors.split('\n') {
                    let err = e.trim();
                    if !err.is_empty() {
                        printer.error(err);
                    }
                }
                // `child.wait()`, not awaited on `do`'s own dispatching thread: the
                // remote process can legitimately keep running long after its own
                // result has already been sent downstream as a still-live stream
                // handle (see `serialize_writer`'s own doc comment) -- waiting here
                // instead, on this already-blocks-until-stderr-closes thread, means
                // `do` itself returns as soon as that result is in hand, not only
                // once the whole remote process exits. Confirmed directly: without
                // this, `$users.me.do {schedule 1s}` -- a command that, like any
                // heartbeat-mode schedule, never exits on its own -- never let `do`
                // return at all, even though its own stream was already fully
                // readable.
                // Handed to whichever side runs the exit-status backstop (see
                // `exit_sender` above); fails harmlessly if nothing is left to check,
                // e.g. a streamed value dropped undrained.
                let status = child.wait();
                drop(exited_sender);
                let _ = exit_sender.send(status?);
                read_result?;
                Ok(())
            },
        )?;

        Ok(())
    } else {
        command_error("Invalid user")
    }
}

/// How long `control_child` keeps asking sudo to relay a `SIGTERM` to its command
/// (giving the `crush --pup` there time to terminate its own jobs, see
/// `install_pup_shutdown` in main.rs) before falling back to `SIGKILL`.
const TERMINATE_GRACE: Duration = Duration::from_secs(2);
/// How often, within `TERMINATE_GRACE`, that `SIGTERM` is re-sent -- see
/// `control_child` for why once is not enough.
const TERMINATE_RETRY: Duration = Duration::from_millis(100);

/// Whether this process has a controlling terminal, i.e. one sudo could prompt on.
fn has_controlling_terminal() -> bool {
    std::fs::File::open("/dev/tty").is_ok()
}

/// Whether sudo would run a command as `username` without asking for a password.
fn sudo_needs_no_password(username: &str) -> bool {
    process::Command::new("sudo")
        .args(["--non-interactive", "--user", username, "--", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The "sudo:control" thread's body: maps this job's control messages onto real
/// signals for the `sudo` child `pid`, until `exited` disconnects (the child has been
/// reaped) or the job is terminated. `own_group` is whether sudo was given its own
/// process group (see `r#do`): if so, continue/kill go to that whole group; otherwise
/// only to sudo itself, since its group is crush's own. `terminal` is whether crush
/// has a controlling terminal.
///
/// Terminate always starts gracefully, with `SIGTERM` to sudo, which relays it to the
/// command -- as the target user, so it works even for `users[root].do {...}` run by
/// an ordinary user, who may not signal that root process directly. The `crush --pup`
/// there then terminates its own jobs (and so whatever external processes its closure
/// started, which live in process groups of their own) before exiting; a bare
/// `SIGKILL` would leave those orphaned. `SIGCONT` first wakes a paused job. The
/// `SIGTERM` is re-sent every `TERMINATE_RETRY`: confirmed directly, one reaching sudo
/// right after a `SIGSTOP`/`SIGCONT` pair (a paused-then-terminated job) is not relayed
/// at all, while one sent a moment later is. `SIGKILL` is the last resort after
/// `TERMINATE_GRACE`.
///
/// Pause/Resume, with its own group: `SIGSTOP`/`SIGCONT` to the group, as in `cmd`,
/// except with a terminal, where sudo (`use_pty`, the default since sudo 1.9.14) runs
/// the command in a session of its own on a new pty, out of the group's reach: then
/// `SIGTSTP` to sudo, which relays it -- confirmed directly, via a real pty session,
/// that this stops the command (and sudo then stops itself), and that `SIGCONT` to
/// sudo resumes both. Without its own group (sudo had to prompt for a password, see
/// `r#do`), pause does nothing at all: a `SIGSTOP` would stop only sudo, and sudo,
/// sharing crush's foreground group, ignores a `SIGTSTP` (confirmed directly, even one
/// sent from another process group). Nor does pause ever reach an external command
/// the closure started (`cmd`, in a process group of its own): it stops the remote
/// crush, not its children -- unlike terminate (see `install_pup_shutdown`). There
/// is no terminal
/// handoff for `ResumeForeground` (it is just a Resume here): `do`'s child always has
/// piped stdin/stdout/stderr and never takes over crush's terminal for its output.
fn control_child(
    pid: Pid,
    own_group: bool,
    terminal: bool,
    control: &Receiver<StreamControlMessage>,
    exited: &Receiver<()>,
) {
    let target = if own_group { Pid::from_raw(-pid.as_raw()) } else { pid };
    loop {
        select! {
            recv(exited) -> _ => return,
            recv(control) -> message => match message {
                Ok(StreamControlMessage::Terminate) => {
                    let _ = signal::kill(target, signal::Signal::SIGCONT);
                    let deadline = Instant::now() + TERMINATE_GRACE;
                    loop {
                        let _ = signal::kill(pid, signal::Signal::SIGTERM);
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        match exited.recv_timeout(TERMINATE_RETRY.min(deadline - now)) {
                            Err(RecvTimeoutError::Timeout) => {}
                            _ => return,
                        }
                    }
                    let _ = signal::kill(target, signal::Signal::SIGKILL);
                    return;
                }
                Ok(StreamControlMessage::Pause) if own_group => {
                    let _ = match terminal {
                        true => signal::kill(pid, signal::Signal::SIGTSTP),
                        false => signal::kill(target, signal::Signal::SIGSTOP),
                    };
                }
                Ok(StreamControlMessage::Resume) | Ok(StreamControlMessage::ResumeForeground) if own_group => {
                    let _ = signal::kill(target, signal::Signal::SIGCONT);
                }
                Ok(StreamControlMessage::Pause)
                | Ok(StreamControlMessage::Resume)
                | Ok(StreamControlMessage::ResumeForeground) => {}
                // Every controller handle dropped: nothing can ask for anything any
                // more, but the child may still be running -- just wait for it.
                Err(_) => {
                    let _ = exited.recv();
                    return;
                }
            },
        }
    }
}

#[signature(
    users.list,
    can_block = true,
    output = Known(ValueType::table_input_stream(&LIST_OUTPUT_TYPE)),
    short = "List all users on the system.",
)]
struct List {}

fn list(context: CommandContext) -> CrushResult<()> {
    let output = context.initialize_output(&LIST_OUTPUT_TYPE)?;
    for u in get_all_users()? {
        output.send(Row::new(vec![
            Value::from(u.name),
            Value::from(u.home),
            Value::from(u.shell),
            Value::from(u.information),
            Value::from(u.uid),
            Value::from(u.gid),
        ]))?;
    }
    Ok(())
}

#[signature(
    users.__getitem__,
    can_block = false,
    output = Known(ValueType::Struct),
    short = "Find a user by name.",
    example = "# Remove the file foo.txt as root",
    example = "users[root].do {rm foo.txt}",
)]
struct GetItem {
    #[description("the name of the user to find.")]
    name: String,
}

fn __getitem__(mut context: CommandContext) -> CrushResult<()> {
    let cfg: GetItem = GetItem::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.output.send(get_user_by_name(&cfg.name)?)
}

fn get_user_by_name(input_name: &str) -> CrushResult<Value> {
    match get_user(input_name) {
        Ok(user) => Ok(Value::Struct(Struct::new(
            vec![
                ("username", Value::from(input_name)),
                ("name", Value::from(user.name)),
                ("home", Value::from(user.home)),
                ("shell", Value::from(user.shell)),
                ("information", Value::from(user.information)),
                ("uid", Value::from(user.uid)),
                ("gid", Value::from(user.gid)),
            ],
            Some(user_struct().clone()),
        ))),
        Err(e) => Err(e),
    }
}

/// Same as `get_user_by_name`, but keyed by uid -- for `me`, which already has its own
/// uid from `getuid()` and would otherwise pay for a by-uid-then-by-name round trip
/// through the passwd database (`get_current_username` to resolve the name, then this
/// function's own lookup to resolve it right back to a `UserData`) to get a value this
/// gets in one lookup.
fn get_user_by_uid(uid: nix::unistd::Uid) -> CrushResult<Value> {
    match crate::util::user_map::get_user_by_uid(uid) {
        Ok(user) => Ok(Value::Struct(Struct::new(
            vec![
                ("username", Value::from(user.name.clone())),
                ("name", Value::from(user.name)),
                ("home", Value::from(user.home)),
                ("shell", Value::from(user.shell)),
                ("information", Value::from(user.information)),
                ("uid", Value::from(user.uid)),
                ("gid", Value::from(user.gid)),
            ],
            Some(user_struct().clone()),
        ))),
        Err(e) => Err(e),
    }
}

static USERS_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "me" => Entry::Value(|| Ok(Value::Command(Me::create_command()))),
    "current" => Entry::Value(|| Ok(Value::Command(Current::create_command()))),
    "list" => Entry::Value(|| Ok(Value::Command(List::create_command()))),
    "__getitem__" => Entry::Value(|| Ok(Value::Command(GetItem::create_command()))),
};

pub fn declare(root: &Scope) -> CrushResult<()> {
    root.create_lazy_namespace(
        "users",
        "User commands.",
        Some(
            "Commands for querying user accounts and login sessions on this system: \
             `$users.me` for the current user, `$users.current` for everyone currently logged \
             in (tty, login time, ...), `$users.list` for every account that exists, and \
             `users[username]` to look one up by name -- the resulting struct has a `do` \
             method to run a closure as that user, e.g. `users[root].do {rm foo.txt}`. This \
             reads local system account data, not any particular authentication or identity \
             provider."
                .into(),
        ),
        &USERS_COMMANDS,
    )?;
    Ok(())
}
