//! `#[restricted_signature(...)]` -- the native-command sibling of
//! `#[signature(...)]` (see that macro's own doc comment in `lib.rs`), for
//! `native-ping` and future native-command binaries. Deliberately a
//! separate, much smaller macro rather than an extension of the existing
//! one: that one's generated code references `crate::lang::*` paths that
//! only resolve inside a crate with its own `use crush_lang as lang;`
//! alias, and constructs real `types::ValueType` values for argument
//! binding against `Vec<Argument>`'s richer, source-span-tracking model.
//! Neither applies here -- a native command's own bound arguments arrive
//! over the wire as a flat `Vec<(String, RestrictedValue)>` (crush's own
//! client-side binding, on the *calling* side, already resolved
//! positional-vs-named and applied every declared default before ever
//! writing the request -- see `crush-restricted-lang`'s own top doc comment),
//! and its value types are `crush_restricted_lang::value::RestrictedValueType`'s
//! small, fixed set, not the full `ValueType`.
//!
//! From one struct definition, this generates:
//! - the struct itself, unchanged,
//! - `fn parse(args: &[(String, RestrictedValue)]) -> RestrictedResult<Self>`,
//! - `const PARAMETERS_JSON: &str`, the exact JSON array a `.signature`
//!   file's own `"parameters"` field needs -- built as a plain string
//!   *during macro expansion* (every field name/type/description/default
//!   is already known then), not assembled at runtime.
//!
//! This crate doesn't itself need `crush-restricted-lang` as a dependency at
//! all: the generated code below that names
//! `crush_restricted_lang::value::RestrictedValue` etc. is only ever emitted as
//! plain tokens/text during macro expansion, never actually referenced by
//! this macro's own compiled form. It type-checks later, when the
//! *caller's* crate (e.g. `native-ping`, which already depends on
//! `crush-restricted-lang` for other reasons) compiles the struct this macro
//! expanded into.
//!
//! See `native-ping/src/args.rs`'s own doc comment for how a `build.rs`
//! gets `PARAMETERS_JSON` into an actual `.signature` file on disk without
//! that JSON ever being linked into the real, shipped binary at all.

use proc_macro2::{Literal, Span, TokenStream, TokenTree};
use quote::quote;
use syn::spanned::Spanned;
use syn::{Fields, Item, Type};

type NativeSignatureResult<T> = Result<T, TokenStream>;

macro_rules! fail {
    ($span:expr, $msg:expr) => {
        Err(quote::quote_spanned! {$span => compile_error!($msg);})
    };
}

/// This macro's own top-level attribute args: `short_help = "..."`
/// (required, once), `long_help = "..."` (optional, repeatable -- each one
/// becomes its own paragraph, exactly like `#[signature(...)]`'s own
/// `long = "..."`), `example = "..."` (optional, repeatable).
struct TopLevel {
    short_help: String,
    long_help: Vec<String>,
    examples: Vec<String>,
}

fn parse_top_level(metadata: TokenStream) -> NativeSignatureResult<TopLevel> {
    let location = metadata.span();
    let tokens: Vec<TokenTree> = metadata.into_iter().collect();
    let groups: Vec<&[TokenTree]> = tokens
        .split(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == ','))
        .filter(|g| !g.is_empty())
        .collect();

    let mut short_help = None;
    let mut long_help = Vec::new();
    let mut examples = Vec::new();

    for group in groups {
        let (key, value) = match group {
            [TokenTree::Ident(key), TokenTree::Punct(eq), TokenTree::Literal(lit)] if eq.as_char() == '=' => {
                let value: syn::LitStr = syn::parse2(TokenStream::from(TokenTree::Literal(lit.clone())))
                    .map_err(|e| e.to_compile_error())?;
                (key.to_string(), value.value())
            }
            _ => return fail!(location, "expected `key = \"...\"`"),
        };
        match key.as_str() {
            "short_help" => short_help = Some(value),
            "long_help" => long_help.push(value),
            "example" => examples.push(value),
            _ => return fail!(location, "unknown #[restricted_signature(...)] key"),
        }
    }

    let Some(short_help) = short_help else {
        return fail!(location, "#[restricted_signature(...)] requires `short_help = \"...\"`");
    };
    Ok(TopLevel { short_help, long_help, examples })
}

