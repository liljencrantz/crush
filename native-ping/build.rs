//! Writes `ping.signature` into this crate's own root -- not `$OUT_DIR` --
//! same reason `native-threads/build.rs` does: `scripts/install.sh`'s own
//! discovery expects `<crate-dir>/<name>.signature` as a real file sitting
//! right next to the crate. Not checked into git (see `.gitignore`) -- this
//! is a build artifact, same as anything under `target/`.
//!
//! The `parameters`/`short_help`/`long_help`/`example` pieces come from
//! `src/args.rs`'s own `#[restricted_signature(...)]`-annotated `PingArgs`
//! struct -- `include!`d here a second time, in this completely separate
//! compilation (`build.rs` is its own binary, compiled and run by cargo
//! *before* `src/main.rs` itself, never linked into the real shipped
//! binary at all), so the exact same struct definition expands the exact
//! same macro here too, generating `PingArgs::PARAMETERS_JSON` etc. all
//! over again -- just read out as plain strings below instead of being
//! left as dead code the way they are in the real binary. One struct
//! definition, no hand-duplicated JSON anywhere, and the JSON itself still
//! never ships as part of `native-ping` itself: see `args.rs`'s own doc
//! comment.
//!
//! `output`'s own schema has no struct to generate it from (it describes
//! this command's *result* type, not its arguments -- see `args.rs`'s own
//! doc comment), so it stays here as its own small, hand-written JSON
//! fragment, exactly as it always was.

include!("src/args.rs");

const OUTPUT_JSON: &str = r#"{
    "kind": "known",
    "type": {
      "table_input_stream": [
        {"name": "seq", "type": "integer", "description": "the echo request's own sequence number."},
        {"name": "bytes", "type": {"one_of": ["integer", "empty"]}, "description": "the reply's own ICMP message size in bytes, if one arrived."},
        {"name": "from", "type": {"one_of": ["string", "empty"]}, "description": "the address that actually replied, if one did."},
        {"name": "ttl", "type": {"one_of": ["integer", "empty"]}, "description": "the reply's own IP time-to-live, if one arrived."},
        {"name": "time", "type": {"one_of": ["duration", "empty"]}, "description": "round-trip time, if a reply arrived."},
        {"name": "status", "type": "string", "description": "\"ok\", \"timeout\", \"unreachable\", \"ttl_exceeded\", or an \"error: ...\" message."}
      ]
    }
  }"#;

fn main() {
    println!("cargo::rerun-if-changed=src/args.rs");

    let signature = format!(
        "{{\n  \"short_help\": {},\n  \"long_help\": {},\n  \"output\": {},\n  \"examples\": {},\n  \"parameters\": {}\n}}\n",
        PingArgs::SHORT_HELP_JSON,
        PingArgs::LONG_HELP_JSON,
        OUTPUT_JSON,
        PingArgs::EXAMPLES_JSON,
        PingArgs::PARAMETERS_JSON,
    );

    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR should always be set by cargo");
    let dest = std::path::Path::new(&manifest_dir).join("ping.signature");
    std::fs::write(&dest, signature).unwrap_or_else(|e| panic!("could not write {}: {}", dest.display(), e));
}
