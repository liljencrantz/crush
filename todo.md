# Todo

* Allow commands to specify the type of input they expect for better/earlier validation
* Add system tests for binary stream handling
* Add package command to create a new namespace
* $pbuf.from/to command that takes a protobuf definition and uses it to deserialize protobuf data
* $avro.from/to command that deserializes avro data
* Support __str__ method for string rendering
* Tab completion doesn't treat a symlink to a directory as a directory --
  `crush-lang/src/util/directory_lister.rs:61`'s `is_directory` is computed via
  `DirEntry::metadata()`, which does not follow a symlink in the entry itself
  (reflects the link, not its target), so a directory-symlink's `is_directory`
  comes back `false`. Two visible effects: it completes without a trailing
  slash (`completion/mod.rs:365`), and it's wrongly excluded entirely from a
  `dirs_only` completion (`completion/mod.rs:359`). Fix: use `fs::metadata`
  (which follows symlinks) instead of `DirEntry::metadata()` for this field,
  or an explicit follow when the entry's own file type is a symlink. Not
  fixed yet -- found incidentally, reported directly, fix deferred.
* tests/pty_ctrl_z_nested_cmd_then_bg_signal_shows_terminated.crush and
  tests/pty_terminate_and_signal_external_job.crush have been repeatedly called
  "pre-existing pty flakes" throughout a long run of native-commands review work --
  that label is wrong. A review of the native-command-install-script branch
  re-ran both 5/5 and both failed every single time (deterministically, not
  intermittently), with the same symptom each time (job-control bookkeeping
  picking up a wrong job id after a second backgrounded job, e.g. "cmd sleep 101
  &" getting job id 1 instead of the assumed 0). Confirmed pre-existing (fails
  identically on commits well before this plan's own work started), but it is a
  real, deterministic bug in this machine's pty/job-control test environment, not
  noise to wave away as a flake. Needs real investigation, not relabeling as
  flaky in every future report.
* fix dynamic loading deadlocks -- the main case (Scope::lock_for holding its own
  mutex across the entire closure-loader run, causing a same-thread reentrant lookup
  to hang forever) is now fixed: a per-thread loading_thread + Condvar lets a
  same-thread reentrant lookup see "not loaded yet" instead of blocking, while a
  genuinely different thread still correctly waits for the real result (verified with
  a real multi-threaded test forcing the race deterministically). Two narrower cases
  remain, confirmed not worse than before this fix: a cross-thread ABBA deadlock (X's
  loader needs Y while Y's loader, on another thread, needs X) and a loader that
  spawns and joins a child thread trying to load the same scope.
* Make IFS configurable for cmd command
* Better syntax highlighting for expression mode
* Figure out what to do about users/groups __getitem__
* Fix help messages in dbus connections
* Support arbitrary filenames with hex escape codes in globs and other places
* $binary_stream.pipe
* syntax highlighting does not understand closure signatures
* syntax highlighting does not understand closure parameters
* Regular file completion of strings
* Static validation pass: close the open gaps in docs/static_validation_limitations.md (missing-required-parameter check, quadratic validation cost, ...)
* pup serialization is incremental at every depth: a top-level table_input_stream/binary_stream is written frame by frame, and a stream nested anywhere in a value (struct field, list/dict element, table cell, a cell of another stream's row) is written as a `StreamRef` placeholder whose data follows the value as multiplexed `StreamFrame`s -- never drained. See crush-lang/src/serialization/stream_mux.rs's module doc. ~~Remaining gap: src/builtins/remote.rs's own `run_remote` (the SSH path) still buffers the whole SSH response into memory before decoding~~ **Fixed by Task 7** of `docs/superpowers/plans/2026-11-28-pup-pull-based-flow-control.md`: `run_remote` no longer calls `channel.send_eof()`/buffers the whole response -- it reads the SSH channel incrementally (`ChannelIo`, see `src/builtins/remote.rs`), the same as `do`'s own pipes, so a remote result holding an unbounded stream (nested or not) now arrives.
* ~~`$users.me.do` result holding a nested stream with more than a little data in it (a struct field, a list element) hangs when captured via `:=`/`$(...)` (not piped onward)~~ **Fixed by Task 5** of `docs/superpowers/plans/2026-11-28-pup-pull-based-flow-control.md` ("do's threading rework"): `do` now tags only "sudo:stdin"/"sudo:stdout" (which finish quickly) with its own containing job; "sudo:stderr"/"sudo:control"/"sudo:relay"/"sudo:write-loop" (which legitimately keep running for as long as an unread nested stream is still being served) are tagged onto a synthetic, nested `stream_job` instead, joined lazily via `with_producer_job`/`set_producer_job` on the result's own nested stream (see `src/builtins/users.rs`'s `stream_job`/`stream_to_own_thread_join` doc comments) -- mirroring exactly how `$foo := $(files)` already returned promptly. Combined with real credit (response and forwarded-input streams are both pulled, never pushed, via `crush-lang/src/serialization/mod.rs`'s `write_long_lived`/`spawn_detagging_pump`/`CreditSink` and the new tagged `PupFrame` wire envelope in crush.proto), `tests/users_do_atomic_result_with_unread_nested_stream_finishes.crush`, `tests/users_do_result_with_large_nested_stream_hangs_bug.crush`, and `tests/users_do_stream_result_with_nested_streams.crush` are back to asserting the promptly-finishes/stream-stays-readable behavior, no longer known-bug repros. (Verification note: this sandbox's own uid can't resolve via NSS -- `sudo`/`$users.me` fail here regardless of correctness -- so these `.crush` files were only confirmed to parse correctly and fail with exactly that one, pre-existing, environment-caused error, not a new one; `cargo test -p crush --test system`'s full failure set is otherwise byte-identical to the pre-Task-5 baseline. Re-run them in a real environment with working `sudo` to get a true pass/fail.)
* pup's nested-stream multiplexing moved from push to pull (plan: `docs/superpowers/plans/2026-11-28-pup-pull-based-flow-control.md`). As of Tasks 5-7, `do`, `pup_inner` (the remote side of that same exchange, shared code for both callers), and `$remote.exec` are all credited: response streams, and (for `do` only -- `$remote.exec` never forwards pipeline input) forwarded-input streams, are both pulled via `StreamControl{request_rows}`/`{cancel}`, multiplexed alongside the data they govern using a `PupFrame{data|stream_control|job_control}` wire envelope (crush.proto) once an exchange's pipe becomes long-lived and bidirectional -- see `crush-lang/src/serialization/mod.rs`'s `write_long_lived`/`begin_long_lived_write`/`spawn_detagging_pump`/`CreditSink`/`read_pup_response_with_control`/`deserialize_reader_with_control`, `src/builtins/users.rs`'s "sudo:relay"/"sudo:write-loop" threads, and `src/builtins/remote.rs`'s `ChannelIo`/`relay_remote_control`. A pump blocked waiting for credit that will never come (the peer disappeared, or this side's own job was explicitly terminated) is released via `CreditSink::cancel_all`, wired into all three callers' own detagging-pump disconnect/terminate paths (final-review fix round of this plan) -- without it, `crush --pup` orphaned forever the instant a response held any nested stream nobody ever granted credit for.
* pup: a stream reached through a closure's captured variables -- directly or nested in a captured struct/list/dict/table -- is refused (it would consume the caller's stream, and the closure is written where nothing can follow it). Discovery never looks inside a stream's rows: a closure there is found by that row's own discovery when the row is sent, so it works, but scopes it captured are sent with the row as separate copies (no sharing with the rest of the value). Nested streams are also refused (clean error, not drained) in a native command's arguments and in a native command's non-stream (atomic) response -- both used to drain them.
* pup can't read back the type `binary_stream`: value_type_serializer.rs writes `ValueType::BinaryInputStream` as SimpleTypeKind 17 (BINARY_STREAM), but the deserializer's match has no arm for 17 and fails with "Unrecognised type" -- so a table/stream with a `binary_stream`-typed column (e.g. `seq 3 | select b={$("x" | $pup.to)} | $pup.to f`, then `$pup.from f`) is written fine but unreadable. Pre-existing, found by review of the nested-stream work. Repro: tests/pup_binary_stream_column_type_unreadable_bug.crush. Fix: add the `17 => ValueType::BinaryInputStream` arm (check the other SimpleTypeKind values for the same gap), then flip the test.
* pup: a stream referred to twice in one value is sent once (the far side gets one stream, read once between its references -- the same single-pass semantics as locally); one referred to from two different rows of a stream is refused. For a binary stream this relies on `BinaryReader::id` being shared by clones that share a cursor (ChannelReader, FileReader, MultiReader, PipeBinaryReader, OrphanAwareReader do); a new shared-cursor `BinaryReader` that keeps the default (fresh id per call) would be sent as two streams racing for its bytes -- tests/pup_shared_binary_stream_sent_once.crush.
* Pre-existing, found while testing nested streams: (a) a script whose variable still holds an unbounded stream (`$x := $(seq)`) never exits, even when the variable is in a closure's scope that has returned (`$var.unset` works); (b) `ChannelWriter` ignores a disconnected reader, so `seq | $pup.to | $pup.from | head 3` spins forever writing to nobody.
* Add support for external commands that are crush-native via pup serialization.
* Move proc as an external pup-native command
* A module command nested two or more directories below a root-level namespace
  (e.g. mymod/sub/x.crush, or a namespace merged into a root-used builtin's own
  nested subdirectory) cannot resolve any root builtin by bareword at all -- its
  compile scope's parent chain never reaches root, since an intermediate namespace's
  own calling/parent scope is itself None. Worse: if an external binary with the same
  name exists (e.g. echo), the bareword silently resolves to that external binary
  instead of erroring, rather than to the real builtin. Found incidentally while
  reviewing the namespace-merge/sibling-bareword work; pre-existing, not introduced
  by it, and doesn't affect the real procs native-command migration (no bareword
  builtin references there). Needs a known-failing golden repro per CLAUDE.md's own
  convention before it's fixed.
