use crate::lang::any_str::AnyStr;
use crate::lang::command::OutputType::Known;
use crate::lang::command::Command;
use crate::lang::data::r#struct::Struct;
use crate::lang::errors::{CrushResult, command_error, terminate};
use crate::lang::job_control::{ChannelBasedController, StreamControlMessage};
use crate::lang::serialization::{
    CreditSink, ExitStatusCheck, ResponseContext, apply_exit_status_backstop,
    begin_long_lived_write, check_exit_status, model, negotiate_as_initiator,
    read_pup_response_with_control, send_frame, spawn_detagging_pump, write_pup_command,
};
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::handles::{JobHandle, JobType};
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::state::this::This;
use crate::lang::threads::{ThreadHandle, ThreadStore};
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use crate::lang::{data::table::ColumnType, data::table::Row};
use crate::util::logins;
use types::struct_type::StructType;
use crate::util::user_map::{UserData, get_all_users, get_user};
use crossbeam::channel::{Receiver, RecvTimeoutError, Select, Sender, TryRecvError, bounded, select, unbounded};
use nix::sys::signal;
use nix::unistd::{Pid, getuid};
use signature::signature;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// The fields of the struct `$users.me` and `users[name]` return: the `do` method (from
/// `user_struct()`, the class every user struct shares), the name it was looked up by,
/// then the same fields as a row of `$users.list`.
static USER_OUTPUT_TYPE: [ColumnType; 8] = [
    ColumnType::new("do", ValueType::Command, "run a closure or command as this user."),
    ColumnType::new("username", ValueType::String, "the name the user was looked up by."),
    ColumnType::new("name", ValueType::String, "the username."),
    ColumnType::new("home", ValueType::String, "the user's home directory."),
    ColumnType::new("shell", ValueType::String, "the user's login shell."),
    ColumnType::new("information", ValueType::String, "the user's full name or other descriptive information (the GECOS field)."),
    ColumnType::new("uid", ValueType::Integer, "the user's id."),
    ColumnType::new("gid", ValueType::Integer, "the id of the user's primary group."),
];

#[signature(
    users.me,
    can_block = false,
    output = Known(ValueType::struct_of(&USER_OUTPUT_TYPE)),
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
    needs_scope = false,
    output = Known(ValueType::TableInputStream(CURRENT_OUTPUT_TYPE.as_slice().into())),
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
    ColumnType::new("home", ValueType::String, "the user's home directory."),
    ColumnType::new("shell", ValueType::String, "the user's login shell."),
    ColumnType::new("information", ValueType::String, "the user's full name or other descriptive information (the GECOS field)."),
    ColumnType::new("uid", ValueType::Integer, "the user's id."),
    ColumnType::new("gid", ValueType::Integer, "the id of the user's primary group."),
];

pub fn user_struct() -> &'static Struct {
    static CELL: OnceLock<Struct> = OnceLock::new();
    CELL.get_or_init(|| {
        Struct::new_class_with_defaults(
            vec![("do", Value::Command(Do::create_command()))],
            USER_OUTPUT_TYPE[1..].to_vec(),
            Vec::new(),
            Arc::new(StructType::new(USER_OUTPUT_TYPE.to_vec())),
        )
        .expect("the user class is a valid class")
    })
}

#[signature(
    users.r#do,
    can_block = true,
    short = "Run specified closure or command as another user.",
    long = "Runs `command` as the given user by shelling out to `sudo`, which spawns a \
    separate crush process running as that user. `command` -- the closure itself, along \
    with whatever values it captures -- is serialized and sent to that process; it runs \
    there, and its result (including any value it returns) is serialized back to this \
    process. This is usually used to perform some action as root, e.g. \
    `users[root].do {...}`, though it works for any user `sudo` on this system can \
    switch to. In practice this is reached as `users.me.do`/`users[USERNAME].do`, not \
    `users.do` directly -- see `user_struct()`, which attaches this as a field on each \
    user's own struct, not through this command's own namespace path.",
    example = "# Calculate what root thinks 1+1 is",
    example = "users[root].do {(1+1)}",
)]
pub struct Do {
    #[description("the command to run as another user.")]
    command: Command,
}

/**
Shells out to `sudo`, which spawns `current_exe()` (a fresh `crush --pup` process) as
the target user; the closure and its captured values are serialized onto that
process's stdin, run there, and the result (including any nested streams) is
serialized back. Several long-lived threads ("sudo:stdin"/"sudo:stdout"/
"sudo:control"/"sudo:relay", see each one's own doc comment) handle the credited,
bidirectional pipe protocol this needs -- response-stream credit, forwarded-input
credit, and job control (pause/resume/terminate) all multiplexed over the same two
pipes, since OS signals can't reach the target process in the general cross-user
case. See `docs/superpowers/specs/2026-11-28-pup-pull-based-flow-control-design.md`
for the full design.
 */
