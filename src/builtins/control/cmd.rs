use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use crate::CrushResult;
use crate::lang::argument::{Argument, SwitchStyle};
use crate::lang::command::OutputType::Known;
use crate::lang::command_invocation::resolve_external_command;
use crate::lang::completion::Completion;
use crate::lang::completion::parse::{LastArgument, PartialCommandResult};
use crate::lang::data::binary::BinaryReader;
use crate::lang::errors::{CrushError, command_error, external_command_error, terminate};
use crate::lang::job_control::{ChannelBasedController, StreamControlMessage};
use crate::lang::ordered_string_map::OrderedStringMap;
use crate::lang::state::global_state::RunMode;
use crate::lang::state::scope::Scope;
use crate::lang::value::Value;
use crate::lang::value::Value::{Binary, BinaryInputStream};
use crate::lang::value::ValueType;
use crate::state::contexts::CommandContext;
use crate::util::file::cwd;
use crossbeam::channel::{Receiver, bounded, select};
use nix::sys::signal;
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{Pid, getpgrp, tcsetpgrp};
use signature::signature;
use std::borrow::BorrowMut;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Stdio};

#[signature(
    control.cmd,
    needs_scope = false,
    short = "Execute an external command.",
    long = "Each argument is passed as exactly one argument, never split at whitespace: a string (newlines, spaces and the empty string included) or a binary as its bytes, any other value as its display (a table stream too). Only a binary stream, such as another command's output, is one argument per line of its bytes.",
    long = "",
    long = "Globs are file-expanded. Argument and switch order is preserved. If the spawned process exits with a nonzero status, raises a catchable ExternalCommandError.",
    long = "",
    long = "A command with a `/` in it (`./build.sh`, `/bin/ls`, `bin/tool`) is the path of the program to run. Any other name (`ls`, `build.sh`) is looked up on `$PATH` only, never in the current directory: write a program in the current directory as `./build.sh`. Tab completion does so for you. A `.` entry on `$PATH` searches the current directory; an empty entry is ignored, unlike in a POSIX shell.",
    example = "cmd ls \"-l\"",
    example = "cmd ./build.sh --release",
    output = Known(ValueType::BinaryInputStream),
    can_block = true,
    complete = fish_complete_cmd,
)]
#[allow(unused)]
pub struct Cmd {
    #[description("the program to run: a path if it has a `/` in it, else a name looked up on `$PATH`.")]
    #[executable]
    command: PathBuf,
    #[named()]
    #[description(
        "Switches to pass in to the command. The name will be prepended with a double dash '--', unless it is a single character name, in which case a single dash '-' will be prepended"
    )]
    switches: OrderedStringMap<Value>,
    #[unnamed()]
    #[description("arguments to pass in to the command.")]
    arguments: Vec<Value>,
}

/// The argv entries an argument to an external command becomes. A value is one entry,
/// exactly as it is -- a string (its raw bytes, see `\y` in the language reference, as
/// the bytes they stand for) or a binary as its bytes, newlines, spaces and an empty
/// string included, and anything else, a table stream included, as its display. `cmd`
/// never splits an argument at whitespace. Only a binary stream (another command's
/// output, `$(cmd find ...)`) is several: it is read, and each non-empty line of its
/// bytes is one entry. A glob is expanded to the files it matches by the caller.
fn format_value(v: &Value) -> CrushResult<Vec<OsString>> {
    Ok(match v {
        Value::String(s) => vec![pua_escape::to_os_string(s)],
        Value::Binary(b) => vec![OsString::from_vec(b.to_vec())],
        Value::BinaryInputStream(_) => match v.clone().read_stream()? {
            Value::Binary(bytes) => bytes
                .split(|b| *b == b'\n')
                .filter(|line| !line.is_empty())
                .map(|line| OsString::from_vec(line.to_vec()))
                .collect(),
            other => vec![pua_escape::to_os_string(&other.to_string())],
        },
        Value::TableInputStream(_) => vec![pua_escape::to_os_string(&v.clone().read_stream()?.to_string())],
        v => vec![pua_escape::to_os_string(&v.to_string())],
    })
}

/// One transition `spawn_child_wait`'s waiter thread observed in the child, decoded
/// from a `WUNTRACED` `waitpid` call so a stop (e.g. the kernel suspending a
/// backgrounded job that tried to read/write the controlling terminal, or a real
/// Ctrl-Z reaching a foregrounded one directly) is reported instead of silently waited
/// through -- plain `Child::wait()` has no stable way to ask for that.
enum ChildEvent {
    /// The child was stopped (SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU, ...) but hasn't
    /// exited. May be followed by more `Stopped` events (each real stop/resume/stop
    /// cycle) before an eventual `Done`.
    Stopped,
    /// The child has exited or been killed; the waiter thread is finished.
    Done(CrushResult<()>),
}

