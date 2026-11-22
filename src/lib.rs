//! Crush as a library.
//!
//! `src/main.rs` remains the binary entry point and keeps its own private
//! `mod lang; mod builtins; mod util;` declarations, compiling the same
//! `src/lang` tree independently of this crate root -- this file is
//! additive, not a restructuring of how the binary itself builds.
//!
//! This library target exists so an external crate (in particular, a future
//! standalone native-command binary -- a separate workspace member, following
//! the `grpc-service`/`ssh-service`/`dns-service` precedent) can depend on
//! `crush` as an ordinary library to construct real `Value`s (scalars,
//! tables, table streams, ...) and speak the native-command wire protocol
//! defined in `src/crush.proto` and implemented in
//! `crush::lang::serialization` (`read_native_request`/`write_native_request`/
//! `read_native_response`/`write_native_response`).
//!
//! `builtins` is deliberately *not* re-exported here: `lang::value::value_type`
//! needs `crate::builtins::types` (the per-`ValueType` builtin method tables)
//! to compile at all, so it's declared below to make that compile, but it is
//! internal plumbing, not part of this crate's public API surface.

#[macro_use]
extern crate lalrpop_util;

mod builtins;
pub mod lang;
mod util;

// Several files under `src/lang`/`src/builtins`/`src/util` resolve sibling paths via a
// bare `crate::foo::...` rather than `crate::lang::foo::...` -- that only works because
// `src/main.rs` (the *other* crate root compiling this same tree) brings each of those
// module paths into scope at its own crate root with an identical, private `use`. A
// private `use` is visible to every descendant module, not just the defining one, which
// is why this has worked there without those files ever needing `crate::lang::` spelled
// out. This crate root needs the same aliases, for the same reason, so the identical
// module tree compiles the same way under this second crate root too. These are
// deliberately private (not `pub use`): they exist only so this internal path shorthand
// keeps resolving, not as part of this crate's public API -- `crate::lang::...` is the
// real, supported public path for everything reachable here.
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::{data, execute, state};