* A top-level module file and a file merged into a root-used namespace sharing the
  same name resolve to a different body from run to run, depending on HashMap
  iteration order in modules::declare -- e.g. top-level helper.crush vs.
  control/helper.crush, with a sibling bareword reference from within control
  returning one or the other roughly 50/50 across repeated runs. Same underlying
  class of bug the top-level sibling-bareword fix already addressed for a different
  pair of shapes, just not yet extended to this one. Found incidentally during the
  same review; pre-existing, not introduced by that work.
* Further shrink crush-lang's dependency footprint by moving the parser/lexer/
  lalrpop grammar out of it too (lalrpop + ~15 small transitive crates). Investigated
  and punted for now: crush-lang's own GlobalState holds a concrete Parser field
  constructed unconditionally in GlobalState::new(), and the parser is used directly
  throughout crush-lang's own REPL/execute/completion/highlight/validate modules
  (which moved into crush-lang, not crush, in the earlier split). Doing this for real
  means either reversing a chunk of that split or redesigning GlobalState to take an
  injected/trait-object parser -- a real architectural change, not a file move. The
  type-level separation (AST node types vs. lexer/grammar/parser-driver) is otherwise
  clean, so this is tractable whenever it's worth doing.
* `PATH_TEST_LOCK` exists as two separate `static`s -- one in
  `crush-lang/src/util/highlight.rs`, one in `crush-lang/src/completion/mod.rs` (plus
  a third, matching copy in `src/lang_tests/completion_tests.rs`) -- each guarding
  tests in its own file that mutate the real process `PATH` env var. Since they're
  different statics, a highlight test and a completion test can still run
  concurrently under `cargo test`'s default multi-threaded test runner and race on
  the same real `PATH`, intermittently flaking either side. Found (not introduced)
  during the native-command-hardening review round 1 -- pre-existing, confirmed
  neither of those two files is touched by that branch, so left unfixed here. The
  real fix: merge the two (three, counting the `src/lang_tests` copy) separate locks
  into one shared lock both files import and lock against.
