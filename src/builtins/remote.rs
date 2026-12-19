use crate::lang::ast::source::Source;
use crate::lang::command::Command;
use crate::lang::command::OutputType::Known;
use crate::lang::completion::Completion;
use crate::lang::completion::parse::{LastArgument, PartialCommandResult};
use crate::lang::data::table::{ColumnType, Row};
use crate::builtins::external_error::ToCrushError;
use crate::builtins::users::defer_thread_join;
use crate::lang::errors::{CrushError, CrushResult, CrushResultExtra, error, terminate};
use crate::lang::job_control::{ChannelBasedController, StreamControlMessage};
use crate::lang::state::global_state::GlobalState;
use crate::lang::serialization::{
    ExitStatusCheck, ResponseContext, apply_exit_status_backstop, model, negotiate_as_initiator,
    read_pup_response_with_control, send_frame, spawn_detagging_pump, unexpected_exit_status, write_pup_command,
};
use crate::lang::signature::files::Files;
use crate::lang::signature::patterns::Patterns;
use crate::lang::signature::text::{Text, optional_string, strings};
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::handles::CommandHandle;
use crate::lang::state::handles::JobType;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use crate::util::escape::{escape, escape_without_quotes};
use crate::util::file::home;
use crate::util::user_map::get_current_username;
use crossbeam::channel::{Receiver, Select, Sender, TryRecvError, bounded, unbounded};
use signature::signature;
use ssh2::KnownHostFileKind;
use ssh2::{CheckResult, Channel, KnownHostKeyFormat, Session};
use std::cmp::min;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv6Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;

static IDENTITY_OUTPUT_TYPE: [ColumnType; 2] = [
    ColumnType::new("identity", ValueType::String, "the identity's comment, usually describing which key it is."),
    ColumnType::new("public_key", ValueType::Binary, "the identity's public key."),
];

static HOST_OUTPUT_TYPE: [ColumnType; 2] = [
    ColumnType::new("host", ValueType::OneOf(std::borrow::Cow::Borrowed(&[ValueType::String, ValueType::Empty])), "the hostname, if the key has one."),
    ColumnType::new("public_key", ValueType::String, "the host's public key."),
];

