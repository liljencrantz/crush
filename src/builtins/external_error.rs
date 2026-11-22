/*!
Adapter for turning a third-party crate's own `Result<T, E>` into a `CrushResult<T>`
at the point where a builtin calls into that crate.

Before the `lang`/`builtins` crate split, `crate::lang::errors::CrushError` had a
dedicated `CrushErrorType` variant (and a matching `impl From<E> for CrushError`) for
nearly every third-party crate's own error type used anywhere in the codebase --
`tonic`, `ssh2`, `trust-dns-client`, `reqwest`, `battery`, `dbus`, `notify`,
`mountpoints`, `netstat2`, `http`, `prost-reflect`, `toml`, `serde_yaml_ng`,
`roxmltree`, `hex`, ... -- which meant every builtin using one of those crates could
just write `fallible_call()?` and let `?`'s automatic `From` conversion do the rest.

`crate::lang::errors::CrushError` now lives in the standalone `crush-lang` crate,
deliberately kept free of those same heavy/optional dependencies (see that crate's own
module docs) -- so it can no longer implement `From` for any of their error types
(Rust's orphan rules only allow that impl in the crate that owns `CrushError` or the
crate that owns the error type, and `crush-lang` owning it would mean `crush-lang`
needing the dependency itself, right back where this started). Every builtin call
site that used to rely on that automatic conversion needs to spell the conversion out
explicitly instead -- that's what `.to_crush(type_name)` below is for, replacing a bare
`fallible_call()?` with `fallible_call().to_crush("SSH2Error")?`.

This is a representation change only, not a behavior change: `type_name` is always the
exact same stable label (`$e.type` in a `catch` block) the removed dedicated variant
used to report, and the message is always that error's own `Display` text, exactly
like every other `CrushErrorType` variant's `message()` arm already rendered it
(`e.to_string()`).
*/

use crate::lang::errors::{CrushResult, to_crush_error};

pub trait ToCrushError<T> {
    /// Converts this `Result`'s `Err` side (any `std::fmt::Display` error from a
    /// third-party crate `crush-lang` doesn't depend on) into a `CrushResult` error
    /// carrying `type_name` as its stable `$e.type` label and the original error's
    /// `Display` text as its message.
    fn to_crush(self, type_name: &'static str) -> CrushResult<T>;
}

impl<T, E: std::fmt::Display> ToCrushError<T> for Result<T, E> {
    fn to_crush(self, type_name: &'static str) -> CrushResult<T> {
        self.map_err(|e| to_crush_error(type_name, e.to_string()))
    }
}