/// Wraps a pipe reader so that, once `child_exited` is set (by `cmd_internal`'s own
/// non-tty branch, right after `wait_for_child` actually confirms the real direct
/// child process has exited), reads stop blocking on data that might never come --
/// from some *other*, unrelated, longer-lived process that happened to inherit the
/// same pipe's write end (confirmed directly: this is exactly what `cargo test`'s own
/// dns-service/grpc-service/ssh-service test fixtures do, for the whole ~90s life of
/// the test binary, to any `cmd` invocation piped through it) -- and report a clean
/// EOF instead, the moment no more data is immediately available.
///
/// The underlying fd is non-blocking from construction, not switched lazily: a single
/// `read()` syscall, once actually blocked waiting for data, can't be "interrupted" by
/// `child_exited` becoming true on some other thread afterward -- confirmed directly
/// as a real, not just theoretical, race (the very first read, issued the instant
/// `cmd_internal` hands this value off, routinely starts before `wait_for_child` ever
/// gets a chance to set the flag at all). `read` instead polls in a short, bounded
/// loop: on real data or a real error, return immediately, same as any ordinary
/// reader; on "nothing available right now", give up and report EOF only once
/// `child_exited` is also true, otherwise sleep briefly and retry -- the real child
/// might still write more. Still no relay thread and no extra copying of the actual
/// bytes: this polls the exact same fd and buffer the caller asked for, just possibly
/// more than once per call.
#[derive(Debug)]
struct OrphanAwareReader {
    inner: os_pipe::PipeReader,
    child_exited: Arc<AtomicBool>,
    /// Shared by every clone, which reads the same pipe -- see `BinaryReader::id`.
    id: crate::lang::pipe::StreamId,
}

impl OrphanAwareReader {
    fn new(inner: os_pipe::PipeReader, child_exited: Arc<AtomicBool>) -> std::io::Result<Self> {
        let fd = inner.as_fd();
        let flags = nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_GETFL)
            .map_err(std::io::Error::from)?;
        let flags = nix::fcntl::OFlag::from_bits_truncate(flags) | nix::fcntl::OFlag::O_NONBLOCK;
        nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_SETFL(flags)).map_err(std::io::Error::from)?;
        Ok(OrphanAwareReader { inner, child_exited, id: crate::lang::pipe::StreamId::new() })
    }
}

impl std::io::Read for OrphanAwareReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match self.inner.read(buf) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if self.child_exited.load(Ordering::SeqCst) {
                        // The real child we actually care about has already exited
                        // (confirmed by `wait_for_child`, which is what set this flag
                        // in the first place), and there's nothing immediately
                        // available to read -- whatever's still holding the write end
                        // open isn't something this is waiting for.
                        return Ok(0);
                    }
                    // Not a fixed sleep-and-retry: that added a real, measured
                    // latency floor to *every* read that ever saw a momentary gap in
                    // the child's own output, not just a stuck, orphan-held one --
                    // confirmed directly as a large, systemic slowdown across the
                    // whole test suite (ordinary, fast, healthy commands included),
                    // not just the orphan case this exists for. `poll` instead blocks
                    // efficiently until data is actually available -- no latency
                    // added over a plain blocking read in the common case -- using
                    // its own timeout purely to re-check `child_exited` periodically
                    // for the one case that's actually waiting on it.
                    let fd = self.inner.as_fd();
                    let mut fds = [nix::poll::PollFd::new(fd, nix::poll::PollFlags::POLLIN)];
                    let _ = nix::poll::poll(&mut fds, 100u16);
                }
                other => return other,
            }
        }
    }
}

impl BinaryReader for OrphanAwareReader {
    fn clone(&self) -> Box<dyn BinaryReader + Send + Sync> {
        // `try_clone` dups the fd, which shares the same underlying open file
        // description on Unix -- the non-blocking flag `OrphanAwareReader::new`
        // already set is a property of that shared description, so the clone
        // inherits it for free; no need to set it again.
        Box::new(OrphanAwareReader {
            inner: self.inner.try_clone().unwrap(),
            child_exited: self.child_exited.clone(),
            id: self.id,
        })
    }

    fn id(&self) -> crate::lang::pipe::StreamId {
        self.id
    }
}

