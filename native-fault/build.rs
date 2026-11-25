//! Writes `fault.signature` into this crate's own root -- not `$OUT_DIR` --
//! the same as `native-ping/build.rs`: `tests/system.rs` copies
//! `<crate-dir>/<name>.signature` into its own private per-run
//! `$XDG_CONFIG_HOME` fixture. Not checked into git (see `.gitignore`) --
//! this is a build artifact, same as anything under `target/`.
//!
//! The `parameters`/`short_help`/`long_help`/`example` pieces come from
//! `src/args.rs`'s own `#[restricted_signature(...)]`-annotated `FaultArgs`
//! struct, `include!`d here a second time in this separate compilation --
//! see `native-ping/build.rs`'s own doc comment for the full explanation of
//! that trick. `output` describes the command's *result*, which has no
//! struct to generate it from, so it stays a small hand-written fragment.

include!("src/args.rs");

const OUTPUT_JSON: &str = r#"{
    "kind": "known",
    "type": {
      "table_input_stream": [
        {"name": "seq", "type": "integer", "description": "the row's own sequence number, 0, 1, 2."}
      ]
    }
  }"#;

fn main() {
    println!("cargo::rerun-if-changed=src/args.rs");

    let signature = format!(
        "{{\n  \"short_help\": {},\n  \"long_help\": {},\n  \"output\": {},\n  \"examples\": {},\n  \"parameters\": {}\n}}\n",
        FaultArgs::SHORT_HELP_JSON,
        FaultArgs::LONG_HELP_JSON,
        OUTPUT_JSON,
        FaultArgs::EXAMPLES_JSON,
        FaultArgs::PARAMETERS_JSON,
    );

    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR should always be set by cargo");
    let dest = std::path::Path::new(&manifest_dir).join("fault.signature");
    std::fs::write(&dest, signature).unwrap_or_else(|e| panic!("could not write {}: {}", dest.display(), e));
}