/// The one thing about each field this macro actually needs to know beyond
/// its name/attributes: which `RestrictedValue` variant it round-trips through,
/// and the matching `.signature` JSON `"type"` string. Deliberately a
/// small, fixed set -- `RestrictedValue`'s own set, minus `File`/`Glob`/`Time`/
/// `Float`/`Empty`, none of which any native command has needed a
/// parameter of yet; adding one here when that changes is a small, local
/// edit, not a redesign.
enum FieldKind {
    String,
    Bool,
    Duration,
    /// Any Rust integer type (`i128`, `u64`, `i32`, `usize`, ...) -- the
    /// wire always carries `RestrictedValue::Integer(i128)`; narrowing to the
    /// field's own declared width happens via `TryFrom<i128>` in the
    /// generated `parse()`, matching the hand-written
    /// `native-procs`/`native-ping` code this macro replaces.
    Integer,
    /// A `String` field marked `#[text]`: accepts any of
    /// `one_of $string $file $binary` on the wire, the same three scalar
    /// kinds crush-lang's own `Text` type (`crush-lang/src/signature/
    /// text.rs`) accepts for a builtin's own "any textual value" argument
    /// -- not that type itself (see `RestrictedValue`'s own doc comment for
    /// why this crate doesn't reuse crush-lang types at all), just the same
    /// three wire kinds, normalized to a plain Rust `String` the same way
    /// `Text::as_string` does (a `File`'s own path must be valid UTF-8, a
    /// `Binary`'s own bytes must be valid UTF-8 -- neither is silently
    /// lossy-converted).
    Text,
    /// A table/stream-shaped field, written
    /// `crush_restricted_lang::value::Table<(Col1, Col2, ...)>` (or
    /// `crush_restricted_lang::value::Table<Col>` for a single column -- no
    /// tuple required) -- the fully-qualified path, the same convention a
    /// `chrono::Duration` field already uses (see `native-ping/src/args.rs`'s
    /// own `interval: chrono::Duration` field); `field_kind` matches by last
    /// path segment only (see the `"Duration"` match arm's own comment
    /// below), so the bare, unqualified spelling `Table<...>` works too,
    /// *given* a `use crush_restricted_lang::value::Table;` already in
    /// scope wherever the struct is declared -- this macro's own generated
    /// output re-splices the original field type verbatim and injects no
    /// `use` of its own. `crush_restricted_lang::value::Table<T>` is a real,
    /// reachable type (a bare `PhantomData<T>` marker -- see its own doc
    /// comment for why it needs to exist as a real type at all, rather than
    /// just being a `FieldKind`-internal fiction): a field written with any
    /// *other* name here is rejected the same as any other unrecognized
    /// field type, by the same fallthrough every other unmatched type name
    /// already gets.
    ///
    /// Each `Col*` is itself validated by a recursive `field_kind` call and
    /// must come back as one of this enum's own *non*-`Table` variants --
    /// i.e. a primitive leaf type -- enforcing, at macro-expansion time, the
    /// invariant the "pup pull-based flow control" design doc's own
    /// "Scope" section calls for: `crush-restricted-lang` must not support
    /// nested streams at all, so a stream's columns may never themselves be
    /// struct/list/dict/nested-stream-shaped. See that doc's own
    /// "Open questions" section for why this check belongs here, at
    /// signature-declaration time, rather than only being discovered later
    /// at serialization time.
    ///
    /// `RestrictedValue` itself has no `Table` variant to hold an actual
    /// table *value* in (by design -- see that type's own doc comment in
    /// `crush-restricted-lang/src/value.rs`), so a field of this kind can't
    /// yet be bound from a real wire argument; `parse()` says so plainly,
    /// at the one point it's ever reached, rather than silently
    /// mishandling it. This variant exists purely as the type-level
    /// declaration/validation hook the design doc calls for.
    Table(Vec<FieldKind>),
}