/// Waits for `child` (identified by `pid`, already spawned onto its own tracked
/// `$cmd.wait` thread that owns it and reports its state transitions via `events`)
/// while reacting to `control` the same way `schedule`'s `wait_for_command` does --
/// except here Pause and Terminate must reach the real OS process this job spawned,
/// not just this waiting thread: `cmd`'s child runs independently of any crush-level
/// job/thread tracking, so without sending it an actual signal, `pause`/
/// `terminate` on this job would stop waiting on the child without the child
/// itself ever stopping or exiting. SIGSTOP/SIGCONT suspend and resume the process;
/// SIGKILL is used (rather than SIGTERM) for Terminate so this matches the immediate,
/// unconditional semantics `terminate()` has everywhere else in the job control
/// system.
///
/// Every one of these signals goes to the child's whole process group (`killpg`;
/// `pid` is also its pgid, see `process_group(0)` in `cmd_internal`), the way a real
/// shell's job control signals a job: signaling only `pid` itself stopped/killed the
/// direct child but nothing it had started -- confirmed directly, terminating `cmd sh
/// -c "sleep 4321; true"` killed the `sh` and left its `sleep` running, orphaned (see
/// tests/cmd_terminate_kills_process_tree.crush).
///
/// `holds_terminal` is true whenever this specific invocation currently has the real
/// controlling terminal handed over to the child's own process group (see
/// `cmd_internal` for the initial handoff, and the `ResumeForeground` arms below for a
/// later one via `fg`) -- only ever true for a command using the real tty, and only
/// when the handoff actually succeeded. It can change over the life of one call (a
/// `Stopped` event always gives the terminal back; a `ResumeForeground` may take it
/// again), so this returns its final value alongside the result rather than assuming
/// it's fixed for the whole call -- see the `wait_for_child` wrapper below, which uses
/// that to decide whether it still needs to hand the terminal back once this inner
/// loop is done.
fn wait_for_child_inner(
    pid: Pid,
    events: &Receiver<ChildEvent>,
    control: &Receiver<StreamControlMessage>,
    context: &CommandContext,
    holds_terminal: bool,
    crush_pgid: Pid,
) -> (CrushResult<()>, bool) {
    select! {
        recv(events) -> res => match res {
            Ok(ChildEvent::Done(r)) => (r, holds_terminal),
            Ok(ChildEvent::Stopped) => {
                // Give crush's own prompt the terminal back immediately, rather than
                // only once this whole call eventually returns -- a job that's stopped
                // (however that happened) but not yet resumed could sit like this for
                // a long time, during which crush itself needs to be able to read the
                // terminal again.
                if holds_terminal {
                    let _ = tcsetpgrp(&std::io::stdin(), crush_pgid);
                }
                // Reuses the exact same machinery pause/a real Ctrl-Z on *crush
                // itself* already use, so every other job-control-aware piece (Job::eval's
                // own recv_or_pause, jobs' status column, a later fg/bg) sees this
                // exactly like any other pause -- regardless of whether it was crush that
                // asked for it (see the Pause arm below) or the kernel that imposed it
                // (e.g. a backgrounded job touching the terminal, or Ctrl-Z reaching a
                // foregrounded job directly once it owns the terminal).
                let _ = context.global_state.pause(context.command_handle().job_handle.id());
                wait_for_child_inner(pid, events, control, context, false, crush_pgid)
            }
            Err(err) => (Err(err.into()), holds_terminal),
        },
        recv(control) -> message => match message {
            Ok(StreamControlMessage::Terminate) => {
                let _ = signal::killpg(pid, signal::Signal::SIGKILL);
                (terminate(), holds_terminal)
            }
            Ok(StreamControlMessage::Resume) => {
                wait_for_child_inner(pid, events, control, context, holds_terminal, crush_pgid)
            }
            Ok(StreamControlMessage::ResumeForeground) => {
                // `fg` on a job that was never using the real tty at all (an ordinary
                // pipeline stage, say) just lands here as a harmless no-op: `pid` is
                // still the process's own pgid (see `process_group(0)` in
                // `cmd_internal`), so `tcsetpgrp` either succeeds pointlessly (nothing
                // was reading the terminal anyway) or fails and is ignored.
                let now_holds = tcsetpgrp(&std::io::stdin(), pid).is_ok();
                let _ = signal::killpg(pid, signal::Signal::SIGCONT);
                wait_for_child_inner(pid, events, control, context, now_holds, crush_pgid)
            }
            Ok(StreamControlMessage::Pause) => {
                // If this job currently owns the terminal (e.g. pause on an
                // actively-running foreground command), give it back to crush's own
                // process group now -- the same reasoning as the Stopped arm above,
                // just triggered by crush itself asking for the pause rather than the
                // kernel imposing it.
                if holds_terminal {
                    let _ = tcsetpgrp(&std::io::stdin(), crush_pgid);
                }
                let _ = signal::killpg(pid, signal::Signal::SIGSTOP);
                let mut now_holds = false;
                loop {
                    match control.recv() {
                        Ok(StreamControlMessage::Resume) => {
                            let _ = signal::killpg(pid, signal::Signal::SIGCONT);
                            break;
                        }
                        Ok(StreamControlMessage::ResumeForeground) => {
                            now_holds = tcsetpgrp(&std::io::stdin(), pid).is_ok();
                            let _ = signal::killpg(pid, signal::Signal::SIGCONT);
                            break;
                        }
                        Ok(StreamControlMessage::Terminate) => {
                            let _ = signal::killpg(pid, signal::Signal::SIGKILL);
                            return (terminate(), now_holds);
                        }
                        Ok(StreamControlMessage::Pause) => {}
                        Err(_) => return (terminate(), now_holds),
                    }
                }
                // The SIGSTOP above caused exactly one real stop, which the waiter
                // thread will separately have reported as its own `ChildEvent::Stopped`
                // -- already accounted for here via this same Pause/Resume exchange, so
                // discard it rather than letting the next iteration mistake it for a
                // *new*, independent stop (e.g. a fresh Ctrl-Z reaching the child
                // directly) immediately after this resume. A `Done` racing in at the
                // same time is genuine and must not be lost, so only a `Stopped` is
                // discarded.
                if let Ok(ChildEvent::Done(r)) = events.try_recv() {
                    return (r, now_holds);
                }
                wait_for_child_inner(pid, events, control, context, now_holds, crush_pgid)
            }
            Err(err) => (Err(err.into()), holds_terminal),
        },
    }
}