* True error propagation for native external commands: a native command's own
  error -- whatever real distinction it had (a bad argument vs. a broken pipe vs.
  a genuine I/O failure vs. an internal panic) -- is always flattened to a plain
  message string before it crosses the wire (`write_native_response`/
  `write_native_response_minimal`'s `Outcome::Error(String)`), and the receiving
  side (`read_native_response` in `crush-lang/src/serialization/mod.rs`) always
  reconstructs it as one generic `command_error(msg)`, regardless of what it
  actually was. A caller doing `try { $io.ping ... } catch { |$e| ... }` can
  never distinguish failure kinds structurally, only by matching on message text.
  Native-procs/native-threads/native-ping's own `NativeError::is_broken_pipe()`
  already proves the *producing* side can tell these apart -- that information
  just doesn't survive the trip across the wire. Would need either a richer
  `Outcome::Error` wire shape (an error kind enum, not just a string) or at
  least a few well-known kinds (bad-argument/io/broken-pipe/internal) crush's
  own side can map back onto real `CrushErrorType` variants. Not investigated
  for a concrete design yet.
* Consider more setuid native commands following the native-procs/native-threads/
  native-ping pattern -- candidates: `chsh` (changing a user's own shell needs root
  to write /etc/passwd), `mount`/`umount` (need root or CAP_SYS_ADMIN). Not
  investigated yet -- noted as a direction, not scoped or designed.
* `try { <single bare cmd statement> } catch { ... }` doesn't invoke `catch` at all
  when the spawned external process exits nonzero -- `try`'s body apparently returns
  before the job's real exit status is known when it's the body's *only* statement,
  so the failure never reaches `catch` synchronously; it only surfaces later (if at
  all), racily, as an unrelated unsynchronized background-thread warning print (see
  `crush-async-print-threads-are-deliberate`). Adding a second, even-unreachable
  statement after the failing `cmd` call makes `catch` fire correctly every time --
  `tests/cmd_nonzero_exit_raises_external_command_error.crush`'s own `try` body
  already happens to have two statements, which is why it was never affected. Found
  incidentally while writing a regression test for
  `scripts/install.sh --install`'s `--root` sanity check (install-script
  hardening task); not specific to that script, a plain interpreter bug. See
  `tests/try_single_statement_cmd_body_failure_is_not_caught.crush`/`.crush.output`
  for the minimal repro (documents today's actual, wrong behavior so it stays green,
  per CLAUDE.md's "write a known-failing test immediately" convention -- not a fix).
* Warnings a `$users.me.do`/`$remote.exec` closure reports while pup is already
  producing a *streamed* value are silently lost: `execute::pup_to` only forwards
  warnings reported before its top-level `ok` outcome frame, and `serialize_writer`'s
  stream writers (`write_table_stream`/`write_binary_stream`) never write a mid-stream
  `Log` frame (the reading side, `read_pup_response`, already handles one). Fixing it
  needs the stream writers to interleave newly reported warnings between rows/chunks.
  Found while adding pup's top-level outcome frame (native-command error/log
  propagation plan, Tasks 13+14). See
  `tests/users_do_mid_stream_warnings_are_lost_bug.crush`/`.crush.status` for the
  repro (exits 7 only while the gap still reproduces; not a fix).
