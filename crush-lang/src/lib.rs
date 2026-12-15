//! Crush's core language runtime: lexing/parsing, the value/type system, the
//! pipe/stream machinery, and the native-command wire-protocol serialization.
//!
//! Physically split out of the main `crush` crate (which now depends on this one)
//! so that a lean, standalone native-command binary (a future, separate workspace
//! member, following the `grpc-service`/`ssh-service`/`dns-service` precedent) can
//! depend on just this crate -- to construct real `Value`s (scalars, tables, table
//! streams, ...) and speak the native-command wire protocol defined in
//! `src/crush.proto` and implemented in `crush_lang::serialization`
//! (`read_native_request`/`write_native_request`/`read_native_response`/
//! `write_native_response`) -- without pulling in every heavy, optional dependency
//! (`tonic`, `ssh2`, `trust-dns-client`, `reqwest`, `dbus`, ...) that only `crush`'s
//! own `builtins` actually need. `native-journal` (`$systemd.journal`) is such a
//! binary. This crate's own
//! `Cargo.toml` lists only the dependencies this code actually uses.
//!
//! `crush`'s `src/main.rs` (its only compiled target -- this crate's own purpose
//! absorbed the role an earlier, now-removed `crush` `src/lib.rs` briefly served,
//! see this workspace's root `Cargo.toml` for that history) brings this crate's
//! content back into scope under its traditional module name with
//! `use crush_lang as lang;` (and `use crush_lang::util;`), so every existing
//! `crate::lang::...`/`crate::util::...` reference throughout `src/builtins/` keeps
//! resolving unchanged.
//!
//! Two things any future native-command binary built on just this crate (without
//! linking `crush`'s own `builtins` crate) needs to know:
//!
//! - Method tables are empty by default. `ValueType::fields()` (and anything that
//!   goes through it -- `$value.method()` dispatch, `validate()`'s method-existence
//!   checks) returns an empty table unless something has called
//!   `value::value_type::set_fields_resolver()` first; `crush` itself installs a
//!   real resolver via `builtins::types::mod`'s `#[ctor] install_fields_resolver`,
//!   but a binary that only links this crate gets nothing for free. That's expected
//!   for a binary that just constructs `Value`s and speaks the native-command wire
//!   protocol rather than evaluating real Crush source -- but it means such a binary
//!   either installs its own (even minimal) resolver, or simply never relies on
//!   method dispatch at all.
//! - The `#[signature(...)]` macro's generated code (see the `signature` crate)
//!   unconditionally refers to `crate::lang::...` paths, following the same
//!   convention described above. Any crate other than `crush` that uses
//!   `#[signature(...)]` on top of `crush-lang` -- including a native-command
//!   binary crate itself -- needs its own `use crush_lang as lang;` alias at its
//!   own crate root for that generated code to resolve.
#[macro_use]
extern crate lalrpop_util;

pub mod any_sequence;
pub mod any_str;
/**
Core language implementation lives in this crate
*/
pub mod argument;
pub mod ast;
pub mod command;
pub mod command_invocation;
pub mod completion;
pub mod data;
pub mod errors;
pub mod execute;
pub mod help;
pub mod helper;
pub mod job;
pub mod job_control;
pub mod modules;
pub mod native_hardening;
pub mod ordered_string_map;
pub mod parser;
pub mod pipe;
pub mod pretty;
pub mod printer;
pub mod serialization;
pub mod signature;
#[cfg(test)]
mod signature_binding_tests;
pub mod state;
pub mod threads;
pub mod util;
pub mod validate;
pub mod value;
pub mod vec_reader;

// Every file below was originally part of the single `crush` crate's own
// `src/lang` tree, and (along with the `#[signature(...)]` macro's own generated
// code -- see `signature/src/lib.rs`) refers to sibling modules via the fully
// qualified `crate::lang::...`, not a relative `super::...`/`crate::...` path --
// that only resolved before the crate split because `crate::lang` *was* this same
// tree, one level down from whichever crate root (`crush`'s `src/main.rs` or
// `src/lib.rs`) compiled it. Now that this content *is* its own crate root, with
// no `lang` submodule of its own, this self-referential alias (a crate aliasing
// its own root under the name a dependent crate -- `crush`, via its own
// `use crush_lang as lang;` -- knows it by) closes that gap: `crate::lang::any_str`
// inside this crate's own code (not just tests) now resolves back to
// `crate::any_str`, exactly like it would from `crush`. Unconditional, not just
// `#[cfg(test)]`: ordinary non-test modules (e.g. `argument.rs`, `ast/mod.rs`)
// spell sibling paths this way too, not only the `#[signature(...)]`-using test
// code that motivated adding it.
use crate as lang;

// A handful of files (`vec_reader.rs`, `util/escape.rs`, `state/this.rs`,
// `ast/parameter_node.rs`) resolve `CrushResult` via a bare `crate::CrushResult`
// rather than `crate::errors::CrushResult` -- this alias is what makes that
// resolve, the same "private `use` at the crate root is visible to every
// descendant module" mechanism `crush`'s own `src/lib.rs`/`src/main.rs` rely on
// for their own bare `crate::` paths into this crate.
use crate::errors::{CrushResult, command_error};