fn parse(
    mut host: String,
    default_username: &Option<String>,
) -> CrushResult<(String, String, u16)> {
    let username;
    if host.contains('@') {
        let mut tmp = host.splitn(2, '@');
        username = tmp.next().unwrap().to_string();
        host = tmp.next().unwrap().to_string();
    } else {
        // `unwrap_or_else`, not `unwrap_or`: the latter evaluates its argument
        // eagerly, regardless of whether `default_username` is actually `None` --
        // which meant `get_current_username()?` ran (and could fail) even when an
        // explicit `username=...` was given, as long as `host` itself had no
        // "user@" prefix. Found while trying to run this project's own
        // `$remote.exec` system tests (e.g. tests/ssh_exec.crush) in a sandbox with
        // no NSS passwd entry for its own uid: every one of them passes
        // `username=...` explicitly, yet still failed with "Unknown user" -- from
        // this eager call, not from anything the test itself exercises. Lazy
        // (`unwrap_or_else`) only calls `get_current_username()` when it's
        // actually needed (no explicit username, and no "user@" prefix either).
        username = match default_username.clone() {
            Some(username) => username,
            None => get_current_username()?.to_string(),
        };
    }

    // An IPv6 address is itself full of colons, so naively splitting `host` on ':' to
    // find a port breaks badly for it -- e.g. a bare "::1" would misparse as host=""
    // port="", and the conventional bracketed form "[::1]:2849" would misparse the
    // bracket itself as the host. Handle the IPv6 shapes explicitly, via std's own
    // address parsers rather than hand-rolled splitting, before falling through to the
    // plain split(':') logic that's already correct for a hostname/IPv4 address (which
    // never contain a literal ':').
    let port: u16;
    if let Ok(addr) = host.parse::<SocketAddr>() {
        // "[<ipv6>]:<port>" (also matches a plain IPv4 "a.b.c.d:port", already handled
        // correctly below, but this is simpler and gives the same result).
        port = addr.port();
        host = addr.ip().to_string();
    } else if let Ok(ip) = host.parse::<Ipv6Addr>() {
        // Bare "<ipv6>", no port, no brackets.
        port = 22;
        host = ip.to_string();
    } else if let Some(inner) = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .filter(|s| s.parse::<Ipv6Addr>().is_ok())
    {
        // Bracketed "[<ipv6>]", no port.
        port = 22;
        host = inner.to_string();
    } else if !host.contains(':') {
        port = 22;
    } else {
        let mut parts = host.split(':');
        let tmp = parts.next().unwrap().to_string();
        port = parts.next().unwrap().parse::<u16>()?;
        drop(parts);
        host = tmp;
    }
    Ok((host, username, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_user_at_host_defaults_to_port_22() {
        let (host, user, port) = parse("alice@example.com".to_string(), &None).unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(user, "alice");
        assert_eq!(port, 22);
    }

    #[test]
    fn test_parse_user_at_host_with_explicit_port() {
        let (host, user, port) = parse("alice@example.com:2222".to_string(), &None).unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(user, "alice");
        assert_eq!(port, 2222);
    }

    #[test]
    fn test_parse_default_username_argument_used_when_host_has_no_at() {
        let (host, user, port) =
            parse("example.com".to_string(), &Some("bob".to_string())).unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(user, "bob");
        assert_eq!(port, 22);
    }

    #[test]
    fn test_parse_falls_back_to_current_username_with_no_at_and_no_default() {
        // No `@` in the host and no default_username given -- falls back to
        // get_current_username(), which should succeed on any machine this runs on.
        let (host, _user, port) = parse("example.com".to_string(), &None).unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(port, 22);
    }

    #[test]
    fn test_parse_invalid_port_errors() {
        assert!(parse("example.com:notaport".to_string(), &None).is_err());
    }

    #[test]
    fn test_parse_at_and_port_together() {
        let (host, user, port) =
            parse("root@10.0.0.1:2200".to_string(), &Some("ignored".to_string())).unwrap();
        assert_eq!(host, "10.0.0.1");
        assert_eq!(user, "root");
        assert_eq!(port, 2200);
    }

    #[test]
    fn test_parse_bare_ipv6_defaults_to_port_22() {
        let (host, _user, port) = parse("::1".to_string(), &None).unwrap();
        assert_eq!(host, "::1");
        assert_eq!(port, 22);
    }

    #[test]
    fn test_parse_bracketed_ipv6_with_no_port_defaults_to_port_22() {
        let (host, _user, port) = parse("[::1]".to_string(), &None).unwrap();
        assert_eq!(host, "::1");
        assert_eq!(port, 22);
    }

    #[test]
    fn test_parse_bracketed_ipv6_with_explicit_port() {
        let (host, _user, port) = parse("[::1]:2849".to_string(), &None).unwrap();
        assert_eq!(host, "::1");
        assert_eq!(port, 2849);
    }

    #[test]
    fn test_parse_full_ipv6_with_at_and_bracketed_port() {
        let (host, user, port) = parse(
            "root@[2001:db8::1]:2222".to_string(),
            &Some("ignored".to_string()),
        )
        .unwrap();
        assert_eq!(host, "2001:db8::1");
        assert_eq!(user, "root");
        assert_eq!(port, 2222);
    }

    #[test]
    fn test_parse_ipv4_with_port_is_unaffected_by_the_ipv6_handling() {
        let (host, _user, port) = parse("10.0.0.1:22".to_string(), &None).unwrap();
        assert_eq!(host, "10.0.0.1");
        assert_eq!(port, 22);
    }
}

fn run_remote(
    cmd: &Vec<u8>,
    env: &Scope,
    response_context: &ResponseContext,
    name: &str,
    host: String,
    default_username: &Option<String>,
    password: &Option<String>,
    host_file: &PathBuf,
    ignore_host_file: bool,
    allow_not_found: bool,
    command_handle: &CommandHandle,
    global_state: &GlobalState,
    source: &Source,
) -> CrushResult<Value> {
    let (host, username, port) = parse(host, &default_username)?;

    // Not `format!("{}:{}", host, port)`: that reintroduces the exact bracket problem
    // `parse()` above just solved, since a bare IPv6 `host` (no brackets, as `parse()`
    // now always returns) glued directly to ":<port>" is ambiguous/unparseable as a
    // single string again. A (&str, u16) tuple's own ToSocketAddrs impl resolves the
    // host component directly -- hostname, IPv4, or bare IPv6 literal -- with no
    // string-level ambiguity at all.
    let tcp = TcpStream::connect((host.as_str(), port))?;
    let mut sess = Session::new().to_crush("SSH2Error")?;

    sess.set_tcp_stream(tcp);
    sess.handshake().to_crush("SSH2Error")?;

    if !ignore_host_file {
        let mut known_hosts = sess.known_hosts().to_crush("SSH2Error")?;
        known_hosts.read_file(host_file, KnownHostFileKind::OpenSSH).to_crush("SSH2Error")?;
        let (key, key_type) = sess
            .host_key()
            .ok_or(&format!("Could not fetch host key for {}", host))?;
        match known_hosts.check_port(&host, port, key) {
            CheckResult::Match => {}
            CheckResult::Mismatch => return error("Host mismatch"),
            CheckResult::NotFound => {
                if !allow_not_found {
                    return error(&format!("Host {} missing from known host file", host));
                } else {
                    let key_format: KnownHostKeyFormat = key_type.into();
                    known_hosts.add(&host, key, "Added by Crush", key_format).to_crush("SSH2Error")?;
                    known_hosts.write_file(host_file, KnownHostFileKind::OpenSSH).to_crush("SSH2Error")?;
                }
            }
            CheckResult::Failure => return error("Host validation check failure"),
        }
    }

    if let Some(pass) = password {
        sess.userauth_password(&username, pass).to_crush("SSH2Error")?
    } else {
        sess.userauth_agent(&username).to_crush("SSH2Error")?;
    }

    let mut channel = sess.channel_session().to_crush("SSH2Error")?;
    channel.exec("crush --pup").to_crush("SSH2Error")?;

    // Negotiated synchronously, right here, before `cmd`'s bytes (built earlier by
    // `write_pup_command`) are written -- the initiator side of the handshake whose
    // responder side `pup_inner` (in `crush-lang/src/execute.rs`) already speaks for
    // every `crush --pup` child, regardless of whether it was spawned by `do` or by
    // this function. Unlike `do` (always negotiating with itself over a fast local
    // pipe), this is a genuine network round-trip to a real remote host, and runs
    // before the termination controller below is registered -- so a terminate
    // requested during a slow/stuck handshake isn't immediately responsive. This is
    // the same inherited, not introduced, limitation as `do`'s own identical
    // insertion shape; see `users.rs`'s `r#do` for the matching comment. A
    // negotiation failure becomes this function's own error, same as any other SSH2
    // failure already handled here.
    //
    // `negotiate_as_initiator` takes separate `&mut dyn Write`/`&mut dyn Read`
    // parameters, so it can't be handed the same `&mut channel` twice (that's two
    // simultaneous mutable borrows of one place, rejected outright by the borrow
    // checker regardless of what the callee actually does with them). `Channel`
    // derives `Clone` precisely for this: per its own doc comment, a clone is just
    // another handle onto the same underlying channel, serialized behind the
    // session's own internal mutex (`ChannelIo` below relies on the same fact) --
    // so writing through one handle and then reading through the other is exactly
    // as safe as doing both through one, just expressible to the borrow checker.
    let mut negotiate_write_channel = channel.clone();
    negotiate_as_initiator(&mut negotiate_write_channel, &mut channel, None)?;

    // No `send_eof()` here any more: the old architecture wrote the whole command,
    // declared the channel done sending, then read the whole response into a buffer
    // before parsing any of it (see `channel.wait_close()` below, in the old code).
    // That can't support a response whose own nested streams are pulled incrementally
    // (Task 7 of the pup pull-based flow control plan) -- this side still needs to
    // *write* to the channel for the rest of the exchange's life, to emit
    // `RequestRows`/`CancelStream` for the response's nested streams and job-control
    // messages (see below), exactly like `do`'s "sudo:stdin" staying open rather than
    // closing right after its own initial write.
    channel.write_all(cmd)?;

    // A plain channel.read_to_end() here would be uninterruptible, exactly like a plain
    // std::thread::sleep() would be in `sleep` (see the comment there) -- so register a
    // controller and poll it the same way, reading in short-timeout chunks in between
    // instead of one single blocking read call. Session::set_timeout bounds libssh2's
    // own blocking wait for data (returning io::ErrorKind::TimedOut, not real failure,
    // once it elapses with nothing read) -- simpler than flipping the session
    // non-blocking and handling WouldBlock ourselves, since libssh2 still does the
    // actual waiting. Still needed now that reading/writing happen on separate threads
    // (see below): `ssh2::Session` serializes every blocking call on any `Channel`
    // cloned from it behind one internal mutex (see `Session`'s own doc comment), so an
    // uninterruptible, unbounded read on one thread would starve a concurrent write (or
    // `close()`) on another for just as long.
    const POLL_INTERVAL_MS: u32 = 50;
    let (control_sender, control_receiver) = bounded(1);
    command_handle.register(Arc::from(ChannelBasedController::new(control_sender)));

    // If a terminate already happened by the time this registers -- e.g. `remote:pexec`
    // racing several hosts' worker threads each into their own `run_remote` call against
    // one `terminate $job_id` that fires while some are still mid-handshake/auth, well
    // before they reach the `register` line above -- the broadcast in
    // `GlobalState::terminate` already ran and will never run again for this job (see
    // `JobControlData::termination_requested`'s own doc comment: once true, always
    // true). Exactly the same race `cmd.rs`'s own `wait_for_child_inner` guards against
    // right after its own `register` call. `channel.close()` here for the same reason
    // as `relay_remote_control`'s own terminate handling below -- the remote `crush
    // --pup` has already been exec'd by this point (see `channel.exec` above), so simply
    // returning would abandon it running, orphaned, exactly like the bug this whole
    // function's close-on-terminate handling exists to fix.
    if command_handle.job_handle.termination_requested() {
        let _ = channel.close();
        return terminate();
    }
    sess.set_timeout(POLL_INTERVAL_MS);

    // A synthetic job, nested under this exec/pexec call's own containing job, that
    // every thread legitimately running for as long as an unread nested stream is still
    // being served ("remote:control"/"remote:wait-exit") is tagged with instead of this
    // call's own containing job -- exactly mirroring `do`'s own
    // `stream_job` (see `users.rs`'s `r#do`): without this, `$r := $remote.exec ...`
    // capturing an atomic result holding an unread nested stream (e.g.
    // `$struct.of x=$(seq 50)`) would block on joining these threads too, even though
    // they have nothing to do with *this* call's own synchronous result and only
    // finish once that stream is actually drained or dropped.
    let backgrounded = global_state.is_backgrounded(command_handle.job_handle.id());
    let stream_job =
        global_state.create_nested_job_handle(JobType::Background, command_handle.job_handle.id(), backgrounded);
    stream_job.set_name(source.clone());

    // Response-side credit: every `StreamControl{request_rows}`/`{cancel}` this side's
    // own reader needs to emit for the *response*'s nested streams -- see
    // `stream_mux::Dispatcher`'s own top-up signal, consumed via
    // `read_pup_response_with_control`'s own `control` parameter below. Relayed onto the
    // channel's write side by `relay_remote_control`.
    let (response_credit_sender, response_credit_receiver) = unbounded::<model::StreamControl>();
    // What `relay_remote_control` feeds `ChannelIo` (below) with, to actually write onto
    // the channel: already fully-encoded `PupFrame` bytes, merged from
    // `response_credit_receiver` and `control_receiver` (job control, converted to the
    // wire `JobControl` message --
    // see `relay_remote_control`'s own doc comment for why this is the *only* path job
    // control has here, unlike `do`'s same-user/root real-signal option).
    let (extra_sender, extra_receiver) = unbounded::<Vec<u8>>();
    let relay_handle = match global_state.threads().spawn(
        "remote:control",
        &stream_job.next_command_handle(),
        {
            let relay_channel = channel.clone();
            // `response_context` itself (not just this one clone) owns the `Arc`
            // backing `ResponseContext::exchanges` -- the `Vec<ExchangeHandle>` that
            // `stream_mux::spawn_reader` (inside `read_pup_response_with_control`,
            // below) registers `x`'s own `ExchangeHandle` into, whose `cancel: Sender<()>`
            // field is what `dispatch`'s own `finish_signal` select arm depends on
            // staying open for the exchange's whole life (see `dispatch`'s own
            // `finish_channel_closed` handling: once that sender's gone, the dispatcher
            // treats a later idle moment -- credit exhausted, nothing queued yet -- as
            // "nothing can ever ask this to finish, so there's nothing left to do" and
            // returns, permanently ending the exchange, mid-stream, with no error at
            // all). `response_context` passed into `run_remote` is only ever a
            // *borrow*, owned by `exec`'s/`pexec`'s own short-lived stack frame --
            // without keeping a clone of it alive somewhere that itself lives for the
            // exchange's whole duration, that frame returning (right after this
            // function call, having already forwarded the result downstream) would
            // drop the last owner of that `Arc`, pulling the registered `cancel`
            // sender out from under the dispatcher while a caller may still be
            // legitimately, actively reading `x`. Confirmed directly as the root
            // cause of a flaky, silent under-count (34/35/46/0 of 50 rows, never
            // erroring) before this clone was added -- a different bug from (if a
            // similar-looking symptom to) the one `ChannelIo`'s own doc comment
            // describes below: that one is libssh2-level corruption from two
            // threads sharing one channel, this one is a premature-drop race with
            // nothing to do with libssh2 at all. `relay_remote_control` *does* now
            // also use this clone directly, to call `finish_exchange` on an
            // explicit `Terminate` -- see its own doc comment -- not just to be
            // kept alive for exactly as long as this thread runs.
            let response_context_clone = response_context.clone();
            move || {
                relay_remote_control(
                    response_credit_receiver,
                    control_receiver,
                    extra_sender,
                    relay_channel,
                    response_context_clone,
                );
                Ok(())
            }
        },
    ) {
        Ok(handle) => handle,
        Err(err) => {
            let _ = channel.close();
            return Err(err);
        }
    };

    // The remote exit status, for the exit-status backstop (see
    // `apply_exit_status_backstop`): sent, once, by `wait_remote_exit`'s own thread --
    // polled, never blocked on, by `remote_exit_check` below, for the same reason as
    // `do`'s identical `exit_check`: the remote process may legitimately still be
    // running, most commonly because it's still serving a nested stream the caller
    // hasn't read yet, in which case there is nothing to judge yet and the override is
    // skipped in favor of trusting the result already in hand.
    let (exit_sender, exit_receiver) = bounded::<bool>(1);
    let wait_exit_handle = match global_state.threads().spawn(
        "remote:wait-exit",
        &stream_job.next_command_handle(),
        {
            let wait_exit_channel = channel.clone();
            move || {
                if let Some(exit_ok) = wait_remote_exit(wait_exit_channel) {
                    let _ = exit_sender.send(exit_ok);
                }
                Ok(())
            }
        },
    ) {
        Ok(handle) => handle,
        Err(err) => {
            let _ = channel.close();
            return Err(err);
        }
    };
    let stream_receiver = exit_receiver.clone();
    let stream_name = name.to_string();
    let stream_exit_check: ExitStatusCheck =
        Box::new(move || remote_exit_check(&stream_receiver, &stream_name));

    // On detecting a credit violation on the response, the universal "stop
    // participating" response already happens via the error every open stream's handle
    // is failed with (see `stream_mux::Dispatcher::violation`); this is the *additional*
    // "trusted parent also kills the child" half (see the design doc's "What 'tear
    // down' means" section) -- the same `channel.close()` remote-process-termination
    // behavior used above, reused here as the channel-level equivalent of `do`'s own
    // SIGTERM-then-SIGKILL cascade, since there is no process on this side to signal.
    let on_violation: Arc<dyn Fn() + Send + Sync> = {
        let violation_channel = channel.clone();
        Arc::new(move || {
            let _ = violation_channel.clone().close();
        })
    };

    // The read+write side: a single thread (spawned inside `spawn_detagging_pump`) owns
    // this one channel clone *exclusively* for the rest of this exchange's life --
    // reading tagged `PupFrame`s as they arrive, forwarding `Data` frames' bytes
    // verbatim into the plain `Read` this hands back (so `read_pup_response_with_control`
    // below can read it exactly as if it were the real, untagged channel), and -- via
    // `ChannelIo`, see its own doc comment -- also writing whatever `relay_remote_control`
    // hands over on `extra_receiver`, on this exact same thread, interleaved with its own
    // reads rather than from a second, concurrent thread.
    //
    // This is deliberately *not* split into separate reader/writer threads each holding
    // their own channel clone (an earlier version of this function did exactly that,
    // mirroring `do`'s split "sudo:stdout"/"sudo:write-loop" pipes): `ssh2::Session`'s own
    // internal mutex only serializes *Rust-level* access to libssh2 -- it does not, in
    // practice, make interleaved reads and writes from two different OS threads safe for
    // libssh2's own internal transport state. Confirmed directly as the cause of a real,
    // reproducible data-corruption bug (flaky, silent under-counts of a nested stream's
    // rows -- 34/35/46/0 of 50 -- and, on one run, an outright "Corrupt pup frame:
    // invalid wire type" decode error) while this function still had a separate
    // "remote:write-loop" thread sharing this channel with the read thread: removing
    // that split (folding the writing into this same thread, via `ChannelIo`) made the
    // same test pass repeatedly with no corruption. `do`'s own "sudo:stdout"/
    // "sudo:write-loop" split is unaffected by this -- its two pipes are genuinely
    // separate OS file descriptors, not clones of one shared `ssh2::Channel`/`Session`.
    //
    // `pup_inner` (the remote side, shared code for `do` and `$remote.exec`) never sends
    // a `StreamControl`/`JobControl` back on this pipe -- this side sends nothing of its
    // own that could ever need crediting, and nothing here ever issues a `JobControl` the
    // remote side would need to answer -- so both are ignored defensively if one somehow
    // arrived. The disconnect callback is a no-op for the same reason: unlike `do`,
    // `$remote.exec` doesn't forward pipeline input at all (a separate feature, not
    // built for this caller -- see `write_pup_command`'s own doc comment), so there
    // is no write-side `CreditSink` of its own that a pump could ever be blocked on
    // here -- see `relay_remote_control`'s own doc comment for where the read-side
    // half of this (`finish_exchange` on an explicit `Terminate`) actually lives
    // instead.
    let piped = match spawn_detagging_pump(
        ChannelIo { channel: channel.clone(), extra: extra_receiver },
        None,
        |_sc: model::StreamControl| {},
        |_jc: model::JobControl| {},
        Box::new(|| {}),
    ) {
        Ok(piped) => piped,
        Err(err) => {
            let _ = channel.close();
            return Err(err);
        }
    };

    // The remote process's top-level outcome frame first (a structured error, or any
    // warnings it reported, surface here), then -- only on `ok` -- its value. A
    // streamed value hands back a live stream at once, fed by its own background reader
    // (see `read_table_stream`/`read_binary_stream`); this call no longer needs
    // `channel.wait_close()` to have already happened before any of this can start.
    let outcome = read_pup_response_with_control(
        piped,
        env,
        response_context,
        Some(stream_exit_check),
        Some(response_credit_sender),
        Some(on_violation),
    );
    let result = match outcome {
        Ok(value) => {
            let handles: crate::lang::threads::JobThreads = [relay_handle, wait_exit_handle].into_iter().collect();
            defer_thread_join(&value, stream_job, global_state.threads().clone(), handles);
            // The value -- a bare stream or not -- may itself still be running, or
            // hold a nested stream (e.g. a struct field) the caller hasn't read yet
            // -- or ever will. There is no way to tell which from here, so nothing
            // is cancelled: the remote process may legitimately still be running
            // (still serving that stream), which is exactly why `remote_exit_check`
            // (above) polls rather than blocks.
            //
            // Deliberately *not* deferred until a bare-stream result is itself
            // fully drained: `stream_exit_check`, passed into
            // `read_pup_response_with_control` above, was meant to run then, via
            // the stream's own producer-resolution hook -- but that hook only ever
            // gets wired for the now-unused `StreamHeader::Table`/`Binary` wire
            // shapes (`read_table_stream`/`read_binary_stream`); every response now
            // travels as `StreamHeader::Value` (even a bare top-level stream -- see
            // `begin_long_lived_write`'s own doc comment), so that deferred hook
            // silently never ran. Checking immediately here instead,
            // non-blockingly, makes this at least not dead code -- but for a
            // genuinely streamed result it is still, in practice, close to no
            // coverage at all: this runs the instant the value is sent
            // downstream, before the caller has had any chance to even start
            // reading the stream, so `remote_exit_check`'s poll will almost
            // always see "remote process still running" and skip the override
            // -- an accepted, inherent limitation of credited streams (the
            // remote process legitimately *is* still running, serving a stream
            // nobody has read yet), not something this call fixes. It is not
            // the same coverage the atomic branch below gets (there, sending
            // and exiting are much more likely to have already raced to
            // completion by the time this runs).
            apply_exit_status_backstop(Ok(value), response_context, || {
                remote_exit_check(&exit_receiver, name)
            })
        }
        Err(err) => apply_exit_status_backstop(Err(err), response_context, || {
            remote_exit_check(&exit_receiver, name)
        }),
    };
    // A terminated job's channel was closed on purpose (see `relay_remote_control`): the
    // truncated response that follows is the expected consequence, not an error worth
    // propagating as one -- `terminate()` is what makes a terminated job actually show
    // up as "Terminated" rather than merely failed (see `pty_assert_job_status`'s use in
    // this plan's own termination tests).
    if command_handle.job_handle.termination_requested() {
        let _ = channel.close();
        return terminate();
    }
    result
}

/// Owns one `Channel` clone exclusively, presenting a plain blocking `Read` that also
/// writes -- on the very same thread, between read attempts -- whatever
/// `relay_remote_control` (a *different* thread, touching only the plain crossbeam
/// channel `extra`, never the real ssh2 channel) hands it via `extra`. See
/// `run_remote`'s own comment, right where this is constructed, for why reading and
/// writing a cloned `ssh2::Channel` must not happen from two different threads at all,
/// even serialized through `Session`'s own internal mutex: this is what keeps every
/// actual libssh2 call on this channel on one thread, for this exchange's whole life.
///
/// A single `channel.read()` call returning `io::ErrorKind::TimedOut` -- expected
/// periodically, since `Session::set_timeout` bounds every blocking call on this
/// channel's underlying session -- is retried internally here rather than surfacing as
/// a real I/O error; any other `Err`, or a genuine `Ok(0)` (which `ssh2::Channel::read`
/// only ever returns once `eof()` is actually true), passes through unchanged. This is
/// what lets an ordinary `Read` consumer (`spawn_detagging_pump`) sit directly on top of
/// a polling-with-timeout channel without knowing anything about the polling.
struct ChannelIo {
    channel: Channel,
    extra: Receiver<Vec<u8>>,
}

impl Read for ChannelIo {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            // Drain and write everything currently queued, non-blockingly, before
            // this thread's own next (possibly up-to-`POLL_INTERVAL_MS`-long) read
            // attempt -- `try_recv`, never `recv`: this function must still return to
            // its caller (and so come back around to drain again soon) even when
            // `extra` has nothing queued right now. `TryRecvError::Disconnected`
            // (`relay_remote_control` has permanently ended, e.g. after a `Terminate`)
            // just means nothing will ever need writing again -- not a reason to stop
            // reading.
            loop {
                match self.extra.try_recv() {
                    Ok(bytes) => self.channel.write_all(&bytes)?,
                    Err(_) => break,
                }
            }
            match self.channel.read(buf) {
                Err(e) if e.kind() == ErrorKind::TimedOut => continue,
                other => return other,
            }
        }
    }
}