impl FieldKind {
    /// The full JSON `"type"` *value* (already including its own quotes for
    /// a plain scalar, or `{...}` for `Text`'s own `one_of`) -- not just a
    /// bare type name, since `Text` has no single name of its own. Returns
    /// an owned `String` (rather than `&'static str`, like every other
    /// variant could use on its own) only because `Table`'s own value is
    /// assembled recursively from its columns' own `json_type()`s.
    fn json_type(&self) -> String {
        match self {
            FieldKind::String => "\"string\"".to_string(),
            FieldKind::Bool => "\"bool\"".to_string(),
            FieldKind::Duration => "\"duration\"".to_string(),
            FieldKind::Integer => "\"integer\"".to_string(),
            FieldKind::Text => "{\"one_of\": [\"string\", \"file\", \"binary\"]}".to_string(),
            FieldKind::Table(columns) => {
                let column_json: Vec<String> = columns.iter().map(FieldKind::json_type).collect();
                format!("{{\"table\": [{}]}}", column_json.join(", "))
            }
        }
    }
}

/// `Table<...>`'s own single type argument -- either a tuple of column
/// types (`Table<(String, i64)>`), or a single bare type for a one-column
/// table (`Table<String>`, equivalent to `Table<(String,)>` without the
/// awkward 1-tuple trailing comma).
fn table_column_types(ty: &Type) -> NativeSignatureResult<Vec<Type>> {
    let Type::Path(p) = ty else {
        return fail!(ty.span(), "#[restricted_signature(...)] does not support this field type");
    };
    let Some(seg) = p.path.segments.last() else {
        return fail!(ty.span(), "#[restricted_signature(...)] does not support this field type");
    };
    let syn::PathArguments::AngleBracketed(args) = &seg.arguments else {
        return fail!(
            ty.span(),
            "`Table<...>` requires an explicit column type argument, e.g. `Table<(String, i64)>`"
        );
    };
    let type_args: Vec<&Type> = args
        .args
        .iter()
        .filter_map(|a| if let syn::GenericArgument::Type(t) = a { Some(t) } else { None })
        .collect();
    match type_args.as_slice() {
        [single] => match single {
            Type::Tuple(tuple) => Ok(tuple.elems.iter().cloned().collect()),
            other => Ok(vec![(*other).clone()]),
        },
        _ => fail!(
            ty.span(),
            "`Table<...>` takes exactly one type argument -- a tuple of column types, or a single type for a one-column table"
        ),
    }
}

fn field_kind(ty: &Type) -> NativeSignatureResult<FieldKind> {
    let Type::Path(p) = ty else {
        return fail!(ty.span(), "#[restricted_signature(...)] does not support this field type");
    };
    let Some(ident) = p.path.segments.last().map(|s| s.ident.to_string()) else {
        return fail!(ty.span(), "#[restricted_signature(...)] does not support this field type");
    };
    match ident.as_str() {
        "String" => Ok(FieldKind::String),
        "bool" => Ok(FieldKind::Bool),
        // Matched by last path segment only, so both `Duration` and
        // `chrono::Duration` spellings work -- same shortcut
        // `#[signature(...)]`'s own `SignatureType::try_from` takes for
        // its own, analogous type dispatch.
        "Duration" => Ok(FieldKind::Duration),
        "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16" | "u32" | "u64" | "usize" => {
            Ok(FieldKind::Integer)
        }
        // See `FieldKind::Table`'s own doc comment for the full rationale.
        // Each column is validated by recursing into `field_kind` itself --
        // which already is a strict allowlist, erroring on anything not
        // explicitly matched above -- so a struct/list/dict column (an
        // unrecognized type name, e.g. `Vec<...>`/`HashMap<...>`/a plain
        // struct name) is already rejected for free by that existing
        // fallthrough. The one case that existing fallthrough *wouldn't*
        // catch on its own -- a column that is itself another `Table<...>`,
        // which `field_kind` would otherwise happily resolve as `Ok(...)`
        // -- is checked explicitly instead, since nesting a stream inside a
        // stream's own column is exactly the one thing this whole check
        // exists to forbid.
        "Table" => {
            let columns = table_column_types(ty)?;
            let mut kinds = Vec::with_capacity(columns.len());
            for column in &columns {
                match field_kind(column) {
                    Ok(FieldKind::Table(_)) => {
                        return fail!(
                            column.span(),
                            "a stream column type must be primitive -- a nested table/stream column is not supported by crush-restricted-lang"
                        );
                    }
                    Ok(k) => kinds.push(k),
                    // `inner` already carries its own, more specific
                    // `compile_error!(...)` -- e.g. `table_column_types`'s
                    // own "takes exactly one type argument" message for a
                    // malformed nested `Table<...>` column, as opposed to
                    // a genuinely non-primitive column like `Vec<...>` --
                    // appended after this arm's own general-purpose
                    // message rather than discarded, so neither one's
                    // diagnostic is lost. Two `compile_error!` invocations
                    // in the same output both get reported by rustc.
                    Err(inner) => {
                        let mut combined = quote::quote_spanned! { column.span() =>
                            compile_error!("a stream column type must be primitive (string, integer, bool, duration, ...) -- struct/list/dict column types are not supported by crush-restricted-lang");
                        };
                        combined.extend(inner);
                        return Err(combined);
                    }
                }
            }
            Ok(FieldKind::Table(kinds))
        }
        _ => fail!(ty.span(), "#[restricted_signature(...)] does not support this field type"),
    }
}

