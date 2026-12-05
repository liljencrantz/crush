# `sockets.unix` command — design proposal

**Goal:** add a fourth command to the `sockets` namespace (alongside the
existing `tcp`/`udp`) that lists Unix domain sockets currently open on the
machine, the same information `ss -x` or `lsof -U` report.

**Why a separate command, not a `family` flag on an existing one:** `tcp`
and `udp` already each get their own command rather than one `sockets.list`
with a protocol flag, and Unix domain sockets don't fit either one's column
shape at all (no IP/port, but they do have a filesystem path and a type that
TCP/UDP don't need). A third single-purpose command matches the existing
pattern more closely than bolting a third shape onto either.

## Why this can't reuse `netstat2`

`tcp`/`udp` both get their data from the `netstat2` crate. Checked its docs
(0.11.1) directly: `ProtocolSocketInfo` has exactly two variants, `Tcp` and
`Udp` — no Unix-domain variant exists, and the crate's own `ProtocolFlags`
only defines `TCP`/`UDP` bits. There's no version of this feature where
`sockets.unix` is "call netstat2 with a different flag."

## Data source: `/proc/net/unix`, Linux only

Unix domain sockets don't have a cross-platform enumeration API the way
TCP/UDP tables do. On Linux, `/proc/net/unix` is a plain text table, one line
per socket, already in a stable, documented kernel format:

```
Num       RefCount Protocol Flags    Type St Inode Path
0000000000000000: 00000002 00000000 00010000 0001 01 20512 /run/dbus/system_bus_socket
0000000000000000: 00000003 00000000 00000000 0001 03 31400 /run/user/1000/bus
```

Fields relevant to this command:
- **Type** (hex): `1` = `SOCK_STREAM`, `2` = `SOCK_DGRAM`, `5` =
  `SOCK_SEQPACKET`.
- **St** (hex) + the `Flags` field's `__SO_ACCEPTCON` bit (`0x10000`):
  together determine whether a stream socket is listening, connected,
  connecting, disconnecting, or unconnected. (This mirrors how `tcp`'s
  `state` column already reports "listen"/"established" rather than a raw
  kernel enum.)
- **Inode**: the socket's inode number. Not directly useful to a user by
  itself, but it's the join key `ss`/`lsof` use to attribute a socket to a
  process (see below).
- **Path**: filesystem bind path, empty (unbound socket, e.g. one half of a
  `socketpair()`), or an abstract-namespace name. Abstract names appear in
  the raw file as the name with no delimiter; `ss`/`lsof` both print these
  with a leading `@` to distinguish them from real paths, and this design
  proposes doing the same for the `path` column.

No existing dependency reads this file. Parsing it is pure `std` (read the
file, split lines, split whitespace) — no new crate needed.

**This makes the command Linux-only.** macOS and the BSDs have no
equivalent of `/proc/net/unix`; enumerating Unix sockets there would need
something like `libproc`/raw `sysctl(3)` calls or shelling out to a system
tool, which is a meaningfully different and more complex implementation.
This codebase already has precedent for OS-gating at the *module*
registration level (`dbus`/`systemd` in `src/builtins/mod.rs`, both
`#[cfg(target_os = "linux")]`). This proposal does the same thing at the
*command* level instead, since `tcp`/`udp` stay cross-platform and only
`unix` needs the gate — `sockets::declare` would register `unix` only
`#[cfg(target_os = "linux")]`, the same way `mod.rs` conditionally calls
`dbus::declare`/`systemd::declare` today. macOS support, if ever wanted, is
future work and out of scope here.

## Proposed columns

Modeled directly on `tcp`'s shape (local/remote-style columns where they
make sense, a `pids` list, a `state` string):

| column        | type              | source                                                                 |
|---------------|-------------------|-------------------------------------------------------------------------|
| `path`        | `string`          | the `Path` field; empty string if unbound, `@name` if abstract-namespace |
| `socket_type` | `string`          | `Type`, mapped to `"stream"`/`"datagram"`/`"seqpacket"`                 |
| `state`       | `string`          | `St`+`Flags`, mapped to `"listening"`/`"connected"`/`"connecting"`/`"disconnecting"`/`"unconnected"` |
| `pids`        | `list<integer>`   | processes holding this socket open — see below                          |

Two columns from `/proc/net/unix` are deliberately **left out**:
- `RefCount` — kernel-internal reference count, not meaningful to a crush
  user (it doesn't mean "number of connections"); omitting it matches
  `tcp`/`udp` already omitting comparable kernel-internal fields.
- `Protocol` — always `0` for Unix sockets, carries no information.

**Open question for the two of you to settle, not a mechanical choice:**
whether to also expose the raw `inode` as an integer column. It's not
directly useful on its own, but it's the one piece of data that lets a user
correlate two ends of a connected `socketpair()` by hand if two rows happen
to share it, and it costs nothing to include. Leaning towards including it
since "contain the data we have" was the brief, but flagging it as cut-able
if it's seen as clutter.

## The `pids` column is real implementation work, not a formality

`tcp`/`udp`'s `pids` column comes for free from `netstat2` — the crate does
that attribution internally via low-level OS APIs. `/proc/net/unix` does
**not** include PIDs; getting them requires walking `/proc/<pid>/fd/*` for
every process, reading each `socket:[<inode>]` symlink target, and matching
inode numbers back to the parsed table — the same technique `ss -p`/`lsof`
use, and the reason both of those need root or matching UID to see other
users' sockets fully. This is meaningfully more code than `tcp`/`udp`
needed, needs its own `/proc/<pid>/fd` permission-error handling (a process
that exits mid-scan, or one whose fds crush can't read, must be skipped, not
treated as a hard error for the whole command), and is the one part of this
proposal that most needs a second look before implementing.

## What's explicitly out of scope

- **Peer address for connected pairs.** `/proc/net/unix` doesn't expose
  "which socket is this one connected to" directly (no peer-inode field) —
  getting that would mean a second pass correlating inodes some other way,
  and even `ss -x` doesn't show it in the general case. Not attempted here.
- **macOS/BSD support.** See above — no equivalent data source; a real
  follow-up project, not a variant of this one.
- **Abstract-namespace NUL-byte edge cases beyond the `@` convention.**
  Matching `ss`'s display convention is "good enough," not a guarantee of
  exactly matching every tool's exact escaping.

## What's left to the builder

- Exact hex-to-string mapping tables for `Type` and `St`/`Flags` (values are
  stable, documented kernel constants — pull them from `man 5 proc`'s
  `/proc/net/unix` section or an equivalent reference while implementing).
- Whether the PID-attribution walk should be a small helper shared with
  nothing else (it has no equivalent in `tcp`/`udp` to share with) or
  structured so a future `sockets.unix` update could reuse it elsewhere.
- Test strategy: this is Linux-only and reads real `/proc/net/unix`, so a
  golden `.crush` test can assert structural properties (column names/types,
  that the command runs without erroring and returns a table) but can't
  assert exact rows. Note that `tcp`/`udp` currently have **no** golden
  tests at all (checked: nothing under `tests/` references `sockets`) — so
  this would also be the first test coverage for this namespace, not just a
  constraint carried over from existing tests.