/// Merges this side's own emitted `StreamControl` for the response's nested streams
/// (`response_credit`, fed by `stream_mux::Dispatcher` via
/// `read_pup_response_with_control`'s own `control` parameter -- see `run_remote`) and
/// local job-control events for this call's own job (`control`, fed by the one
/// `ChannelBasedController` `run_remote` registers) into `extra` -- what `ChannelIo`
/// (owning the channel exclusively, on its own thread) writes onto the channel's write
/// side, tagged.
///
/// `$remote.exec`'s target process runs on a different machine, so unlike `do`'s
/// "sudo:control" (which also has a same-user/root real-signal option as an incidental,
/// defense-in-depth fallback) there is no real OS-signal path here at all: every
/// terminate/pause/resume is carried *only* as a wire `JobControl` message, multiplexed
/// over this same channel -- see the design doc's "do and $remote.exec cannot rely on
/// OS signals" section. `execute::apply_job_control` is the remote side's own dispatch
/// for it (shared code with `do`, already built). A `Terminate` also gets the
/// channel-level kill directly, via `channel` -- the same `channel.close()`
/// remote-process-termination behavior already confirmed correct (see `run_remote`'s
/// own pre-loop check) -- reused here as the "trusted parent also kills the child"
/// bonus layer the design doc describes; then this function returns, dropping its own
/// end of `extra` -- `ChannelIo` itself doesn't care (it only ever drains `extra`
/// non-blockingly), but this is also what lets `extra_receiver` ever disconnect at all.
///
/// Also calls `response_context.request_finish_exchange()` on that same
/// `Terminate` -- the read-side counterpart to `channel.close()`: stop
/// requesting more of the response's own nested streams before forcibly
/// dropping the connection, the same way `do`'s own `relay_control_to_wire`
/// does (see `users.rs`). The non-blocking variant, specifically: this
/// function returns (dropping `extra`, closing `channel`) right after, with
/// no further relaying of its own left to do either way -- so, unlike
/// `do`'s "sudo:relay" (which keeps looping afterward and does need the
/// non-blocking variant to go on relaying `response_credit`'s own emitted
/// cancel messages), what matters here is narrower: the ordinary, blocking
/// `finish_exchange` would make `channel.close()` below wait, unbounded, for
/// the exchange's own reader to finish -- unreachable in good time against
/// an unresponsive or unpatched peer. Unlike `do`, there's no separate
/// write-side `CreditSink` to release here: `$remote.exec` doesn't forward
/// pipeline input at all (see
/// `write_pup_command`'s own doc comment in `crush-lang/src/serialization/mod.rs`),
/// so this side never has a pump of its own blocked waiting for credit in the
/// first place.
fn relay_remote_control(
    response_credit: Receiver<model::StreamControl>,
    control: Receiver<StreamControlMessage>,
    extra: Sender<Vec<u8>>,
    mut channel: Channel,
    response_context: ResponseContext,
) {
    // Only registered in the `Select` below while still open -- the same shape
    // `users.rs`'s `relay_control_to_wire` uses for its own `job_control_open` --
    // so there's exactly one code path regardless of whether `control` has
    // disconnected yet, rather than a separate, special-cased blocking-`recv`
    // loop over just `response_credit` for afterward.
    let mut control_open = true;
    loop {
        let mut sel = Select::new();
        let credit_idx = sel.recv(&response_credit);
        let control_idx = if control_open { Some(sel.recv(&control)) } else { None };
        let i = sel.ready();
        if i == credit_idx {
            match response_credit.try_recv() {
                Ok(sc) => {
                    if !send_frame(&extra, model::pup_frame::Body::StreamControl(sc)) {
                        return;
                    }
                }
                // Nothing left will ever need relaying -- `response_context`
                // owns this sender for exactly as long as any of the
                // response's nested streams are still open (see `run_remote`'s
                // own comment where it clones `response_context` for this
                // thread).
                Err(TryRecvError::Disconnected) => return,
                Err(TryRecvError::Empty) => {}
            }
        } else if Some(i) == control_idx {
            match control.try_recv() {
                Ok(StreamControlMessage::Terminate) => {
                    let _ = send_frame(
                        &extra,
                        model::pup_frame::Body::JobControl(model::JobControl {
                            action: Some(model::job_control::Action::Terminate(true)),
                        }),
                    );
                    // `request_finish_exchange`, never the blocking
                    // `finish_exchange`: this function returns right after
                    // `channel.close()` below regardless, with nothing left
                    // of its own to relay either way -- what the non-blocking
                    // variant buys here is narrower than in `do`'s own
                    // "sudo:relay" (see `users.rs`): just making sure
                    // `channel.close()` itself actually runs promptly,
                    // rather than only after an unbounded wait for a peer
                    // that may be unresponsive or simply never finishes
                    // reading -- see `ExchangeHandle::finish`'s own doc
                    // comment for the general hazard this avoids.
                    response_context.request_finish_exchange();
                    let _ = channel.close();
                    return;
                }
                Ok(msg @ (StreamControlMessage::Pause
                | StreamControlMessage::Resume
                | StreamControlMessage::ResumeForeground)) => {
                    let action = match msg {
                        StreamControlMessage::Pause => model::job_control::Action::Pause(true),
                        StreamControlMessage::Resume => model::job_control::Action::Resume(true),
                        StreamControlMessage::ResumeForeground => {
                            model::job_control::Action::ResumeForeground(true)
                        }
                        StreamControlMessage::Terminate => unreachable!("handled above"),
                    };
                    if !send_frame(&extra, model::pup_frame::Body::JobControl(model::JobControl { action: Some(action) })) {
                        return;
                    }
                }
                // Every controller handle dropped: nothing can ask for anything any
                // more, but `response_credit` may still have something to relay (a
                // nested stream the caller is still reading) -- fall through to just
                // that, above.
                Err(TryRecvError::Disconnected) => control_open = false,
                Err(TryRecvError::Empty) => {}
            }
        }
    }
}

