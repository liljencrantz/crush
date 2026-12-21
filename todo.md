# Todo

* Allow `$self` in method parameter defaults (needs the class to exist before its methods,
  e.g. write-once member slots)
* $pbuf.from/to command that takes a protobuf definition and uses it to deserialize protobuf data
* $avro.from/to command that deserializes avro data
* $xml.from/to codec pair, alongside the existing json/yaml/toml/csv ones in src/builtins/io -- draft design with open questions in docs/superpowers/specs/2026-12-14-xml-codec-design.md
* Support __str__ method for string rendering
* Ctrl-Z on a foreground `cmd` nested inside a block (`{ { cmd sleep 100 } }`) hangs
  the interactive session: the prompt never comes back. Inside a block, `cmd` doesn't
  get the terminal (`use_tty` is false), so it hands its stdout back as a
  `binary_stream` and the outermost job's `Job::eval` waits for the pretty-printer to
  drain it (`wait_for_stream`, listening only on *that* job's own control channel).
  Ctrl-Z reaches crush's SIGTSTP handler, which pauses `current_job()` -- the
  *innermost* job -- so the external process really does stop, but nothing ever tells
  the outermost job, and its printer-drain wait never returns. Fix is a design choice:
  either Ctrl-Z pauses the outermost foreground job (pausing it already reaches every
  descendant), or the printer-drain wait also reacts to a nested job being paused.
  Repro: `tests/pty_ctrl_z_nested_cmd_then_bg_signal_shows_terminated.crush` (fails
  every time). Bisected: passed until `6c8e18ad` (rustyline -> reedline swap), after
  which a Ctrl-Z typed at the prompt no longer reached the still-running job;
  `c2c21e32` (printer-completion wait extended to binary streams) then turned that into
  the hang above. (Its former sibling in this entry,
  `tests/pty_terminate_and_signal_external_job.crush`, was a test bug, not a crush one
  -- it hardcoded job ids, which aren't deterministic; fixed, along with every other
  test doing the same -- see "Job ids" in `tests/pty_test_helpers.crush`.)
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
* Fix help messages in dbus connections
* Codec output of raw bytes: `$json.to`, `$yaml.to`, `$toml.to`, `$csv.to` (and `grpc`
  string fields) write a string's raw bytes (`\yHH`, see "Raw bytes" in
  docs/language_reference.md) as the reserved private-use characters U+10FF80..U+10FFFF
  they're stored as, i.e. as valid but meaningless UTF-8. Decide per format: an error,
  an escape the format itself has (e.g. JSON has none for bytes), or the raw bytes
  (which makes the output invalid UTF-8).
* Raw bytes not yet preserved at a few boundaries, each still lossy or skipping:
  `$systemd.journal`'s record fields (the `systemd` crate's `JournalRecord` is already
  a lossy `String` map), group names and other `sysinfo`-sourced text, `nix`'s
  `User::name`, module/namespace names under the module directories (a non-UTF-8 name
  is skipped), and error messages built with `Path::display()`. In the interactive
  session, output routed through reedline's external printer shows the reserved
  characters rather than the raw bytes (reedline takes a `String`).
* $binary_stream.pipe
* Binary literals: single-quoted literals (`'...'`) are a parse error reserved for them
  (`Token::SingleQuoted` still lexes the span). Decide the syntax inside the quotes
  (`\xHH` for any byte, plain ASCII as itself?) and make them produce a `binary`.
* A quoted string in an argument that isn't declared as a path (e.g. a plain `Text`) gets
  no file completion, even when the user is clearly typing a path. Path arguments (a
  `PathBuf`/`Files` signature type or `#[file_completion]`) complete files, quoted or not.
* Static validation pass: close the open gaps in docs/static_validation_limitations.md (missing-required-parameter check, quadratic validation cost, ...)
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
  Found during the pup deserializer bounds sweep.
