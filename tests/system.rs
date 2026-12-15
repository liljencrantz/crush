use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use test_finder::test_finder;
use ctor::{ctor, dtor};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

/// Every system test's budget for actually finishing. `run_system_test` used to run the
/// child via `Command::output()`, which waits forever -- fine for a script that's just
/// wrong, but a script that *hangs* (a real deadlock, not a bug in this specific test)
/// took the whole suite and CI down with it. `test_join_large_stream_does_not_deadlock`
/// used to work around that with its own bespoke, non-auto-discovered test outside
/// tests/*.crush + test_finder!() entirely; this timeout is what let that one-off be
/// deleted and its script (see tests/join_large_stream_deadlock.crush) become a normal,
/// auto-discovered golden test like every other one -- the regular mechanism adapted to
/// cover this case, rather than another special case added alongside it.
///
/// Raised from the original 30s: the pty_remote_*/ssh-related tests' own internal
/// retry budgets (tests/pty_test_helpers.crush, tests/pty_remote_*.crush) were bumped
/// to tolerate real contention over the single, non-scalable ssh-service fixture they
/// all share (confirmed: that contention, not a timeout being merely "too tight", is
/// what made them flake under this suite's own default parallelism -- see the git
/// history on this change). A single one of those scripts can now legitimately use up
/// to ~30s of its own internal waiting before even reaching its final assertion; this
/// outer ceiling has to clear that with real margin left over for everything else the
/// script does, or it starts firing *before* the inner retry budget ever gets to,
/// turning a would-be clean assertion failure into this constant's own "likely a hang"
/// panic instead -- a strictly worse failure mode this change is specifically meant to
/// stop reintroducing, not just move the goalposts on.
const TEST_TIMEOUT: Duration = Duration::from_secs(90);

fn drain_to_string(mut pipe: impl std::io::Read) -> String {
    let mut buf = String::new();
    let _ = pipe.read_to_string(&mut buf);
    buf
}

/// Whether `name` needs `XDG_CONFIG_HOME` set for *its own* process (the outer,
/// `run_system_test`-spawned one -- not a nested `cmd $crush_bin ...` session that
/// already sets its own), before module discovery runs at its own startup (module
/// discovery only ever runs once, at process startup; a script can't retroactively
/// enable it for the process already running it, see `HOST_NATIVE_XDG_CONFIG_HOME`'s
/// own doc comment for the full story).
///
/// Computed from each script's own source text rather than a hand-maintained
/// allowlist: every script that calls `$host.procs`, `$host.threads`, `$host.battery`,
/// `$systemd.journal`, `$dns.query`/`$dns.query_reverse` or the test-only `$test.fault` (see
/// `host_native_xdg_config_home`) directly, or
/// `source`s `tests/pty_test_helpers.crush` (whether or not it actually calls that
/// file's `pty_child_pid`, which does), needs this. The `source` case isn't optional
/// for a script that merely defines-but-never-calls `pty_child_pid`: `$host` already
/// exists as a real, statically-known builtin namespace in this test binary (host.rs's
/// own `declare()` still declares `name`/`uptime`/`memory`/`battery`/`os`/`cpu`/
/// `signal`), so referencing `$host.procs`/`$host.threads` anywhere in a sourced file
/// is eagerly validated against that known namespace at compile time -- regardless of
/// whether the closure referencing it is ever actually invoked -- and fails validation
/// with "Missing field procs in value of type scope" (or the same for `threads`)
/// unless this process's own `$host` already has that name merged in by the time that
/// validation runs. Confirmed directly: an earlier, hand-maintained version of this
/// allowlist only covered scripts that actually *called* `pty_child_pid`, and every
/// other script that merely `source`d the helper file (including the helper file
/// itself, auto-discovered as its own test) failed for exactly this reason once the
/// helper switched from a never-resolving `$host_native.procs` (quietly left
/// unvalidated, since `$host_native` itself was never a known namespace to eagerly
/// validate anything against) to the real, now-resolvable `$host.procs`.
///
/// crush's module system merges a module-discovered namespace into an existing
/// builtin one of the same name per child name, rather than shadowing the whole thing
/// outright (see crush-lang/src/modules.rs's own `merge_into_existing_namespace`), and
/// neither `procs` nor `threads` collides with any of `$host`'s own existing members,
/// so both merge in cleanly and resolve as real native commands once this is set.
///
/// Not a blanket default for every test, still: enabling module discovery at all
/// (even where nothing it discovers collides with anything) is reported via
/// `global_state.warn_always`, which unconditionally adds one entry to
/// `$crush.warn.list` at startup regardless of run mode -- harmless for every test
/// here, but it would silently break `tests/warnings.crush`'s own exact-count
/// assertions (and similar exact-count checks elsewhere) if applied to every test
/// process instead of just the ones that actually need it.
fn test_needs_host_native_xdg_config(path: &Path) -> bool {
    if path.file_name().and_then(|f| f.to_str()) == Some("pty_test_helpers.crush") {
        return true;
    }
    match fs::read_to_string(path) {
        Ok(contents) => {
            contents.contains("$host.procs")
                || contents.contains("$host.threads")
                || contents.contains("$host.battery")
                || contents.contains("$systemd.journal")
                || contents.contains("$test.fault")
                || contents.contains("$test.shape")
                || contents.contains("$dns.query")
                || contents.contains("source tests/pty_test_helpers.crush")
        }
        Err(_) => false,
    }
}