/// Blocks (via a timeout-retrying loop around `channel.wait_close()` -- see
/// `ChannelIo::read`'s identical reasoning) until the remote `crush --pup` has
/// actually exited, then reports whether it exited cleanly: `Some(true)` for exit code
/// 0 and no signal, `Some(false)` for anything else, `None` if the exit status itself
/// couldn't be determined (a non-timeout error from `wait_close`/`exit_status`/
/// `exit_signal`) -- treated by `remote_exit_check`'s caller the same as "not yet
/// known": no backstop override either way. Run on its own long-lived thread (see
/// `run_remote`'s own `stream_job`), since a response holding an unread nested stream
/// may legitimately keep the remote process running for an arbitrarily long time --
/// this must never be awaited synchronously.
fn wait_remote_exit(mut channel: Channel) -> Option<bool> {
    loop {
        match channel.wait_close() {
            Ok(()) => break,
            Err(e) => {
                let io_err: std::io::Error = e.into();
                if io_err.kind() == ErrorKind::TimedOut {
                    continue;
                }
                return None;
            }
        }
    }
    let status_ok = channel.exit_status().ok() == Some(0);
    let signal_ok = channel.exit_signal().ok().is_some_and(|s| s.exit_signal.is_none());
    Some(status_ok && signal_ok)
}