/// Escapes `"` and `\` for embedding `s` inside a JSON string literal --
/// the only two characters this crate's own hand-written `description`/
/// `default` literals have ever needed, matching the same minimal escaping
/// `native-threads/build.rs`'s own hand-written JSON already gets away
/// with. Not a general JSON encoder: there is no array/object/number
/// value to encode here, only ever a single description/default string.
fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// One field's own description/default attributes. No `unnamed`/`named`
/// support at all: in crush's own argument-binding model, those mark a
/// field as the stray-arguments *collector* (`@ $name`/`@@ $name`, a
/// `Vec`-shaped catch-all for extra positional/named arguments a
/// `Parameter` list doesn't otherwise match -- see the design doc's own
/// `parameters` grammar), not "this is the positional field". An ordinary
/// field is already positional-capable by default, exactly like a
/// builtin's own plain field -- found the hard way, when `host` (a plain
/// `String`, not a collector) was marked `#[unnamed]` here, bound
/// correctly on crush's own client side, but then failed to deserialize
/// at all on the wire (`native-wire (minimal): missing element`) the
/// moment `native-ping` tried to read it back: crush's own
/// `write_native_request`/binding path serializes a collector field very
/// differently from a scalar one, and a single `String` field is never a
/// valid collector target in the first place. Removing the attribute
/// entirely, rather than just not using it, means no future
/// `#[restricted_signature(...)]` caller can repeat this mistake.
struct FieldMeta {
    description: Option<String>,
    /// The attribute's own token, rendered to JSON as-is for a number/bool
    /// literal, or JSON-escaped and quoted for a string literal -- never
    /// itself validated against the field's own `FieldKind` beyond that
    /// (an incompatible pairing, e.g. `#[default(true)]` on a `String`
    /// field, is caught the same way a hand-written `.signature`'s own
    /// mismatched default would be: at the point something tries to parse
    /// it back, not here).
    default_json: Option<String>,
    /// `#[text]` -- see `FieldKind::Text`'s own doc comment. Only valid on
    /// a plain `String` field; checked where this is consumed, not here.
    text: bool,
}

fn field_meta(attrs: &[syn::Attribute]) -> NativeSignatureResult<FieldMeta> {
    let mut description = None;
    let mut default_json = None;
    let mut text = false;
    for attr in attrs {
        if attr.path.is_ident("description") {
            let lit: syn::LitStr = attr.parse_args().map_err(|e| e.to_compile_error())?;
            description = Some(lit.value());
        } else if attr.path.is_ident("default") {
            let lit: syn::Lit = attr.parse_args().map_err(|e| e.to_compile_error())?;
            default_json = Some(match lit {
                syn::Lit::Str(s) => format!("\"{}\"", json_escape(&s.value())),
                syn::Lit::Int(i) => i.base10_digits().to_string(),
                syn::Lit::Bool(b) => b.value.to_string(),
                other => return fail!(other.span(), "#[default(...)] must be a string, integer, or bool literal"),
            });
        } else if attr.path.is_ident("text") {
            text = true;
        } else if attr.path.is_ident("unnamed") {
            return fail!(
                attr.span(),
                "#[unnamed] is not supported here -- an ordinary field is already positional-capable by default"
            );
        }
    }
    Ok(FieldMeta { description, default_json, text })
}

