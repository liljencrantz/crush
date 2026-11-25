use crate::lang::command::Command;
use crate::lang::command::OutputType::Known;
use crate::lang::completion::Completion;
use crate::lang::completion::parse::{LastArgument, PartialCommandResult};
use crate::lang::data::table::{ColumnType, Row};
use crate::builtins::external_error::ToCrushError;
use crate::lang::errors::{CrushError, CrushResult, CrushResultExtra, error, terminate};
use crate::lang::job_control::{ChannelBasedController, StreamControlMessage};
use crate::lang::state::global_state::GlobalState;
use crate::lang::serialization::{
    ResponseContext, apply_exit_status_backstop, read_pup_response, unexpected_exit_status,
    write_pup_command,
};
use crate::lang::signature::files::Files;
use crate::lang::signature::patterns::Patterns;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::handles::CommandHandle;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use crate::util::escape::{escape, escape_without_quotes};
use crate::util::file::home;
use crate::util::user_map::get_current_username;
use crossbeam::channel::{bounded, unbounded};
use signature::signature;
use ssh2::KnownHostFileKind;
use ssh2::{CheckResult, KnownHostKeyFormat, Session};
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
        username = default_username
            .clone()
            .unwrap_or(get_current_username()?.to_string());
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
    channel.write(cmd)?;
    channel.send_eof().to_crush("SSH2Error")?;

    // A plain channel.read_to_end() here would be uninterruptible, exactly like a plain
    // std::thread::sleep() would be in `sleep` (see the comment there) -- so register a
    // controller and poll it the same way, reading in short-timeout chunks in between
    // instead of one single blocking read call. Session::set_timeout bounds libssh2's
    // own blocking wait for data (returning io::ErrorKind::TimedOut, not real failure,
    // once it elapses with nothing read) -- simpler than flipping the session
    // non-blocking and handling WouldBlock ourselves, since libssh2 still does the
    // actual waiting.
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
    // as the main loop's own terminate handling below -- the remote `crush --pup` has
    // already been exec'd by this point (see `channel.exec` above), so simply returning
    // would abandon it running, orphaned, exactly like the bug this whole function's
    // close-on-terminate handling exists to fix.
    if command_handle.job_handle.termination_requested() {
        let _ = channel.close();
        return terminate();
    }
    sess.set_timeout(POLL_INTERVAL_MS);
    let mut out_buf = Vec::new();
    let mut chunk = [0u8; 16384];
    loop {
        match channel.read(&mut chunk) {
            Ok(0) => {
                if channel.eof() {
                    break;
                }
            }
            Ok(n) => out_buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::TimedOut => {}
            Err(e) => return Err(e.into()),
        }
        match control_receiver.try_recv() {
            // channel.close() sends SSH_MSG_CHANNEL_CLOSE, which is what tells the
            // remote end (see ssh-service's own channel_close handler, the test
            // fixture standing in for a real sshd here) to actually kill the `crush
            // --pup` child it's running on our behalf. Without this, dropping the
            // local Channel/Session on the way out just closes our end of the TCP
            // connection -- the remote process, having produced no output since (e.g.
            // mid-`sleep`), never notices and keeps running orphaned until it finishes
            // on its own.
            Ok(StreamControlMessage::Terminate) => {
                let _ = channel.close();
                return terminate();
            }
            Ok(StreamControlMessage::Pause) => loop {
                match control_receiver.recv() {
                    Ok(StreamControlMessage::Terminate) => {
                        let _ = channel.close();
                        return terminate();
                    }
                    Ok(StreamControlMessage::Resume)
                    | Ok(StreamControlMessage::ResumeForeground) => break,
                    Ok(StreamControlMessage::Pause) => {}
                    Err(_) => {
                        let _ = channel.close();
                        return terminate();
                    }
                }
            },
            Ok(StreamControlMessage::Resume) | Ok(StreamControlMessage::ResumeForeground) | Err(_) => {}
        }
    }
    sess.set_timeout(0);

    // The remote `crush --pup` has closed its end by now (that's what ended the loop
    // above), so waiting for the channel to close can't block on anything this side
    // still owes it -- and only once it has is the remote exit status known.
    channel.wait_close().to_crush("SSH2Error")?;
    let exit_ok = channel.exit_status().to_crush("SSH2Error")? == 0
        && channel.exit_signal().to_crush("SSH2Error")?.exit_signal.is_none();
    let exit_check = move || if exit_ok { Ok(()) } else { unexpected_exit_status(name) };
    let stream_name = name.to_string();
    let stream_exit_check = Box::new(move || {
        if exit_ok { Ok(()) } else { unexpected_exit_status(&stream_name) }
    });

    // The remote process's top-level outcome frame first (a structured error, or any
    // warnings it reported, surface here), then -- only on `ok` -- its value; see
    // `read_pup_response`. `out_buf` is already fully buffered by the polling loop
    // above, so this doesn't make the read itself incremental, just correct against
    // the framing. `Cursor` over an owned `Vec<u8>` satisfies its `Read + Send +
    // 'static` bound. Then the exit-status backstop, with the same policy as a native
    // command or `do` (see `apply_exit_status_backstop`): a structured error always
    // wins; otherwise a nonzero remote exit overrides even a successfully read value.
    // A streamed value runs the same check itself, once drained to its end -- the
    // structured-error flag for its mid-stream frames isn't final until then.
    match read_pup_response(
        std::io::Cursor::new(out_buf),
        env,
        response_context,
        Some(stream_exit_check),
    ) {
        Ok(value @ (Value::TableInputStream(_) | Value::BinaryInputStream(_))) => Ok(value),
        result => apply_exit_status_backstop(result, response_context, exit_check),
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
    host: String,
    #[description("username on remote machines.")]
    username: Option<String>,
    #[description(
        "password on remote machines. If no password is provided, agent authentication will be used."
    )]
    password: Option<String>,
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
        cfg.host,
        &cfg.username,
        &cfg.password,
        &host_file,
        cfg.ignore_host_file,
        cfg.allow_not_found,
        context.command_handle(),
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
    #[description("the command to execute.")]
    command: Command,
    #[unnamed()]
    #[custom_completion(ssh_host_complete)]
    #[description("hosts to execute the command on.")]
    host: Vec<String>,
    #[description("maximum number of hosts to run on in parallel.")]
    #[default(32)]
    parallel: i128,
    #[description("username on remote machines.")]
    username: Option<String>,
    #[description(
        "password on remote machines. If no password is provided, agent authentication will be used."
    )]
    password: Option<String>,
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

    for host in &cfg.host {
        host_send.send(host.clone())?;
    }

    drop(host_send);

    let thread_count = min(cfg.parallel as usize, cfg.host.len());
    for _ in 0..thread_count {
        let my_recv = host_recv.clone();
        let my_send = result_send.clone();
        let my_buf = in_buf.clone();
        let my_env = context.scope.clone();
        let my_username = cfg.username.clone();
        let my_password = cfg.password.clone();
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