/// Whether `name` needs `do`'s own real-OS-signal path disabled for its
/// process (see `src/builtins/users.rs`'s `send_signal`/
/// `signals_disabled_for_test`) -- set for exactly one test,
/// tests/users_do_terminate_wire_only_without_signal_delivery.crush, which
/// exists to prove the wire-only `JobControl` message path (Task 5 Step 8b
/// of the pup pull-based flow control plan) is sufficient *by itself* to
/// terminate a remote `do` closure. Without this, that test (same-user,
/// since this project has no real fixture for the actual cross-user target
/// scenario) couldn't tell "the real OS signal did it" apart from "the wire
/// message did it", since both would otherwise fire together.
fn test_needs_do_signals_disabled(path: &Path) -> bool {
    path.file_name().and_then(|f| f.to_str()) == Some("users_do_terminate_wire_only_without_signal_delivery.crush")
}

fn run_system_test(name: &Path) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_crush"));
    command.args(&[name.to_str().unwrap()]);
    if test_needs_host_native_xdg_config(name) {
        let xdg = std::env::var("HOST_NATIVE_XDG_CONFIG_HOME")
            .expect("HOST_NATIVE_XDG_CONFIG_HOME should have been set by start_test_servers");
        command.env("XDG_CONFIG_HOME", xdg);
    }
    if test_needs_do_signals_disabled(name) {
        command.env("CRUSH_TEST_DISABLE_DO_SIGNALS", "1");
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to execute process");

    // Drain stdout/stderr on their own threads, concurrently with the wait loop below,
    // not just after it: the OS pipe buffer is small (order 64KB), and a child that
    // fills it (test_help_rendering's generate_docs.crush, printing every builtin's
    // full help text, easily does) blocks trying to write more with nothing reading --
    // try_wait() below would then just spin seeing "still running" until the timeout
    // killed it, misreporting an ordinary slow-but-fine test as a hang. This is exactly
    // the kind of "must drain concurrently or deadlock" bug this whole test suite exists
    // to catch in crush itself; the harness can't be the one committing it.
    let stdout_pipe = child.stdout.take().expect("stdout was piped");
    let stderr_pipe = child.stderr.take().expect("stderr was piped");
    let stdout_reader = std::thread::spawn(move || drain_to_string(stdout_pipe));
    let stderr_reader = std::thread::spawn(move || drain_to_string(stderr_pipe));

    let deadline = std::time::Instant::now() + TEST_TIMEOUT;
    let status = loop {
        match child.try_wait().expect("failed to poll child") {
            Some(status) => break status,
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                let stdout = stdout_reader.join().unwrap_or_default();
                let stderr = stderr_reader.join().unwrap_or_default();
                panic!(
                    "crush did not finish running {} within {:?} -- likely a hang, not \
                     just a slow machine.\nStdout so far:\n{}\nStderr so far:\n{}",
                    name.to_str().unwrap(),
                    TEST_TIMEOUT,
                    stdout,
                    stderr,
                );
            }
        }
    };

    // The child has already exited, so both reader threads are at (or immediately
    // reaching) EOF -- this is not an extra wait on top of the loop above.
    let actual_string = stdout_reader.join().expect("stdout reader thread panicked");
    let stderr = stderr_reader.join().expect("stderr reader thread panicked");

    let status_name = name.with_extension("crush.status");
    let expected_status: i32 = match fs::read_to_string(&status_name) {
        Ok(s) => s.trim().parse::<i32>().unwrap_or_else(|_| {
            panic!(
                "failed to parse expected exit status from {}: {:?}",
                status_name.to_str().unwrap(),
                s
            )
        }),
        Err(_) => 0,
    };
    assert_eq!(
        status.code(),
        Some(expected_status),
        "Wrong exit status while running file {}. Expected {}, got {:?}.\nStdout:\n{}\nStderr:\n{}",
        name.to_str().unwrap(),
        expected_status,
        status.code(),
        actual_string,
        stderr,
    );

    // A test with no .crush.output file skips the output comparison entirely -- it's
    // only checking the exit status (via a .crush.status file, or the default-0 check
    // above).
    let output_name = name.with_extension("crush.output");
    let expected_output = match fs::read_to_string(&output_name) {
        Ok(s) => s,
        Err(_) => return,
    };
    let expected_lines = expected_output.lines().collect::<Vec<&str>>();
    let actual_lines = actual_string.lines().collect::<Vec<&str>>();

    for (idx, (expected, actual)) in expected_lines.iter().zip(actual_lines.iter()).enumerate() {
        assert_eq!(
            actual,
            expected,
            "Error on line {} of output while running file {}.",
            idx+1,
            name.to_str().unwrap()
        );
    }

    // The loop above only compares the overlapping prefix, via zip(), so it can't by
    // itself catch a run that produces a different number of lines than expected (e.g.
    // one that now errors out partway through and produces fewer lines, or that emits
    // unexpected trailing output). Check the lengths too.
    assert_eq!(
        actual_lines.len(),
        expected_lines.len(),
        "Wrong number of output lines while running file {}. Expected {} lines, got {}.\n\
         Expected output:\n{}\nActual output:\n{}",
        name.to_str().unwrap(),
        expected_lines.len(),
        actual_lines.len(),
        expected_output,
        actual_string,
    );
}