* `Scope::stack_trace` (`crush-lang/src/state/scope.rs`) unwraps `calling_scope`
  for `Block`/`Loop`/`Conditional` scopes, so it panics on such a scope with no
  calling scope. The runtime never builds one, but pup deserialization can (a
  crafted `UserScope` with `scope_type` block and no `calling`). No path is known
  that makes a deserialized scope a command's `context.scope` (where `with_trace`
  calls `stack_trace`) -- they only appear as closure envs, i.e. parents -- so it's
  unreachable today; returning the trace so far on `None` would make it robust.
  Found during the pup deserializer bounds sweep
  (`security-fix-deserializer-bounds-sweep-report.md`).
* A deserialized `Table` (pup `Arc<Table>::deserialize`) only has its rows' *width*
  checked against its columns, not each cell's type. A `TableInputStream` checks
  both on `recv` (`TableInputStream::validate`), but reading a `Table`
  (`TableReader`) checks nothing, so a crafted pup value can carry a column whose
  cells don't match its declared type. No builtin is known to panic on that (they
  match on the cell value), but it isn't audited; validating with
  `ct.cell_type.is(cell)` like `validate` does needs care, since `Value::materialize`
  may leave a materialized table's column types saying `table_input_stream`. Found
  during the same sweep.
* Defining a closure whose parameter default is a struct, list, dict, binary or
  table value (e.g. `$f := {|$x=$($struct.of a=1)| val $x}`) panics the whole
  process. Building the closure's signature string (`create_signature_string` ->
  `Parameter`'s `Display`) renders the default with `Value::repr`, and that
  function's `List`/`Dict`/`Binary`/`Struct`/`Empty`/table/stream arms are bare
  `panic!()`s (`crush-lang/src/value/mod.rs:174-188`). Those arms need a real
  rendering (or `Parameter` needs to fall back to `Display` for values with no
  literal syntax). Found during review of the pup deserializer bounds sweep;
  unrelated to it. See `tests/closure_with_struct_default_panics_bug.crush`/
  `.crush.status` for the repro (exits 101, a Rust panic, only while the bug
  reproduces; not a fix).