fn wait_for_child(
    pid: Pid,
    events: &Receiver<ChildEvent>,
    control: &Receiver<StreamControlMessage>,
    context: &CommandContext,
    holds_terminal: bool,
) -> CrushResult<()> {
    let crush_pgid = getpgrp();
    let (result, still_holds_terminal) =
        wait_for_child_inner(pid, events, control, context, holds_terminal, crush_pgid);
    if still_holds_terminal {
        let _ = tcsetpgrp(&std::io::stdin(), crush_pgid);
    }
    result
}

/// Spawns a dedicated thread that owns `child` and does the actual blocking wait,
/// reporting every state transition (stopped, and finally exited/killed) through the
/// returned receiver -- so the caller can race that against the job's control channel
/// via `wait_for_child` instead of blocking on `child.wait()` directly (which, like
/// `schedule`'s old `cmd.eval(...)` call, would leave this job's control channel
/// unreachable for the entire lifetime of the child). Uses a raw `waitpid` with
/// `WUNTRACED` rather than `Child::wait()`: the latter has no stable way to ask for a
/// stop to be reported at all, so a stopped (not exited) child would otherwise just
/// leave this call blocked indefinitely, with nothing to report a stop happened.
fn spawn_child_wait(
    context: &CommandContext,
    child: Child,
    command_name: String,
) -> CrushResult<Receiver<ChildEvent>> {
    let (event_sender, event_receiver) = bounded(8);
    let pid = Pid::from_raw(child.id() as i32);
    // Cloned/copied out of `context` up front (rather than capturing `context` itself,
    // which isn't `'static`) so this thread can call
    // `GlobalState::mark_terminated_by_signal` below -- see the `Signaled` arm's own
    // comment for why.
    let global_state = context.global_state.clone();
    let job_id = context.command_handle().job_handle.id();
    context.global_state.threads().spawn(
        "cmd:wait",
        &context.next_command_handle(),
        move || {
            // Keeps `child` (and so its underlying pid) alive for the duration --
            // waited on directly by pid below rather than via `Child::wait()`, since
            // that has no stable way to request `WUNTRACED`.
            let _child = child;
            loop {
                let event = match waitpid(pid, Some(WaitPidFlag::WUNTRACED)) {
                    Ok(WaitStatus::Stopped(_, _)) => ChildEvent::Stopped,
                    Ok(WaitStatus::Exited(_, 0)) => ChildEvent::Done(Ok(())),
                    Ok(WaitStatus::Exited(_, code)) => ChildEvent::Done(external_command_error(
                        format!("`{}` exited with status {}", command_name, code),
                    )),
                    Ok(WaitStatus::Signaled(_, _, _)) => {
                        // The child died because it received a real OS signal directly
                        // (e.g. via `$host.signal ... SIGKILL`, or a pipeline stage
                        // killed by `SIGPIPE`, or a process that terminates itself with
                        // `kill -TERM $$`), entirely bypassing crush's own job-control
                        // plumbing -- nothing has told job control this job is dead yet,
                        // and `jobs` would otherwise just silently stop listing it with
                        // no indication it was ever killed.
                        //
                        // `mark_terminated_by_signal`, not the full `terminate`: this is
                        // bookkeeping only (status + the one-time `jobs` snapshot), with
                        // no `StreamControlMessage::Terminate` broadcast to this job's
                        // registered controllers -- `terminate`'s broadcast is for
                        // telling a *still-running* job to stop, and would otherwise
                        // make `wait_for_child_inner` below treat this as an explicit
                        // termination request and return an error, aborting the
                        // enclosing script even for an entirely ordinary signal-caused
                        // death that was never a `terminate` request at all. Confirmed
                        // directly: a `cmd sh -c 'kill -TERM $$'` followed by more
                        // script aborted instead of continuing past it when this instead
                        // called the full `terminate`.
                        //
                        // Only for a job not currently holding the foreground, directly
                        // or via an ancestor, however it got there (`is_backgrounded`:
                        // trailing `&`, `{ cmd sleep 100 } &` where this `cmd`'s own
                        // job id is nested under the block's, or a pause such as
                        // Ctrl-Z followed by `bg`): every `terminate`/`$host.signal`
                        // scenario this exists for targets one, and gating on it
                        // avoids leaving a misleading one-time "Terminated" row behind for an entirely ordinary
                        // *foreground* command that happens to die from a signal for
                        // reasons that have nothing to do with job control at all (e.g.
                        // an interactive pipeline stage killed by `SIGPIPE`) -- nobody
                        // asked job control about that command at all, so `jobs`
                        // reporting it one more time after the fact would be
                        // misleading, not helpful.
                        if global_state.is_backgrounded(job_id) {
                            global_state.mark_terminated_by_signal(job_id);
                        }
                        ChildEvent::Done(Ok(()))
                    }
                    Ok(_) => continue,
                    Err(err) => ChildEvent::Done(Err(err.into())),
                };
                let done = matches!(event, ChildEvent::Done(_));
                let _ = event_sender.send(event);
                if done {
                    break;
                }
            }
            Ok(())
        },
    )?;
    Ok(event_receiver)
}