/// The exit-status backstop's own check, run non-blocking (`try_recv`, never `recv`)
/// against `receiver` -- fed, once, by `wait_remote_exit`'s own thread. Not yet known
/// (the remote process may legitimately still be running) or never will be (that thread
/// hasn't sent yet, or won't -- `wait_remote_exit` returned `None`) both mean no status
/// to judge, so no override -- mirroring `do`'s own `exit_check` (see the design doc's
/// "do's reported $status is decoupled..." section) for `$remote.exec`.
fn remote_exit_check(receiver: &Receiver<bool>, name: &str) -> CrushResult<()> {
    match receiver.try_recv() {
        Ok(true) => Ok(()),
        Ok(false) => unexpected_exit_status(name),
        Err(_) => Ok(()),
    }
}

/// Report a single host's `run_remote` failure into the warning log rather than
/// aborting `pexec`. `err`'s own message usually says nothing about which host it came
/// from (e.g. a raw `TcpStream::connect` I/O error), so the host is folded into the
/// message text explicitly, the same way `$fs.files`' own per-entry warnings do.
fn warn_connect_failure(global_state: &GlobalState, host: &str, err: CrushError) {
    global_state.warn(
        &error::<()>(format!(
            "Failed to run command on host {}. Reason: {}",
            host,
            err.message()
        ))
        .with_command("remote:pexec")
        .err()
        .unwrap(),
    );
}