* `Scope::collect_internal` (behind `dump`/`dump_local`/`local_value_pairs`) still
  walks `parent` and `uses` one path at a time, with no memoization, so a scope
  reachable along several paths is visited once per path -- exponential in depth
  for a scope DAG, the same shape `do_exit`/`get` had before they were made to
  visit each scope once (`VisitedScopes` in `crush-lang/src/state/scope.rs`; see
  `tests/exit_from_deep_recursion.crush`). Not measured, but structurally the same
  walk. Fixing it isn't just adding a visited set: the walk's insertion order *is*
  its precedence (later inserts win), so it needs a decision about which visit of
  a repeated scope should count. (pup used to cap path counts at its wire
  boundary, `MAX_LINK_WALK`, but that was removed -- see
  `tests/pup_round_trips_closure_from_shallow_recursion.crush` -- so a crafted pup
  value can hand the runtime such a DAG directly too.)
* pup sends a closure's captured variables by name (see
  `crush-lang/src/serialization/capture.rs`), so a dynamic lookup through an alias
  made outside the closure (`$get := $var.get`, then `get "x"` inside it) isn't
  recognized and `x` isn't sent. Usually the far side then fails with "Unknown
  variable", but if the far side has something else by that name the lookup
  silently finds that instead: with `$get := $var.get; $seq := "user value"`,
  `get "seq"` gives "user value" locally, but `$users.me.do {get "seq"}` gives the
  far side's `seq` builtin. (`$var.*`, `eval`, `source` and `__current_scope__`
  written in the closure itself are recognized, and send everything.)
* `$remote.exec`/`$remote.pexec` terminate probably orphans the remote process
  against a real OpenSSH `sshd`. `run_remote` (src/builtins/remote.rs) handles
  `Terminate` with `channel.close()`, relying on the server to kill the remote
  `crush --pup` once the channel closes. Only the test fixture (ssh-service's
  `channel_close` handler) does that. For a non-pty session, stock `sshd` just closes
  the command's pipes, and a command that isn't writing (mid-`sleep`, say) never
  notices. So tests/pty_remote_exec_terminate_kills_remote_process.crush passes but
  can't catch the real-world orphan. Two client-side fixes for whoever picks this up:
  (1) send the SSH "signal" channel request (RFC 4254 6.9; OpenSSH 7.9+ honors it for
  a command session). libssh2 has `libssh2_channel_signal_ex`; the `ssh2`/`libssh2-sys`
  crates don't bind it today, but a small `extern "C"` declaration reaches it.
  (2) Leave the channel's stdin open instead of calling `send_eof()`, and have pup mode
  treat stdin EOF/hangup as "parent gone: terminate my own jobs and exit" (the same
  path `install_pup_shutdown` in src/main.rs uses for SIGTERM). That would also cover a
  `$users.me.do` whose crush dies before it can signal sudo.