// dns-service/grpc-service/ssh-service are started once, here, before any test runs --
// not per-test the way they used to be -- so that tests/dns_query.crush,
// tests/grpc_mirror.crush, and tests/ssh_exec*.crush can be plain, auto-discovered
// tests/*.crush golden files with no custom Rust wiring of their own, exactly like
// every other system test. `#[ctor]`/`#[dtor]` (not a plain #[test] fn) are the only
// hook Rust's test harness offers for "run once before/after every test in this
// binary" -- test_finder!()-generated tests have no body of their own to start a
// server from, and cargo test's own generated `main()` isn't something this crate can
// edit. All three servers bind an OS-assigned port (so several instances -- e.g.
// concurrent `cargo test` runs -- never collide over the same port) and announce it as
// the first line of their own stdout; see spawn_and_read_port below for how that's
// turned into DNS_PORT/GRPC_PORT/SSHD_PORT for test scripts to read via
// `crush:env[...]`. ssh-service additionally uses a fixed, committed host key (see its
// own src/main.rs for why that's safe here) so the known_hosts fixtures the ssh_exec*
// tests verify against can stay plain, self-contained literals.
static TEST_SERVERS: OnceLock<Mutex<Vec<Child>>> = OnceLock::new();

/// Spawns `path` with its stdout piped, and blocks until it writes its first line --
/// by convention (see each of dns-service/grpc-service/ssh-service's own src/main.rs)
/// that line is the port number it bound to, printed right after binding and before
/// accepting any connections, so this doubles as both "read the chosen port" and "wait
/// for the server to be ready" -- no separate polling loop needed. None of the three
/// ever write anything else to stdout afterward, so it's safe to stop reading right
/// after this one line.
fn spawn_and_read_port(path: &str, extra_args: &[&str]) -> (Child, u16) {
    let mut child = Command::new(path)
        .args(extra_args)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("Failed to start {}: {}", path, e));

    let stdout = child.stdout.take().expect("child was spawned with a piped stdout");
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .unwrap_or_else(|e| panic!("failed to read the port {} announced on stdout: {}", path, e));
    let port: u16 = line.trim().parse().unwrap_or_else(|_| {
        panic!(
            "expected {} to announce its bound port as the first line of stdout, got {:?}",
            path, line
        )
    });

    (child, port)
}

