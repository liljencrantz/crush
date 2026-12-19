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

/// `<$name>/crush` if environment variable `$name` is set to a non-empty value,
/// else `<home>/<fallback>`. Per the XDG Base Directory spec, an empty
/// `XDG_*_HOME` counts as unset -- not as a relative path, which would resolve
/// against whatever directory crush happens to be started in.
/// (`scripts/install.sh`'s `${XDG_CONFIG_HOME:-$HOME/.config}` agrees.)
fn xdg_dir(name: &str, fallback: &str) -> CrushResult<PathBuf> {
    xdg_dir_from(env::get(name).ok(), fallback, home)
}

fn xdg_dir_from(
    value: Option<String>,
    fallback: &str,
    home: impl FnOnce() -> CrushResult<PathBuf>,
) -> CrushResult<PathBuf> {
    match value.filter(|s| !s.is_empty()) {
        Some(s) => Ok(PathBuf::from(s).join("crush")),
        None => Ok(home()?.join(fallback)),
    }
}

/// `$XDG_CONFIG_HOME/crush`, falling back to `~/.config/crush`.
pub fn config_dir() -> CrushResult<PathBuf> {
    xdg_dir("XDG_CONFIG_HOME", ".config/crush")
}

/// Same convention as `config_dir`, but for data that's fine to lose/rebuild
/// (currently just `util::whatis`'s own cached whatis database on macOS) --
/// `$XDG_CACHE_HOME`, falling back to `~/.cache/crush`.
pub fn cache_dir() -> CrushResult<PathBuf> {
    xdg_dir("XDG_CACHE_HOME", ".cache/crush")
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::errors::data_error;

    fn home() -> CrushResult<PathBuf> {
        Ok(PathBuf::from("/home/someone"))
    }

    #[test]
    fn set_xdg_value_is_used() {
        assert_eq!(
            xdg_dir_from(Some("/xdg".to_string()), ".config/crush", home).unwrap(),
            PathBuf::from("/xdg/crush")
        );
    }

    #[test]
    fn unset_xdg_value_falls_back_to_home() {
        assert_eq!(
            xdg_dir_from(None, ".config/crush", home).unwrap(),
            PathBuf::from("/home/someone/.config/crush")
        );
    }

    #[test]
    fn empty_xdg_value_counts_as_unset() {
        assert_eq!(
            xdg_dir_from(Some(String::new()), ".config/crush", home).unwrap(),
            PathBuf::from("/home/someone/.config/crush")
        );
    }

    #[test]
    fn set_xdg_value_does_not_need_home() {
        assert_eq!(
            xdg_dir_from(Some("/xdg".to_string()), ".cache/crush", || data_error("no home")).unwrap(),
            PathBuf::from("/xdg/crush")
        );
    }
}
