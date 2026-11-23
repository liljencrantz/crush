//! Writes `threads.signature` into this crate's own root -- not `$OUT_DIR` --
//! because `scripts/install.sh`'s own discovery expects to find
//! `<crate-dir>/<name>.signature` as a real file sitting right next to the
//! crate, the same way `native-procs/procs.signature` does.
//!
//! Unlike `native-procs`, whose output schema is identical on every
//! platform (a single, static, checked-in `.signature` file), `$host.threads`
//! genuinely has a *different* output schema per platform: macOS's own
//! implementation (`libproc`/`mach2`) exposes real per-thread scheduling
//! priority and a user/kernel CPU-time split that Linux's `sysinfo`-based
//! one doesn't, while Linux's exposes the owning user's name and
//! memory (rss/vms) that macOS's doesn't -- this isn't a gap to paper over,
//! it's the exact same schema difference the old builtin
//! (`src/builtins/host.rs`'s separate `macos`/`linux` modules) already had,
//! carried over faithfully rather than unified into a lowest-common-
//! denominator shape. A single, static `.signature` file can't describe two
//! different schemas, so this crate generates the right one at build time
//! instead, via `cfg!(target_os = ...)` -- which reflects the actual
//! platform this is being compiled *for*, not just the host running the
//! build, since this project only ever builds natively, never
//! cross-compiles (confirmed: every build in this project's own history
//! runs directly on its target platform).
//!
//! Not checked into git (see `.gitignore`) -- this is a build artifact, same
//! as anything under `target/`, not a source file. `scripts/install.sh`
//! checks for a crate's own `.signature` file only *after* building it, not
//! before, specifically so this generated-at-build-time file exists by the
//! time that check runs on a fresh checkout.

use std::io::Write;

const MACOS_SIGNATURE: &str = r#"{
  "short_help": "Return a table stream containing information on all running threads on this host.",
  "long_help": [
    "$host.threads accepts no arguments.",
    "",
    "A real, standalone native-command binary (see native-threads/src/main.rs),",
    "discovered here under the real $host namespace -- crush's module system",
    "merges a module-discovered namespace into an existing builtin one of the",
    "same name per child name, rather than shadowing the whole thing outright.",
    "",
    "This is the macOS-specific schema (real per-thread scheduling priority",
    "and a user/kernel CPU-time split, from libproc/mach2) -- see",
    "native-threads/src/main.rs's own Linux implementation for why that",
    "platform's own schema differs instead of matching this one."
  ],
  "output": {
    "kind": "known",
    "type": {
      "table_input_stream": [
        {"name": "tid", "type": "integer", "description": "the thread id."},
        {"name": "pid", "type": "integer", "description": "the id of the process this thread belongs to."},
        {"name": "priority", "type": "integer", "description": "the thread's scheduling priority."},
        {"name": "user", "type": "duration", "description": "the CPU time the thread has spent in user mode."},
        {"name": "system", "type": "duration", "description": "the CPU time the thread has spent in kernel mode."},
        {"name": "name", "type": "string", "description": "the thread's name."}
      ]
    }
  },
  "parameters": []
}
"#;

const LINUX_SIGNATURE: &str = r#"{
  "short_help": "Return a table stream containing information on all running threads on this host.",
  "long_help": [
    "$host.threads accepts no arguments.",
    "",
    "A real, standalone native-command binary (see native-threads/src/main.rs),",
    "discovered here under the real $host namespace -- crush's module system",
    "merges a module-discovered namespace into an existing builtin one of the",
    "same name per child name, rather than shadowing the whole thing outright.",
    "",
    "This is the Linux-specific schema (the owning user's name and rss/vms",
    "memory use, from sysinfo's own thread_kind()-tagged process entries --",
    "sysinfo has no per-thread support on macOS at all) -- see",
    "native-threads/src/main.rs's own macOS implementation for why that",
    "platform's own schema differs instead of matching this one."
  ],
  "output": {
    "kind": "known",
    "type": {
      "table_input_stream": [
        {"name": "tid", "type": "integer", "description": "the thread id."},
        {"name": "pid", "type": {"one_of": ["integer", "empty"]}, "description": "the id of the process this thread belongs to, if known."},
        {"name": "user", "type": "string", "description": "the name of the user running the thread's process."},
        {"name": "rss", "type": "integer", "description": "the thread's resident set size, i.e. physical memory in use."},
        {"name": "vms", "type": "integer", "description": "the thread's virtual memory size."},
        {"name": "cpu", "type": "duration", "description": "the total CPU time the thread has used."},
        {"name": "name", "type": "string", "description": "the thread's name."}
      ]
    }
  },
  "parameters": []
}
"#;

fn main() {
    let signature = if cfg!(target_os = "macos") {
        MACOS_SIGNATURE
    } else if cfg!(target_os = "linux") {
        LINUX_SIGNATURE
    } else {
        panic!(
            "native-threads has no implementation (and so no .signature schema) for this \
             platform -- see src/main.rs's own cfg(target_os = ...) blocks"
        );
    };

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR")
        .expect("CARGO_MANIFEST_DIR should always be set by cargo");
    let dest = std::path::Path::new(&manifest_dir).join("threads.signature");
    let mut file = std::fs::File::create(&dest)
        .unwrap_or_else(|e| panic!("could not create {}: {}", dest.display(), e));
    file.write_all(signature.as_bytes())
        .unwrap_or_else(|e| panic!("could not write {}: {}", dest.display(), e));

    // Not strictly needed (this file's own content only depends on the
    // target platform, which cargo already reruns build scripts for on
    // its own), but explicit is cheap insurance against ever assuming a
    // stale signature file is still correct.
    println!("cargo::rerun-if-changed=build.rs");
}