// dns-service/grpc-service/ssh-service are workspace members with their own [[bin]]
// targets, not dependencies of this crate -- so unlike `crush` itself, Cargo has no
// CARGO_BIN_EXE_<name> env var for them (that mechanism only covers binaries of the
// *current* package), and neither `cargo test --workspace` nor `cargo llvm-cov
// --workspace` builds them on their own: both restrict target selection to test
// harnesses (`cargo test`'s underlying invocation passes `--tests`), so a package with
// only a plain `[[bin]]` and no tests of its own is never built as a side effect.
//
// So this builds them itself, once, on demand, with an explicit `cargo build -p ...`
// targeting the exact directory `CARGO_BIN_EXE_crush` was itself built into -- plain
// target/debug for `cargo test`, target/llvm-cov-target/debug for `cargo llvm-cov
// --workspace`. Because this runs as a genuine child process of that same (possibly
// RUSTC_WRAPPER-wrapped) cargo invocation, it inherits the wrapper/coverage env vars
// automatically, so the resulting binaries end up instrumented exactly like `crush`
// itself under `cargo llvm-cov` -- confirmed by checking for __llvm_profile symbols in
// the resulting binaries. (An earlier attempt at this via the `escargot` crate appeared
// to produce uninstrumented binaries no matter how it was pointed; that was actually a
// stale-fingerprint artifact from these two packages not having been rebuilt in days --
// Cargo's fingerprint doesn't treat RUSTC_WRAPPER as a cache-invalidating input, so it
// silently relinked old unwrapped object files. `cargo clean -p dns-service -p
// ssh-service` followed by a fresh build resolved it; a real dependency on the crate
// wasn't the fix and was reverted.)
fn build_siblings_and_locate(name: &str) -> std::path::PathBuf {
    let crush_bin = std::path::Path::new(env!("CARGO_BIN_EXE_crush"));
    // .../<target-dir>/debug/crush -> .../<target-dir>
    let target_dir = crush_bin
        .parent()
        .and_then(Path::parent)
        .expect("CARGO_BIN_EXE_crush should be two levels under the target dir");

    // `native-procs` -- the real, compiled `$host.procs` native-command binary (see
    // native-procs/src/main.rs and tests/fixtures/xdg_config_native/crush/modules/host/
    // procs.exec) -- is built here too, on demand, for exactly the same reason as the
    // three test-fixture servers: it's a workspace member with its own plain `[[bin]]`
    // target and no `#[test]`s of its own, so nothing else would build it as a side
    // effect of `cargo test`/`cargo llvm-cov --workspace`. `native-threads`,
    // `native-battery`, `native-journal` (Linux only: it refuses to build elsewhere) and the
    // test-only `native-fault` (`$test.fault`, see `host_native_xdg_config_home`) are built
    // here for the same reason.
    let mut packages = vec![
        "build",
        "-p",
        "dns-service",
        "-p",
        "grpc-service",
        "-p",
        "ssh-service",
        "-p",
        "native-procs",
        "-p",
        "native-threads",
        "-p",
        "native-fault",
        "-p",
        "native-helper-fixture",
        "-p",
        "native-battery",
        "-p",
        "native-dns",
    ];
    if cfg!(target_os = "linux") {
        packages.extend(["-p", "native-journal"]);
    }
    let status = Command::new("cargo")
        .args(packages)
        .arg("--target-dir")
        .arg(target_dir)
        .status()
        .expect(
            "failed to invoke cargo to build dns-service/grpc-service/ssh-service and the native commands",
        );
    assert!(
        status.success(),
        "cargo build of dns-service/grpc-service/ssh-service and the native commands failed"
    );

    crush_bin.with_file_name(name)
}