* A backgrounded statement inside a closure body (`{sleep 2s &; ...}`,
  `{cmd sleep 2 &; ...}`) doesn't run in the background: the next statement only
  starts once it has finished, because `Closure::eval_inner` `join_job`s every
  non-last statement. At a script's top level the same `&` returns at once. See
  tests/closure_background_statement_blocks_next_bug.crush (exits 7 while the bug
  reproduces). Found while testing `$users.me.do` job control.
* `pause` on a `$users.me.do`/`users[...].do` job has gaps (see `control_child` in
  src/builtins/users.rs). (a) When sudo had to prompt for a password, it shares
  crush's foreground process group and nothing reaches the command: sudo ignores a
  `SIGTSTP` there, and a `SIGSTOP` would stop only sudo, so pause is a no-op.
  (b) Pause never reaches an external command the closure started (`cmd`, in its own
  process group): it stops the remote crush, not its children. A fix for (b) could
  have pup mode catch `SIGTSTP` (the relayed form) and pause its own jobs, the way
  `install_pup_shutdown` terminates them on SIGTERM. (a) needs sudo in a background
  group to be handed the terminal while it prompts, the way `cmd` does for foreground
  commands.
* Native commands (`crush-lang/src/command/native.rs`'s `wait_for_native_child`)
  signal only the child's own pid on terminate/pause, like `cmd` did before it switched
  to `killpg` (tests/cmd_terminate_kills_process_tree.crush). A native command that
  starts processes of its own would orphan them. Not checked whether any does.
* Closing the terminal of an interactive crush (crush dies from SIGHUP) orphans every
  `$users.me.do`/`users[...].do` job it was running. sudo, the `crush --pup` sudo runs,
  and any external command that closure started all keep running under pid 1. A plain
  `cmd sleep ... &` in the same session doesn't leak this way. Nothing reaches the
  `do` job's processes: crush just dies, sudo is in a process group of its own (or,
  having prompted for a password, runs the command in a session of its own on its pty),
  so the terminal's SIGHUP never gets there. See
  tests/pty_users_do_orphaned_on_terminal_hangup_bug.crush (exits 7 while the bug
  reproduces). Fix direction (2) of the `$remote.exec`/OpenSSH entry above fixes this
  too: pup mode treating stdin EOF/hangup as "parent gone, terminate my own jobs and
  exit". Alternatively, crush could terminate its own jobs on SIGHUP before dying.
* `$users.me.do`/`users[...].do` has no safe way to be tested in a sandbox with no
  resolvable user account (no NSS/Directory Services entry for the running uid, so
  even `sudo -u "$(whoami)"` fails with "you do not exist in the passwd database"
  before `do` ever gets a chance to run) -- this blocked real end-to-end verification
  of several `do`-specific fixes during the pup pull-based flow control work (see the
  entry below). `$remote.exec` shares all the same pup-level flow-control code and
  already has a safe, hermetic test path (the local `ssh-service` fixture, no real
  system account needed), which covers most of the shared logic -- but `do`'s own
  sudo-spawning/signal/thread-tagging code still has no equivalent. Worth figuring
  out: a fake `sudo` on `PATH` for tests (execs the command directly, or relays
  signals, without real privilege escalation) would let this run in any sandbox,
  the same spirit as the existing `CRUSH_TEST_DISABLE_DO_SIGNALS` test-only escape
  hatch.
* The pup pull-based flow control plan (crush.proto's StreamControl/JobControl,
  stream_mux.rs's Dispatcher/Credit, do/pup_inner/$remote.exec's long-lived credited
  pipes) was fully implemented and reviewed across 8 tasks plus 3 final-review fix
  rounds, but every do/sudo-dependent test (Tasks 4-6, and do's own wire-only job
  control path) was only ever verified by code reading or Rust-level unit tests in
  this session's own sandbox, never by a real end-to-end run: this sandbox's own uid
  has no NSS passwd entry at all, so `sudo` refuses to run for any target.
  **Run `cargo build && cargo test --no-fail-fast` in an environment with working
  sudo/NSS before trusting any `users_do_*.crush`/`pty_users_do_*.crush` test's
  result.** `$remote.exec`'s ssh-service-fixture tests don't have this limitation and
  were genuinely run throughout.