pub fn restricted_signature_real(metadata: TokenStream, input: TokenStream) -> NativeSignatureResult<TokenStream> {
    let top = parse_top_level(metadata)?;
    let root: Item = syn::parse2(input).map_err(|e| e.to_compile_error())?;
    let Item::Struct(mut s) = root else {
        return fail!(Span::call_site(), "#[restricted_signature(...)] only applies to a struct");
    };
    let struct_name = s.ident.clone();
    let Fields::Named(fields) = &mut s.fields else {
        return fail!(struct_name.span(), "#[restricted_signature(...)] requires named fields");
    };

    let mut parse_assignments = TokenStream::new();
    let mut parameter_json_entries: Vec<String> = Vec::new();

    for field in fields.named.iter_mut() {
        let Some(name) = field.ident.clone() else {
            return fail!(field.span(), "#[restricted_signature(...)] requires named fields");
        };
        let name_str = name.to_string();
        let name_lit = Literal::string(&name_str);
        let mut kind = field_kind(&field.ty)?;
        let meta = field_meta(&field.attrs)?;
        if meta.text {
            if !matches!(kind, FieldKind::String) {
                return fail!(field.span(), "#[text] only applies to a `String` field");
            }
            kind = FieldKind::Text;
        }
        // `description`/`default`/`text` are this macro's own helper
        // attributes, consumed above -- Rust has no automatic "helper
        // attribute" declaration for a `#[proc_macro_attribute]` (unlike
        // `#[proc_macro_derive(..., attributes(...))]`), so leaving them
        // in place would make the struct this macro re-emits below fail
        // to compile with "cannot find attribute" the moment anything
        // tries to resolve them as real attributes on their own.
        field.attrs.retain(|attr| {
            !attr.path.is_ident("description") && !attr.path.is_ident("default") && !attr.path.is_ident("text")
        });

        let ty = &field.ty;
        // No command name prefix -- this macro is generic, reused by
        // whichever native command declares a struct with it, not just
        // `native-ping`.
        let missing_or_wrong_type = format!("missing or wrong-typed argument `{name_str}`");
        let out_of_range = format!("argument `{name_str}` is out of range");
        let extraction = match kind {
            FieldKind::String => quote! {
                match crush_restricted_lang::find_restricted_argument(_args, #name_lit) {
                    Some(crush_restricted_lang::value::RestrictedValue::String(s)) => s.clone(),
                    _ => return crush_restricted_lang::errors::data_error(#missing_or_wrong_type),
                }
            },
            FieldKind::Bool => quote! {
                match crush_restricted_lang::find_restricted_argument(_args, #name_lit) {
                    Some(crush_restricted_lang::value::RestrictedValue::Bool(b)) => *b,
                    _ => return crush_restricted_lang::errors::data_error(#missing_or_wrong_type),
                }
            },
            FieldKind::Duration => quote! {
                match crush_restricted_lang::find_restricted_argument(_args, #name_lit) {
                    Some(crush_restricted_lang::value::RestrictedValue::Duration(d)) => *d,
                    _ => return crush_restricted_lang::errors::data_error(#missing_or_wrong_type),
                }
            },
            FieldKind::Integer => quote! {
                match crush_restricted_lang::find_restricted_argument(_args, #name_lit) {
                    Some(crush_restricted_lang::value::RestrictedValue::Integer(i)) => {
                        match <#ty as std::convert::TryFrom<i128>>::try_from(*i) {
                            Ok(v) => v,
                            Err(_) => return crush_restricted_lang::errors::data_error(#out_of_range),
                        }
                    }
                    _ => return crush_restricted_lang::errors::data_error(#missing_or_wrong_type),
                }
            },
            // Matches `Text::as_string` (`crush-lang/src/signature/text.rs`)
            // exactly: a `File`'s own path, and a `Binary`'s own bytes, must
            // each be valid UTF-8 or this is a real error -- never silently
            // lossy-converted.
            FieldKind::Text => {
                let invalid_utf8 = format!("argument `{name_str}` is not valid UTF-8");
                quote! {
                    match crush_restricted_lang::find_restricted_argument(_args, #name_lit) {
                        Some(crush_restricted_lang::value::RestrictedValue::String(s)) => s.clone(),
                        Some(crush_restricted_lang::value::RestrictedValue::File(p)) => match p.to_str() {
                            Some(s) => s.to_string(),
                            None => return crush_restricted_lang::errors::data_error(#invalid_utf8),
                        },
                        Some(crush_restricted_lang::value::RestrictedValue::Binary(b)) => match String::from_utf8(b.clone()) {
                            Ok(s) => s,
                            Err(_) => return crush_restricted_lang::errors::data_error(#invalid_utf8),
                        },
                        _ => return crush_restricted_lang::errors::data_error(#missing_or_wrong_type),
                    }
                }
            }
            // `RestrictedValue` has no `Table` variant to extract an actual
            // value out of at all (see `FieldKind::Table`'s own doc
            // comment) -- `return <expr>` (no trailing `;`: this whole
            // block is spliced in as `#name: #extraction,`, an *expression*
            // position, and a trailing `;` here would make it a statement
            // followed by a stray `;` before the field's own trailing
            // comma -- a real syntax error a from-scratch downstream
            // compile caught, since the unit tests below never actually
            // compile this generated code, only inspect whether expansion
            // itself returned `Ok`/`Err`), not a placeholder value, since
            // `return <expr>` type-checks as any expected type via
            // never-type coercion, and this really is a hard "not yet
            // supported" rather than a value this code could ever
            // plausibly produce.
            FieldKind::Table(_) => {
                let not_yet_supported =
                    format!("argument `{name_str}` is table/stream-typed, which #[restricted_signature(...)]'s own parse() does not yet support binding from a wire argument");
                quote! {
                    return crush_restricted_lang::errors::data_error(#not_yet_supported)
                }
            }
        };
        parse_assignments.extend(quote! { #name: #extraction, });

        let mut entry = format!(
            "{{\"name\": \"{}\", \"type\": {}",
            json_escape(&name_str),
            kind.json_type()
        );
        if let Some(d) = &meta.description {
            entry.push_str(&format!(", \"description\": \"{}\"", json_escape(d)));
        }
        if let Some(default_json) = &meta.default_json {
            entry.push_str(&format!(", \"default\": {default_json}"));
        }
        entry.push('}');
        parameter_json_entries.push(entry);
    }

    let parameters_json = format!("[{}]", parameter_json_entries.join(", "));
    let parameters_json_lit = Literal::string(&parameters_json);
    // Already-quoted JSON (`"\"...\""`), matching `LONG_HELP_JSON`/
    // `EXAMPLES_JSON` below -- every one of these splices directly into a
    // larger JSON document as-is, with no further quoting needed at the
    // call site.
    let short_help_lit = Literal::string(&format!("\"{}\"", json_escape(&top.short_help)));
    let long_help_json = format!(
        "[{}]",
        top.long_help.iter().map(|l| format!("\"{}\"", json_escape(l))).collect::<Vec<_>>().join(", ")
    );
    let long_help_json_lit = Literal::string(&long_help_json);
    let examples_json = format!(
        "[{}]",
        top.examples.iter().map(|e| format!("\"{}\"", json_escape(e))).collect::<Vec<_>>().join(", ")
    );
    let examples_json_lit = Literal::string(&examples_json);

    let generated = quote! {
        #s

        impl #struct_name {
            /// Everything `#[restricted_signature(...)]`'s own field attributes
            /// described, as the exact JSON a `.signature` file's own
            /// `"parameters"` array needs -- built once, during this
            /// macro's own expansion, from the struct definition right
            /// above. Never referenced by this struct's own `parse()`
            /// below, so an ordinary build (of the real, shipped binary)
            /// drops it via plain dead-code elimination; only a `build.rs`
            /// that pulls in this same struct definition via `include!`
            /// (see `native-ping/src/args.rs`'s own doc comment) ever
            /// actually reads it, to write the real `.signature` file.
            pub const PARAMETERS_JSON: &'static str = #parameters_json_lit;
            pub const SHORT_HELP_JSON: &'static str = #short_help_lit;
            pub const LONG_HELP_JSON: &'static str = #long_help_json_lit;
            pub const EXAMPLES_JSON: &'static str = #examples_json_lit;

            /// Parses this struct from the caller's own already-bound
            /// wire arguments. "Missing" is a genuine protocol error here,
            /// not a per-call omission to fall back on: crush's own
            /// client-side binding already resolved every positional
            /// argument and applied every declared default before ever
            /// writing the request (see this module's own top doc
            /// comment) -- every field this struct declares is always
            /// present in `_args` for a well-formed request.
            // A `Table`-typed field's own generated extraction always
            // unconditionally `return`s (see `FieldKind::Table`'s own doc
            // comment) -- if such a field is declared anywhere but last,
            // every struct-literal field initializer written after it in
            // this same expression is genuinely unreachable, and rustc's
            // own lint says so correctly; `#[allow(unreachable_code)]`
            // here is only ever needed in that case, and is a no-op
            // otherwise.
            #[allow(unreachable_code)]
            pub fn parse(_args: &[(String, crush_restricted_lang::value::RestrictedValue)]) -> crush_restricted_lang::errors::RestrictedResult<Self> {
                Ok(#struct_name { #parse_assignments })
            }
        }
    };

    Ok(generated)
}

// Mirrors the pattern `signature/src/lib.rs`'s own `mod tests` uses for
// `signature_real()`: call `restricted_signature_real()` -- the plain
// function this module's `#[proc_macro_attribute]` wrapper in `lib.rs`
// delegates to -- directly, rather than actually expanding
// `#[restricted_signature(...)]` on a struct compiled elsewhere (which
// would need a real `crush_restricted_lang` dependency at the call site;
// this crate has none -- see this file's own top doc comment). Calling the
// function directly sidesteps that entirely, and lets these tests check
// only what's actually under test here -- did macro expansion accept or
// reject the input? -- without pinning down any particular wording, since
// a `Result::Err` here is exactly what becomes a `compile_error!(...)` for
// a real caller of the macro.
#[cfg(test)]
mod tests {
    use super::restricted_signature_real;
    use proc_macro2::TokenStream;
    use std::str::FromStr;

    fn expand(metadata: &str, input: &str) -> Result<TokenStream, TokenStream> {
        restricted_signature_real(TokenStream::from_str(metadata).unwrap(), TokenStream::from_str(input).unwrap())
    }

    #[test]
    fn restricted_signature_rejects_a_struct_typed_stream_column() {
        let result = expand(
            "short_help = \"dummy\"",
            "struct Foo {
                rows: Table<(String, SomeStruct)>,
            }",
        );
        assert!(
            result.is_err(),
            "a stream field with a struct-typed (non-primitive) column should be rejected"
        );
    }

    #[test]
    fn restricted_signature_rejects_a_list_typed_stream_column() {
        let result = expand(
            "short_help = \"dummy\"",
            "struct Foo {
                rows: Table<(String, Vec<String>)>,
            }",
        );
        assert!(
            result.is_err(),
            "a stream field with a list-typed (Vec<...>, non-primitive) column should be rejected"
        );
    }

    #[test]
    fn restricted_signature_rejects_a_dict_typed_stream_column() {
        let result = expand(
            "short_help = \"dummy\"",
            "struct Foo {
                rows: Table<(String, HashMap<String, String>)>,
            }",
        );
        assert!(
            result.is_err(),
            "a stream field with a dict-typed (HashMap<...>, non-primitive) column should be rejected"
        );
    }

    #[test]
    fn restricted_signature_rejects_a_nested_stream_typed_stream_column() {
        let result = expand(
            "short_help = \"dummy\"",
            "struct Foo {
                rows: Table<(String, Table<String>)>,
            }",
        );
        assert!(
            result.is_err(),
            "a stream field with a nested table/stream (non-primitive) column should be rejected"
        );
    }

    #[test]
    fn restricted_signature_accepts_a_primitive_only_stream_column() {
        let result = expand(
            "short_help = \"dummy\"",
            "struct Foo {
                rows: Table<(String, i64, bool, Duration)>,
            }",
        );
        assert!(
            result.is_ok(),
            "a stream field whose columns are all primitive types should be accepted"
        );
    }

    #[test]
    fn restricted_signature_accepts_a_single_primitive_column_without_a_tuple() {
        let result = expand(
            "short_help = \"dummy\"",
            "struct Foo {
                rows: Table<String>,
            }",
        );
        assert!(
            result.is_ok(),
            "a one-column table need not be written as an awkward 1-tuple"
        );
    }

    #[test]
    fn restricted_signature_accepts_a_zero_column_table() {
        // `Table<()>` -- the empty tuple -- is intentionally accepted as a
        // degenerate, zero-column table rather than rejected: there's
        // nothing non-primitive about having no columns at all, and
        // rejecting it would need its own special-cased check for no real
        // safety benefit. Documented here so the behavior is a deliberate,
        // tested choice rather than an untested accident.
        let result = expand(
            "short_help = \"dummy\"",
            "struct Foo {
                rows: Table<()>,
            }",
        );
        assert!(result.is_ok(), "a zero-column table should be accepted, not rejected");
    }
}