/// How long `run_fish_do_complete` waits for `fish` before giving up on it. Generous
/// relative to a real invocation (an ordinary call completes in well under 50ms even
/// cold) but still short enough that a hung or unusually slow completion script
/// (one that hits the network, say) can't make tab completion visibly freeze --
/// completion runs synchronously on the thread handling keyboard input.
const FISH_COMPLETE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(300);

/// `cmd`'s own whole-command completion hook (see `#[signature(..., complete =
/// fish_complete_cmd)]` above and `CrushCommand::complete`'s own doc comment for why
/// this exists): consults fish's own completion engine for whatever external command
/// is actually being completed, since that command's own argument structure --
/// subcommands, flags, which flags take a value -- isn't something crush's generic
/// completion logic could ever know. The generic completion pipeline in
/// `completion/mod.rs` only ever calls this once the bareword being completed (e.g.
/// `git` in `git chec<cursor>`) has already resolved as a real `$PATH` executable --
/// covering both an explicit `cmd git chec` and the far more common bare `git chec`,
/// which crush itself rewrites into a `cmd` invocation before ever running it (see
/// `command_invocation.rs`'s `try_external_command`), so completion now mirrors that
/// same equivalence.
fn fish_complete_cmd(
    cmd: &PartialCommandResult,
    cursor: usize,
    _scope: &Scope,
    res: &mut Vec<Completion>,
) -> CrushResult<()> {
    let prefix = match &cmd.last_argument {
        LastArgument::Unknown => "",
        LastArgument::Field(prefix) => prefix.as_str(),
        // The generic dispatch in completion/mod.rs only ever calls this hook for
        // the two arms above (a plain, not-yet-quoted bareword); anything else
        // reaching here has nothing for fish to usefully complete against.
        _ => return Ok(()),
    };
    let Ok(Some(fish_path)) = resolve_external_command("fish") else {
        return Ok(());
    };
    let Some(output) = run_fish_do_complete(&fish_path, &cmd.command_line_so_far) else {
        return Ok(());
    };
    for line in output.lines() {
        // Tab-separated: the completion text, then an optional human-readable
        // description (e.g. "checkout\tCheckout and switch to a branch").
        let mut columns = line.split('\t');
        let candidate = columns.next().unwrap_or(line);
        let description = columns.next();
        if candidate.is_empty() || !candidate.starts_with(prefix) {
            continue;
        }
        let suffix = &candidate[prefix.len()..];
        // A directory fish completed (trailing `/`) shouldn't also get a trailing
        // space appended after that slash -- the same directory-vs-plain-file
        // distinction crush's own `complete_file` already makes for its own
        // completions.
        let separator = if suffix.ends_with('/') { "" } else { " " };
        let completion = Completion::new(format!("{}{}", suffix, separator), candidate, cursor);
        res.push(match description {
            Some(d) if !d.is_empty() => completion.with_description(d),
            _ => completion,
        });
    }
    Ok(())
}