/// Builds a private, per-process `$XDG_CONFIG_HOME` directory containing a
/// `crush/modules/host/` with both `procs.{exec,signature}` and
/// `threads.{exec,signature}` pairs -- real native commands wired up to the
/// real, just-built `native-procs`/`native-threads` binaries (via
/// `NATIVE_PROCS_BIN`/`NATIVE_THREADS_BIN`, read by the checked-in `.exec`
/// wrappers this writes) -- plus a `crush/modules/test/fault.{exec,signature}`
/// pair for the test-only `native-fault` binary (`$test.fault`, via
/// `NATIVE_FAULT_BIN`), for `test_needs_host_native_xdg_config` to point
/// its callers' own `XDG_CONFIG_HOME` at.
///
/// Named after the real, intended production module path, `host/`: `$host`
/// already exists as a real builtin namespace in this test binary (host.rs's
/// own `declare()` still declares `name`/`uptime`/`memory`/`battery`/`os`/
/// `cpu`/`signal`), and crush's module system merges a module-discovered
/// namespace into an existing builtin one of the same name per child name,
/// rather than shadowing the whole thing outright (see
/// crush-lang/src/modules.rs's own `merge_into_existing_namespace`) --
/// neither `procs` nor `threads` collides with any of `$host`'s own existing
/// members, so both merge in cleanly and `$host.procs`/`$host.threads`
/// resolve correctly here, confirmed directly (see
/// tests/host_procs_is_a_real_native_command.crush and
/// tests/host_threads_is_a_real_native_command.crush, which exercise the
/// exact same checked-in fixture pairs this mirrors, under
/// tests/fixtures/xdg_config_native/crush/modules/host/).
///
/// Written to a fresh directory under `std::env::temp_dir()`, suffixed with this
/// test harness process's own pid -- never into the checked-in fixture tree under
/// tests/fixtures/ -- for the same reason tests/pty_history_persists_across_
/// sessions.crush's own `$history_dir` uses a `/tmp/..._{pid}` path instead of a
/// checked-in directory: every test this is pointed at spawns at least one real
/// *interactive* nested session (`$pty.create`/`pty_spawn`), and an interactive
/// session writes a real `history` file under its own `$XDG_CONFIG_HOME/crush/`
/// (see `crush_history_file` in crush-lang/src/interactive/mod.rs) -- writing
/// that into a shared, checked-in fixture directory would both corrupt it
/// across concurrent `cargo test` runs and leave untracked litter in the actual
/// git worktree.
fn host_native_xdg_config_home() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("crush-test-host-native-xdg-{}", std::process::id()));
    let modules_dir = dir.join("crush").join("modules").join("host");
    fs::create_dir_all(&modules_dir)
        .unwrap_or_else(|e| panic!("failed to create {}: {}", modules_dir.display(), e));

    write_native_command_fixture(&modules_dir, "procs", "NATIVE_PROCS_BIN", &Path::new(env!("CARGO_MANIFEST_DIR")).join("native-procs").join("procs.signature"));
    write_native_command_fixture(&modules_dir, "threads", "NATIVE_THREADS_BIN", &Path::new(env!("CARGO_MANIFEST_DIR")).join("native-threads").join("threads.signature"));
    write_native_command_fixture(&modules_dir, "battery", "NATIVE_BATTERY_BIN", &Path::new(env!("CARGO_MANIFEST_DIR")).join("native-battery").join("battery.signature"));

    // `$systemd.journal`, in its real namespace. There's no builtin `$systemd` for it to
    // merge into any more, so the module system creates the namespace. Linux only, like
    // the binary itself: elsewhere there's no `$systemd` at all.
    if cfg!(target_os = "linux") {
        let systemd_modules_dir = dir.join("crush").join("modules").join("systemd");
        fs::create_dir_all(&systemd_modules_dir)
            .unwrap_or_else(|e| panic!("failed to create {}: {}", systemd_modules_dir.display(), e));
        write_native_command_fixture(&systemd_modules_dir, "journal", "NATIVE_JOURNAL_BIN", &Path::new(env!("CARGO_MANIFEST_DIR")).join("native-journal").join("journal.signature"));
    }

    // `$dns.query`/`$dns.query_reverse` and their helper, merged into the builtin `$dns`
    // namespace (which still declares `nameserver`/`search_paths`/`domain` itself). The
    // helper is a sibling file named by `query.signature`'s `"helper"` key.
    let dns_modules_dir = dir.join("crush").join("modules").join("dns");
    fs::create_dir_all(&dns_modules_dir)
        .unwrap_or_else(|e| panic!("failed to create {}: {}", dns_modules_dir.display(), e));
    let native_dns_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("native-dns");
    write_native_command_fixture(&dns_modules_dir, "query", "NATIVE_DNS_QUERY_BIN", &native_dns_dir.join("query.signature"));
    write_native_command_fixture(&dns_modules_dir, "query_reverse", "NATIVE_DNS_QUERY_REVERSE_BIN", &native_dns_dir.join("query_reverse.signature"));
    write_helper_fixture(&dns_modules_dir.join("dns.helper"), "NATIVE_DNS_HELPER_BIN");

    // The test-only `native-fault` fixture, as `$test.fault`: deliberately its own
    // `test/` namespace, never a real one (`$host`/`$io`) a real user would see --
    // `native-fault` is never installed anywhere (it has no
    // `[package.metadata.native-command]` table for scripts/install.sh to find), so
    // this private directory is the only place it is ever discoverable at all.
    let test_modules_dir = dir.join("crush").join("modules").join("test");
    fs::create_dir_all(&test_modules_dir)
        .unwrap_or_else(|e| panic!("failed to create {}: {}", test_modules_dir.display(), e));
    write_native_command_fixture(&test_modules_dir, "fault", "NATIVE_FAULT_BIN", &Path::new(env!("CARGO_MANIFEST_DIR")).join("native-fault").join("fault.signature"));

    // The test-only `native-helper-fixture`, as `$test.shape`, plus its helper: the helper
    // is a sibling file of `shape.exec`, named by `shape.signature`'s `"helper"` key.
    write_native_command_fixture(&test_modules_dir, "shape", "NATIVE_HELPER_FIXTURE_BIN", &Path::new(env!("CARGO_MANIFEST_DIR")).join("native-helper-fixture").join("shape.signature"));
    write_helper_fixture(&test_modules_dir.join("shape.helper"), "NATIVE_HELPER_FIXTURE_HELPER_BIN");

    dir
}

