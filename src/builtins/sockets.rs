use std::sync::LazyLock;
use netstat2::*;
use signature::signature;
use crate::lang::command::OutputType::Known;
use crate::lang::data::list::List;
use crate::lang::data::table::{ColumnType, Row};
use crate::builtins::external_error::ToCrushError;
use crate::lang::errors::CrushResult;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueType};

static TCP_OUTPUT_TYPE: LazyLock<[ColumnType; 6]> = LazyLock::new(|| [
    ColumnType::new("local_address", ValueType::String, "the local IP address the socket is bound to."),
    ColumnType::new("local_port", ValueType::Integer, "the local port the socket is bound to."),
    ColumnType::new("remote_address", ValueType::String, "the remote peer's IP address."),
    ColumnType::new("remote_port", ValueType::Integer, "the remote peer's port."),
    ColumnType::new("pids", ValueType::list(ValueType::Integer), "the ids of the processes that own the socket."),
    ColumnType::new("state", ValueType::String, "the connection's current TCP state, e.g. listen or established."),
]);

#[signature(
    sockets.tcp,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::table_input_stream(TCP_OUTPUT_TYPE.as_ref())),
    short = "List open TCP sockets.",
)]

struct TCP {}

fn tcp(mut context: CommandContext) -> CrushResult<()> {
    let _ = TCP::parse(context.remove_arguments(), &context.global_state.printer())?;
    let output = context.initialize_output(TCP_OUTPUT_TYPE.as_ref())?;

    let af_flags = AddressFamilyFlags::IPV4 | AddressFamilyFlags::IPV6;
    let proto_flags = ProtocolFlags::TCP;
    let sockets_info = get_sockets_info(af_flags, proto_flags).to_crush("Netstat2Error")?;

    for si in sockets_info {
        match si.protocol_socket_info {
            ProtocolSocketInfo::Tcp(tcp_si) => output.send(Row::new(vec![
                Value::from(tcp_si.local_addr.to_string()),
                Value::from(tcp_si.local_port),
                Value::from(tcp_si.remote_addr.to_string()),
                Value::from(tcp_si.remote_port),
                List::new(ValueType::Integer, si.associated_pids.iter().map(|i| Value::from(*i)).collect::<Vec<_>>()).into(),
                Value::from(tcp_si.state.to_string()),
            ]))?,
            ProtocolSocketInfo::Udp(_) => (),
        }
    }
    Ok(())
}

static UDP_OUTPUT_TYPE: LazyLock<[ColumnType; 3]> = LazyLock::new(|| [
    ColumnType::new("local_address", ValueType::String, "the local IP address the socket is bound to."),
    ColumnType::new("local_port", ValueType::Integer, "the local port the socket is bound to."),
    ColumnType::new("pids", ValueType::list(ValueType::Integer), "the ids of the processes that own the socket."),
]);

#[signature(
    sockets.udp,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::table_input_stream(UDP_OUTPUT_TYPE.as_ref())),
    short = "List open UDP sockets.",
)]

struct UDP {}

fn udp(mut context: CommandContext) -> CrushResult<()> {
    let _ = UDP::parse(context.remove_arguments(), &context.global_state.printer())?;
    let output = context.initialize_output(UDP_OUTPUT_TYPE.as_ref())?;

    let af_flags = AddressFamilyFlags::IPV4 | AddressFamilyFlags::IPV6;
    let proto_flags = ProtocolFlags::UDP;
    let sockets_info = get_sockets_info(af_flags, proto_flags).to_crush("Netstat2Error")?;

    for si in sockets_info {
        match si.protocol_socket_info {
            ProtocolSocketInfo::Tcp(_) => (),
            ProtocolSocketInfo::Udp(udp_si) => output.send(Row::new(vec![
                Value::from(udp_si.local_addr.to_string()),
                Value::from(udp_si.local_port),
                List::new(ValueType::Integer, si.associated_pids.iter().map(|i| Value::from(*i)).collect::<Vec<_>>()).into(),
            ]))?
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
static UNIX_OUTPUT_TYPE: LazyLock<[ColumnType; 5]> = LazyLock::new(|| [
    ColumnType::new("path", ValueType::String, "the socket's bind path; empty if unbound, or `@name` if bound in the abstract namespace."),
    ColumnType::new("inode", ValueType::Integer, "the socket's inode number."),
    ColumnType::new("socket_type", ValueType::String, "the socket's type: stream, datagram, or seqpacket."),
    ColumnType::new("state", ValueType::String, "the socket's current state, e.g. listening, connected, or unconnected."),
    ColumnType::new("pids", ValueType::list(ValueType::Integer), "the ids of the processes that have this socket open."),
]);

#[cfg(target_os = "linux")]
#[signature(
    sockets.unix,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::table_input_stream(UNIX_OUTPUT_TYPE.as_ref())),
    short = "List open Unix domain sockets.",
    long = "Reads `/proc/net/unix`, the same source `ss -x`/`lsof -U` use. Linux only: Unix \
            domain sockets have no cross-platform enumeration API the way TCP/UDP do, so \
            there is no `sockets.unix` command on other platforms at all.\n\n\
            The `pids` column costs more than it does for `$sockets.tcp`/`$sockets.udp`: \
            `/proc/net/unix` has no PID information of its own, so this walks every process's \
            `/proc/<pid>/fd` entries looking for `socket:[<inode>]` links. A process this \
            command can't read the file descriptors of (not owned by the caller, or exited \
            mid-scan) is silently skipped rather than failing the whole command -- so an \
            empty `pids` list can mean either \"no process has this socket open\" or \"none \
            of the processes examined were ones we could inspect\".",
)]
struct Unix {}