* Smaller items deferred out of that same plan, not yet acted on:
  - A credited reader still accepts a top-level Table/Binary header (instead of the
    Value header do/$remote.exec always send) and would queue it unbounded -- cheap
    hardening would reject a Table/Binary header while credited.
  - No dedicated test exercises a credit violation specifically through $remote.exec
    (the underlying mechanisms are each tested elsewhere).
  - A wire JobControl{terminate} arriving at pup_inner before the job it targets
    exists could be lost -- there's a sticky flag for credit (Credit::terminated) but
    none for jobs.
  - TopTable's lazily-started dispatcher means `request_finish` can briefly wait on
    the reader thread until the first nested stream appears -- unreachable with
    same-version peers, only a concern for a non-conforming/older $remote.exec peer.
  - Credit ledger entries leak for a stream registered but never pumped (low
    severity, bounded by the exchange's own lifetime); `Credit::grant_credit`/`forget`
    wake every waiter via notify_all (a throughput cost, not a correctness issue).
* Fixed (the crash; the underlying stack-depth ceiling itself is not lifted, by
  design -- see below): a left-nested chain of binary-operator/method calls
  (`1+1+1+...`, since `+` desugars to repeated `.__add__`) used to overflow the stack
  around a couple hundred terms, in the recursive compile/eval of that same
  left-nested AST shape -- plain, non-tail recursion with no elimination, one stack
  frame per chain level (`crush-lang/src/value/value_definition.rs`'s
  `ValueDefinition::GetAttr::eval`, `crush-lang/src/ast/node.rs`'s
  `JobNode`/`JobListNode::compile`). Found while fixing the exponential-time
  validation bug in tests/validate_long_operator_chain_does_not_blow_up.crush --
  that fix (memoizing `checks::job_output_type` on `TypeEnv`) made a chain long
  enough to hit this overflow reachable in practice for the first time, where
  before it would have taken longer than anyone would wait for anyway.
  Fixed by rejecting anything nesting deeper than 64 levels with a clean,
  compile-time error instead of letting compile/validate/eval ever recurse into
  it -- `crush-lang/src/ast/mod.rs`'s `check_nesting_depth`/`MAX_NESTING_DEPTH`,
  called once from `Parser::parse` right after parsing, before `.compile()` ever
  runs (see that function's own doc comment for why checking the raw parse tree
  once, there, is sufficient to also bound compile/validate/eval downstream, and
  exactly what "one level" counts as). Deliberately the cheap fix, not the
  general one: a script that legitimately needs more than ~64 levels of real
  nesting (not just reachable by scripted generation) still can't run -- rewriting
  the actual recursive compile/eval functions as iterative, explicit-work-stack
  algorithms would lift the ceiling entirely, but is a substantially larger,
  riskier change to code this central, and wasn't judged worth it for a case this
  unlikely to occur legitimately. Regression test:
  tests/deeply_nested_expression_is_a_clean_error.crush (+ matching
  `.crush.status`, since parse-time failure can't be caught by an in-script
  try/catch).
* `trust-dns-client`/`trust-dns-proto` (0.23.2, used by `src/builtins/dns.rs`'s `$dns`
  command) are at their final-ever published version -- that project renamed itself to
  `hickory-dns` and stopped publishing under the old name. Not yet migrated: this
  isn't a drop-in rename. `dns.rs` uses the fully synchronous API (`SyncClient`,
  `ClientConnection`, `TcpClientConnection`, `UdpClientConnection`); `hickory-client`
  (the direct successor, 0.25.2) is async-only, with no sync client at all, and its
  own 0.26 line has already folded it into a not-yet-stable `hickory-net` crate, with
  hickory-client's own maintainers saying no further releases of it are expected.
  Migrating now would mean either rewriting dns.rs's query code to run under a Tokio
  runtime (crush's builtin dispatch isn't async-aware) onto a crate that's itself
  already being superseded again, or waiting for hickory-net to stabilize and
  migrating once, or finding a different crate that still offers a sync DNS client
  (not checked). trust-dns-client isn't yanked and still works fine as-is; held off on
  this specifically rather than rewrite working DNS code on an uncertain target.