/// Runs `fish --command 'complete --do-complete -- $argv[1]' -- raw_line`, bounded by
/// `FISH_COMPLETE_TIMEOUT` (see that constant's own doc comment for why). `raw_line`
/// is passed to fish via `$argv`, never embedded into the `-c` script fish itself
/// runs (that script is the fixed string above, with no interpolation of `raw_line`
/// into it at all): confirmed directly that a string containing shell
/// metacharacters (`;`, `$(...)`, unmatched quotes) passed this way is only ever
/// treated as the literal text to find completions *for*, never executed -- so no
/// escaping of `raw_line` is needed, or would even help, since it's never parsed as
/// fish syntax in the first place.
///
/// `None` on any failure -- spawn error, timeout, non-UTF-8 output -- which the
/// caller treats as "no fish completions available" rather than an error to
/// propagate: this is a best-effort enhancement over crush's own completion, never
/// something else depends on succeeding.
fn run_fish_do_complete(fish_path: &std::path::Path, raw_line: &str) -> Option<String> {
    let mut cmd = std::process::Command::new(fish_path);
    cmd.arg("--command")
        .arg("complete --do-complete -- $argv[1]")
        .arg("--")
        .arg(raw_line);
    crate::util::subprocess::run_with_timeout(cmd, FISH_COMPLETE_TIMEOUT)
}