fn r#do(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Do = Do::parse(context.remove_arguments(), &context.global_state.printer())?;
    let this = context.this.r#struct()?;
    if let Some(Value::String(username)) = this.get("username") {
        let mut cmd = process::Command::new("sudo");
        let printer = context.global_state.printer().clone();

        let exe = std::env::current_exe()?;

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
            .register(Arc::from(ChannelBasedController::new(control_sender.clone())));
        // A *second* registration for the same job: feeds the long-lived write loop
        // below (via "sudo:relay") instead of `control_child`'s real-signal path.
        // `do`'s job control must not depend on a real OS signal ever reaching the
        // target process -- no UID relationship holds for `users["someone-else"].do`
        // run by a non-root shell, so the kernel's signal-permission check simply
        // fails there -- so every terminate/pause/resume is *also* sent as a
        // `JobControl` wire message, multiplexed alongside `StreamControl` on the
        // same long-lived pipe. Real signal delivery (via `control_sender` above)
        // remains an incidental, defense-in-depth path for when it happens to work
        // (root, same-user); `do`'s own correctness does not depend on it.
        let (wire_control_sender, wire_control_receiver) = bounded(1);
        context
            .command_handle()
            .register(Arc::from(ChannelBasedController::new(wire_control_sender)));
        // A terminate that already happened before the lines above was broadcast to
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
        // A name's raw bytes (see `\y` in the language reference) are passed as the
        // bytes they stand for.
        cmd.arg("--user").arg(pua_escape::to_os_string(&username.to_string()));
        cmd.arg("--").arg(exe).arg("--pup");

        let mut child = cmd.spawn()?;
        let child_pid = Pid::from_raw(child.id() as i32);

        // Negotiated synchronously, right here, before anything else touches
        // `child`'s stdin/stdout: both pipes are taken once, now, and reused
        // as-is by the rest of this function (the "sudo:stdin"/"sudo:stdout"
        // threads spawned below, which used to each take them straight off
        // `child` themselves) rather than re-taken later, since `Child::stdin`/
        // `Child::stdout` only ever yield their handle once. `do` always
        // spawns `current_exe()` -- the same binary negotiating with itself --
        // so the agreed version is always the single one this binary
        // supports; the negotiation still runs for real, matching what
        // `$remote.exec` (Task 5) and native commands (Task 7) do against a
        // genuinely different peer. A failure here (including the remote side
        // never speaking the handshake at all) is this function's own error,
        // same as any other setup failure before the long-lived threads
        // start: the child is killed and reaped first, exactly like the
        // `control_handle` spawn failure just below, since nothing else will
        // ever stop or reap it otherwise.
        //
        // By far the most common way this handshake fails is sudo itself
        // refusing to run `crush --pup` at all -- a wrong password, "not in
        // sudoers", an unknown user, `-n` credentials that expired since the
        // probe above -- in which case all the handshake sees is an empty
        // stdout, while sudo's own explanation went to its stderr, which the
        // "sudo:stderr" thread below (not yet started) would normally print.
        // So on failure, that stderr is read here instead (see
        // `handshake_failure_with_stderr`) and folded into the returned error.
        let mut stdin = child.stdin.take().ok_or("Expected stdin stream")?;
        let mut stdout = child.stdout.take().ok_or("Expected output stream")?;
        if let Err(err) = negotiate_as_initiator(&mut stdin, &mut stdout, None) {
            drop(stdin);
            drop(stdout);
            let _ = child.kill();
            let _ = child.wait();
            return Err(handshake_failure_with_stderr(err, child.stderr.take()));
        }

        // A synthetic job, nested under this `do`'s own containing job, that every
        // thread legitimately running for as long as an unread nested stream is
        // still being served -- "sudo:control"/"sudo:stderr"/"sudo:relay"/
        // "sudo:write-loop", as opposed to "sudo:stdin"/"sudo:stdout", which finish
        // quickly -- is tagged with instead of `do`'s own containing job.
        // `crush-lang/src/job.rs`'s `Job::eval` blocks a capturing `:=`/`$(...)` on
        // *every* thread tagged with the job's own id (`ThreadStore::join_job`);
        // tagging the slow threads there too (as this used to) means that join
        // waits for the child to have already exited even for a result that
        // doesn't hold a stream the caller has read yet -- confirmed directly as a
        // real hang, not just a theoretical one (see
        // tests/users_do_atomic_result_with_unread_nested_stream_finishes.crush).
        // Tagging them here instead means they're only joined lazily, once the
        // result's own bare stream (found below, in "sudo:stdout", via
        // `defer_thread_join`/`bare_stream_safe_to_join_on`) is actually drained
        // or dropped -- or, for anything else, on a dedicated detached thread that
        // doesn't block `do`'s own return on them -- mirroring how `$foo :=
        // $(files)` already returns promptly today.
        let backgrounded = context.global_state.is_backgrounded(context.command_handle().job_handle.id());
        let stream_job = context.global_state.create_nested_job_handle(
            JobType::Background,
            context.command_handle().job_handle.id(),
            backgrounded,
        );
        stream_job.set_name(context.source.clone());

        // Disconnected (by dropping the sender) by the "sudo:stderr" thread right after
        // `child.wait()` reaps the child, so the "sudo:control" thread stops signaling
        // a pid (and process group) the OS is now free to reuse.
        let (exited_sender, exited_receiver) = bounded::<()>(0);
        // Keeps `do`'s own containing job (the one `$job_id := $(... &)` reports back)
        // from being pruned by `remove_finished_jobs` -- which removes a job the moment
        // its `JobControlData` Arc's strong count hits zero -- while `control_child`
        // below is still the one real thing standing between a live remote process and
        // a `terminate $job_id` that can actually reach it. `r#do`'s own function
        // returns almost immediately (by design: it must not block on the long-lived
        // threads it spawns here), so nothing else keeps that specific job's entry
        // alive for as long as the remote process actually runs -- it was observed
        // disappearing from `jobs`'s own listing within ~1s of being backgrounded,
        // confirmed via `jobs` itself. Once gone, its numeric id becomes free for *any*
        // later job to reuse, making a captured `$job_id` either resolve to nothing
        // ("Unknown job") or, worse, to some unrelated job that happens to reuse the
        // same number -- `terminate` then "succeeds" against the wrong job while the
        // real remote process runs on. `stream_job` (used for thread-tagging/join
        // purposes just below) doesn't help here: it's a *different* job, with no
        // controllers of its own registered on it, and `terminate $job_id`'s cascade to
        // descendants is moot once `job_id`'s own entry is already gone. Just holding
        // this clone (not tagging the thread with it -- that's `stream_job`'s own,
        // separate, job-join concern) is enough: `control_child` already blocks for
        // exactly the remote process's real lifetime, so this is alive for exactly as
        // long as `$job_id` needs to still mean something.
        let containing_job_handle = context.command_handle().job_handle.clone();
        let control_handle = match context.global_state.threads().spawn(
            "sudo:control",
            &stream_job.next_command_handle(),
            move || {
                control_child(child_pid, own_group, terminal, &control_receiver, &exited_receiver);
                drop(containing_job_handle);
                Ok(())
            },
        ) {
            Ok(handle) => handle,
            Err(err) => {
                // Nothing would ever be able to stop the child otherwise.
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        };

        // Warnings the closure reported remotely (`log` frames) are attributed to this
        // call site, and the shared flag records whether a structured `Error` frame
        // arrived anywhere in the response. Also registers the response's own
        // nested-stream exchanges (see `read_pup_response_with_control` below), so
        // that explicit termination (below, in "sudo:relay") can stop requesting
        // more of them via `request_finish_exchange` -- the read-side counterpart
        // to `credit`'s own `cancel_all`, just below: one is about streams `do`
        // reads, the other about streams it sends. The non-blocking variant,
        // specifically -- see `ResponseContext::finish_exchange`'s own doc
        // comment for why "sudo:relay" must never use the blocking one.
        let response_context = ResponseContext::new(
            context.global_state.clone(),
            Some("do".to_string()),
            Some(context.source.clone()),
        );
        // The writer-side credit ledger for *this* side's own forwarded-input
        // nested streams (if any): fed by "sudo:stdout"'s own incoming
        // `StreamControl` for them (Step 7), consulted by whichever pump
        // "sudo:write-loop" (below) ends up driving for them. Also released --
        // `cancel_all` -- on explicit termination or on learning the remote side
        // is gone (see "sudo:relay"/"sudo:stdout" below): without this, a pump
        // still blocked in `Credit::acquire`, waiting for a grant that can now
        // never come, orphans the whole exchange forever.
        let credit = CreditSink::new();

        // Response-side credit: every `StreamControl{request_rows}`/`{cancel}` this
        // side's own reader (below, "sudo:stdout") needs to emit for the
        // *response*'s nested streams -- see `stream_mux::Dispatcher`'s own top-up
        // signal, consumed via `read_pup_response_with_control`'s own `control`
        // parameter. Relayed onto the wire, on the opposite pipe (`stdin`) from the
        // response data they govern, by "sudo:relay" below.
        let (response_credit_sender, response_credit_receiver) = unbounded::<model::StreamControl>();
        // What "sudo:relay" (below) feeds `stdin`'s own long-lived writer with:
        // already fully-encoded `PupFrame` bytes, merged from
        // `response_credit_receiver` and `wire_control_receiver`.
        let (extra_sender, extra_receiver) = unbounded::<Vec<u8>>();
        let relay_credit = credit.clone();
        let relay_response_context = response_context.clone();
        let relay_handle = context.global_state.threads().spawn(
            "sudo:relay",
            &stream_job.next_command_handle(),
            move || {
                relay_control_to_wire(
                    response_credit_receiver,
                    wire_control_receiver,
                    extra_sender,
                    relay_credit,
                    relay_response_context,
                );
                Ok(())
            },
        )?;

        let input = context.input.clone();
        let command = cfg.command;
        let stdin_job = context.command_handle().job_handle.clone();
        let write_loop_credit = credit.clone();
        let stdout_credit = credit;
        let threads = context.global_state.threads().clone();
        let write_loop_job = stream_job.clone();
        // How "sudo:stdout" learns the long-lived write loop's own thread handle,
        // once "sudo:stdin" has gotten far enough to spawn it (after
        // `input.recv()`, which must not block `do`'s own synchronous return, so
        // can't happen any earlier). A disconnect (nothing ever sent, because
        // `input.recv()`/writing the initial frame itself failed) is handled the
        // same as never having had a write loop at all.
        let (write_loop_handle_sender, write_loop_handle_receiver) = bounded::<ThreadHandle>(1);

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
                let result = write_pup_command(Value::Command(command), has_input, &mut stdin).and_then(|()| {
                    let input_value = if has_input { Some(input.recv()?) } else { None };
                    // The forwarded input's own nested streams (if any) are sent
                    // credited, pulled only as far as the remote side asks (via
                    // `write_loop_credit`, fed by "sudo:stdout") -- the same
                    // `StreamRef`-plus-multiplexed-framing path the response
                    // already uses, just flowing the opposite direction.
                    // `begin_long_lived_write`'s own quick, synchronous half runs
                    // right here, so a failure writing it is still reported
                    // through this thread, tagged to `do`'s own job, exactly as
                    // before; the long-lived rest -- this value's own
                    // nested-stream pumps plus every response-credit/job-control
                    // frame "sudo:relay" hands over -- is handed off to its own
                    // thread, tagged to `stream_job` instead (see that job's own
                    // doc comment above), so `do`'s own job finishes as soon as
                    // this quick part has.
                    let long_lived = begin_long_lived_write(input_value, stdin, &write_loop_credit)?;
                    let handle = threads.spawn("sudo:write-loop", &write_loop_job.next_command_handle(), move || {
                        long_lived.run(extra_receiver)
                    })?;
                    let _ = write_loop_handle_sender.send(handle);
                    Ok(())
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
        // checked by exactly one of two places. For an atomic value or a streamed
        // value's own completion step (`stream_exit_check`), this is deliberately a
        // poll (`try_recv`), never a wait (`recv`): `do`'s reported `$status` must
        // not depend on the child having already exited, since it may legitimately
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
        //
        // The *other* place -- "sudo:stdout" itself, once its own response read has
        // already unconditionally failed -- is different: see that branch's own
        // comment, below, for why a bounded wait (not a poll) is correct there
        // specifically.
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

        let mut stderr = child.stderr.take().ok_or("Expected error stream")?;
        let stderr_handle = context.global_state.threads().spawn(
            "sudo:stderr",
            &stream_job.next_command_handle(),
            move || {
                // Neither a read error nor non-UTF-8 output returns early: the
                // `child.wait()` below must always run, both to reap the child and to
                // keep the "sudo:control" thread able to signal it until it has.
                let mut buff = Vec::new();
                let read_result = stderr.read_to_end(&mut buff);
                let errors = pua_escape::decode(&buff);
                for e in errors.split('\n') {
                    let err = e.trim();
                    if !err.is_empty() {
                        printer.error(err);
                    }
                }
                // `child.wait()`, not awaited on `do`'s own dispatching thread: the
                // remote process can legitimately keep running long after its own
                // result has already been sent downstream as a still-live stream
                // handle -- waiting here instead, on this already-blocks-until-
                // stderr-closes thread (now tagged to `stream_job`, not `do`'s own
                // containing job -- see that job's own doc comment above), means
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

        // Deliberately *not* `context.scope.clone()`: this is read only to resolve
        // global, read-only, intrinsic-to-the-binary namespace paths while
        // deserializing the response (see `crush-lang/src/command/closure.rs`'s own
        // comment on exactly this), never anything in the *calling* scope's own
        // variable map -- so holding a clone of that calling scope here for as long
        // as this thread reads an unbounded result stream would otherwise create a
        // real reference cycle (the calling scope can hold the very stream value
        // whose disconnection is what lets this thread finish). See
        // `GlobalState::root_scope`'s own doc comment.
        let env = context.global_state.root_scope().clone();
        let my_context = context.clone();
        // On detecting a credit violation on the response, the universal "stop
        // participating" response already happens via the error every open
        // stream's handle is failed with (see `stream_mux::Dispatcher::violation`);
        // this is the *additional* "trusted parent also kills the child" half (see
        // the design doc's "What 'tear down' means" section) -- reusing `do`'s own
        // established SIGTERM-then-SIGKILL machinery exactly like an explicit
        // `terminate` would, via the real signal path (`control_sender`). `stdin`
        // closes naturally once the child is killed (a broken pipe on the write
        // loop's next write, not an error -- see `run_mux`).
        let on_violation: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = control_sender.send(StreamControlMessage::Terminate);
        });
        context.global_state.threads().spawn(
            "sudo:stdout",
            &context.next_command_handle(),
            move || {
                // Incoming `StreamControl` on this pipe is about streams *this
                // side* is sending (the forwarded input, if it had any nested
                // streams) -- the opposite direction from the response data this
                // thread is itself reading -- so it's routed to the writer-side
                // credit ledger those pumps consult, not to anything
                // `read_pup_response_with_control` itself manages (Step 7).
                // `pup_inner` never sends a `JobControl` message back to `do`;
                // one arriving anyway is ignored defensively. On learning the
                // remote side is gone (clean EOF or a real read error -- either
                // way, nothing will ever grant credit again), releases any pump
                // of the forwarded input still blocked waiting for it -- without
                // this, such a pump orphans the whole exchange forever (confirmed
                // live, see `CreditSink::cancel_all`'s own doc comment).
                let disconnect_credit = stdout_credit.clone();
                let piped = spawn_detagging_pump(
                    stdout,
                    None,
                    move |sc: model::StreamControl| stdout_credit.apply(&sc),
                    move |_jc: model::JobControl| {},
                    Box::new(move || disconnect_credit.cancel_all()),
                )?;
                // The structured-error flag's writer for the top-level outcome and an
                // atomic value is this very thread (inside
                // `read_pup_response_with_control`), so reading it below is race-free;
                // a streamed value's own reader thread writes it for the stream, read
                // only by the stream's completion step.
                let result = match read_pup_response_with_control(
                    piped,
                    &env,
                    &response_context,
                    Some(stream_exit_check),
                    Some(response_credit_sender),
                    Some(on_violation),
                ) {
                    Ok(value) => {
                        // The threads tagged to `stream_job` (see that job's own doc
                        // comment above) are joined lazily, via this bare stream's own
                        // producer-job tracking if `value` is one, or a dedicated
                        // detached thread otherwise -- see `defer_thread_join`'s own
                        // doc comment. The write loop's own handle is included too, once
                        // "sudo:stdin" has gotten far enough to produce it -- waiting
                        // for it here is never a real delay in practice (writing the
                        // request is a prerequisite for the remote side ever
                        // responding at all).
                        let mut handles: crate::lang::threads::JobThreads = [control_handle, stderr_handle, relay_handle].into_iter().collect();
                        if let Ok(handle) = write_loop_handle_receiver.recv() {
                            handles.push(handle);
                        }
                        defer_thread_join(&value, stream_job, my_context.global_state.threads().clone(), handles);
                        // Forwarded immediately, before the child need have exited --
                        // see the `child.wait()` comment on "sudo:stderr" above for
                        // why that matters.
                        my_context.output.send(value)?;
                        // The value just sent downstream -- a bare stream or not --
                        // may itself still be running, or hold a nested stream (e.g.
                        // a struct field) the caller hasn't read yet -- or ever will.
                        // There is no way to tell which from here, so nothing is
                        // cancelled: the child may legitimately still be running
                        // (still serving that stream), which is exactly why
                        // `exit_check` (above) polls rather than blocks. Overrides
                        // `do`'s own reported status, not the value already sent
                        // downstream, and only if a status is already known.
                        //
                        // Deliberately *not* deferred until a bare-stream result is
                        // itself fully drained: `stream_exit_check`, passed into
                        // `read_pup_response_with_control` above, was meant to run
                        // then, via the stream's own producer-resolution hook -- but
                        // that hook only ever gets wired for the now-unused
                        // `StreamHeader::Table`/`Binary` wire shapes
                        // (`read_table_stream`/`read_binary_stream`); every response
                        // now travels as `StreamHeader::Value` (even a bare top-level
                        // stream -- see `begin_long_lived_write`'s own doc comment),
                        // so that deferred hook silently never ran. Checking
                        // immediately here instead, non-blockingly, makes this at
                        // least not dead code -- but for a genuinely streamed
                        // result it is still, in practice, close to no coverage
                        // at all: this runs the instant the value is sent
                        // downstream, before the caller has had any chance to even
                        // start reading the stream, so `exit_check`'s poll will
                        // almost always see "child still running" and skip the
                        // override -- an accepted, inherent limitation of
                        // credited streams (the child legitimately *is* still
                        // running, serving a stream nobody has read yet), not
                        // something this call fixes. It is not the same coverage
                        // the atomic branch below gets (there, sending and exiting
                        // are much more likely to have already raced to
                        // completion by the time this runs).
                        apply_exit_status_backstop(Ok(()), &response_context, || exit_check(&exit_receiver))
                    }
                    // Unlike `exit_check` above, this *blocks* (briefly, bounded) rather
                    // than polling: the response read has already unconditionally
                    // failed by this point, so -- unlike the streamed case, where the
                    // child might legitimately still be running and serving an unread
                    // stream -- there is nothing here that could still be "legitimately
                    // in flight". The child is already dead or dying (that's *why* the
                    // read failed), so "sudo:stderr"'s own `child.wait()` resolves
                    // essentially immediately; waiting briefly for its real status,
                    // rather than racing it, makes the more informative error (e.g.
                    // `ProcessKilledBySignal`) the deterministic outcome instead of a
                    // scheduler-dependent coin flip between it and the generic read
                    // error -- confirmed directly: without this, the ratio between the
                    // two outcomes flips depending on the host's own thread scheduling
                    // (observed skewing one way under a Docker test sandbox and the
                    // other way on real hardware). The bound (rather than an
                    // unconditional `recv`) is just a defensive fallback for the one
                    // path where "sudo:stderr" itself never sends at all (it errored
                    // before reaching `child.wait()`) -- in practice this is never
                    // actually waited out.
                    Err(err) => apply_exit_status_backstop(Err(err), &response_context, || {
                        match exit_receiver.recv_timeout(Duration::from_secs(2)) {
                            Ok(status) => check_exit_status("do", status),
                            Err(_) => Ok(()),
                        }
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

        Ok(())
    } else {
        command_error("Invalid user")
    }
}

/// Ensures `stream_job`'s own long-lived background threads (`do`'s
/// "sudo:stderr"/"sudo:control"/"sudo:relay"/"sudo:write-loop", or `remote.rs`'s
/// `defer_thread_join`'s companion: `value` is safe to synchronously block this
/// exchange's own thread-join on only when it's a *bare* stream -- the value
/// itself, not wrapped in a struct. There, no sibling stream can ever be left
/// unread, so blocking on this one stream's own completion can never deadlock.
/// Deliberately does *not* also pick a stream-typed struct member the way an
/// earlier version of this did: a struct result may hold more than one stream,
/// and "sudo:relay" only exits once *every* nested stream of the response
/// closes, not just whichever one got picked -- so reading the picked one to
/// completion while a sibling is never read deadlocked waiting for threads that
/// were legitimately still serving that sibling (confirmed directly: see
/// `tests/users_do_multiple_concurrent_streams_both_directions.crush`). `None`
/// (a struct result, or no stream at all) tells `defer_thread_join` to fall back
/// to a dedicated, non-blocking thread instead.
fn bare_stream_safe_to_join_on(value: &Value) -> Option<Value> {
    match value {
        Value::TableInputStream(_) | Value::BinaryInputStream(_) => Some(value.clone()),
        _ => None,
    }
}

/// Ensures `stream_job`'s own long-lived background threads (`do`'s
/// "sudo:stderr"/"sudo:control"/"sudo:relay"/"sudo:write-loop", or `remote.rs`'s
/// "remote:control"/"remote:wait-exit") eventually get joined, without blocking
/// the caller of `do`/`$remote.exec` on an open-ended wait (see `r#do`'s own
/// `stream_job` doc comment, and `run_remote`'s identical use, for why that
/// matters).
///
/// When `value` is a bare stream (`bare_stream_safe_to_join_on`), it's safe to
/// defer the join to that stream's own completion -- there's no sibling stream
/// that might never be read, so this can never deadlock -- via its own
/// producer-job tracking (`with_producer_job`/`set_producer_job`, the same
/// mechanism an ordinary streaming command's own producer thread already uses).
/// That deliberately goes into a *second*, independent slot alongside whatever
/// producer hook pup's own deserialization already installed on that same
/// stream (its per-stream resolution hook, wired up when deserializing the
/// `StreamRef` for it -- every response travels as `StreamHeader::Value` now,
/// bare top-level stream included, see `begin_long_lived_write`'s own doc
/// comment, so this is the only hook any response stream ever gets) -- not into
/// that same slot, which would silently discard it (confirmed directly as a
/// real bug an earlier version of this had).
///
/// Otherwise (a struct result, possibly holding more than one stream, or no
/// stream at all), there is no single stream safe to tie this to, so this
/// spawns one detached, untracked thread instead -- deliberately not
/// `ThreadStore`-managed, the same "fire and forget" pattern already used for
/// background printing (see `PrettyPrinter::spawn_print`'s own doc comment) --
/// that blocks on `threads.join_job`, holding `handles` alive (protecting them
/// from `ThreadStore::reap`'s unscoped sweep) until that returns. Shared between
/// `do` and `$remote.exec` (`pub(crate)`) since both exchanges have the exact
/// same problem -- see the pup pull-based flow control plan's Task 7.
pub(crate) fn defer_thread_join(
    value: &Value,
    stream_job: JobHandle,
    threads: ThreadStore,
    handles: crate::lang::threads::JobThreads,
) {
    match bare_stream_safe_to_join_on(value) {
        Some(Value::TableInputStream(s)) => {
            s.with_producer_job(stream_job, threads, handles);
        }
        Some(Value::BinaryInputStream(mut b)) => {
            b.set_producer_job(stream_job, threads, handles);
        }
        Some(_) => unreachable!("bare_stream_safe_to_join_on only ever returns a stream"),
        None => {
            std::thread::spawn(move || {
                let _handles = handles;
                let _ = threads.join_job(stream_job.id());
            });
        }
    }
}

/// "sudo:relay"'s own body: merges `response_credit` (this side's own
/// `StreamControl` emitted for the response's nested streams) and
/// `wire_job_control` (job-control messages to forward instead of/in addition
/// to real signal delivery -- see Task 5 Step 8b) into `extra`, as
/// already-encoded `PupFrame` bytes -- what the long-lived write loop
/// ("sudo:write-loop", or "sudo:stdin" itself when there's no forwarded
/// input) interleaves with whatever it's otherwise writing. Returns once
/// `response_credit` disconnects -- the response's own dispatcher thread
/// holds the sending end for exactly as long as any of the response's nested
/// streams are still open, so this is the right signal that nothing will
/// ever need relaying again, regardless of whether `wire_job_control` (whose
/// own sender may be held by this job's control-registration list
/// indefinitely) has disconnected yet.
///
/// On an explicit `Terminate` (the same broadcast "sudo:control" also acts
/// on, via real signals), also releases `write_credit` -- any pump of the
/// forwarded input still blocked waiting for a grant that `do`'s own job
/// being torn down means will now never come -- and calls
/// `response_context.request_finish_exchange()` (the non-blocking variant;
/// this very thread is the one that must keep relaying `response_credit`'s
/// own emitted cancel messages, so it must never block here -- see
/// `ExchangeHandle::finish`'s doc comment), so `do`'s own reading side stops
/// requesting more of the response too. Complementary, not redundant: one
/// is about streams `do` sends, the other about streams it reads. The wire
/// `Terminate` frame is always sent first, before either of these -- see the
/// comment at that call site.
fn relay_control_to_wire(
    response_credit: Receiver<model::StreamControl>,
    wire_job_control: Receiver<StreamControlMessage>,
    extra: Sender<Vec<u8>>,
    write_credit: CreditSink,
    response_context: ResponseContext,
) {
    let mut job_control_open = true;
    loop {
        let mut sel = Select::new();
        let credit_idx = sel.recv(&response_credit);
        let job_idx = if job_control_open { Some(sel.recv(&wire_job_control)) } else { None };
        let i = sel.ready();
        if i == credit_idx {
            match response_credit.try_recv() {
                Ok(sc) => {
                    if !send_frame(&extra, model::pup_frame::Body::StreamControl(sc)) {
                        return;
                    }
                }
                // Nothing left will ever need relaying -- see this function's
                // own doc comment.
                Err(TryRecvError::Disconnected) => return,
                Err(TryRecvError::Empty) => {}
            }
        } else if Some(i) == job_idx {
            match wire_job_control.try_recv() {
                Ok(msg) => {
                    let action = match msg {
                        StreamControlMessage::Terminate => model::job_control::Action::Terminate(true),
                        StreamControlMessage::Pause => model::job_control::Action::Pause(true),
                        StreamControlMessage::Resume => model::job_control::Action::Resume(true),
                        StreamControlMessage::ResumeForeground => model::job_control::Action::ResumeForeground(true),
                    };
                    // The wire message itself goes out first, and
                    // unconditionally, before anything below that could ever
                    // block or take any time at all: it's what actually gets
                    // the remote side to stop, and nothing here should be
                    // able to delay it.
                    if !send_frame(&extra, model::pup_frame::Body::JobControl(model::JobControl { action: Some(action) })) {
                        return;
                    }
                    if matches!(msg, StreamControlMessage::Terminate) {
                        write_credit.cancel_all();
                        // `request_finish_exchange`, never the blocking
                        // `finish_exchange`: this thread (`relay_control_to_wire`,
                        // "sudo:relay") is the one that must keep relaying
                        // `response_credit`'s own emitted cancel messages (which
                        // `finish_exchange`'s own `cancel_open` is about to
                        // produce) onto `extra` -- blocking it here on
                        // `finish_exchange`'s own `done.recv()` would deadlock:
                        // that can only resolve once those cancel messages
                        // actually reach the peer, which can't happen while this
                        // thread is blocked instead of relaying them. Confirmed
                        // directly as a real hang (by sound reasoning: the exact
                        // same shape already reproduced live in `pup_inner`'s own
                        // equivalent, this project's own `sudo` being broken in
                        // the environment that found it), not just a theoretical
                        // risk.
                        response_context.request_finish_exchange();
                    }
                }
                Err(TryRecvError::Disconnected) => job_control_open = false,
                Err(TryRecvError::Empty) => {}
            }
        }
    }
}

/// How long `control_child` keeps asking sudo to relay a `SIGTERM` to its command
/// (giving the `crush --pup` there time to terminate its own jobs, see
/// `install_pup_shutdown` in main.rs) before falling back to `SIGKILL`.
const TERMINATE_GRACE: Duration = Duration::from_secs(2);
/// How often, within `TERMINATE_GRACE`, that `SIGTERM` is re-sent -- see
/// `control_child` for why once is not enough.
const TERMINATE_RETRY: Duration = Duration::from_millis(100);

/// How long `handshake_failure_with_stderr` waits for sudo's stderr to reach EOF.
/// sudo itself has already been killed and reaped by then, so this only matters if
/// something else (a still-running `crush --pup` grandchild) inherited the pipe.
const HANDSHAKE_STDERR_GRACE: Duration = Duration::from_secs(2);

/// The error `do` reports when its pup handshake with `sudo ... crush --pup` fails,
/// given that handshake's own error and the (already killed and reaped) child's
/// stderr. When sudo refused to run at all, its stderr holds the real reason (wrong
/// password, not in sudoers, unknown user, ...) and the handshake error is only a
/// symptom ("missing ProtocolNegotiationResult frame"), so a non-empty stderr becomes
/// the error's message, with the handshake error appended for context. An empty one
/// leaves `handshake_err` unchanged.
///
/// Read on a helper thread, bounded by `HANDSHAKE_STDERR_GRACE`, rather than
/// directly: whatever sudo wrote before exiting is already in the pipe, but EOF only
/// arrives once *every* holder of the write end is gone, and a grandchild that
/// outlived sudo's kill would otherwise hang `do` here indefinitely.
fn handshake_failure_with_stderr(
    handshake_err: crate::lang::errors::CrushError,
    stderr: Option<process::ChildStderr>,
) -> crate::lang::errors::CrushError {
    let Some(mut stderr) = stderr else {
        return handshake_err;
    };
    let (sender, receiver) = bounded::<Vec<u8>>(1);
    let _ = std::thread::Builder::new()
        .name("sudo:handshake-stderr".to_string())
        .spawn(move || {
            let mut buff = Vec::new();
            let _ = stderr.read_to_end(&mut buff);
            let _ = sender.send(buff);
        });
    let message = match receiver.recv_timeout(HANDSHAKE_STDERR_GRACE) {
        Ok(buff) => pua_escape::decode(&buff).trim().to_string(),
        Err(_) => String::new(),
    };
    if message.is_empty() {
        handshake_err
    } else {
        crate::lang::errors::CrushErrorType::ExternalCommandError(format!("{} ({})", message, handshake_err))
            .into()
    }
}

/// Whether this process has a controlling terminal, i.e. one sudo could prompt on.
fn has_controlling_terminal() -> bool {
    std::fs::File::open("/dev/tty").is_ok()
}

/// Whether sudo would run a command as `username` without asking for a password.
fn sudo_needs_no_password(username: &str) -> bool {
    process::Command::new("sudo")
        .args(["--non-interactive", "--user"])
        .arg(pua_escape::to_os_string(username))
        .args(["--", "true"])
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
/// Test-only escape hatch, read fresh each time (cheap; not cached, so a
/// single test process could in principle vary it across jobs): when set
/// (to anything), `control_child` never actually sends a real OS signal --
/// see `send_signal`'s own doc comment for why this exists at all.
fn signals_disabled_for_test() -> bool {
    std::env::var_os("CRUSH_TEST_DISABLE_DO_SIGNALS").is_some()
}

/// `control_child`'s own `signal::kill`, routed through
/// `signals_disabled_for_test` first. Exists so a termination test can prove
/// the wire-only `JobControl` message path (Task 5 Step 8b) is sufficient
/// *by itself* -- without this, a same-user test can't tell "the real OS
/// signal did it" apart from "the wire message did it", since both fire
/// together and this project has no real fixture for the actual target
/// scenario (a different, non-root target user) that would let signal
/// delivery fail on its own. Set only by that one test
/// (`CRUSH_TEST_DISABLE_DO_SIGNALS`); never in ordinary operation.
fn send_signal(target: Pid, signal: signal::Signal) {
    if !signals_disabled_for_test() {
        let _ = signal::kill(target, signal);
    }
}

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
                    send_signal(target, signal::Signal::SIGCONT);
                    let deadline = Instant::now() + TERMINATE_GRACE;
                    loop {
                        send_signal(pid, signal::Signal::SIGTERM);
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        match exited.recv_timeout(TERMINATE_RETRY.min(deadline - now)) {
                            Err(RecvTimeoutError::Timeout) => {}
                            _ => return,
                        }
                    }
                    send_signal(target, signal::Signal::SIGKILL);
                    return;
                }
                Ok(StreamControlMessage::Pause) if own_group => match terminal {
                    true => send_signal(pid, signal::Signal::SIGTSTP),
                    false => send_signal(target, signal::Signal::SIGSTOP),
                },
                Ok(StreamControlMessage::Resume) | Ok(StreamControlMessage::ResumeForeground) if own_group => {
                    send_signal(target, signal::Signal::SIGCONT);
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
    needs_scope = false,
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
    output = Known(ValueType::struct_of(&USER_OUTPUT_TYPE)),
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

/// Builds the `Struct` value shared by `get_user_by_name`/`get_user_by_uid`: the two
/// differ only in which lookup function they call and whether `username` comes from
/// the caller's own input or the resolved record's own name.
fn user_value(username: impl Into<AnyStr>, user: UserData) -> CrushResult<Value> {
    Ok(Value::Struct(Struct::new_instance(
        vec![
            ("username".into(), Value::from(username.into())),
            ("name".into(), Value::from(user.name)),
            ("home".into(), Value::from(user.home)),
            ("shell".into(), Value::from(user.shell)),
            ("information".into(), Value::from(user.information)),
            ("uid".into(), Value::from(user.uid)),
            ("gid".into(), Value::from(user.gid)),
        ],
        user_struct().clone(),
    )?))
}

fn get_user_by_name(input_name: &str) -> CrushResult<Value> {
    let user = get_user(input_name)?;
    user_value(input_name.to_string(), user)
}

/// Same as `get_user_by_name`, but keyed by uid -- for `me`, which already has its own
/// uid from `getuid()` and would otherwise pay for a by-uid-then-by-name round trip
/// through the passwd database (`get_current_username` to resolve the name, then this
/// function's own lookup to resolve it right back to a `UserData`) to get a value this
/// gets in one lookup.
fn get_user_by_uid(uid: nix::unistd::Uid) -> CrushResult<Value> {
    let user = crate::util::user_map::get_user_by_uid(uid)?;
    let username = user.name.clone();
    user_value(username, user)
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