* `do`/`$remote.exec`'s pup version handshake (`negotiate_as_initiator`, in
  `src/builtins/users.rs`'s `r#do` and `src/builtins/remote.rs`'s `run_remote`) still
  runs synchronously, before either function's job-control/termination-watching
  machinery is set up, so a `terminate` arriving during a slow or stuck handshake isn't
  acted on until the handshake itself returns. The pup versioning plan's Task 7 fixed
  exactly this for native commands (`NativeCommand::eval` runs its handshake on a
  background thread raced against the job's control channel via `wait_with_control`),
  but `do`/`$remote.exec` were never revisited the same way. Judged acceptable to ship
  in that plan's final review: `do` always negotiates with itself over a fast local
  pipe, and `$remote.exec`'s own preceding SSH connect/auth already has the same
  non-responsiveness, so this doesn't materially widen anything -- but it's a real
  inconsistency worth fixing the same way Task 7 did.
* Consider giving `struct` a full signature instead of just a bag of named
  values -- essentially making it a `table` with exactly one row: declared
  column names, types, and ordering, the same metadata a `table`'s own
  `ColumnType`s already carry, reused for a single-row shape. Would let
  struct-typed values be checked/completed the same way table columns already
  are (e.g. a command's `#[signature]`-declared struct argument could reject
  an unknown or mistyped field before running, the same way bad arguments do
  today), and could unify some of the current `Struct`/`Table` code that
  already treats them as closely related (see `crush-lang/src/data/struct.rs`
  vs `data/table.rs`). Not investigated: how much of today's `Struct` API
  (dynamic field addition, structural rather than nominal typing in places)
  would need to change, and whether every existing use of `struct` actually
  wants a fixed schema rather than today's open-ended bag.
* Consider unifying `crush-lang` and `crush-restricted-lang`'s codebases via
  feature flags instead of two independently-maintained implementations.
  `crush-restricted-lang` exists specifically to minimize the attack surface
  of setuid-eligible native-command binaries (see its own `Cargo.toml` doc
  comment) by hand-duplicating a minimal subset of `Value`, serialization,
  and the wire protocol rather than depending on `crush-lang`'s own, much
  heavier versions of the same things. The pup versioning/compression plan
  (see `docs/superpowers/specs/2026-12-05-pup-versioning-and-compression-design.md`)
  had to add the *same* new wire messages independently to both crates' own
  `.proto` files and keep their field numbers in sync by hand, caught only by
  `crush-restricted-lang/tests/wire_compatibility.rs`'s cross-implementation
  round-trip tests -- a real, recurring cost, and a real risk of silent
  divergence if that test suite ever missed a case. The alternative: compile
  `crush-lang`'s own `Value`/serialization code *twice*, once normally and
  once under a `restricted`-style feature flag that strips out everything
  `crush-restricted-lang` doesn't want (every variant/dependency beyond its
  current minimal allowlist), so there is exactly one implementation instead
  of two kept in sync by convention and tests. Trade-off, not yet weighed:
  the separation between "what a setuid binary links" and "what it doesn't"
  would live in `#[cfg(feature = ...)]` attributes scattered through one
  shared codebase instead of being structurally enforced by two separate
  crates with two separate dependency lists -- a compile-time feature-flag
  mistake (forgetting to gate something new) is a different, and arguably
  easier to miss, failure mode than today's forgetting-to-duplicate-it-by-hand
  one. Not investigated: how cleanly crush-lang's actual `Value` enum (and
  its dependents, including the proc-macro-generated code `signature`
  produces) could be split along a restricted/full feature boundary, and
  whether that boundary can be made to fail loudly (a compile error) rather
  than silently (an unflagged new variant quietly available in restricted
  mode) if someone adds a new case without thinking about it.
