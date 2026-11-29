//! Proves `#[restricted_signature(...)]`'s `Table<...>` field-type syntax
//! (see `signature::restricted_signature`'s own `FieldKind::Table` doc
//! comment) actually compiles in a real downstream crate using the real
//! macro, not just that `signature::restricted_signature_real()`'s own
//! `Result` says `Ok(...)` -- `signature/src/restricted_signature.rs`'s own
//! unit tests call that function directly and only inspect its `Result`,
//! which never actually compiles the `TokenStream` it returns; a field type
//! that re-splices verbatim into generated output can still reference a
//! type that doesn't exist anywhere, and an earlier version of this macro
//! did exactly that (`Table` had no real definition at all) without any of
//! those unit tests catching it. An ordinary integration test, not a
//! `#[cfg(test)] mod tests` inside `src/lib.rs`, for the same reason
//! `wire_compatibility.rs` is one: `signature` is a dev-dependency only
//! here (see `Cargo.toml`), never a real dependency `native-procs`/
//! `native-threads`/`native-ping` link -- `cargo build -p
//! crush-restricted-lang` never compiles this file; only `cargo test -p
//! crush-restricted-lang` does.

use crush_restricted_lang::value::Table;

/// A real struct, using the real `#[restricted_signature(...)]` macro, with
/// a `Table<...>` field whose columns are all primitive -- the "accepted"
/// case. If `Table` didn't actually resolve to a real type (the bug this
/// file exists to catch), this struct definition itself would fail to
/// compile with a generic `E0425: cannot find type` error, and `cargo test
/// -p crush-restricted-lang` would fail outright, before any `#[test]`
/// function below even ran.
#[allow(dead_code)]
#[signature::restricted_signature(short_help = "A fixture struct, never installed as a real command.")]
struct TableFixture {
    #[description("an ordinary primitive argument, alongside the table field below.")]
    #[default(0)]
    count: i64,

    #[description("a table/stream-shaped field with only primitive columns.")]
    rows: Table<(String, i64, bool)>,
}

/// Confirms the whole generated `impl TableFixture` block -- not just the
/// struct definition itself -- compiles and is reachable: the associated
/// consts `#[restricted_signature(...)]` generates regardless of field
/// kind, plus `parse()`, which a `Table`-typed field's own generated
/// extraction code (a `return data_error(...)`, see `FieldKind::Table`'s
/// own doc comment for why) must also type-check inside.
#[test]
fn a_table_typed_field_with_primitive_columns_compiles_and_parses_runs() {
    assert!(TableFixture::PARAMETERS_JSON.contains("\"table\""));
    assert!(TableFixture::PARAMETERS_JSON.contains("\"rows\""));

    // `count` is optional (has a default), so parse() with an empty
    // argument list reaches the `rows` field's own extraction code --
    // which, since `RestrictedValue` has no `Table` variant to bind a
    // real wire value from yet, always returns a data_error rather than
    // ever constructing a real `TableFixture`. Confirms the generated
    // `parse()` body is reachable, executable code, not merely code that
    // type-checks without ever actually running.
    let result = TableFixture::parse(&[]);
    assert!(
        result.is_err(),
        "a Table-typed field's own parse() should report a clear \"not yet supported\" error, not panic or succeed"
    );
}
