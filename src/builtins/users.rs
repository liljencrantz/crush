use crate::lang::any_sequence::AnySequence;
use crate::lang::any_str::AnyStr;
use crate::lang::command::OutputType::Known;
use crate::lang::command::OutputType::Unknown;
use crate::lang::command::{Command, CrushCommand};
use crate::lang::data::r#struct::Struct;
use crate::lang::errors::{CrushResult, command_error};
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
use nix::unistd::getuid;
use signature::signature;
use std::io::Read;
use std::process;
use std::process::Stdio;
use std::sync::OnceLock;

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

        cmd.arg("--user").arg(&username.to_string());
        cmd.arg("--").arg(exe).arg("--pup");
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = cmd.spawn()?;
        let mut stdin = child.stdin.take().ok_or("Expected stdin stream")?;
        let input = context.input.clone();
        let command = cfg.command;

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
                write_pup_command(Value::Command(command), has_input, &mut stdin)?;
                if has_input {
                    serialize_writer(input.recv()?, stdin)?.join()?;
                }
                Ok(())
            },
        )?;

        // The child's exit status, for the exit-status backstop (see
        // `apply_exit_status_backstop` for the policy, shared with native commands):
        // sent by the "sudo:stderr" thread below once `child.wait()` returns, and
        // received by exactly one of two places -- the "sudo:stdout" thread itself for
        // an atomic value or a failed read, or a streamed value's own completion step
        // (`stream_exit_check`) once that stream has been drained to its end. Either
        // way it's only waited on after the child's stdout has been fully read, so the
        // child can't be blocked on us any more. If the wait fails (or the "sudo:
        // stderr" thread otherwise never sends), the sender is dropped and the check
        // sees a disconnect: no status to judge, no override -- same as native.
        let (exit_sender, exit_receiver) = crossbeam::channel::bounded::<process::ExitStatus>(1);
        let exit_check = move |receiver: &crossbeam::channel::Receiver<process::ExitStatus>| {
            match receiver.recv() {
                Ok(status) => check_exit_status("do", status),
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
                match read_pup_response(stdout, &env, &response_context, Some(stream_exit_check)) {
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
                            // Overrides the value already sent downstream, exactly
                            // like a native command's atomic response.
                            apply_exit_status_backstop(Ok(()), &response_context, || {
                                exit_check(&exit_receiver)
                            })
                        }
                    }
                    Err(err) => apply_exit_status_backstop(Err(err), &response_context, || {
                        exit_check(&exit_receiver)
                    }),
                }
            },
        )?;

        let mut stderr = child.stderr.take().ok_or("Expected error stream")?;
        context.global_state.threads().spawn(
            "sudo:stderr",
            &context.next_command_handle(),
            move || {
                let mut buff = Vec::new();
                stderr.read_to_end(&mut buff)?;
                let errors = String::from_utf8(buff)?;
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
                let status = child.wait()?;
                let _ = exit_sender.send(status);
                Ok(())
            },
        )?;

        Ok(())
    } else {
        command_error("Invalid user")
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