fn ssh_host_complete(
    cmd: &PartialCommandResult,
    _cursor: usize,
    _scope: &Scope,
    res: &mut Vec<Completion>,
) -> CrushResult<()> {
    let session = Session::new().to_crush("SSH2Error")?;
    let mut known_hosts = session.known_hosts().to_crush("SSH2Error")?;
    let host_file = home()?.join(".ssh/known_hosts");

    known_hosts.read_file(&host_file, KnownHostFileKind::OpenSSH).to_crush("SSH2Error")?;
    for host in known_hosts.iter().to_crush("SSH2Error")? {
        match &cmd.last_argument {
            LastArgument::Unknown => {
                let completion = escape(host.name().unwrap_or(""));
                res.push(Completion::new(completion, host.name().unwrap_or(""), 0))
            }

            LastArgument::QuotedString(stripped_prefix) => {
                let completion = host.name().unwrap_or("");
                if completion.starts_with(stripped_prefix) && completion.len() > 0 {
                    res.push(Completion::new(
                        format!(
                            "{}\" ",
                            escape_without_quotes(&completion[stripped_prefix.len()..])
                        ),
                        host.name().unwrap_or(""),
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
    remote.exec,
    can_block = true,
    short = "Execute a command on a remote host.",
    long = "Serializes `command` (a closure), sends it over SSH to `host`, runs it there in a",
    long = "fresh crush process, and returns its result. The remote host's key is checked",
    long = "against `host_file` unless `ignore_host_file` is set. Security note: setting",
    long = "`ignore_host_file` disables that check entirely (no protection against a",
    long = "different host answering at that address); `allow_not_found` instead trusts an",
    long = "unrecognized host's key on first use and saves it, rather than erroring -- both",
    long = "weaken protection against a machine-in-the-middle impersonating the remote host.",
    example = "$remote.exec {$host.name} \"my-server.example.com\" username=\"alice\"",
)]
struct Exec {
    #[description("the command to execute.")]
    command: Command,
    #[custom_completion(ssh_host_complete)]
    #[description("host to execute the command on.")]
    host: Text,
    #[description("username on remote machines.")]
    username: Option<Text>,
    #[description(
        "password on remote machines. If no password is provided, agent authentication will be used."
    )]
    password: Option<Text>,
    #[description("(~/.ssh/known_hosts) known hosts file.")]
    host_file: Option<Files>,
    #[description("skip checking the know hosts file.")]
    #[default(false)]
    ignore_host_file: bool,
    #[description(
        "allow missing hosts in the known hosts file. Missing hosts will be automatically added to the file."
    )]
    #[default(false)]
    allow_not_found: bool,
}

fn exec(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Exec = Exec::parse(context.remove_arguments(), &context.global_state.printer())?;

    let host_file =
        crate::lang::signature::files::path(cfg.host_file, home()?.join(".ssh/known_hosts"))?;

    let mut in_buf = Vec::new();
    write_pup_command(Value::Command(cfg.command), false, &mut in_buf)?;
    let response_context = ResponseContext::new(
        context.global_state.clone(),
        Some("exec".to_string()),
        Some(context.source.clone()),
    );
    context.output.send(run_remote(
        &in_buf,
        &context.scope,
        &response_context,
        "exec",
        cfg.host.as_string()?,
        &optional_string(&cfg.username)?,
        &optional_string(&cfg.password)?,
        &host_file,
        cfg.ignore_host_file,
        cfg.allow_not_found,
        context.command_handle(),
        &context.global_state,
        &context.source,
    )?)
}

#[signature(
    remote.pexec,
    can_block = true,
    short = "Execute a command on a set of hosts.",
    long = "Like `exec`, but runs `command` on every host listed in `host` (up to `parallel`",
    long = "of them at a time). pexec always attempts every host in the list, regardless of",
    long = "whether earlier hosts failed to connect or authenticate -- it never fails outright",
    long = "just because some, or even all, of the hosts couldn't be reached.",
    long = "A host that succeeds contributes one row (`host`/`result` columns) to the output;",
    long = "a host that fails contributes no row at all. Instead, the failure is logged as a",
    long = "warning (see `$crush.warn.list`) naming the host and the underlying error. pexec's",
    long = "own exit status stays 0 either way, so the only way to tell whether every host",
    long = "succeeded is to compare the length of the output to the length of the `host` list",
    long = "you passed in -- fewer output rows than hosts means some connections failed.",
    long = "The same host-key verification applies independently to each host -- see `exec`",
    long = "for what `ignore_host_file`/`allow_not_found` mean for security.",
    example = "$remote.pexec {$host.name} \"web1.example.com\" \"web2.example.com\" username=\"alice\"",
    output = Known(ValueType::table_input_stream(&PEXEC_OUTPUT_TYPE)),
)]
struct Pexec {
    #[description("the command to execute.")]
    command: Command,
    #[unnamed()]
    #[custom_completion(ssh_host_complete)]
    #[description("hosts to execute the command on.")]
    host: Vec<Text>,
    #[description("maximum number of hosts to run on in parallel.")]
    #[default(32)]
    parallel: i128,
    #[description("username on remote machines.")]
    username: Option<Text>,
    #[description(
        "password on remote machines. If no password is provided, agent authentication will be used."
    )]
    password: Option<Text>,
    #[description("(~/.ssh/known_hosts) known hosts file.")]
    host_file: Option<Files>,
    #[description("skip checking the know hosts file.")]
    #[default(false)]
    ignore_host_file: bool,
    #[description(
        "allow missing hosts in the known hosts file. Missing hosts will be automatically added to the file."
    )]
    #[default(false)]
    allow_not_found: bool,
}