/// Writes an executable `sh` wrapper at `helper_path` that delegates to the just-built
/// helper binary named by `bin_env_var`, the way `write_native_command_fixture`'s
/// `.exec` wrappers do for commands.
fn write_helper_fixture(helper_path: &Path, bin_env_var: &str) {
    fs::write(
        helper_path,
        format!(
            "#!/bin/sh\n# Written fresh by tests/system.rs: delegates to the just-built helper binary.\nexec \"${bin_env_var}\"\n"
        ),
    )
    .unwrap_or_else(|e| panic!("failed to write {}: {}", helper_path.display(), e));
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(helper_path, fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|e| panic!("failed to chmod {}: {}", helper_path.display(), e));
    }
}

/// Writes one `<name>.exec`/`<name>.signature` pair into `modules_dir`, shared by
/// `host_native_xdg_config_home`'s own `procs`/`threads` entries. The `.exec`
/// wrapper delegates to the real, just-built binary via `bin_env_var`, an
/// environment variable this process just inherits unchanged -- mirroring the
/// checked-in `tests/fixtures/xdg_config_native/crush/modules/host/<name>.exec`
/// wrappers exactly. The signature is copied straight from each crate's own
/// canonical file (`native-<name>/<name>.signature`) instead of embedding a
/// second, separately maintained literal here -- this function's own
/// predecessor used to embed its own abbreviated copy of the procs JSON inline,
/// which had already drifted from the real one by the time that was noticed.
fn write_native_command_fixture(
    modules_dir: &Path,
    name: &str,
    bin_env_var: &str,
    canonical_signature: &Path,
) {
    let exec_path = modules_dir.join(format!("{name}.exec"));
    fs::write(
        &exec_path,
        format!(
            "#!/bin/sh\n\
             # Written fresh by tests/system.rs's own write_native_command_fixture() --\n\
             # see host_native_xdg_config_home()'s own doc comment. Mirrors the\n\
             # checked-in tests/fixtures/xdg_config_native/crush/modules/host/{name}.exec\n\
             # wrapper exactly: delegates to the real, just-built native-{name} binary\n\
             # via ${bin_env_var}, an environment variable this process just inherits\n\
             # unchanged.\n\
             exec \"${bin_env_var}\"\n",
        ),
    )
    .unwrap_or_else(|e| panic!("failed to write {}: {}", exec_path.display(), e));
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&exec_path)
            .unwrap_or_else(|e| panic!("failed to stat {}: {}", exec_path.display(), e))
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&exec_path, perms)
            .unwrap_or_else(|e| panic!("failed to chmod {}: {}", exec_path.display(), e));
    }

    let signature_contents = fs::read_to_string(canonical_signature).unwrap_or_else(|e| {
        panic!(
            "failed to read canonical signature {}: {}",
            canonical_signature.display(),
            e
        )
    });
    let signature_path = modules_dir.join(format!("{name}.signature"));
    fs::write(&signature_path, signature_contents)
        .unwrap_or_else(|e| panic!("failed to write {}: {}", signature_path.display(), e));
}

