// `$io.ping`'s own bound arguments -- the single source of truth for both
// this binary's own `PingArgs::parse(...)` (used by `src/main.rs`) and the
// `.signature` file `scripts/install.sh` ships next to this binary (built
// by `build.rs`, which `include!`s this exact file a second time, in its
// own, completely separate compilation, and writes `PingArgs::
// PARAMETERS_JSON`/`SHORT_HELP_JSON`/`LONG_HELP_JSON`/`EXAMPLES_JSON` out
// to `ping.signature`). See `signature::restricted_signature`'s own top doc
// comment for the macro itself, and `build.rs`'s own doc comment for why
// `include!`, not a shared library dependency, is what lets the exact same
// struct definition generate real parsing code in the shipped binary *and*
// a JSON file that never ships as part of it at all.
//
// Deliberately just this one struct -- no other code -- so both
// `src/main.rs` and `build.rs` can `include!` it verbatim without pulling
// in anything that only makes sense in one of the two.
//
// `output`'s own schema (seq/bytes/from/ttl/time/status) isn't generated
// from here: it describes this command's *result* type, not its
// arguments, so it has no natural 1:1 struct to derive it from the way
// `parameters` does. `build.rs` still writes it, just as its own small,
// hand-written JSON fragment, same as it always was.
#[signature::restricted_signature(
    short_help = "Sends ICMP echo requests to a host.",
    long_help = "Sends ICMP echo request packets to the given host and reports one row",
    long_help = "per request: whether it was answered, the round-trip time, and the",
    long_help = "replying host's own TTL. Requires a raw socket, which is why this",
    long_help = "command is installed setuid-root rather than requiring crush itself to",
    long_help = "run with elevated privilege.",
    long_help = "",
    long_help = "By default this runs until interrupted or the pipeline downstream of it",
    long_help = "stops reading, the same way plain `ping` does without `-c`. Set `count`",
    long_help = "to stop after a fixed number of requests instead.",
    long_help = "",
    long_help = "This reports one row per request rather than a single summary line --",
    long_help = "use the existing stream commands for statistics, e.g.",
    long_help = "`$io.ping host | aggregate avg=avg($time) max=max($time)` or",
    long_help = "`$io.ping host count=20 | where {($status != \"ok\")} | count` for",
    long_help = "packet loss.",
    long_help = "",
    long_help = "IPv4/ICMP only. Flood pinging is not supported: real ping itself",
    long_help = "restricts that to the super-user, and this command would otherwise make",
    long_help = "it trivially available to any local user via its own setuid bit.",
    long_help = "`interval` therefore has a hard floor of 0.1s (100ms); any smaller",
    long_help = "value is rejected rather than silently clamped.",
    example = "$io.ping example.com count=10 interval=500ms",
    example = "$io.ping example.com | head 5",
    example = "# Count the lost packets",
    example = "$io.ping example.com count=20 | where {($time == $empty)} | count"
)]
// `build.rs`'s own, separate inclusion of this file never constructs or
// reads a `PingArgs` at all (it only reads the macro-generated JSON
// consts) -- `dead_code` would otherwise warn about every field, there
// and only there, since the real binary's own `src/main.rs` genuinely
// does read them all.
#[allow(dead_code)]
struct PingArgs {
    // No `named`/`unnamed` flag: an ordinary field like this one is
    // already positional-capable by default, the same as a builtin's own
    // plain field -- `$io.ping example.com` and `$io.ping
    // host=example.com` both work. See `signature::restricted_signature`'s
    // own doc comment on `FieldMeta` for why there's no `#[unnamed]` here
    // to mark that explicitly: that attribute means something else
    // entirely (a stray-arguments collector), and marking an ordinary
    // scalar field with it is actively broken, not just redundant.
    //
    // `#[text]`: the hostname is any textual value (`one_of $string $file
    // $binary`, the same three wire kinds crush-lang's own `Text` type
    // accepts -- see `FieldKind::Text`'s own doc comment for why this
    // crate doesn't just reuse that type), not only a `$string` -- a path-
    // or binary-valued hostname (e.g. piped in from `$fs.files`/read from
    // a file) should work the same as a plain string literal does.
    #[text]
    #[description("the hostname or IP address to ping.")]
    host: String,

    /// `0` means unbounded -- matches bare `ping`'s own default of "run
    /// until interrupted".
    #[description(
        "number of echo requests to send. 0 means unbounded: run until interrupted or the downstream pipeline stops reading, the same as plain ping without -c."
    )]
    #[default(0)]
    count: u64,

    #[description(
        "delay between sending each echo request. Must be at least 0.1s (100ms) -- flood pinging is not supported by this command, see this command's own long help."
    )]
    #[default("1s")]
    interval: chrono::Duration,

    #[description("how long to wait for each individual reply before reporting that request as timed out.")]
    #[default("1s")]
    timeout: chrono::Duration,

    /// `0s` means no overall deadline.
    #[description("overall time limit for the whole command. 0s means no deadline.")]
    #[default("0s")]
    deadline: chrono::Duration,

    /// `0` means "use the OS/kernel's own default TTL" -- a real TTL is
    /// never actually `0` (a packet with TTL `0` never leaves the sending
    /// host at all), so it's an unambiguous sentinel.
    #[description("the IP time-to-live to send with each request. 0 means use the OS's own default.")]
    #[default(0)]
    ttl: i32,

    #[description("number of ICMP payload bytes to send with each request (0-65507).")]
    #[default(56)]
    size: usize,

    #[description("set the IP don't-fragment bit on outgoing requests.")]
    #[default(false)]
    dont_fragment: bool,

    /// Empty string means "not set, let the OS choose the source address".
    /// `#[text]` for the same reason as `host` above.
    #[text]
    #[description("source address to send requests from. Empty means let the OS choose.")]
    #[default("")]
    source: String,
}
