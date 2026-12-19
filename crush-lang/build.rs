extern crate lalrpop;

use std::env;

fn main() {
    lalrpop::process_root().unwrap();
    // Like crush.proto below: the rerun-if lines opt this script out of cargo's
    // rebuild-on-any-change default, so a grammar edit needs its own watch, or the
    // stale parser is silently kept.
    println!("cargo:rerun-if-changed=src/lalrparser.lalrpop");
    // Without this, editing crush.proto alone doesn't trigger regeneration: the
    // `rerun-if-env-changed=CRUSH_SYSCONFDIR` line below already opts this build
    // script out of cargo's default "rebuild if any file in the package changed"
    // fallback, so crush.proto needs its own explicit watch -- confirmed directly,
    // a proto-only edit built clean in under a second with no model.rs changes
    // until this was added.
    println!("cargo:rerun-if-changed=src/crush.proto");
    prost_build::compile_protos(&["src/crush.proto"], &["src/"]).unwrap();

    // Baked into the binary at compile time (via `env!("CRUSH_SYSCONFDIR")` in
    // this crate's own `interactive/mod.rs`'s `sys_conf_dir`), not read at runtime --
    // the Cargo analog of autoconf's `--sysconfdir`: a packager building for a
    // nonstandard prefix sets `CRUSH_SYSCONFDIR=/usr/local/etc cargo build
    // --release` instead of passing a configure flag. Defaults to `/etc`, matching
    // every major Linux distribution and macOS. An empty value counts as unset (a
    // relative, empty sysconfdir would make crush look for its system config
    // relative to whatever directory it's started in) -- scripts/install.sh's
    // `${CRUSH_SYSCONFDIR:-/etc}` resolves it the same way.
    let sysconfdir = env::var("CRUSH_SYSCONFDIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/etc".to_string());
    println!("cargo:rustc-env=CRUSH_SYSCONFDIR={}", sysconfdir);
    println!("cargo:rerun-if-env-changed=CRUSH_SYSCONFDIR");
}
