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
* pup serialization is now incremental for the simple case -- a *top-level* table_input_stream/binary_stream value, not one nested inside a struct field, table cell, etc. (still out of scope; those still go through Value::materialize's existing eager, read-everything-first handling, and error out exactly as before if they contain a stream). See src/lang/serialization/mod.rs's own doc comments (serialize_writer/deserialize_reader, the StreamHeader/TableStreamFrame/BinaryStreamFrame framing in crush.proto) and the new TableInputStream::with_producer/BinaryReader::set_producer generalization in src/lang/pipe.rs/src/lang/data/binary.rs. execute::pup's own output (used by both `sudo`/users.rs's `do` and $remote.exec/$remote.pexec) and users.rs's `do` input side both use this now, confirmed end to end with a genuinely unbounded producer (`$users.me.do {schedule 1s}`, read incrementally via `| head`). Remaining gap: src/builtins/remote.rs's own `run_remote` (the SSH path) only updated to speak the new framing correctly -- it still buffers the whole SSH response into memory before decoding (its own polling loop, interleaved with job-control messages, isn't a plain `Read` `deserialize_reader` can be handed directly) -- making that genuinely incremental too is a separate follow-up.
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
* Serializing a struct that contains itself (`$s := $(class); $s.self = $s;
  val $s | $pup.to f`) deadlocks forever with no CPU use, instead of serializing
  it -- the pup serializer itself handles such cycles (`with_id`), but
  `build_serialized_value` calls `Value::materialize` first, and
  `Struct::materialize` (`crush-lang/src/data/struct.rs`) takes the struct's own
  lock (`struct.rs:219`) and then, still holding it, materializes every member
  (`struct.rs:227`), so the `self` member re-locks it.
  Materializing a member cycle also needs to preserve the cycle rather than
  recursing forever once the lock is no longer held. Pre-existing; found during
  review of the pup deserializer bounds sweep. See
  `tests/pup_self_referential_struct_deadlock_bug.crush` for the repro (passes only
  while the hang still reproduces, bounded by `timeout`; not a fix).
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
* `Scope::do_exit` (through `parent` *and* `calling`) and `Scope::get` (through
  `parent` and `uses`) walk the scope graph one path at a time, with no memoization,
  so a scope reachable along several paths is visited once per path -- exponential
  in depth for a scope DAG. The runtime builds such DAGs by itself, no pup needed: a
  closure created n calls deep in an ordinary recursion
  (`$rec := {|$n| if ($n == 0) { val {|| "deep"} } else { $rec ($n - 1) } }`) has
  each call's calling scope be the caller's `if` block, whose parent and calling
  scope are both the caller's call scope; built directly with `Scope::create_child`,
  `do_exit` on that shape took 114ms at 10 levels and didn't finish in 60s at 20.
  The fix is to make those walks visit each scope once. (pup used to cap path counts
  at its wire boundary, `MAX_LINK_WALK`, but that refused honest closures from 7
  levels deep while leaving the runtime cost reachable without pup, so it was
  removed -- see `tests/pup_round_trips_closure_from_shallow_recursion.crush`. A
  crafted pup value can therefore now hand the runtime such a DAG directly too.)
* pup loses sharing between structs, and its output is exponential in the value's
  size for a shared struct DAG (20 levels of `$($struct.of x=$n y=$n)` write 57 MB).
  `build_serialized_value` calls `Value::materialize` first, and `Struct::materialize`
  (`crush-lang/src/data/struct.rs`) copies every member struct, so a struct held in two
  fields comes back as two unrelated structs. The pup format already shares elements
  (`SerializationState::with_id`); materialize needs to preserve identity (likely the
  same fix as the self-referential struct deadlock above). Found during the pup
  writer/reader symmetry fix. See `tests/pup_shared_struct_is_unshared_bug.crush`
  (passes only while the bug reproduces; not a fix).