fn cmd_internal(
    context: CommandContext,
    file: PathBuf,
    mut arguments: Vec<Argument>,
) -> CrushResult<()> {
    let (control_sender, control_receiver) = bounded(1);
    let control = Arc::from(ChannelBasedController::new(control_sender));
    context.command_handle().register(control);

    // If a termination was already explicitly requested by the time this real
    // controller registers -- e.g. `terminate $job_id` immediately followed by `fg
    // $job_id`/`bg $job_id`, racing this worker thread's own registration against
    // `GlobalState::resume_foreground`/`resume`, which revive `status` back to
    // Running/Paused even though the kill was never actually delivered to anything
    // able to carry it out -- `register_command`'s own replay-on-registration logic
    // is gated on the *current* `status` reading `Terminated`, not just
    // `termination_requested`, so it can miss exactly this case (see that function's
    // own doc comment: it needs `status` too, for a different, legitimate scenario --
    // a job resumed well after an ineffective terminate must NOT replay a stale kill
    // to a later, unrelated registrant). Checking `termination_requested()` directly
    // here, before ever spawning the external process, is immune to that race: once
    // an explicit terminate has happened, it stays true forever, however `status`
    // gets jostled afterward. Confirmed directly via `sample`-based thread
    // backtraces: without this, `cmd sleep 100 &; terminate $job_id; fg $job_id`
    // could leave the external process running forever and this job's own worker
    // thread parked waiting for it.
    if context.command_handle().job_handle.termination_requested() {
        return terminate();
    }

    let use_tty = !context.input.is_pipeline() && !context.output.is_pipeline();
    let mut cmd = std::process::Command::new(file.as_os_str());
    // Every external command gets its own process group -- the same thing a real
    // shell's own job control does for every job it launches -- rather than silently
    // sharing crush's, which is what let a backgrounded job that touches the terminal
    // (e.g. `emacs &`) simply take it over instead of being stopped by the kernel like
    // it should be. `0` means "make the child its own group leader" (its pgid becomes
    // its own pid).
    cmd.process_group(0);
    // Crush itself ignores SIGTTOU/SIGTTIN for its own process (see
    // `interactive::ignore_terminal_control_signals`) -- otherwise its own terminal
    // operations while momentarily not the foreground group (e.g. reclaiming the
    // terminal after a foreground child exits) would fail outright with EIO rather than
    // just working. `SIG_IGN` survives `exec` (unlike a caught handler, which resets to
    // default), so without this the child would silently inherit that same "ignore"
    // disposition -- exactly undoing the point of giving it its own process group: a
    // backgrounded child that's ignoring SIGTTOU no longer gets stopped when it writes
    // to the terminal, it just writes to it, displacing crush's own prompt all over
    // again. Resetting both to their default disposition here, after fork but before
    // exec, is the standard fix real shells use for the exact same reason.
    unsafe {
        cmd.pre_exec(|| {
            let _ = nix::sys::signal::signal(
                nix::sys::signal::Signal::SIGTTOU,
                nix::sys::signal::SigHandler::SigDfl,
            );
            let _ = nix::sys::signal::signal(
                nix::sys::signal::Signal::SIGTTIN,
                nix::sys::signal::SigHandler::SigDfl,
            );
            Ok(())
        });
    }

    for a in arguments.drain(..) {
        match a.argument_type {
            None => match a.value {
                Value::Glob(glob) => {
                    let mut files = Vec::new();
                    glob.glob_files(&cwd()?, &mut files)?;
                    for file in files {
                        cmd.arg(file);
                    }
                }
                _ => {
                    for s in format_value(&a.value)? {
                        cmd.arg(s);
                    }
                }
            },

            Some(name) => {
                let (switch, join_string) = match a.switch_style {
                    SwitchStyle::None => {
                        if name.len() == 1 {
                            (format!("-{}", name), "")
                        } else {
                            (format!("--{}", name), "=")
                        }
                    }
                    SwitchStyle::Single => (format!("-{}", name), ""),
                    SwitchStyle::Double => (format!("--{}", name), "="),
                };
                match a.value {
                    Value::Bool(true) => {
                        cmd.arg(switch);
                    }
                    Value::Glob(glob) => {
                        let mut files = Vec::new();
                        glob.glob_files(&cwd()?, &mut files)?;
                        for file in files {
                            let mut arg = std::ffi::OsString::from(format!("{}{}", switch, join_string));
                            arg.push(file.as_os_str());
                            cmd.arg(arg);
                        }
                    }
                    _ => {
                        for s in format_value(&a.value)? {
                            let mut arg = std::ffi::OsString::from(format!("{}{}", switch, join_string));
                            arg.push(s);
                            cmd.arg(arg);
                        }
                    }
                }
            }
        }
    }

    if use_tty {
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());

        let child = cmd.spawn()?;
        let pid = Pid::from_raw(child.id() as i32);
        // Only a genuinely foreground invocation (no trailing `&`, not paused
        // mid-flight -- see `JobContext::foreground`) hands the terminal over: the
        // caller is actually going to block waiting for this, so it's safe for the
        // child to own the terminal until it stops or exits. A backgrounded one keeps
        // the terminal with crush's own process group instead, so if it tries to
        // read/write it, the kernel stops it automatically (SIGTTIN/SIGTTOU) exactly
        // like a real shell's background job would -- crush itself is never affected,
        // since it was never handed away. `tcsetpgrp` failing (e.g. crush's own stdin
        // isn't actually a terminal right now) just means there's nothing to hand off
        // or reclaim.
        //
        // Also gated on actually being an interactive session: a file-mode script has
        // no business doing real terminal job control at all, regardless of whether
        // its own stdin happens to be a real tty (e.g. inherited transitively from an
        // interactive shell several forks up, the way every nested `.crush` system
        // test run under `cargo test` is). `ignore_terminal_control_signals` (see
        // main.rs) makes this call itself safe -- it no longer gets *this* process
        // SIGTTOU'd -- but doesn't make it correct: confirmed directly that without
        // this gate, dozens of concurrently-running, unrelated file-mode scripts each
        // doing their own ordinary `cmd` call would each successfully steal the real
        // controlling terminal's foreground process group for their own, entirely
        // unrelated child -- so a later Ctrl-C/Ctrl-Z from the actual interactive
        // session reaches whichever one of them happened to grab it last, not the job
        // the user actually meant to signal.
        let holds_terminal = context.foreground
            && matches!(context.global_state.run_mode(), RunMode::Interactive)
            && tcsetpgrp(&std::io::stdin(), pid).is_ok();
        let events = spawn_child_wait(&context, child, file.display().to_string())?;
        wait_for_child(pid, &events, &control_receiver, &context, holds_terminal)?;
        context.output.send(Value::Empty)
    } else {
        let input = context.input.recv()?;

        let (stdout_reader, stdout_writer) = os_pipe::pipe()?;
        let (stderr_reader, stderr_writer) = os_pipe::pipe()?;

        cmd.stdin(Stdio::piped());
        cmd.stdout(stdout_writer);
        cmd.stderr(stderr_writer);

        let mut child = cmd.spawn()?;
        // `Command::spawn` takes `&mut self`, not `self` -- `cmd` itself (and so its
        // own internal copy of the `Stdio` built from `stdout_writer`/`stderr_writer`)
        // would otherwise stay alive, still holding crush's own copy of both pipes'
        // write ends open, for as long as `cmd` itself remains in scope -- i.e. for
        // this whole function's remaining body, not just until the child exits.
        // Confirmed directly as a real, reproducible bug once this function started
        // actually waiting on anything before returning (see the stderr/stdout
        // drain-thread handling below): the dependency became circular -- draining
        // waits for EOF, EOF waits for every write-end holder to close, and one of
        // those holders was this function itself, waiting on the drain. Dropping
        // `cmd` here, right after it's no longer needed, breaks that regardless of
        // anything this function does afterward.
        drop(cmd);
        let mut stdin = child.stdin.take().ok_or("Expected stdin stream")?;

        match input {
            Value::Empty => {
                drop(stdin);
            }
            Binary(v) => {
                context.global_state.threads().spawn(
                    "cmd:stdin",
                    &context.next_command_handle(),
                    move || {
                        stdin.write(&v)?;
                        Ok(())
                    },
                )?;
            }
            BinaryInputStream(mut r) => {
                context.global_state.threads().spawn(
                    "cmd:stdin",
                    &context.next_command_handle(),
                    move || {
                        std::io::copy(r.as_mut(), stdin.borrow_mut())?;
                        Ok(())
                    },
                )?;
            }
            _ => return command_error("Invalid input: Expected binary data"),
        }

        // Wrapped rather than handed off directly: whoever ends up reading this value
        // (`timeit`'s own stdout-draining thread, `$lines.from`, anything) just sees a
        // plain `Read`, with no way to know when the real child this `cmd` spawned has
        // actually exited versus some other, unrelated, longer-lived process still
        // holding the same pipe's write end open -- see `OrphanAwareReader`'s own doc
        // comment. `child_exited` is flipped below, once `wait_for_child` has actually
        // confirmed that.
        let child_exited = Arc::new(AtomicBool::new(false));
        context.output.send(BinaryInputStream(Box::new(
            OrphanAwareReader::new(stdout_reader, child_exited.clone())?,
        )))?;
        let mut stderr_reader = OrphanAwareReader::new(stderr_reader, child_exited.clone())?;
        let my_context = context.clone();
        let stderr_thread = context.global_state.threads().spawn(
            "cmd:stderr",
            &context.next_command_handle(),
            move || {
                let _ = &my_context;
                let mut buff = Vec::new();
                stderr_reader.read_to_end(&mut buff)?;
                let errors = pua_escape::decode(&buff);
                for e in errors.split('\n') {
                    let err = e.trim();
                    if !err.is_empty() {
                        // A non-fatal side channel, not a command failure in its own
                        // right (the command's actual success/failure is still its
                        // exit status) -- reported as a warning rather than printed
                        // as an error directly. This also means it now goes through
                        // the warning log's own existing rules ($crush.warn.list,
                        // $crush.warn.print) instead of always printing immediately.
                        my_context.global_state.warn(&CrushError::from(err));
                    }
                }
                Ok(())
            },
        )?;

        let pid = Pid::from_raw(child.id() as i32);
        let events = spawn_child_wait(&context, child, file.display().to_string())?;
        let wait_result = wait_for_child(pid, &events, &control_receiver, &context, false);
        // Unconditionally, before propagating any error from `wait_for_child` (e.g. a
        // real `Terminate`, which several job-control tests exercise directly): the
        // real child this `cmd` spawned is gone either way once that call returns at
        // all, and `OrphanAwareReader`'s own read loop (see its doc comment) has no
        // other way to find that out. Skipping this on the error path left it polling
        // forever instead -- confirmed directly as a real hang, not just a slow test,
        // once anything terminated a `cmd` job while its own stdout was still being
        // read.
        child_exited.store(true, Ordering::SeqCst);
        wait_result?;

        // A plain, blocking join -- not a bounded `join_one_briefly` wait falling back
        // to `detach`, like an earlier version of this had: stderr now reads through
        // the same `OrphanAwareReader` stdout does, so this thread's own `read_to_end`
        // call already stops polling and returns EOF the moment `child_exited` (just
        // set above) is true, regardless of whether some other, unrelated, longer-lived
        // process is still holding the same pipe's write end open (confirmed directly:
        // this is exactly what `cargo test`'s own dns-service/grpc-service/ssh-service
        // test fixtures do, for the whole ~90s life of the test binary, to any `cmd`
        // invocation piped through it) -- it no longer depends on how promptly the OS
        // happens to schedule this thread to notice that, the way a bounded wall-clock
        // wait did, which was observed to flake under heavy full-suite parallel load
        // (confirmed directly: tests/cmd_stderr_reported_as_warning.crush failing
        // because this thread hadn't been scheduled yet when a 2-second bound gave up
        // and detached it, well before the warning it reports was ever written).
        context.global_state.threads().join_one(stderr_thread.id())?;

        Ok(())
    }
}

/// The error for a command name found neither as a path nor on `$PATH`. A name without
/// a `/` is never looked up in the current directory, so when a file of that name is
/// there, it was most likely what was meant.
fn unknown_command_message(name: &str) -> String {
    match crate::lang::command_invocation::local_command_hint(name, false) {
        Some(local) => format!("Unknown command `{}`, did you mean `{}`?", name, local),
        None => format!("Unknown command `{}`", name),
    }
}

fn cmd(mut context: CommandContext) -> CrushResult<()> {
    let mut arguments = context.remove_arguments();
    if arguments.is_empty() {
        return command_error("No command given");
    }
    match arguments.remove(0).value {
        // A name with a `/` in it is a path to the executable; any other name is looked
        // up in `$PATH` (see `resolve_external_command`).
        Value::String(s) => {
            if let Some(file) = resolve_external_command(s.as_ref())? {
                cmd_internal(context, file, arguments)
            } else {
                command_error(unknown_command_message(&s))
            }
        }

        _ => command_error("Not a valid command"),
    }
}