#[ctor]
fn start_test_servers() {
    let mut children = Vec::new();

    // A single `cargo build -p ...` call builds all three siblings; only the first
    // call's path is used directly here, the other two are cheap same-directory lookups
    // once the build above has already happened.
    let dns_service = build_siblings_and_locate("dns-service");
    let target_dir = dns_service
        .parent()
        .expect("dns-service path should have a parent directory")
        .to_path_buf();
    let grpc_service = target_dir.join("grpc-service");
    let ssh_service = target_dir.join("ssh-service");
    let native_procs = target_dir.join("native-procs");
    let native_threads = target_dir.join("native-threads");
    let native_fault = target_dir.join("native-fault");
    let native_helper_fixture = target_dir.join("native-helper-fixture");
    let native_helper_fixture_helper = target_dir.join("native-helper-fixture-helper");
    let native_journal = target_dir.join("native-journal");
    let native_battery = target_dir.join("native-battery");
    let native_dns_query = target_dir.join("native-dns-query");
    let native_dns_query_reverse = target_dir.join("native-dns-query_reverse");
    let native_dns_helper = target_dir.join("native-dns-helper");

    let (dns_child, dns_port) = spawn_and_read_port(dns_service.to_str().unwrap(), &[]);
    children.push(dns_child);

    let (grpc_child, grpc_port) = spawn_and_read_port(grpc_service.to_str().unwrap(), &[]);
    children.push(grpc_child);

    // ssh-service defaults to spawning "./target/debug/crush" for each exec channel's
    // `crush --pup` if not told otherwise -- the same stale-path problem
    // CARGO_BIN_EXE_crush fixes here, just one process further out. Pass the real one
    // explicitly, so the pup wire round trip these tests are meant to exercise reaches
    // the actual instrumented crush binary rather than whatever debug build happens to
    // already exist on disk.
    let (ssh_child, ssh_port) = spawn_and_read_port(
        ssh_service.to_str().unwrap(),
        &[env!("CARGO_BIN_EXE_crush")],
    );
    children.push(ssh_child);

    // SAFETY: start_test_servers runs as a #[ctor], i.e. before main() and before the
    // test harness spawns any test threads -- there is no concurrent access to the
    // environment yet. Every test-server-dependent test script reads these back via
    // `crush:env["..."]` (see e.g. tests/dns_query.crush, tests/grpc_mirror.crush,
    // tests/ssh_exec.crush) instead of a hardcoded port, since each server now binds an
    // OS-assigned one specifically so that running several instances of this test
    // binary at once never collides over a fixed port.
    unsafe {
        std::env::set_var("DNS_PORT", dns_port.to_string());
        std::env::set_var("GRPC_PORT", grpc_port.to_string());
        std::env::set_var("SSHD_PORT", ssh_port.to_string());
        // So a .crush test can spawn *the exact binary under test* inside a pty session
        // (pty:create $(crush:env["CRUSH_BIN"])) instead of relying on a `crush` found on
        // $PATH -- which during `cargo test` is not guaranteed to be this build at all.
        std::env::set_var("CRUSH_BIN", env!("CARGO_BIN_EXE_crush"));
        // Read by tests/fixtures/xdg_config_native/crush/modules/host/{procs,threads}.exec,
        // the same way CRUSH_BIN above is read by tests/fixtures/.../net/ping.exec
        // -- lets those static, checked-in `.exec` wrappers delegate to the real,
        // just-built native-procs/native-threads binaries without needing to know
        // their paths (which depend on the target directory in use) at commit time.
        std::env::set_var("NATIVE_PROCS_BIN", &native_procs);
        std::env::set_var("NATIVE_THREADS_BIN", &native_threads);
        std::env::set_var("NATIVE_FAULT_BIN", &native_fault);
        std::env::set_var("NATIVE_HELPER_FIXTURE_BIN", &native_helper_fixture);
        std::env::set_var("NATIVE_HELPER_FIXTURE_HELPER_BIN", &native_helper_fixture_helper);
        std::env::set_var("NATIVE_JOURNAL_BIN", &native_journal);
        std::env::set_var("NATIVE_BATTERY_BIN", &native_battery);
        std::env::set_var("NATIVE_DNS_QUERY_BIN", &native_dns_query);
        std::env::set_var("NATIVE_DNS_QUERY_REVERSE_BIN", &native_dns_query_reverse);
        std::env::set_var("NATIVE_DNS_HELPER_BIN", &native_dns_helper);
        std::env::set_var(
            "HOST_NATIVE_XDG_CONFIG_HOME",
            host_native_xdg_config_home(),
        );
    }

    TEST_SERVERS
        .set(Mutex::new(children))
        .unwrap_or_else(|_| panic!("start_test_servers ran more than once"));
}

