// `$test.fault`'s own bound arguments -- the single source of truth for both
// this binary's own `FaultArgs::parse(...)` (used by `src/main.rs`) and the
// `fault.signature` file `build.rs` writes next to this crate (by
// `include!`ing this exact file a second time, in its own separate
// compilation). See native-ping/src/args.rs's own doc comment for the full
// explanation of this pattern.
//
// Deliberately just this one struct -- no other code -- so both
// `src/main.rs` and `build.rs` can `include!` it verbatim.
#[signature::restricted_signature(
    short_help = "Test-only: streams a few rows, then fails in a chosen way.",
    long_help = "A never-installed test fixture for the native-command error-propagation",
    long_help = "system. Sends `warnings` warning frames, then three rows (`seq` 0, 1, 2),",
    long_help = "then fails according to `mode`:",
    long_help = "",
    long_help = "* `exit`: exits with status `exit_code`.",
    long_help = "* `signal`: kills itself with signal `signal_number`.",
    long_help = "* `segfault`: kills itself with SIGSEGV.",
    long_help = "* `error`: sends a structured error (`error_kind`, `error_message`) as the",
    long_help = "  stream's last frame, then exits with status `exit_code` anyway.",
    example = "$test.fault exit exit_code=7 | count",
    example = "$test.fault signal signal_number=9 | count",
    example = "$test.fault error error_kind=io_error warnings=2 | count"
)]
// See native-ping/src/args.rs's own identical comment: `build.rs`'s
// separate inclusion never reads these fields.
#[allow(dead_code)]
struct FaultArgs {
    // First, so it binds positionally: `$test.fault exit` as well as
    // `$test.fault mode=exit`. Required (no `#[default]`) -- choosing a
    // failure mode is the whole point of this command.
    #[description("how to fail after the rows: \"exit\", \"signal\", \"segfault\" or \"error\".")]
    mode: String,

    #[description("number of warning (Log) frames to send before any row.")]
    #[default(0)]
    warnings: u64,

    #[description("the exit status to exit with, for mode=exit and mode=error (0-255).")]
    #[default(1)]
    exit_code: i64,

    #[description("the signal to kill this process with, for mode=signal. Must be one whose default action terminates the process.")]
    #[default(15)]
    signal_number: i64,

    #[description("the structured error's kind, for mode=error: \"invalid_data\" or \"io_error\".")]
    #[default("invalid_data")]
    error_kind: String,

    #[description("the structured error's message, for mode=error.")]
    #[default("synthetic test error")]
    error_message: String,
}
