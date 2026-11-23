//! Where crush's own config/cache/sysconf directories live -- used by both
//! `crush-interactive` (loading `config.crush`, persisting history) and
//! crush-lang's own core, non-interactive code (`modules.rs`'s module
//! discovery, `util::whatis`'s cache). These three functions used to live in
//! `crush-interactive`'s own predecessor (`crush-lang/src/interactive/mod.rs`,
//! before that module moved out into its own crate), but module discovery
//! needs them too, non-interactively, on every run mode -- not just an
//! interactive session -- so they live here instead, the one place both
//! `crush-interactive` and crush-lang's own core can reach them without
//! crush-lang depending back on `crush-interactive`.
use crate::lang::errors::CrushResult;
use crate::util::env;
use crate::util::file::home;
use std::path::PathBuf;

pub fn config_dir() -> CrushResult<PathBuf> {
    env::get("XDG_CONFIG_HOME")
        .map(|s| PathBuf::from(s).join("crush"))
        .or_else(|_| match home() {
            Ok(home) => Ok(home.join(".config/crush")),
            Err(e) => Err(e),
        })
}

/// Same convention as `config_dir`, but for data that's fine to lose/rebuild
/// (currently just `util::whatis`'s own cached whatis database on macOS) --
/// `$XDG_CACHE_HOME`, falling back to `~/.cache/crush`.
pub fn cache_dir() -> CrushResult<PathBuf> {
    env::get("XDG_CACHE_HOME")
        .map(|s| PathBuf::from(s).join("crush"))
        .or_else(|_| match home() {
            Ok(home) => Ok(home.join(".cache/crush")),
            Err(e) => Err(e),
        })
}

/// `CRUSH_SYSCONFDIR` is baked in at compile time by crush-lang's own
/// `build.rs` (defaulting to `/etc`) -- the Cargo analog of autoconf's
/// `--sysconfdir`, letting a packager building for a nonstandard prefix
/// override it without a runtime env var lookup. Has to stay in crush-lang
/// itself (rather than moving to `crush-interactive` with the rest of the
/// old `interactive/mod.rs`): `env!(...)` resolves at the compile time of
/// *this* file's own crate, so it only sees `CRUSH_SYSCONFDIR` because
/// crush-lang's own `build.rs` sets it for crush-lang's own compilation --
/// it would resolve to nothing meaningful from a different crate.
pub fn sys_conf_dir() -> PathBuf {
    PathBuf::from(env!("CRUSH_SYSCONFDIR"))
}
