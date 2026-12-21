//! The real, standalone native-command binary for `$io.ping`: ICMP echo
//! requests. `$io.ping` has existed only as a `--native-test-fixture`
//! stand-in used to exercise the generic native-command discovery/dispatch
//! machinery (see `tests/native_command_is_discovered.crush` and friends)
//! and as the hypothetical "full worked example" in
//! `docs/superpowers/specs/2026-11-22-native-commands-design.md`'s own
//! `.signature` grammar section -- this is the first real implementation.
//!
//! `PingArgs` (argument struct, `parse()`, and the `.signature` JSON this
//! binary's own `build.rs` writes to disk) all come from one
//! `#[restricted_signature(...)]`-annotated definition in `src/args.rs` --
//! see that file's own doc comment, and `signature::restricted_signature`'s,
//! for the macro itself.
//!
//! Needs a raw socket (`SOCK_RAW`/`IPPROTO_ICMP`), which needs root on both
//! platforms this binary targets -- the design doc's own motivating example
//! for why setuid helpers exist at all (see its "Intent and why" section).
//! Unlike `native-procs`/`native-threads`, the privileged window here is a
//! *single* elevation at startup, not a repeated one: creating a raw socket
//! is the only operation that needs root; sending/receiving on an
//! already-open raw socket, and configuring it (TTL, source address,
//! don't-fragment), needs no privilege at all. So `main` creates the socket
//! first, then calls `drop_to_real_identity_permanently` once -- which sets
//! the real, effective *and saved* uid/gid to the caller's own and verifies
//! that `seteuid(0)` can no longer succeed -- so the rest of this process,
//! including DNS resolution of the caller's own `host` argument and parsing
//! of every ICMP packet that arrives on the raw socket, runs fully and
//! irreversibly unprivileged on that one already-open fd. (This binary never
//! uses `TemporaryRoot`, so it skips `drop_to_real_identity_temporarily`
//! entirely.) This is a
//! *smaller* privileged window than either existing native command needs.
//!
//! No macOS/Linux module split: raw ICMP echo is the same syscall-level
//! protocol on both platforms (unlike `/proc` vs `libproc` enumeration), so
//! `build_result` below is shared, platform-agnostic code -- the one
//! exception is `set_ttl`, which drops to a bare `nix::libc::setsockopt` call
//! since `nix`'s own typed `Ipv4Ttl` sockopt wrapper doesn't exist for
//! macOS at all (see `Cargo.toml`'s own comment on this).
//!
//! `count` defaults to unbounded (`0` -- see `ping_column_types`'s sibling,
//! the `.signature` file's own parameter descriptions, for why `0` and not
//! a `one_of(integer, empty)` default of "empty": the native-command
//! `.signature` JSON grammar's own `default` literal has no way to express
//! "empty" as a literal, only a plain JSON string/number/bool, so every
//! optional-with-a-meaningful-absence parameter here uses an explicit,
//! documented sentinel instead -- `0`/`0s`/`""` -- the same convention many
//! real-world tools already use for "no limit"/"not set"), matching bare
//! `ping`'s own default of "run until interrupted": `$io.ping host | head
//! 20` or an interactive Ctrl-C both work exactly as they would against any
//! other crush pipeline, reusing `cmd.rs`'s existing job-control wiring
//! (terminating this process's own child kills the row-producing loop with
//! it) rather than this binary needing any signal-handling code of its own.
//!
//! Deliberately does *not* implement flood (`-f`) or preload (`-l`) ping's
//! own flags support: real `ping` already gates both behind "only the
//! super-user may use this... can be very hard on a network, use with
//! caution". Making flood-ping trivially available to *any* local user (not
//! just root) via a setuid helper would be a misuse-enabling feature, not a
//! nice-to-have, so there's no code path for it here at all. `validate_args`
//! below backs this up with an actual floor on `interval` (0.1s/100ms,
//! rejected rather than silently clamped) -- without it, `interval=0s`
//! would let any local user drive the root-created raw socket as fast as
//! the kernel allows, i.e. exactly the flood-ping behavior this paragraph
//! says is unsupported. `timeout=0s` has no such floor: it just means every
//! request is reported as timed out immediately, which is wasteful but
//! bounded by `interval` the same as any other run, not an unthrottled-send
//! vector on its own.
//!
//! IPv4/ICMP only -- IPv6/ICMPv6 is a distinct protocol and socket family,
//! deliberately left as a separate follow-up rather than branching this
//! first version.
//!
//! No per-packet pipelining: this sends one echo request, waits up to
//! `timeout` for its own matching reply (or a `Destination Unreachable`/
//! `Time Exceeded` naming it), then sleeps out the rest of `interval`
//! before the next one -- not real `ping`'s own behavior of keeping
//! several requests in flight when `interval` is shorter than the RTT. A
//! reasonable, honest simplification for a first version, worth calling
//! out rather than silently diverging from `ping`'s own timing.

use chrono::Duration;
use crush_restricted_lang::errors::{RestrictedError, RestrictedResult, data_error, error};
use crush_restricted_lang::hardening::{drop_to_real_identity_permanently, harden_process_environment, harden_resource_limits};
use crush_restricted_lang::value::{RestrictedColumnType, RestrictedTableInput, RestrictedValue, RestrictedValueType, restricted_table_stream};
use crush_restricted_lang::{RestrictedOutcome, negotiate_restricted_protocol_version, read_restricted_request_minimal, serialize_writer_minimal, write_restricted_response_minimal};
use nix::sys::socket::{AddressFamily, MsgFlags, SockFlag, SockProtocol, SockType, SockaddrIn, sockopt};
use nix::sys::time::TimeVal;
use std::net::{Ipv4Addr, ToSocketAddrs};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::time::{Duration as StdDuration, Instant};

