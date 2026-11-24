//! Compiles `src/crush_restricted.proto` -- a deliberate *subset* of
//! crush-lang's own `crush.proto` (see that file's own top comment for
//! exactly which messages/fields were kept and why), not crush-lang's full
//! schema. Measured directly: compiling the full schema (as an earlier
//! version of this crate's own build.rs did, pointed at
//! `../crush-lang/src/crush.proto`) pulled in real, compiled encode/
//! decode/drop code for message types this crate's own hand-written code
//! never constructs at all -- `Job`, `Closure`, `CommandClosure`,
//! `ValueDefinition`, `ArgumentDefinition`, confirmed directly via `nm`
//! against the built binary -- because `prost` generates one function per
//! message that handles its *whole* oneof in a single `match`, so merely
//! compiling `Element::encode`/`decode` at all pulls in every arm,
//! regardless of which ones this crate's own code ever actually uses. The
//! narrower schema here means there's nothing in the schema itself for
//! those arms to exist in, the same "structural, not optimizer-dependent"
//! guarantee `RestrictedValue`/`RestrictedError` give for the Rust-level types.
//!
//! Using this crate's own local copy (not crush-lang's) also means this
//! build no longer touches `crush-lang` at all, even at build time -- the
//! last reason this crate's own `Cargo.toml` would have needed it as
//! anything beyond a dev-dependency.

fn main() {
    println!("cargo::rerun-if-changed=src/crush_restricted.proto");
    prost_build::compile_protos(&["src/crush_restricted.proto"], &["src/"]).unwrap();
}
