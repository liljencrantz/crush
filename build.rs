extern crate lalrpop;

use std::env;

fn main() {
    lalrpop::process_root().unwrap();
    prost_build::compile_protos(&["src/crush.proto"], &["src/"]).unwrap();

    // Baked into the binary at compile time (via `env!("CRUSH_SYSCONFDIR")` in
    // src/lang/interactive/mod.rs's `sys_conf_dir`), not read at runtime -- the
    // Cargo analog of autoconf's `--sysconfdir`: a packager building for a
    // nonstandard prefix sets `CRUSH_SYSCONFDIR=/usr/local/etc cargo build
    // --release` instead of passing a configure flag. Defaults to `/etc`, matching
    // every major Linux distribution and macOS.
    let sysconfdir = env::var("CRUSH_SYSCONFDIR").unwrap_or_else(|_| "/etc".to_string());
    println!("cargo:rustc-env=CRUSH_SYSCONFDIR={}", sysconfdir);
    println!("cargo:rerun-if-env-changed=CRUSH_SYSCONFDIR");
}