/// Mirrors `ping.signature`'s own `output` block exactly -- one row per
/// echo request, not real `ping`'s own flat per-line text: `bytes`/`from`/
/// `ttl`/`time` are all `one_of(_, empty)` since a `timeout`/`unreachable`/
/// `ttl_exceeded`/`error` row has none of them. No built-in min/avg/max/
/// stddev summary -- that's `| aggregate avg=avg($time) ...`'s job, not
/// this command's own, matching every other stream-producing command in
/// this project (`$host.procs`, `where`, `group`, ...): compose with the
/// existing stream operators rather than baking in a second way to do the
/// same thing.
fn ping_column_types() -> Vec<RestrictedColumnType> {
    vec![
        RestrictedColumnType::new("seq", RestrictedValueType::Integer),
        RestrictedColumnType::new(
            "bytes",
            RestrictedValueType::OneOf(vec![RestrictedValueType::Integer, RestrictedValueType::Empty]),
        ),
        RestrictedColumnType::new(
            "from",
            RestrictedValueType::OneOf(vec![RestrictedValueType::String, RestrictedValueType::Empty]),
        ),
        RestrictedColumnType::new(
            "ttl",
            RestrictedValueType::OneOf(vec![RestrictedValueType::Integer, RestrictedValueType::Empty]),
        ),
        RestrictedColumnType::new(
            "time",
            RestrictedValueType::OneOf(vec![RestrictedValueType::Duration, RestrictedValueType::Empty]),
        ),
        RestrictedColumnType::new("status", RestrictedValueType::String),
    ]
}

// `PingArgs` itself -- struct, `parse()`, and the `.signature` JSON this
// binary's own `build.rs` writes out -- all come from this one
// `#[restricted_signature(...)]`-annotated definition, `include!`d so the
// exact same source also compiles (and is read back out, as JSON) inside
// `build.rs`'s own, separate compilation. See `args.rs`'s own doc comment.
include!("args.rs");

/// `#[restricted_signature(...)]`'s own generated `PingArgs::parse` has no way
/// to express this struct's one semantic (not just type-level) constraint
/// -- `size` has to be a real ICMP payload length, not just "some
/// `usize`" -- so it stays here, as an ordinary post-parse check, the same
/// separation `native-procs`/`native-threads` already draw between
/// mechanical argument extraction and this binary's own domain rules.
fn validate_args(args: &PingArgs) -> RestrictedResult<()> {
    if !(0..=65507).contains(&args.size) {
        return data_error("ping: `size` must be between 0 and 65507 bytes");
    }
    // `interval` is the one knob standing between this setuid helper and an
    // unprivileged user getting real `ping -f` (flood ping) behavior for
    // free: with no floor, `interval=0s` (or anything sub-100ms) lets a
    // caller fire ICMP echo requests from the root-created raw socket as
    // fast as the kernel will let it, which is exactly the misuse this
    // binary's own `long_help` above says flood ping is deliberately *not*
    // available here. 100ms matches `interval`'s own `#[description(...)]`
    // floor in `args.rs` -- keep both in sync if this ever changes.
    if args.interval < Duration::milliseconds(100) {
        return data_error("ping: `interval` must be at least 0.1s (100ms) -- flood pinging is not supported by this command");
    }
    Ok(())
}

/// `format!("{host}:0").to_socket_addrs()` is the standard, dependency-free
/// way to resolve a hostname via the system's own resolver (`getaddrinfo`
/// under the hood) without a DNS crate of this binary's own -- the `:0`
/// port is never used, `ToSocketAddrs` just requires one. Only ever called
/// after `drop_to_real_identity_permanently`: resolution needs no privilege, so it
/// never runs during the one privileged window this binary has.
fn resolve_ipv4(host: &str) -> RestrictedResult<Ipv4Addr> {
    // A hostname is text: one holding raw bytes (a binary or file name that isn't
    // valid UTF-8, see the `pua-escape` crate) can't be resolved as what it says.
    if crush_restricted_lang::pua_escape::has_raw_bytes(host) {
        return data_error("ping: `host` is not valid UTF-8");
    }
    let addrs = format!("{host}:0")
        .to_socket_addrs()
        .map_err(|e| format!("ping: could not resolve `{host}`: {e}"))?;
    for addr in addrs {
        if let std::net::SocketAddr::V4(v4) = addr {
            return Ok(*v4.ip());
        }
    }
    data_error(format!("ping: `{host}` has no IPv4 address"))
}