static PEXEC_OUTPUT_TYPE: [ColumnType; 2] = [
    ColumnType::new("host", ValueType::String, "the host the command was run on."),
    ColumnType::new("result", ValueType::Any, "the command's own output value from that host."),
];

fn pexec(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Pexec = Pexec::parse(context.remove_arguments(), &context.global_state.printer())?;
    let host_file =
        crate::lang::signature::files::path(cfg.host_file, home()?.join(".ssh/known_hosts"))?;

    let (host_send, host_recv) = unbounded::<String>();
    let (result_send, result_recv) = unbounded::<(String, Value)>();

    let mut in_buf = Vec::new();

    write_pup_command(Value::Command(cfg.command), false, &mut in_buf)?;

    let username = optional_string(&cfg.username)?;
    let password = optional_string(&cfg.password)?;
    for host in strings(&cfg.host)? {
        host_send.send(host)?;
    }

    drop(host_send);

    let thread_count = min(cfg.parallel as usize, cfg.host.len());
    for _ in 0..thread_count {
        let my_recv = host_recv.clone();
        let my_send = result_send.clone();
        let my_buf = in_buf.clone();
        let my_env = context.scope.clone();
        let my_username = username.clone();
        let my_password = password.clone();
        let my_host_file = host_file.clone();
        let my_ignore_host_file = cfg.ignore_host_file;
        let my_allow_not_found = cfg.allow_not_found;
        let my_global_state = context.global_state.clone();
        let my_source = context.source.clone();
        let my_command_handle = context.next_command_handle();
        let thread_command_handle = my_command_handle.clone();

        context.global_state.threads().spawn(
            "remote:pexec",
            &my_command_handle,
            move || {
                let my_command_handle = thread_command_handle;
                while let Ok(host) = my_recv.recv() {
                    // A failure here must not propagate via `?`: that would unwind this
                    // whole worker thread out of its loop, permanently pulling it out of
                    // the shared pool -- any host still queued that no other worker
                    // happens to claim first would then never be attempted at all, not
                    // just never reported. Report it as a warning and keep going instead.
                    // A fresh context per host: the structured-error flag belongs to
                    // one response, never shared across hosts.
                    let response_context = ResponseContext::new(
                        my_global_state.clone(),
                        Some("pexec".to_string()),
                        Some(my_source.clone()),
                    );
                    match run_remote(
                        &my_buf,
                        &my_env,
                        &response_context,
                        "pexec",
                        host.clone(),
                        &my_username,
                        &my_password,
                        &my_host_file,
                        my_ignore_host_file,
                        my_allow_not_found,
                        &my_command_handle,
                        &my_global_state,
                        &my_source,
                    ) {
                        Ok(res) => my_send.send((host, res))?,
                        Err(err) => warn_connect_failure(&my_global_state, &host, err),
                    }
                }
                Ok(())
            },
        )?;
    }

    drop(result_send);
    let output = context.initialize_output(&PEXEC_OUTPUT_TYPE)?;

    while let Ok((host, val)) = result_recv.recv() {
        output.send(Row::new(vec![Value::from(host), val]))?;
    }

    Ok(())
}