* A deserialized `Table` (pup `Arc<Table>::deserialize`) only has its rows' *width*
  checked against its columns, not each cell's type. A `TableInputStream` checks
  both on `recv` (`TableInputStream::validate`), but reading a `Table`
  (`TableReader`) checks nothing, so a crafted pup value can carry a column whose
  cells don't match its declared type. No builtin is known to panic on that (they
  match on the cell value), but it isn't audited; validating with
  `ct.cell_type.is(cell)` like `validate` does needs care, since `Value::materialize`
  may leave a materialized table's column types saying `table_input_stream`. Found
  during the same sweep.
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
  reproduces). Fix direction: pup mode could treat stdin EOF/hangup as "parent gone:
  terminate my own jobs and exit" (today `pup_inner`'s disconnect handler in
  crush-lang/src/execute.rs only cancels stream credit). Alternatively, crush could
  terminate its own jobs on SIGHUP before dying.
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
* `trust-dns-client`/`trust-dns-proto` (0.23.2, used by `native-dns/src/lib.rs`'s `$dns.query`/
  `$dns.query_reverse`, and by the `dns-service` test fixture) are at their final-ever published version -- that project renamed itself to
  `hickory-dns` and stopped publishing under the old name. Not yet migrated: this
  isn't a drop-in rename. `native-dns` uses the fully synchronous API (`SyncClient`,
  `ClientConnection`, `TcpClientConnection`, `UdpClientConnection`); `hickory-client`
  (the direct successor, 0.25.2) is async-only, with no sync client at all, and its
  own 0.26 line has already folded it into a not-yet-stable `hickory-net` crate, with
  hickory-client's own maintainers saying no further releases of it are expected.
  Migrating now would mean either rewriting native-dns's query code to run under a Tokio
  runtime onto a crate that's itself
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
* Evaluate making bare `$dict` mean `Dict(Any, Any)` (any dict) instead of today's
  `Dict(Empty, Empty)`, which makes `|$d: $dict|` reject every non-empty dict. Bare
  `$struct` now accepts every struct simply because it requires nothing
  (docs/superpowers/specs/2026-12-16-struct-signatures-design.md). Another option, for
  more consistency: disallow unparametrized structs altogether.
* The static checker never checks closure-call arguments against the closure's
  parameter types: `$f := {|$p: $integer| $p}; $f "hello"` validates and only fails at
  runtime.
* Other keywords can't be used as named-argument names in expression mode:
  `$struct.of(match=1)` is a parse error. (`class` and `mixin` are handled.)
* Strict rejection of unknown members on struct types is planned next: `.name` reads,
  `[]` via `__getitem__`, and assignment via `__setattr__`/`__setitem__` on a struct
  type that doesn't declare the member. When that is done, depth-truncated derived
  struct types (past 100 levels) must become `Any` rather than an empty struct.
* Dropping a struct nested about 20000 levels deep overflows the stack in the
  recursive `Drop` (pre-existing).
* Struct `PartialEq` ignores class/kind: `$($point.new 1.0 2.0) == $($struct.of x=1.0
  y=2.0)` is true. An instance of a class should probably only equal another instance
  of the same class.
* Diamond mixins fail: if mixins `$a_mixin` and `$b_mixin` both include `$base`,
  `class mixins=[$a_mixin $b_mixin]` errors "member `hello` is defined by both mixin 1
  and mixin 2". Dedupe inherited members by identity (the same member reached through
  two mixins) before reporting a conflict.
* A closure whose parameter is annotated with a huge derived type (`|$v: $(typeof
  $big)|`, e.g. the type of a DAG of structs sharing members) builds its signature
  string eagerly at creation, rendering the whole type: exponential for such a DAG.
  Error messages render types with `ValueType::brief`; help text still uses `Display`.
* Consider declared types for scope variables (a variable keeps its declared type
  across reassignment). Today a reassignment must match the current value's type; only
  an instance's declared class fields are typed by their declaration.
* Class field types can't refer to `$self` yet: `$next: $(one_of $self $empty)` should
  work (today: "Unknown variable `self`", since field types are evaluated before the
  class exists; see `tests/class_self_reference.crush`). A *method* parameter already
  can (`|$n: $(one_of $self $empty)|`, since `one_of` accepts a class via
  `Value::as_type`), and so can a field typed with another, already-defined class
  (`tests/class_as_type.crush`).
* Make structural typing work with primitive types. Today a struct type / class pattern only matches
  structs: a value like a string or an integer never satisfies a type that asks for members (e.g. a
  class pattern requiring a `len` method), even when the value's type has those methods. One possible
  approach: make primitive types into object instances, i.e. have each primitive type behave as a
  class whose instances are the primitive values, so its methods are members a pattern can match.
* `repr` of a list or dict loses sharing: two references to one list read back as two separate,
  equal lists (and a list or dict that contains itself has no `repr` at all). A DAG of shared lists
  is also written out in full along every path, so its `repr` can be exponentially long.
* Validation can't check a member access on a variable holding a type (`$t := $list; $t.nosuch`):
  it only knows the variable is some `type`, so the error comes at runtime. It could still report a
  member that no builtin type has.
- Glob completion ignores escaped wildcards: `completion/parse.rs` builds `LastArgument::Glob(unescape_partial(...))`
  instead of using `unescape_glob_literal`, so completing `./a\**` offers `aXb1` too. The `LastArgument::Glob`
  arm also reports completions at position 0 and inserts suffixes (e.g. a `*` from a file name) unescaped.
* `#[content]` (signature macro) should only be allowed on a `BinaryInput` (alone, `Vec` or `Option`) and
  always be rejected next to `#[file_completion]`/`#[directories_only]`/`#[executable]`; today the guard is
  skipped for every path-typed field, so those combinations compile silently.