/// Standard ICMP/IP one's-complement checksum: sum every 16-bit big-endian
/// word (a trailing odd byte is padded with a zero low byte), fold any
/// carry back into the low 16 bits, then complement. The caller always
/// computes this with the checksum field itself still zeroed.
fn icmp_checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut chunks = data.chunks_exact(2);
    for chunk in &mut chunks {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    if let [last] = *chunks.remainder() {
        sum += (last as u32) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

const ICMP_ECHO_REPLY: u8 = 0;
const ICMP_DEST_UNREACHABLE: u8 = 3;
const ICMP_ECHO_REQUEST: u8 = 8;
const ICMP_TIME_EXCEEDED: u8 = 11;

/// Builds one ICMP echo request: 8-byte header (type/code/checksum/id/seq)
/// followed by `payload_len` bytes of filler, the same incrementing-byte
/// pattern real `ping` uses for its own pad bytes (data-dependent network
/// problems are occasionally pattern-sensitive, so a varying fill is more
/// useful than all-zero padding).
fn build_echo_request(id: u16, seq: u16, payload_len: usize) -> Vec<u8> {
    let mut packet = vec![0u8; 8 + payload_len];
    packet[0] = ICMP_ECHO_REQUEST;
    packet[1] = 0; // code
    packet[4..6].copy_from_slice(&id.to_be_bytes());
    packet[6..8].copy_from_slice(&seq.to_be_bytes());
    for (i, b) in packet[8..].iter_mut().enumerate() {
        *b = (i % 256) as u8;
    }
    let checksum = icmp_checksum(&packet);
    packet[2..4].copy_from_slice(&checksum.to_be_bytes());
    packet
}

/// What a received packet turned out to be, once its IP header has been
/// skipped and its ICMP header read.
enum IcmpReply {
    /// A real echo reply matching our own `id`+`seq` -- `ttl` is the
    /// reply's own IP-header TTL, `len` is the ICMP message's own total
    /// length (header + data, matching real `ping`'s "64 bytes" framing).
    EchoReply { seq: u16, ttl: u8, len: usize },
    /// `Destination Unreachable` or `Time Exceeded` -- these encapsulate
    /// the original IP+ICMP header we sent as their own payload, which is
    /// how this is attributed to the right outstanding request (see
    /// `parse_icmp_packet`'s own handling of this case); by the time this
    /// variant is constructed that attribution has already happened, so
    /// there's nothing left for the caller to re-check.
    Error { kind: &'static str },
    /// A real ICMP packet, just not one relevant to this exchange (someone
    /// else's echo reply/request, or too short/malformed to be either of
    /// the above) -- the caller keeps waiting out the rest of its own
    /// timeout rather than treating this as a failure.
    Irrelevant,
}

/// Skips the IP header (length from the IHL nibble, since the raw socket
/// hands back the *whole* IP packet on both platforms this binary targets,
/// not just the ICMP payload) and classifies the ICMP message that
/// follows. `expected_id` filters out another ping process's own echo
/// traffic on the same host; `expected_seq` is only used to accept the one
/// exchange this call is actually waiting on.
fn parse_icmp_packet(buf: &[u8], expected_id: u16, expected_seq: u16) -> IcmpReply {
    if buf.len() < 20 {
        return IcmpReply::Irrelevant;
    }
    let ihl = (buf[0] & 0x0F) as usize * 4;
    if buf.len() < ihl + 8 {
        return IcmpReply::Irrelevant;
    }
    let reply_ttl = buf[8];
    let icmp = &buf[ihl..];
    match icmp[0] {
        ICMP_ECHO_REPLY => {
            let id = u16::from_be_bytes([icmp[4], icmp[5]]);
            let seq = u16::from_be_bytes([icmp[6], icmp[7]]);
            if id == expected_id {
                IcmpReply::EchoReply { seq, ttl: reply_ttl, len: icmp.len() }
            } else {
                IcmpReply::Irrelevant
            }
        }
        kind @ (ICMP_DEST_UNREACHABLE | ICMP_TIME_EXCEEDED) => {
            // The original IP header we sent, then its own ICMP header,
            // follow this error's own 8-byte header -- reading the
            // original seq (not id: a damaged/truncated inner header is
            // common enough in the wild that treating a readable seq as
            // good enough, without also insisting the inner id matches, is
            // the more useful default) is how this is attributed to the
            // right outstanding request.
            let label = if kind == ICMP_DEST_UNREACHABLE { "unreachable" } else { "ttl_exceeded" };
            let inner_ip_start = 8;
            if icmp.len() < inner_ip_start + 20 + 8 {
                // Too short to carry a readable inner header at all --
                // since this exchange only ever has one request
                // outstanding at a time (see this file's own top doc
                // comment on why there's no pipelining), attributing an
                // otherwise-unattributable error to it is still the more
                // useful default over silently discarding it.
                return IcmpReply::Error { kind: label };
            }
            let inner_ihl = (icmp[inner_ip_start] & 0x0F) as usize * 4;
            let inner_icmp_start = inner_ip_start + inner_ihl;
            let seq = if icmp.len() >= inner_icmp_start + 8 {
                Some(u16::from_be_bytes([icmp[inner_icmp_start + 6], icmp[inner_icmp_start + 7]]))
            } else {
                None
            };
            if seq.is_none_or(|s| s == expected_seq) {
                IcmpReply::Error { kind: label }
            } else {
                IcmpReply::Irrelevant
            }
        }
        _ => IcmpReply::Irrelevant,
    }
}

fn create_raw_icmp_socket() -> RestrictedResult<OwnedFd> {
    nix::sys::socket::socket(AddressFamily::Inet, SockType::Raw, SockFlag::empty(), SockProtocol::Icmp)
        .map_err(|e| format!("ping: socket(AF_INET, SOCK_RAW, IPPROTO_ICMP): {e}").into())
}

/// Sets `IP_TTL` via a bare `nix::libc::setsockopt` call rather than `nix`'s own
/// typed `Ipv4Ttl` wrapper -- see `Cargo.toml`'s own comment: that wrapper
/// is `#[cfg(any(linux_android, target_os = "freebsd"))]` only, even though
/// the underlying `IPPROTO_IP`/`IP_TTL` option exists on macOS too. A
/// `ttl` of `0` (the sentinel for "not requested", see `PingArgs::ttl`'s
/// own doc comment) is never applied at all, leaving the OS's own default.
fn set_ttl(fd: RawFd, ttl: i32) -> RestrictedResult<()> {
    if ttl == 0 {
        return Ok(());
    }
    let ret = unsafe {
        nix::libc::setsockopt(
            fd,
            nix::libc::IPPROTO_IP,
            nix::libc::IP_TTL,
            &ttl as *const i32 as *const nix::libc::c_void,
            std::mem::size_of::<i32>() as nix::libc::socklen_t,
        )
    };
    if ret != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

/// Builds the real result: a `RestrictedTableInput` populated with one row per
/// echo request, sent and awaited one at a time (see this file's own top
/// doc comment on why this doesn't pipeline several in flight the way real
/// `ping` can). The raw socket itself was already created, with root, by
/// `main` before `drop_to_real_identity_permanently` -- everything here, including DNS
/// resolution of `args.host`, runs fully unprivileged.
fn build_result(
    sock: OwnedFd,
    args: PingArgs,
) -> RestrictedResult<(RestrictedTableInput, std::thread::JoinHandle<()>)> {
    let target = resolve_ipv4(&args.host)?;
    set_ttl(sock.as_raw_fd(), args.ttl)?;
    if !args.source.is_empty() {
        let source_addr = resolve_ipv4(&args.source)?;
        let octets = source_addr.octets();
        let bind_addr = SockaddrIn::new(octets[0], octets[1], octets[2], octets[3], 0);
        nix::sys::socket::bind(sock.as_raw_fd(), &bind_addr)
            .map_err(|e| format!("ping: could not bind to source `{}`: {e}", args.source))?;
    }
    if args.dont_fragment {
        set_dont_fragment(sock.as_raw_fd())?;
    }

    let (output, input) = restricted_table_stream(ping_column_types());

    let producer_handle = std::thread::Builder::new()
        .name("native-ping-producer".to_string())
        .spawn(move || {
            run_ping_loop(sock, target, args, output);
        })
        .expect("failed to spawn native-ping's own row-producing thread");

    Ok((input, producer_handle))
}

/// The actual send/wait/report loop, run entirely on the producer thread
/// (sending, sleeping, and waiting for replies all block, so this can't
/// run on the thread that still has to write the response header first --
/// the same reason `native-procs`/`native-threads` already split producer
/// from writer).
fn run_ping_loop(
    sock: OwnedFd,
    target: Ipv4Addr,
    args: PingArgs,
    output: crush_restricted_lang::value::RestrictedTableOutput,
) {
    let fd = sock.as_raw_fd();
    let id = (std::process::id() & 0xFFFF) as u16;
    let octets = target.octets();
    let dest = SockaddrIn::new(octets[0], octets[1], octets[2], octets[3], 0);
    let start = Instant::now();
    let interval = std_duration(args.interval);
    let timeout = std_duration(args.timeout);
    let deadline = if args.deadline.is_zero() { None } else { Some(std_duration(args.deadline)) };

    let mut seq: u64 = 0;
    loop {
        if args.count != 0 && seq >= args.count {
            break;
        }
        if let Some(d) = deadline {
            if start.elapsed() >= d {
                break;
            }
        }
        let sent_at = Instant::now();
        let request = build_echo_request(id, seq as u16, args.size);
        let row = match nix::sys::socket::sendto(fd, &request, &dest, MsgFlags::empty()) {
            Ok(_) => await_reply(fd, id, seq as u16, timeout, sent_at),
            Err(e) => vec![
                RestrictedValue::from(seq as i128),
                RestrictedValue::Empty,
                RestrictedValue::Empty,
                RestrictedValue::Empty,
                RestrictedValue::Empty,
                RestrictedValue::from(format!("error: send failed: {e}")),
            ],
        };
        if output.send(row).is_err() {
            break; // downstream consumer stopped reading early -- see native-procs::build_result's own identical comment
        }
        seq += 1;
        let elapsed = sent_at.elapsed();
        if elapsed < interval {
            std::thread::sleep(interval - elapsed);
        }
    }
}

/// Waits up to `timeout` (shrinking the actual `recvfrom` wait as time
/// passes, via `SO_RCVTIMEO`) for either our own matching echo reply or an
/// ICMP error attributable to this exchange; any *other* packet received
/// in the meantime (someone else's ping traffic on the same host) is
/// silently skipped, not treated as this exchange's own answer.
fn await_reply(fd: RawFd, id: u16, seq: u16, timeout: StdDuration, sent_at: Instant) -> Vec<RestrictedValue> {
    let mut buf = [0u8; 2048];
    loop {
        let remaining = timeout.saturating_sub(sent_at.elapsed());
        if remaining.is_zero() {
            return vec![
                RestrictedValue::from(seq as i128),
                RestrictedValue::Empty,
                RestrictedValue::Empty,
                RestrictedValue::Empty,
                RestrictedValue::Empty,
                RestrictedValue::from("timeout"),
            ];
        }
        let _ = nix::sys::socket::setsockopt(&unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }, sockopt::ReceiveTimeout, &timeval_from(remaining));
        match nix::sys::socket::recvfrom::<SockaddrIn>(fd, &mut buf) {
            Ok((n, from)) => match parse_icmp_packet(&buf[..n], id, seq) {
                IcmpReply::EchoReply { seq: reply_seq, ttl, len } if reply_seq == seq => {
                    let from = from.map(|a| a.ip().to_string()).unwrap_or_else(|| "?".to_string());
                    return vec![
                        RestrictedValue::from(seq as i128),
                        RestrictedValue::from(len as i128),
                        RestrictedValue::from(from.as_str()),
                        RestrictedValue::from(ttl as i128),
                        RestrictedValue::Duration(Duration::nanoseconds(sent_at.elapsed().as_nanos() as i64)),
                        RestrictedValue::from("ok"),
                    ];
                }
                IcmpReply::Error { kind } => {
                    return vec![
                        RestrictedValue::from(seq as i128),
                        RestrictedValue::Empty,
                        RestrictedValue::Empty,
                        RestrictedValue::Empty,
                        RestrictedValue::Empty,
                        RestrictedValue::from(kind),
                    ];
                }
                _ => continue, // not ours -- keep waiting out the remaining timeout
            },
            // `EAGAIN`/`EWOULDBLOCK` are the same errno value on both
            // platforms this binary targets -- a single arm, not two.
            Err(nix::errno::Errno::EAGAIN) => {
                return vec![
                    RestrictedValue::from(seq as i128),
                    RestrictedValue::Empty,
                    RestrictedValue::Empty,
                    RestrictedValue::Empty,
                    RestrictedValue::Empty,
                    RestrictedValue::from("timeout"),
                ];
            }
            Err(e) => {
                return vec![
                    RestrictedValue::from(seq as i128),
                    RestrictedValue::Empty,
                    RestrictedValue::Empty,
                    RestrictedValue::Empty,
                    RestrictedValue::Empty,
                    RestrictedValue::from(format!("error: recv failed: {e}")),
                ];
            }
        }
    }
}

fn std_duration(d: Duration) -> StdDuration {
    d.to_std().unwrap_or(StdDuration::ZERO)
}

fn timeval_from(d: StdDuration) -> TimeVal {
    // `suseconds_t` is `i32` on macOS but `i64` on Linux -- cast through
    // that platform type directly rather than picking one width by hand.
    TimeVal::new(d.as_secs() as nix::libc::time_t, d.subsec_micros() as nix::libc::suseconds_t)
}

/// `IP_DONTFRAG` (macOS) vs `IP_MTU_DISCOVER`/`IP_PMTUDISC_DO` (Linux) --
/// the one place this binary's otherwise platform-agnostic logic needs a
/// `target_os` split at all, since the two kernels expose "don't fragment
/// this socket's own packets" through genuinely different options.
#[cfg(target_os = "macos")]
fn set_dont_fragment(fd: RawFd) -> RestrictedResult<()> {
    let value: i32 = 1;
    let ret = unsafe {
        nix::libc::setsockopt(
            fd,
            nix::libc::IPPROTO_IP,
            nix::libc::IP_DONTFRAG,
            &value as *const i32 as *const nix::libc::c_void,
            std::mem::size_of::<i32>() as nix::libc::socklen_t,
        )
    };
    if ret != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn set_dont_fragment(fd: RawFd) -> RestrictedResult<()> {
    let value: i32 = nix::libc::IP_PMTUDISC_DO;
    let ret = unsafe {
        nix::libc::setsockopt(
            fd,
            nix::libc::IPPROTO_IP,
            nix::libc::IP_MTU_DISCOVER,
            &value as *const i32 as *const nix::libc::c_void,
            std::mem::size_of::<i32>() as nix::libc::socklen_t,
        )
    };
    if ret != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

/// `run()`'s own real body -- pulled out as a function generic over `reader`/
/// `destination` purely so it's unit-testable without touching this
/// process's own real stdin/stdout; see native-procs::run_with_request's
/// own identical doc comment. `sock` is still taken by value, same as
/// before: it's only ever actually used inside `build_result`, reached
/// only once request-reading, argument parsing, and validation have all
/// already succeeded.
fn run_with_request<R: std::io::Read>(mut reader: R, sock: OwnedFd, destination: &mut dyn std::io::Write) -> RestrictedResult<()> {
    // Runs this crate's own responder side of the live pup version handshake
    // before reading the real request -- see native-procs::run_with_request's
    // own identical comment for why this must come first.
    negotiate_restricted_protocol_version(&mut reader, destination)?;

    // See native-procs::run's own doc comment for why the request is
    // always read regardless -- identical here, except `$io.ping` *does*
    // use its own bound arguments (unlike `$host.procs`/`$host.threads`,
    // which take none).
    //
    // Request-reading, argument parsing, and validation are all folded into
    // this one `and_then` chain -- rather than each bailing out early via
    // its own separate `?` -- so a bad argument (by far the most common
    // real-world failure for this command, e.g. `$io.ping x size=100000`)
    // goes through the exact same structured-error-response path below as a
    // failure in `build_result` itself, instead of surfacing only as the
    // generic exit-status backstop with no wire response at all. See the
    // `Err(e)` arm's own doc comment for the matching variant-preservation
    // fix.
    let result = read_restricted_request_minimal(reader).and_then(|(arguments, _input)| {
        let args = PingArgs::parse(&arguments)?;
        validate_args(&args)?;
        build_result(sock, args)
    });

    match result {
        Ok((input, producer_handle)) => {
            write_restricted_response_minimal(&[], Ok(()), destination)?;
            let write_result = match serialize_writer_minimal(RestrictedOutcome::Table(input), std::io::stdout())?.join() {
                Ok(()) => Ok(()),
                // See native-procs::run's own doc comment: the downstream
                // consumer stopping early (e.g. `$io.ping host | head 5`)
                // is entirely ordinary, not a failure of `ping` itself.
                Err(err) if err.is_broken_pipe() => Ok(()),
                Err(err) => Err(err),
            };
            match (producer_handle.join(), write_result) {
                (Ok(()), write_result) => write_result,
                (Err(_), Err(e)) => Err(e),
                (Err(_), Ok(())) => error(
                    "native-ping's own row-producing thread panicked mid-exchange -- \
                     the echo sequence above may be incomplete",
                ),
            }
        }
        Err(e) => {
            // See native-procs::run's own identical doc comment: `message()` only
            // borrows `e`, so it's read here before `e` itself (preserving its
            // real variant) is moved into `write_restricted_response_minimal`.
            let message = e.message();
            write_restricted_response_minimal(&[], Err(e), destination)?;
            error(message)
        }
    }
}

fn run(sock: OwnedFd) -> RestrictedResult<()> {
    run_with_request(std::io::stdin(), sock, &mut std::io::stdout())
}

/// See `native-procs`'s own identical function for the full doc comment --
/// extracted the same way, for the same reason (unit-testable without
/// invoking `std::process::exit`).
fn report_hardening_failure(context: &str, error: RestrictedError, destination: &mut dyn std::io::Write) -> RestrictedResult<()> {
    let contextualized = match error {
        RestrictedError::InvalidData(message) => RestrictedError::InvalidData(format!("{context}: {message}")),
        RestrictedError::IoError { message, broken_pipe } => {
            RestrictedError::IoError { message: format!("{context}: {message}"), broken_pipe }
        }
        RestrictedError::External { code, message } => RestrictedError::External { code, message: format!("{context}: {message}") },
    };
    write_restricted_response_minimal(&[], Err(contextualized), destination)
}

fn main() {
    if let Err(e) = harden_resource_limits() {
        let message = e.message();
        let _ = report_hardening_failure("resource limits", e, &mut std::io::stdout());
        eprintln!("ping: FATAL: failed to harden resource limits: {}", message);
        std::process::exit(1);
    }

    // Create the raw socket *before* dropping privilege -- this is the one
    // and only operation in this whole process that needs root (see this
    // file's own top doc comment). Everything configured on it afterward
    // (TTL, source address, don't-fragment) needs no privilege at all,
    // which is why those happen later, in `build_result`, well after the
    // drop below.
    let sock = match create_raw_icmp_socket() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ping: FATAL: failed to create a raw ICMP socket: {}", e.message());
            std::process::exit(1);
        }
    };

    // Permanent, not temporary: this binary never re-elevates, so there is
    // no reason to keep the saved uid at 0 for even one more instruction.
    if let Err(e) = drop_to_real_identity_permanently() {
        let message = e.message();
        let _ = report_hardening_failure("privilege drop", e, &mut std::io::stdout());
        eprintln!("ping: FATAL: failed to drop privileges: {}", message);
        std::process::exit(1);
    }

    // The raw socket's own fd has to survive this call -- see
    // `harden_process_environment`'s own doc comment on `keep_fds` for why
    // this is the one native command that needs to pass anything here at
    // all (found directly: an earlier version of this call passed none,
    // and the socket came back `EBADF` the moment `run` tried to use it).
    if let Err(e) = harden_process_environment(&[sock.as_raw_fd()]) {
        let message = e.message();
        let _ = report_hardening_failure("process environment", e, &mut std::io::stdout());
        eprintln!("ping: FATAL: failed to harden the process environment: {}", message);
        std::process::exit(1);
    }

    if let Err(e) = run(sock) {
        eprintln!("ping: {}", e.message());
        std::process::exit(1);
    }
}

#[cfg(test)]
mod hardening_failure_tests {
    use super::*;
    use crush_restricted_lang::model;
    use prost::Message;

    #[test]
    fn hardening_failure_is_written_as_a_structured_error_response() {
        let mut buf = Vec::new();
        report_hardening_failure(
            "resource limits",
            RestrictedError::IoError { message: "denied".into(), broken_pipe: false },
            &mut buf,
        )
        .unwrap();

        let response = model::RestrictedCommandResponse::decode_length_delimited(buf.as_slice()).unwrap();
        match response.outcome {
            Some(model::restricted_command_response::Outcome::Error(e)) => {
                assert_eq!(e.code, "IOError");
                assert!(e.message.contains("denied"), "message was: {}", e.message);
            }
            other => panic!("expected an Error outcome, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod run_with_request_tests {
    use super::*;
    use crush_restricted_lang::model;
    use prost::Message;
    use std::io::Read as _;

    /// The bytes a real initiator (`negotiate_as_initiator`, crush-lang's
    /// own Task 3) sends as the very first thing on the wire -- a
    /// `ProtocolSupported` frame naming a range covering
    /// `RESTRICTED_PUP_VERSION`. `run_with_request` now always negotiates
    /// (`negotiate_restricted_protocol_version`) before reading anything
    /// else, so every hand-built `reader` below has to start with this.
    fn handshake_bytes() -> Vec<u8> {
        // The `ProtocolSupported` frame, then -- since it is accepted -- the
        // `FormatHeader{NONE}` the real initiator always writes right after.
        let mut bytes = model::ProtocolSupported {
            versions: vec![model::protocol_supported::VersionRange {
                start_inclusive: 0,
                end_exclusive: crush_restricted_lang::RESTRICTED_PUP_VERSION + 1,
            }],
        }
        .encode_length_delimited_to_vec();
        bytes.extend(
            model::FormatHeader { compression: model::format_header::Compression::None as i32 }
                .encode_length_delimited_to_vec(),
        );
        bytes
    }

    /// `handshake_bytes()` followed by `rest` -- the shape every hand-built
    /// request below now needs.
    fn with_handshake(rest: Vec<u8>) -> Vec<u8> {
        let mut bytes = handshake_bytes();
        bytes.extend(rest);
        bytes
    }

    /// Skips over one length-delimited frame (the `ProtocolNegotiationResult`
    /// handshake reply `negotiate_restricted_protocol_version` always writes
    /// first) and returns the remaining bytes -- a plain varint-length skip,
    /// not a real decode, since every caller here only cares about what
    /// comes after.
    fn skip_handshake_reply(buf: &[u8]) -> &[u8] {
        let mut i = 0usize;
        let mut len: u64 = 0;
        let mut shift = 0u32;
        loop {
            let byte = buf[i];
            i += 1;
            len |= ((byte & 0x7f) as u64) << shift;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        &buf[i + len as usize..]
    }

    /// A fd that is valid (so `OwnedFd` construction itself can't fail) but
    /// is deliberately *not* a socket -- every test below that reaches this
    /// far always fails before `build_result` would actually need a real
    /// raw ICMP socket, so a plain, harmless fd is enough; one test
    /// (`io_error_from_build_result_reports_as_io_error_on_the_wire` below)
    /// deliberately exploits exactly this non-socket-ness to produce a real
    /// `std::io::Error` without needing root at all.
    fn dummy_sock() -> OwnedFd {
        std::fs::File::open("/dev/null").expect("/dev/null should always be openable").into()
    }

    /// Builds a minimal, valid native-wire (restricted) request carrying
    /// `entries` as its flat named-arguments struct and no input value --
    /// the same shape `read_restricted_request_minimal` expects (see that
    /// function's own doc comment in `crush-restricted-lang/src/lib.rs`),
    /// hand-assembled here (rather than reusing a serializer, since this
    /// crate's own argument *encoder* is intentionally read-side only -- a
    /// native command never has to write a request, only read one) via the
    /// exact same `Element`/`Struct`/`Member` shape `deserialize_named_arguments`
    /// reads back out.
    fn encode_request(entries: Vec<(&str, model::element::Element)>) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend(model::RestrictedCommandRequest { has_input: false }.encode_length_delimited_to_vec());
        buf.extend(
            model::StreamHeader { kind: Some(model::stream_header::Kind::Value(true)) }
                .encode_length_delimited_to_vec(),
        );

        let mut elements = Vec::new();
        let mut member_indices = Vec::new();
        for (name, value) in entries {
            let name_idx = elements.len() as u64;
            elements.push(model::Element { element: Some(model::element::Element::String(name.to_string())) });
            let value_idx = elements.len() as u64;
            elements.push(model::Element { element: Some(value) });
            let member_idx = elements.len() as u64;
            elements.push(model::Element {
                element: Some(model::element::Element::Member(model::Member { name: name_idx, value: value_idx })),
            });
            member_indices.push(member_idx);
        }
        let struct_idx = elements.len() as u64;
        elements.push(model::Element {
            element: Some(model::element::Element::Struct(model::Struct { class: None, members: member_indices, kind: None })),
        });

        buf.extend(model::SerializedValue { root: struct_idx, elements }.encode_length_delimited_to_vec());
        buf
    }

    /// A complete, valid set of `PingArgs`' own wire arguments -- every
    /// field explicit, none omitted. Unlike crush itself (which applies a
    /// command's declared `#[default(...)]`s, from the `.signature` JSON,
    /// *before* ever sending the wire request -- see `restricted_signature`'s
    /// own doc comment), `PingArgs::parse` itself has no defaulting logic at
    /// all: a field missing from `_args` is `missing_or_wrong_type`, a real
    /// parse failure, regardless of whether that field happens to have a
    /// declared default. So a hand-built test request has to supply every
    /// field itself; `overrides` replaces (or adds) just the ones a given
    /// test actually cares about.
    fn default_ping_args(overrides: Vec<(&'static str, model::element::Element)>) -> Vec<(&'static str, model::element::Element)> {
        let mut args: Vec<(&'static str, model::element::Element)> = vec![
            ("host", model::element::Element::String("127.0.0.1".to_string())),
            ("count", model::element::Element::SmallInteger(1)),
            ("interval", model::element::Element::Duration(model::Duration { secs: 1, nanos: 0 })),
            ("timeout", model::element::Element::Duration(model::Duration { secs: 1, nanos: 0 })),
            ("deadline", model::element::Element::Duration(model::Duration { secs: 0, nanos: 0 })),
            ("ttl", model::element::Element::SmallInteger(0)),
            ("size", model::element::Element::SmallInteger(56)),
            ("dont_fragment", model::element::Element::Bool(false)),
            ("source", model::element::Element::String(String::new())),
        ];
        for (name, value) in overrides {
            match args.iter_mut().find(|(n, _)| *n == name) {
                Some(entry) => entry.1 = value,
                None => args.push((name, value)),
            }
        }
        args
    }

    fn decode_error(buf: &[u8]) -> model::Error {
        let response = model::RestrictedCommandResponse::decode_length_delimited(skip_handshake_reply(buf)).unwrap();
        match response.outcome {
            Some(model::restricted_command_response::Outcome::Error(e)) => e,
            other => panic!("expected an Error outcome, got {other:?}"),
        }
    }

    /// A `Read` that always fails with a real `std::io::Error` (not an
    /// ordinary end-of-stream) on every read -- see native-procs's own
    /// identical type for the full doc comment.
    struct FailingReader;

    impl std::io::Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "boom"))
        }
    }

    /// Finding 1 regression test: a pre-output failure reading the request
    /// itself that's genuinely an `IoError` must be reported on the wire
    /// with its real variant (`"IOError"`), not downgraded to
    /// `"InvalidData"` -- see native-procs's own identical test for the
    /// full doc comment.
    #[test]
    fn io_error_reading_the_request_reports_as_io_error_on_the_wire() {
        let mut buf = Vec::new();
        // A real handshake first (so negotiation itself succeeds), then the
        // failure this test is actually about.
        let reader = std::io::Cursor::new(handshake_bytes()).chain(FailingReader);
        let _ = run_with_request(reader, dummy_sock(), &mut buf);

        let e = decode_error(&buf);
        assert_eq!(e.code, "IOError");
        assert!(e.message.contains("boom"), "message was: {}", e.message);
    }

    /// Finding 1 regression test, variant 2: a genuine `IoError` that
    /// surfaces *later* -- from inside `build_result` itself, after
    /// request-reading/parsing/validation have all already succeeded --
    /// must round-trip with its real variant too. `set_ttl` calling
    /// `setsockopt(..., IP_TTL, ...)` on `dummy_sock()`'s own fd (openable,
    /// but deliberately not a socket at all) fails with a real OS error
    /// (`ENOTSOCK`), exercising this without needing root or a real raw
    /// socket.
    #[test]
    fn io_error_from_build_result_reports_as_io_error_on_the_wire() {
        let request = encode_request(default_ping_args(vec![("ttl", model::element::Element::SmallInteger(64))]));

        let mut buf = Vec::new();
        let _ = run_with_request(std::io::Cursor::new(with_handshake(request)), dummy_sock(), &mut buf);

        let e = decode_error(&buf);
        assert_eq!(e.code, "IOError");
    }

    /// Finding 2 regression test: an invalid argument (`size` out of range)
    /// -- by far the most common real-world pre-output failure for this
    /// command (e.g. `$io.ping x size=100000`) -- must still produce a
    /// real, structured `Error` response frame on the wire. Before
    /// request-reading/parsing/validation were folded into the same
    /// `Result` `build_result()` produces, `PingArgs::parse`/`validate_args`
    /// each bailed out of `run` via their own earlier, separate `?` *before*
    /// the match that writes a response at all, so `buf` would have stayed
    /// empty here.
    #[test]
    fn invalid_size_argument_still_produces_a_structured_error_response() {
        let request = encode_request(default_ping_args(vec![("size", model::element::Element::SmallInteger(100_000))]));

        let mut buf = Vec::new();
        let _ = run_with_request(std::io::Cursor::new(with_handshake(request)), dummy_sock(), &mut buf);

        let e = decode_error(&buf);
        assert_eq!(e.code, "InvalidData");
        assert!(e.message.contains("size"), "message was: {}", e.message);
    }

    /// Regression test for the flood-ping-via-`interval=0` finding: an
    /// `interval` below the 100ms floor `validate_args` now enforces must
    /// still produce a real, structured `Error` response frame on the wire
    /// -- same shape as `invalid_size_argument_still_produces_a_structured_error_response`
    /// above, just for the other validated field.
    #[test]
    fn interval_below_the_floor_still_produces_a_structured_error_response() {
        let request = encode_request(default_ping_args(vec![(
            "interval",
            model::element::Element::Duration(model::Duration { secs: 0, nanos: 50_000_000 }),
        )]));

        let mut buf = Vec::new();
        let _ = run_with_request(std::io::Cursor::new(with_handshake(request)), dummy_sock(), &mut buf);

        let e = decode_error(&buf);
        assert_eq!(e.code, "InvalidData");
        assert!(e.message.contains("interval"), "message was: {}", e.message);
    }

    /// The flip side of the test above: `interval` set to exactly the 100ms
    /// floor must be *accepted* by `validate_args` -- proven the same way
    /// `io_error_from_build_result_reports_as_io_error_on_the_wire` proves
    /// `ttl=64` makes it past validation (`dummy_sock()` isn't a real
    /// socket, so `set_ttl`'s `setsockopt` call fails with a real OS error
    /// once execution actually reaches `build_result`, which it only does
    /// after `validate_args` itself has already returned `Ok`).
    #[test]
    fn interval_at_the_floor_is_accepted_and_reaches_build_result() {
        let request = encode_request(default_ping_args(vec![
            ("interval", model::element::Element::Duration(model::Duration { secs: 0, nanos: 100_000_000 })),
            ("ttl", model::element::Element::SmallInteger(64)),
        ]));

        let mut buf = Vec::new();
        let _ = run_with_request(std::io::Cursor::new(with_handshake(request)), dummy_sock(), &mut buf);

        let e = decode_error(&buf);
        assert_eq!(e.code, "IOError");
    }

    /// Finding 2 regression test, variant 2 -- a malformed/unreadable
    /// request itself (not merely a bad argument), same as native-procs's/
    /// native-threads's own identical test.
    #[test]
    fn malformed_request_still_produces_a_structured_error_response() {
        let mut buf = Vec::new();
        let _ = run_with_request(std::io::Cursor::new(with_handshake(Vec::new())), dummy_sock(), &mut buf);

        let e = decode_error(&buf);
        assert_eq!(e.code, "InvalidData");
        assert!(e.message.contains("Empty native command request"), "message was: {}", e.message);
    }
}

/// `host` and `source` are `#[text]` fields: any of `one_of $string $file $binary`
/// binds, converted to a string losslessly; a host that isn't valid UTF-8 fails to
/// resolve, naming the argument.
#[cfg(test)]
mod text_argument_tests {
    use super::*;
    use crush_restricted_lang::value::RestrictedValue;
    use std::path::PathBuf;

    fn arguments(host: RestrictedValue, source: RestrictedValue) -> Vec<(String, RestrictedValue)> {
        vec![
            ("host".to_string(), host),
            ("count".to_string(), RestrictedValue::Integer(1)),
            ("interval".to_string(), RestrictedValue::Duration(chrono::Duration::seconds(1))),
            ("timeout".to_string(), RestrictedValue::Duration(chrono::Duration::seconds(1))),
            ("deadline".to_string(), RestrictedValue::Duration(chrono::Duration::seconds(0))),
            ("ttl".to_string(), RestrictedValue::Integer(0)),
            ("size".to_string(), RestrictedValue::Integer(56)),
            ("dont_fragment".to_string(), RestrictedValue::Bool(false)),
            ("source".to_string(), source),
        ]
    }

    #[test]
    fn source_accepts_string_file_and_binary() {
        for source in [
            RestrictedValue::String("10.0.0.1".to_string()),
            RestrictedValue::File(PathBuf::from("10.0.0.1")),
            RestrictedValue::Binary(b"10.0.0.1".to_vec()),
        ] {
            let args = PingArgs::parse(&arguments(RestrictedValue::Binary(b"example.com".to_vec()), source)).ok().unwrap();
            assert_eq!(args.source, "10.0.0.1");
            assert_eq!(args.host, "example.com");
        }
    }

    #[test]
    fn invalid_utf8_binds_losslessly_and_non_text_is_rejected() {
        let host = || RestrictedValue::String("example.com".to_string());
        let args = PingArgs::parse(&arguments(host(), RestrictedValue::Binary(vec![0xff]))).ok().unwrap();
        assert_eq!(args.source, "\u{10FFFF}");
        let args = PingArgs::parse(&arguments(
            RestrictedValue::File(PathBuf::from(<std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(
                vec![b'a', 0xc3],
            ))),
            RestrictedValue::String(String::new()),
        ))
        .ok()
        .unwrap();
        assert_eq!(args.host, "a\u{10FFC3}");
        assert!(PingArgs::parse(&arguments(host(), RestrictedValue::Integer(1))).is_err());
    }

    #[test]
    fn a_host_holding_raw_bytes_is_not_resolved() {
        let e = resolve_ipv4("a\u{10FFFF}").err().unwrap();
        assert!(format!("{:?}", e).contains("not valid UTF-8"), "{:?}", e);
    }
}