#[signature(
    remote.identity,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::table_input_stream(&IDENTITY_OUTPUT_TYPE)),
    short = "List all known ssh-agent identities."
)]
struct Identity {}

fn identity(context: CommandContext) -> CrushResult<()> {
    let output = context.initialize_output(&IDENTITY_OUTPUT_TYPE)?;
    let sess = Session::new().to_crush("SSH2Error")?;
    let mut agent = sess.agent().to_crush("SSH2Error")?;

    agent.connect().to_crush("SSH2Error")?;
    agent.list_identities().to_crush("SSH2Error")?;

    for identity in agent.identities().to_crush("SSH2Error")? {
        output.send(Row::new(vec![
            Value::from(identity.comment().to_string()),
            Value::from(identity.blob()),
        ]))?;
    }
    Ok(())
}

mod host {
    use super::*;

    #[signature(
        remote.host.list,
        can_block = true,
        needs_scope = false,
        output = Known(ValueType::table_input_stream(&HOST_OUTPUT_TYPE)),
        short = "List all known hosts.",
        long = "If a given host key has no hostname, the `host` column will be `$empty`."
    )]
    pub struct List {
        #[description("(~/.ssh/known_hosts) known hosts file.")]
        host_file: Option<Files>,
    }

    fn list(mut context: CommandContext) -> CrushResult<()> {
        let cfg: List = List::parse(context.remove_arguments(), &context.global_state.printer())?;
        let output = context.initialize_output(&HOST_OUTPUT_TYPE)?;
        let session = Session::new().to_crush("SSH2Error")?;

        let mut known_hosts = session.known_hosts().to_crush("SSH2Error")?;

        // Initialize the known hosts with a global known hosts file
        let host_file =
            crate::lang::signature::files::path(cfg.host_file, home()?.join(".ssh/known_hosts"))?;
        known_hosts.read_file(&host_file, KnownHostFileKind::OpenSSH).to_crush("SSH2Error")?;
        for host in known_hosts.iter().to_crush("SSH2Error")? {
            output.send(Row::new(vec![
                host.name().map(Value::from).unwrap_or(Value::Empty),
                Value::from(host.key()),
            ]))?;
        }
        Ok(())
    }

    #[signature(
        remote.host.remove,
        can_block = true,
        needs_scope = false,
        short = "Remove hosts from known_hosts file.",
        output = Known(ValueType::Integer),
        long = "Remove all hosts that match both the host and the key filters.\n    Returns the number of host entries deleted."
    )]
    pub struct Remove {
        #[description("(~/.ssh/known_hosts) known hosts file.")]
        host_file: Option<Files>,
        #[description("host filter.")]
        host: Patterns,
        #[description("key filter.")]
        key: Patterns,
    }

    fn remove(mut context: CommandContext) -> CrushResult<()> {
        let cfg: Remove =
            Remove::parse(context.remove_arguments(), &context.global_state.printer())?;
        let host_file =
            crate::lang::signature::files::path(cfg.host_file, home()?.join(".ssh/known_hosts"))?;

        let session = Session::new().to_crush("SSH2Error")?;
        let mut known_hosts = session.known_hosts().to_crush("SSH2Error")?;

        known_hosts.read_file(&host_file, KnownHostFileKind::OpenSSH).to_crush("SSH2Error")?;
        let all_hosts = known_hosts.hosts().to_crush("SSH2Error")?;
        let victims = all_hosts
            .iter()
            .filter(|host| cfg.host.test(host.name().unwrap_or("")))
            .filter(|host| cfg.key.test(host.key()))
            .collect::<Vec<_>>();
        let victim_count = victims.len();
        for v in victims {
            known_hosts.remove(v).to_crush("SSH2Error")?;
        }
        known_hosts.write_file(&host_file, KnownHostFileKind::OpenSSH).to_crush("SSH2Error")?;
        context.output.send(Value::Integer(victim_count as i128))
    }
}

static REMOTE_HOST_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "list" => Entry::Value(|| Ok(Value::Command(host::List::create_command()))),
    "remove" => Entry::Value(|| Ok(Value::Command(host::Remove::create_command()))),
};

static REMOTE_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "exec" => Entry::Value(|| Ok(Value::Command(Exec::create_command()))),
    "pexec" => Entry::Value(|| Ok(Value::Command(Pexec::create_command()))),
    "identity" => Entry::Value(|| Ok(Value::Command(Identity::create_command()))),
    "host" => Entry::Namespace {
        description: "Known remote hosts.",
        long_help: "",
        table: &REMOTE_HOST_COMMANDS,
    },
};

pub fn declare(scope: &Scope) -> CrushResult<()> {
    scope.create_lazy_namespace(
        "remote",
        "Remote code execution.",
        Some(
            "Commands for running code on other machines over SSH: `$remote.exec` runs a \
             closure on one host, `$remote.pexec` runs it across several in parallel, and \
             `$remote.identity` lists the identities your ssh-agent has loaded. `$remote.host` \
             tracks known-hosts entries, the same trust store `ssh` itself uses."
                .into(),
        ),
        &REMOTE_COMMANDS,
    )?;
    Ok(())
}