#[cfg(target_os = "linux")]
fn unix_socket_pids_by_inode() -> std::collections::HashMap<u64, Vec<i32>> {
    let mut result: std::collections::HashMap<u64, Vec<i32>> = std::collections::HashMap::new();
    let Ok(proc_entries) = std::fs::read_dir("/proc") else {
        return result;
    };
    for proc_entry in proc_entries.flatten() {
        let Ok(pid) = proc_entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let Ok(fd_entries) = std::fs::read_dir(proc_entry.path().join("fd")) else {
            continue;
        };
        for fd_entry in fd_entries.flatten() {
            let Ok(target) = std::fs::read_link(fd_entry.path()) else {
                continue;
            };
            let target = target.to_string_lossy();
            if let Some(inode) = target
                .strip_prefix("socket:[")
                .and_then(|s| s.strip_suffix(']'))
                .and_then(|s| s.parse::<u64>().ok())
            {
                result.entry(inode).or_default().push(pid);
            }
        }
    }
    result
}

#[cfg(target_os = "linux")]
fn unix(mut context: CommandContext) -> CrushResult<()> {
    let _ = Unix::parse(context.remove_arguments(), &context.global_state.printer())?;
    let output = context.initialize_output(UNIX_OUTPUT_TYPE.as_ref())?;

    let pids_by_inode = unix_socket_pids_by_inode();
    // Read as bytes, not with `read_to_string`: a socket path is a file name, which
    // needn't be valid UTF-8, and one such path would otherwise fail the whole listing.
    // Its invalid bytes become raw bytes (see `\y` in the language reference).
    let content = pua_escape::decode_vec(std::fs::read("/proc/net/unix").to_crush("ProcNetUnixError")?);

    for line in content.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        // Num RefCount Protocol Flags Type St Inode [Path]; Path is only present when the
        // socket is bound to a name.
        if fields.len() < 7 {
            continue;
        }
        let flags = u32::from_str_radix(fields[3], 16).unwrap_or(0);
        let socket_type = match u32::from_str_radix(fields[4], 16).unwrap_or(0) {
            1 => "stream",
            2 => "datagram",
            5 => "seqpacket",
            _ => "unknown",
        };
        // __SO_ACCEPTCON (1 << 16): set on a stream socket that is listening. Checked before
        // the St field because a listening socket's St is just SS_UNCONNECTED (1), identical
        // to an ordinary never-connected socket.
        const SO_ACCEPTCON: u32 = 0x10000;
        let state = if flags & SO_ACCEPTCON != 0 {
            "listening"
        } else {
            match u8::from_str_radix(fields[5], 16).unwrap_or(0) {
                0 => "free",
                1 => "unconnected",
                2 => "connecting",
                3 => "connected",
                4 => "disconnecting",
                _ => "unknown",
            }
        };
        let Ok(inode) = fields[6].parse::<u64>() else {
            continue;
        };
        // The kernel itself renders an abstract-namespace name with a leading `@` in this
        // file; an unbound socket has no 8th field at all.
        let path = fields.get(7).copied().unwrap_or("").to_string();
        let pids = pids_by_inode.get(&inode).cloned().unwrap_or_default();

        output.send(Row::new(vec![
            Value::from(path),
            Value::from(inode),
            Value::from(socket_type),
            Value::from(state),
            List::new(ValueType::Integer, pids.iter().map(|i| Value::from(*i)).collect::<Vec<_>>()).into(),
        ]))?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
static SOCKETS_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "tcp" => Entry::Value(|| Ok(Value::Command(TCP::create_command()))),
    "udp" => Entry::Value(|| Ok(Value::Command(UDP::create_command()))),
    "unix" => Entry::Value(|| Ok(Value::Command(Unix::create_command()))),
};

#[cfg(not(target_os = "linux"))]
static SOCKETS_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "tcp" => Entry::Value(|| Ok(Value::Command(TCP::create_command()))),
    "udp" => Entry::Value(|| Ok(Value::Command(UDP::create_command()))),
};

#[cfg(target_os = "linux")]
const SOCKETS_NAMESPACE_HELP: &str =
    "Lists the TCP, UDP, and (Linux only) Unix domain sockets currently open on this \
     machine -- the same information tools like `netstat`, `ss`, or `lsof` report. \
     Read-only: this namespace can tell you what's listening or connected, but (unlike \
     `$grpc.connect` or `$io.http`) has no way to open a connection of its own.";

#[cfg(not(target_os = "linux"))]
const SOCKETS_NAMESPACE_HELP: &str =
    "Lists the TCP and UDP sockets currently open on this machine -- the same information \
     tools like `netstat` or `ss` report. Read-only: this namespace can tell you what's \
     listening or connected, but (unlike `$grpc.connect` or `$io.http`) has no way to open a \
     connection of its own. (Unix domain sockets aren't listed here: `sockets.unix` only \
     exists on Linux, where `/proc/net/unix` provides the data.)";

pub fn declare(root: &Scope) -> CrushResult<()> {
    root.create_lazy_namespace(
        "sockets",
        "List opened sockets.",
        Some(SOCKETS_NAMESPACE_HELP.into()),
        &SOCKETS_COMMANDS,
    )?;
    Ok(())
}
