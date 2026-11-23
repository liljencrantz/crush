//! Compiles the exact same `crush.proto` schema crush-lang's own
//! `build.rs` does, into this crate's own, independent `OUT_DIR` -- two
//! separate `prost`-generated Rust bindings (this crate's `model::*`,
//! crush-lang's own `model::*`), but byte-identical on the wire, since
//! protobuf's wire format is a function of the schema (field numbers and
//! types), not of which generated Rust struct happens to encode/decode it.
//! Pointed at crush-lang's own copy of the file (not a second, separately
//! maintained copy here) so there is exactly one schema to keep in sync.

fn main() {
    println!("cargo::rerun-if-changed=../crush-lang/src/crush.proto");
    prost_build::compile_protos(&["../crush-lang/src/crush.proto"], &["../crush-lang/src/"])
        .unwrap();
}
