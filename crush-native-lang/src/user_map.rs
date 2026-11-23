//! A minimal username lookup for native-command binaries -- the one piece
//! of `crush_lang::util::user_map` (`get_user_by_uid`) native commands
//! actually need, ported here (not reused from crush-lang, see this
//! crate's own top-of-file doc comment on why there's no real dependency
//! on it) without the rest of that module's own `UserData` struct (home
//! directory, shell, gecos info, `sysinfo::Uid`/`Gid` -- none of which
//! `native-procs`/`native-threads` read; they only ever display a
//! username string in a `user` column).
//!
//! `nix::unistd::User::from_uid` is a thin, safe wrapper over
//! `getpwuid_r` -- the same primitive `crush_lang::util::user_map::
//! get_user_by_uid` already uses, just returning the one field this
//! crate's own callers want instead of building a whole struct around it.

use nix::unistd::{Uid, User};

/// Looks up the username for `uid`, or `None` if the lookup fails for any
/// reason (no such uid, a `getpwuid_r` error, ...) -- callers already
/// have their own "?" fallback for an unresolvable username (matching the
/// old, sysinfo-based implementations' own behavior), so there's no
/// separate error type to thread through here.
pub fn username_for_uid(uid: u32) -> Option<String> {
    User::from_uid(Uid::from_raw(uid)).ok().flatten().map(|u| u.name)
}