// A plain SIGKILL (std::process::Child::kill's only option on Unix) gives coverage
// instrumentation's atexit-based profraw flush no chance to run, so an
// instrumented-but-SIGKILLed service binary always reports 0% coverage regardless of
// what its own tests actually exercised -- confirmed by comparing report output before
// and after switching this to SIGTERM. SIGTERM lets each service's normal signal
// handling (or, absent one, the default terminate-after-atexit-hooks-run behavior) exit
// it cleanly; a short grace period with a SIGKILL fallback keeps this from hanging if a
// service doesn't respond to SIGTERM.
#[dtor]
fn stop_test_servers() {
    if let Some(m) = TEST_SERVERS.get() {
        let mut children = m.lock().unwrap();
        for child in children.iter_mut() {
            let _ = kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM);
        }
        for child in children.iter_mut() {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
    }
}

/// Regression test for native-procs/src/main.rs's own response-writing side of the
/// `$host.procs | head 1` early-stop pipe -- see
/// tests/host_procs_downstream_early_stop_does_not_print_broken_pipe_noise.crush's own
/// comment for the full story, and the symmetrical calling-side fix/test,
/// tests/native_command_downstream_early_stop_does_not_fail.crush.
///
/// This can't be an ordinary golden test: `test_finder!()`'s own `run_system_test`
/// only ever checks exit status and stdout, and this bug's only observable symptom is
/// neither -- the old, unfixed code already left the overall script's exit status at
/// 0 (the native command's own nonzero exit never propagates through
/// `NativeCommand::eval`, confirmed directly), and the raw `procs: Broken pipe (os
/// error 32)` text lands on `native-procs`'s own inherited stderr, never routed
/// through anything a `try`/`catch` inside the script could capture as a string. A
/// Rust assertion against the captured stderr is the genuinely-necessary exception
/// CLAUDE.md's own testing section carves out for exactly this shape of bug -- kept as
/// narrow as that section asks for too: it checks the structural property (stderr
/// produced no "Broken pipe" text) rather than demanding stderr be byte-for-byte
/// empty, so it isn't coupled to incidental warnings this or any other test might
/// legitimately print.
#[test]
fn host_procs_downstream_early_stop_prints_no_broken_pipe_noise() {
    let script = Path::new("tests/host_procs_downstream_early_stop_does_not_print_broken_pipe_noise.crush");
    let xdg = std::env::var("HOST_NATIVE_XDG_CONFIG_HOME")
        .expect("HOST_NATIVE_XDG_CONFIG_HOME should have been set by start_test_servers");

    let output = Command::new(env!("CARGO_BIN_EXE_crush"))
        .arg(script.to_str().unwrap())
        .env("XDG_CONFIG_HOME", xdg)
        .output()
        .expect("failed to execute process");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected {} to exit successfully, got {:?}\nstdout:\n{}\nstderr:\n{}",
        script.to_str().unwrap(),
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        stderr,
    );
    assert!(
        !stderr.contains("Broken pipe"),
        "native-procs should treat a downstream early stop as benign, not print \
         \"Broken pipe\" noise to stderr; got:\n{}",
        stderr,
    );
}

test_finder!();
