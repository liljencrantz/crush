use crate::signature::Signature;
/**
This macro is used on command signature structs. It outputs methods that let you
parse and declare a command based on its signature.
 */
use proc_macro2;
use proc_macro2::{Ident, Span};
use proc_macro2::{Literal, TokenStream, TokenTree};
use quote::{quote, quote_spanned, ToTokens};
use simple_signature::SimpleSignature;
use syn::spanned::Spanned;
use syn::{Attribute, Item};

mod restricted_signature;
mod signature;
mod simple_signature;
mod value_type_tokens;

macro_rules! fail {
    ($span:expr, $msg:literal) => {
        Err(quote_spanned! {$span => compile_error!($msg);})
    };
}

type SignatureResult<T> = Result<T, TokenStream>;

fn call_is_named(attr: &Attribute, name: &str) -> bool {
    let path = &attr.path;
    match (&path.leading_colon, path.segments.len()) {
        (None, 1) => {
            let seg = &path.segments[0];
            seg.ident.to_string().as_str() == name
        }
        _ => false,
    }
}

fn call_is_default(attr: &Attribute) -> bool {
    call_is_named(attr, "default")
}

fn call_values(attr: &Attribute) -> SignatureResult<Vec<TokenTree>> {
    let mut res = Vec::new();
    for tree in attr.tokens.clone().into_iter() {
        res.push(tree);
    }
    Ok(res)
}

fn call_literals(attr: &Attribute) -> SignatureResult<Vec<Literal>> {
    let mut res = Vec::new();
    for tree in attr.tokens.clone().into_iter() {
        match tree {
            TokenTree::Group(g) => {
                for item in g.stream().into_iter() {
                    match item {
                        TokenTree::Literal(l) => res.push(l),
                        TokenTree::Punct(_) => {}
                        _ => return fail!(attr.span(), "All values must be literals"),
                    }
                }
            }
            _ => return fail!(attr.span(), "All values must be literals"),
        }
    }
    Ok(res)
}

fn call_trees(attr: &Attribute) -> SignatureResult<Vec<TokenTree>> {
    let mut res = Vec::new();
    for tree in attr.tokens.clone().into_iter() {
        match tree {
            TokenTree::Group(g) => {
                for item in g.stream().into_iter() {
                    match item {
                        TokenTree::Punct(_) => {}
                        item => res.push(item),
                    }
                }
            }
            _ => return fail!(attr.span(), "All values must be grou"),
        }
    }
    Ok(res)
}

fn call_literal(attr: &Attribute) -> SignatureResult<Literal> {
    let mut res = call_literals(attr)?;
    if res.len() == 1 {
        Ok(res.remove(0))
    } else {
        fail!(attr.span(), "Expected one description argument")
    }
}

fn call_value(attr: &Attribute) -> SignatureResult<TokenTree> {
    let values = call_values(attr)?;
    if values.len() == 1 {
        Ok(values[0].clone())
    } else {
        fail!(attr.span(), "Expected exactly one literal")
    }
}

struct Metadata {
    identifier: Ident,
    name: String,
    can_block: bool,
    needs_scope: bool,
    short_description: Option<String>,
    long_description: Vec<String>,
    example: Vec<String>,
    output: Option<TokenStream>,
    dynamic_output: Option<TokenStream>,
    /// `#[signature(..., complete = some_fn)]` -- a whole-command completion hook,
    /// as opposed to the existing per-argument `#[custom_completion(some_fn)]`
    /// (parsed in `parse_struct_field`, stored per-`Parameter`, not here). See
    /// `CrushCommand::complete`'s own doc comment for why a command would want
    /// this instead: completing its arguments as a single unit (e.g. by shelling
    /// out to another program's own completion engine) rather than one argument's
    /// value at a time.
    complete: Option<TokenStream>,
    #[allow(unused)]
    condition: bool,
    path: Vec<String>,
}

/// Strip a raw identifier's `r#` prefix, if present -- e.g. turns the Rust field name
/// `r#type` (raw because `type` is a reserved word) back into the crush-facing argument
/// name `type`. Used everywhere a field's `Ident` is turned into a string for crush to
/// see (argument matching, help text, usage strings) rather than re-emitted as a token
/// in generated Rust code, where the raw form is required to stay valid.
pub(crate) fn unraw(ident: &Ident) -> String {
    let s = ident.to_string();
    match s.strip_prefix("r#") {
        Some(rest) => rest.to_string(),
        None => s,
    }
}

fn unescape(s: &str) -> String {
    let mut res = "".to_string();
    let mut was_backslash = false;
    for c in s[1..s.len() - 1].chars() {
        if was_backslash {
            match c {
                'n' => res += "\n",
                'r' => res += "\r",
                't' => res += "\t",
                _ => res += &c.to_string(),
            }
            was_backslash = false;
        } else if c == '\\' {
            was_backslash = true;
        } else {
            res += &c.to_string();
        }
    }
    res
}

fn parse_full_name(
    location: Span,
    name_tree: &[TokenTree],
) -> SignatureResult<(String, Ident, Vec<String>)> {
    let mut res = vec![];
    for el in name_tree.into_iter() {
        match el {
            TokenTree::Ident(l) => res.push(l),
            TokenTree::Punct(p) => {
                if p.as_char() != '.' {
                    return fail!(el.span(), "Unexpected punctuation");
                }
            }
            TokenTree::Group(_) | TokenTree::Literal(_) => {
                return fail!(el.span(), "Expected command name to be an identifier");
            }
        }
    }

    if res.len() < 1 {
        return fail!(location.span(), "Expected identifier");
    }

    let i = res.pop().unwrap();
    return Ok((
        unraw(i),
        i.clone(),
        res.iter().map(|id| id.to_string()).collect(),
    ));
}

fn parse_metadata(metadata: TokenStream) -> SignatureResult<Metadata> {
    let mut can_block = true;
    let mut needs_scope = true;
    let mut example = Vec::new();
    let mut short_description = None;
    let mut long_description = Vec::new();
    let mut output: Option<TokenStream> = None;
    let mut dynamic_output: Option<TokenStream> = None;
    let mut complete: Option<TokenStream> = None;
    let mut condition = false;

    let location = metadata.span().clone();
    let metadata_iter = metadata.into_iter().collect::<Vec<_>>();
    let v = metadata_iter
        .split(|e| match e {
            TokenTree::Punct(p) => p.as_char() == ',',
            _ => false,
        })
        .collect::<Vec<_>>();
    if v.len() == 0 {
        return fail!(location, "No name specified");
    }

    let (name, identifier, path) = parse_full_name(location, v[0])?;

    for meta in &v[1..] {
        if meta.len() == 0 {
            continue;
        }
        if let TokenTree::Ident(name) = &meta[0] {
            if name.to_string().as_str() == "output" && meta.len() > 2 {
                let mut tmp = TokenStream::new();
                for s in &meta[2..] {
                    tmp.extend(s.into_token_stream());
                }
                output = Some(tmp);
            } else if name.to_string().as_str() == "dynamic_output" && meta.len() > 2 {
                let mut tmp = TokenStream::new();
                for s in &meta[2..] {
                    tmp.extend(s.into_token_stream());
                }
                dynamic_output = Some(tmp);
            } else if name.to_string().as_str() == "complete" && meta.len() > 2 {
                let mut tmp = TokenStream::new();
                for s in &meta[2..] {
                    tmp.extend(s.into_token_stream());
                }
                complete = Some(tmp);
            } else {
                if meta.len() != 3 {
                    return fail!(meta[0].span(), "Invalid parameter format");
                }
                match (&meta[1], &meta[2]) {
                    (TokenTree::Punct(p), TokenTree::Literal(l)) => {
                        let unescaped = unescape(&l.to_string());
                        match (name.to_string().as_str(), p.as_char()) {
                            ("short", '=') => short_description = Some(unescaped),
                            ("long", '=') => long_description.push(unescaped),
                            ("example", '=') => example.push(unescaped),
                            _ => return fail!(l.span(), "Unknown argument"),
                        }
                    }
                    (TokenTree::Punct(p), TokenTree::Ident(l)) => {
                        match (name.to_string().as_str(), p.as_char()) {
                            ("can_block", '=') => {
                                can_block = match l.to_string().as_str() {
                                    "true" => true,
                                    "false" => false,
                                    _ => return fail!(l.span(), "Expected a boolean value"),
                                }
                            }
                            ("needs_scope", '=') => {
                                needs_scope = match l.to_string().as_str() {
                                    "true" => true,
                                    "false" => false,
                                    _ => return fail!(l.span(), "Expected a boolean value"),
                                }
                            }
                            ("condition", '=') => {
                                condition = match l.to_string().as_str() {
                                    "true" => true,
                                    "false" => false,
                                    _ => return fail!(l.span(), "Expected a boolean value"),
                                }
                            }
                            _ => return fail!(l.span(), "Unknown argument"),
                        }
                    }
                    _ => return fail!(meta[0].span(), "Invalid parameter format"),
                }
            }
        }
    }

    Ok(Metadata {
        identifier,
        name,
        can_block,
        needs_scope,
        short_description,
        long_description,
        example,
        output,
        dynamic_output,
        complete,
        condition,
        path,
    })
}

fn generate_signature(path: &[String], signature: Vec<String>) -> String {
    // `path` never includes the command's own name (`parse_full_name` pops that off
    // into `signature[0]` instead), so this is the one place that reassembles the
    // full, actually-typeable reference -- and a dotted bareword command never
    // resolves on its own (see CLAUDE.md: `fs.files` is ambiguous with a real
    // external `files` command found via PATH in a `fs` directory), so it needs the
    // `$` that every other dotted value reference in a signature already gets (e.g.
    // the `$string`/`$binary` alternatives in a `one_of` argument type).
    let full_name = if path.is_empty() {
        signature[0].clone()
    } else {
        format!("${}.{}", path.join("."), signature[0])
    };
    match (signature[0].as_str(), signature.len()) {
        ("__add__", 2) => format!(
            "{} + {} # Only available in expression mode",
            full_name, signature[1]
        ),
        ("__sub__", 2) => format!(
            "{} - {} # Only available in expression mode",
            full_name, signature[1]
        ),
        ("__mul__", 2) => format!(
            "{} * {} # Only available in expression mode",
            full_name, signature[1]
        ),
        ("__div__", 2) => format!(
            "{} / {} # Only available in expression mode",
            full_name, signature[1]
        ),
        ("__getitem__", 2) => format!("{}[{}]", full_name, signature[1]),
        ("__setitem__", 3) => format!("{}[{}] = {}", full_name, signature[1], signature[2]),
        ("match", 2) => format!("{} =~ {}", full_name, signature[1]),
        ("not_match", 2) => format!("{} !~ {}", full_name, signature[1]),
        _ if signature.len() == 1 => full_name,
        _ => format!("{} {}", full_name, signature[1..].join(" ")),
    }
}

fn signature_real(metadata: TokenStream, input: TokenStream) -> SignatureResult<TokenStream> {
    let metadata_location = metadata.span();
    let metadata = parse_metadata(metadata)?;

    let description = Literal::string(
        metadata
            .short_description
            .unwrap_or_else(|| "Missing description".to_string())
            .as_str(),
    );

    let command_invocation = metadata.identifier;
    let command_name = Literal::string(&metadata.name);
    let can_block = Ident::new(
        if metadata.can_block { "true" } else { "false" },
        metadata_location,
    );
    let needs_scope = Ident::new(
        if metadata.needs_scope { "true" } else { "false" },
        metadata_location,
    );

    let root: Item = syn::parse2(input).expect("Invalid syntax tree");

    // The `long_help` text is assembled at runtime (inside the generated `create_command()`,
    // not at macro-expansion time) because an argument's type -- shown in its bullet whenever
    // it has no default value -- must come from the real `ValueType`'s own `Display` impl
    // (see `format!(" ({})", (#crush_internal_type).to_string())` below) rather than a
    // hand-duplicated compile-time string, which has drifted from the real type before (e.g.
    // the `Number` synopsis's hardcoded "one_of $float $integer" vs. the real declared
    // `Integer, Float` order). `section_stmts` accumulates the Rust statements that push each
    // section's text into a local `_sections: Vec<AnyStr>` at runtime; `has_content` mirrors
    // that Vec's emptiness at compile time, since which sections exist -- just not their
    // bullets' exact text -- is fully known at macro-expansion time. Using `AnyStr` (rather
    // than `String`) means every static section -- which is almost all of them, the per-
    // argument bullet line being the one exception -- costs nothing to push.
    let mut section_stmts = TokenStream::new();
    let mut has_content = false;
    if !metadata.long_description.is_empty() {
        let text = Literal::string(&metadata.long_description.join("\n"));
        section_stmts.extend(quote! { _sections.push(crate::lang::any_str::AnyStr::Borrowed(#text)); });
        has_content = true;
    }
    let mut signature = vec![metadata.name.to_string()];
    let output = metadata
        .output
        .map(|o| quote! {#o})
        .unwrap_or(quote! {crate::lang::command::OutputType::Unknown});
    let dynamic_output = metadata
        .dynamic_output
        .map(|o| quote! {Some(#o)})
        .unwrap_or(quote! {None});
    let complete = metadata
        .complete
        .map(|o| quote! {Some(#o)})
        .unwrap_or(quote! {None});

    match root {
        Item::Struct(mut s) => {
            let mut named_matchers = proc_macro2::TokenStream::new();
            let mut values = proc_macro2::TokenStream::new();
            let mut unnamed_mutations = proc_macro2::TokenStream::new();
            let mut assignments = proc_macro2::TokenStream::new();
            let mut named_fallback = proc_macro2::TokenStream::new();
            let mut had_unnamed_target = false;
            let mut had_named_target = false;
            let struct_name = s.ident.clone();

            let mut argument_desciptions = quote! {};
            // Whether every field's `Parameter` (built into `argument_desciptions` below)
            // can be a compile-time constant -- true unless some field has a `#[default(...)]`
            // or `#[values(...)]`, since those build a `Value`/`Vec<Value>` that may need a
            // real heap allocation (e.g. a `Value::String` default, or any `#[values(...)]`
            // list at all -- `Vec` literals are never const). When true, the whole array is
            // emitted as `AnySequence::Borrowed(&[...])`, rvalue-static-promoted to a
            // `&'static` slice with zero runtime allocation; otherwise it falls back to
            // `AnySequence::Owned(vec![...])`, exactly like before this field was added.
            let mut completion_data_const_eligible = true;

            for field in &mut s.fields {
                let mut default_value = None;
                let mut default_value_node = quote! {None};
                let mut is_unnamed_target = false;
                let mut is_named_target = false;
                let mut allowed_values = None;
                let mut description = None;
                let mut completion_command = quote! {None};
                let mut is_dirs_only = false;
                let mut is_file_completion = false;
                let mut is_executable = false;
                let mut is_content = false;

                if !field.attrs.is_empty() {
                    for attr in &field.attrs {
                        if call_is_default(attr) {
                            default_value = Some(call_value(attr)?);
                            default_value_node =
                                quote! {Some(crate::lang::value::Value::from(#default_value))};
                        } else if call_is_named(attr, "unnamed") {
                            if had_unnamed_target {
                                return fail!(
                                    attr.span(),
                                    "A signature struct can only have one #[unnamed()] field"
                                );
                            }
                            is_unnamed_target = true;
                        } else if call_is_named(attr, "named") {
                            if had_named_target {
                                return fail!(
                                    attr.span(),
                                    "A signature struct can only have one #[named()] field"
                                );
                            }
                            is_named_target = true;
                        } else if call_is_named(attr, "values") {
                            allowed_values = Some(call_trees(attr)?);
                        } else if call_is_named(attr, "custom_completion") {
                            let name = call_value(attr)?;
                            completion_command = quote! {Some(#name)};
                        } else if call_is_named(attr, "description") {
                            description = Some(unescape(&(call_literal(attr)?.to_string())));
                        } else if call_is_named(attr, "directories_only") {
                            is_dirs_only = true;
                        } else if call_is_named(attr, "file_completion") {
                            is_file_completion = true;
                        } else if call_is_named(attr, "executable") {
                            is_executable = true;
                        } else if call_is_named(attr, "content") {
                            is_content = true;
                        }
                    }
                }
                field.attrs = Vec::new();
                completion_data_const_eligible &=
                    default_value.is_none() && allowed_values.is_none();
                let name = &field.ident.clone().unwrap();

                let field_signature = Signature::new(
                    &field.ty,
                    name,
                    default_value.clone(),
                    is_unnamed_target,
                    allowed_values,
                )?;
                // A path parameter is completed with file names, as is a directory
                // one and a `Text` marked `#[file_completion]`.
                is_file_completion |= field_signature.is_path() || is_dirs_only || is_executable;
                // `#[content]`: a `BinaryInput` whose string is the data itself, not a
                // path (`$pty` `write "ls\n"`), so its strings aren't file names.
                if is_content {
                    if is_file_completion && !field_signature.is_path() {
                        return fail!(
                            field.span(),
                            "#[content] can't be combined with #[file_completion], #[directories_only] or #[executable]"
                        );
                    }
                    is_file_completion = false;
                }
                let type_data = field_signature.type_data()?;

                // `type_data.bullet_name`, when set (only ever for a
                // `#[named()]` `OrderedStringMap<T>` collector field, see
                // its own doc comment), overrides what this parameter's own
                // `Parameter.name` shows in help/completion -- "<any>=$type"
                // instead of the real Rust field name, since the field
                // itself has no single fixed name a caller would ever write
                // at all. Not used anywhere else in this macro, so there's
                // nothing else that still needs the raw field name once this
                // is built.
                let name_string = Literal::string(&type_data.bullet_name.clone().unwrap_or_else(|| unraw(name)));

                // `List`/`Dict` box their inner `ValueType`(s) (`Box<ValueType>`), and a
                // `Box` always has drop glue -- it deallocates on drop, regardless of what
                // it holds -- so a `Parameter` whose `value_type` is one of these can never
                // be part of an rvalue-static-promoted `&'static` array, no matter how the
                // `Box` gets built (`Box::new` has special compiler support that makes it
                // usable in a `const` context; that doesn't change whether the *result* can
                // be promoted to 'static). This only disqualifies this one field's
                // `Parameter`, so it's an AND across every field like the default/allowed
                // check above, not a per-command one-shot decision. A `Struct` is
                // built by a (const) function call, `ValueType::empty_struct()`, and a
                // function call is never promoted either.
                completion_data_const_eligible &= !matches!(
                    type_data.crush_internal_type,
                    types::ValueType::List(_) | types::ValueType::Dict(_) | types::ValueType::Struct(_)
                );

                signature.push(type_data.signature);

                let initialize = type_data.initialize;
                let mappings = type_data.mappings;
                values.extend(initialize);

                if is_named_target {
                    named_fallback.extend(mappings)
                } else {
                    named_matchers.extend(mappings);
                }

                if !had_unnamed_target || default_value.is_some() {
                    if let Some(mutate) = type_data.unnamed_mutate {
                        unnamed_mutations.extend(quote! {
                            #mutate
                        });
                    }
                }

                assignments.extend(type_data.assign);
                had_unnamed_target |= is_unnamed_target;
                had_named_target |= is_named_target;
                let crush_internal_type =
                    crate::value_type_tokens::value_type_to_tokens(&type_data.crush_internal_type);

                let allowed_values = match &type_data.allowed_values {
                    None => quote! { None },
                    Some(literals) => {
                        let mut literal_params = proc_macro2::TokenStream::new();
                        for l in literals {
                            literal_params.extend(quote! { crate::lang::value::Value::from(#l),});
                        }
                        let res = quote! {
                            Some(vec![#literal_params])
                        };
                        res
                    }
                };

                // `Some(AnyStr::Borrowed(...))`, not `Some(#description.into())`, for the
                // same const-context reason the comment just below gives for `name` --
                // this is what lets `SimpleCommand`/`ConditionCommand`'s own `long_help()`
                // build a real "## Input signature" section at help-render time straight
                // from this real, already-parsed `Parameter` list (see
                // `crate::lang::command::input_signature_section`), instead of this macro
                // baking a separate copy of the same bullet text into `long_help` itself up
                // front -- the two would drift (and did: this field used to always be
                // `None`, with the bullet text built as a second, parallel copy here).
                let description_tokens = match &description {
                    Some(d) => {
                        let lit = Literal::string(d);
                        quote! { Some(crate::lang::any_str::AnyStr::Borrowed(#lit)) }
                    }
                    None => quote! { None },
                };

                argument_desciptions = quote! {
                    #argument_desciptions
                    crate::lang::command::Parameter {
                        // `AnyStr::Borrowed(...)`, not `#name_string.into()` -- a plain
                        // enum-variant constructor is usable in a const context (needed for
                        // `completion_data_const_eligible`'s rvalue static promotion below),
                        // but calling the generic `Into` trait method is not, even though it
                        // would produce the exact same value here.
                        name: crate::lang::any_str::AnyStr::Borrowed(#name_string),
                        value_type: #crush_internal_type,
                        allowed: #allowed_values,
                        description: #description_tokens,
                        complete: #completion_command,
                        named: #is_named_target,
                        unnamed: #is_unnamed_target,
                        default: #default_value_node,
                        dirs_only: #is_dirs_only,
                        file_completion: #is_file_completion,
                        executable: #is_executable,
                        annotated: false,
                    },
                };
            }

            if !had_unnamed_target {
                unnamed_mutations.extend(quote! {
                    if !_unnamed.is_empty() {
                        let (_value, _source) = &_unnamed[0];
                        return crate::lang::errors::argument_error(format!("Stray unnamed argument"), &_source);
                    }
                });
            }

            if !metadata.example.is_empty() {
                if has_content {
                    section_stmts.extend(quote! { _sections.push(crate::lang::any_str::AnyStr::Borrowed("")); });
                }
                let mut example_lines = vec!["# Examples".to_string(), "".to_string()];
                example_lines.extend(metadata.example.iter().map(|e| format!("    {}", e)));
                let text = Literal::string(&example_lines.join("\n"));
                section_stmts.extend(quote! { _sections.push(crate::lang::any_str::AnyStr::Borrowed(#text)); });
                has_content = true;
            }

            let signature_literal = Literal::string(&generate_signature(&metadata.path, signature));

            let long_description = if has_content {
                quote! {
                    Some({
                        let mut _sections: Vec<crate::lang::any_str::AnyStr> = Vec::new();
                        #section_stmts
                        _sections.join("\n")
                    })
                }
            } else {
                quote! {None::<String>}
            };

            // Every segment here is a compile-time literal, so this whole array is
            // rvalue-static-promoted to a `&'static [AnyStr]` with zero runtime allocation --
            // `AnySequence::Borrowed` then wraps it for free. Contrast `AnySequence::Owned`,
            // needed only when a segment is a genuinely runtime value (e.g. the grpc.connect
            // builtin's dynamically-discovered method name).
            let mut full_name_stream = TokenStream::new();
            full_name_stream.extend(quote! { crate::lang::any_str::AnyStr::Borrowed("global"), });
            for e in &metadata.path {
                let lit = Literal::string(e);
                full_name_stream.extend(quote! { crate::lang::any_str::AnyStr::Borrowed(#lit), });
            }
            full_name_stream
                .extend(quote! { crate::lang::any_str::AnyStr::Borrowed(#command_name), });
            let full_name_expr = quote! {
                crate::lang::any_sequence::AnySequence::Borrowed(&[#full_name_stream])
            };

            let completion_data_expr = if completion_data_const_eligible {
                quote! {
                    crate::lang::any_sequence::AnySequence::Borrowed(&[#argument_desciptions])
                }
            } else {
                quote! {
                    crate::lang::any_sequence::AnySequence::Owned(vec![#argument_desciptions])
                }
            };

            let handler = quote! {

            #[allow(unused_parens)] // TODO: don't emit unnecessary parenthesis in the first place
            impl #struct_name {
                /// This command's own bare name (not its full dotted path) -- the exact
                /// literal `declare`/`declare_method` already use, exposed so a module's
                /// hand-written `declare()` can build a `(name, constructor)` table entry
                /// for `Scope::create_lazy_namespace` without retyping the name as a
                /// second string literal.
                pub const NAME: &'static str = #command_name;

                pub fn declare(_env: &mut crate::lang::state::scope::ScopeLoader) -> crate::lang::errors::CrushResult <()> {
                    _env.declare(#command_name, crate::lang::value::Value::Command(#struct_name::create_command()))
                }

                pub fn declare_method(_env: &mut ordered_map::OrderedMap<crate::lang::any_str::AnyStr, crate::lang::command::Command>) {
                    _env.insert(crate::lang::any_str::AnyStr::Borrowed(#command_name), #struct_name::create_command());
                }

                pub fn create_command() -> crate::lang::command::Command {
                    <dyn crate::lang::command::CrushCommand>::command(
                            #command_invocation,
                            #can_block,
                            #needs_scope,
                            #full_name_expr,
                            #signature_literal,
                            #description,
                            #long_description,
                            #output,
                            #completion_data_expr,
                            #dynamic_output,
                            #complete,
                    )
                }

                #[allow(unreachable_patterns)]
                pub fn parse(_arguments: Vec<crate::lang::argument::Argument>, _printer: &crate::lang::printer::Printer) -> crate::lang::errors::CrushResult < # struct_name > {
                    use std::convert::TryFrom;
                    use std::ops::Deref;
                    # values
                    let mut _unnamed = crate::lang::argument::UnnamedArgs::new();

                    for _arg in _arguments {
                        let _source = _arg.source.clone();
                        match (_arg.argument_type.as_deref(), _arg.value) {
                            #named_matchers
                            #named_fallback
                            (None, _value) => _unnamed.push_back((_value, _arg.source)),
                            (Some(_name), _value) => return crate::lang::errors::argument_error(format!("Unexpected argument named `{}` with value of type `{}`", _name, _value.value_type().brief()), &_source),
                        }
                    }

                    #unnamed_mutations

                    Ok( #struct_name { #assignments })
            }
                    }
                };

            let mut output = s.to_token_stream();
            output.extend(handler.into_token_stream());
            //            if struct_name.to_string() == "Sort" {
            //                println!("{}", output.to_string());
            //            }
            Ok(output)
        }
        _ => fail!(root.span(), "Expected a struct"),
    }
}

#[proc_macro_attribute]
pub fn signature(
    metadata: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    match signature_real(TokenStream::from(metadata), TokenStream::from(input)) {
        Ok(res) | Err(res) => proc_macro::TokenStream::from(res),
    }
}

/// See `restricted_signature.rs`'s own top doc comment -- this is the
/// native-command sibling of `#[signature(...)]` above, generating a
/// `parse()` method plus the JSON a `.signature` file's own `parameters`/
/// `short_help`/`long_help`/`example` fields need, from one struct
/// definition, for a native-command binary that has no dependency on
/// crush-lang at all.
#[proc_macro_attribute]
pub fn restricted_signature(
    metadata: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    match restricted_signature::restricted_signature_real(TokenStream::from(metadata), TokenStream::from(input)) {
        Ok(res) | Err(res) => proc_macro::TokenStream::from(res),
    }
}

// These tests call signature_real() -- the plain Rust function the #[proc_macro_attribute]
// wrapper above delegates to -- directly, rather than actually expanding #[signature(...)]
// on a struct compiled elsewhere. Doing a real expansion would need a struct whose fields
// use crate::lang::* types, which only resolve inside the crush binary crate (this crate
// can't depend on it as a library, and it has no lib target to depend on anyway); calling
// signature_real() directly sidesteps that entirely, and lets these check only what we
// actually care about -- did it accept or reject the input? -- without pinning down any
// wording, since a Result::Err here is exactly what becomes a compile_error!(...) for real
// callers of the macro.
#[cfg(test)]
mod tests {
    use super::signature_real;
    use proc_macro2::TokenStream;
    use std::str::FromStr;

    fn expand(metadata: &str, input: &str) -> Result<TokenStream, TokenStream> {
        signature_real(
            TokenStream::from_str(metadata).unwrap(),
            TokenStream::from_str(input).unwrap(),
        )
    }

    #[test]
    fn two_unnamed_collector_fields_are_rejected() {
        let result = expand(
            "dummy",
            "struct Foo {
                #[unnamed()]
                a: Vec<String>,
                #[unnamed()]
                b: Vec<String>,
            }",
        );
        assert!(
            result.is_err(),
            "a signature struct with two #[unnamed()] fields should be rejected"
        );
    }

    #[test]
    fn two_named_collector_fields_are_rejected() {
        let result = expand(
            "dummy",
            "struct Foo {
                #[named()]
                a: OrderedStringMap<String>,
                #[named()]
                b: OrderedStringMap<String>,
            }",
        );
        assert!(
            result.is_err(),
            "a signature struct with two #[named()] fields should be rejected"
        );
    }

    #[test]
    fn a_single_unnamed_collector_field_is_still_accepted() {
        let result = expand(
            "dummy",
            "struct Foo {
                first: i128,
                #[unnamed()]
                rest: Vec<String>,
            }",
        );
        assert!(
            result.is_ok(),
            "a single #[unnamed()] field should still be accepted"
        );
    }

    #[test]
    fn a_single_named_collector_field_is_still_accepted() {
        let result = expand(
            "dummy",
            "struct Foo {
                first: i128,
                #[named()]
                rest: OrderedStringMap<String>,
            }",
        );
        assert!(
            result.is_ok(),
            "a single #[named()] field should still be accepted"
        );
    }

    #[test]
    fn one_unnamed_and_one_named_collector_field_together_is_accepted() {
        // Different collector kinds don't conflict with each other, only with a second
        // instance of the same kind.
        let result = expand(
            "dummy",
            "struct Foo {
                #[unnamed()]
                items: Vec<String>,
                #[named()]
                extra: OrderedStringMap<String>,
            }",
        );
        assert!(
            result.is_ok(),
            "one #[unnamed()] field and one #[named()] field together should be fine"
        );
    }

    #[test]
    fn text_fields_in_every_shape_are_accepted() {
        let result = expand(
            "dummy",
            "struct Foo {
                plain: Text,
                #[default(\"x\")]
                defaulted: Text,
                #[values(\"a\", \"b\")]
                #[default(\"a\")]
                choice: Text,
                optional: Option<Text>,
                named_list: Vec<Text>,
                #[unnamed()]
                rest: Vec<Text>,
            }",
        );
        assert!(
            result.is_ok(),
            "Text, defaulted Text, Text with values, Option<Text> and Vec<Text> fields should all be accepted"
        );
    }

    #[test]
    fn text_list_with_allowed_values_is_rejected_like_any_list() {
        let result = expand(
            "dummy",
            "struct Foo {
                #[values(\"a\")]
                choices: Vec<Text>,
            }",
        );
        assert!(result.is_err());
    }

    fn text_type() -> types::ValueType {
        types::ValueType::OneOf(std::borrow::Cow::Owned(vec![
            types::ValueType::String,
            types::ValueType::Binary,
        ]))
    }

    fn field(
        ty: &str,
        unnamed: bool,
        default: Option<&str>,
        values: Option<&str>,
    ) -> crate::signature::TypeData {
        let ty: syn::Type = syn::parse_str(ty).unwrap();
        let name = proc_macro2::Ident::new("field", proc_macro2::Span::call_site());
        let tree = |s: &str| {
            TokenStream::from_str(s)
                .unwrap()
                .into_iter()
                .collect::<Vec<proc_macro2::TokenTree>>()
        };
        crate::signature::Signature::new(
            &ty,
            &name,
            default.map(|d| tree(d).remove(0)),
            unnamed,
            values.map(tree),
        )
        .ok()
        .unwrap()
        .type_data()
        .ok()
        .unwrap()
    }

    #[test]
    fn text_fields_have_a_textual_static_type() {
        assert_eq!(field("Text", false, None, None).crush_internal_type, text_type());
        assert_eq!(
            field("Option<Text>", false, None, None).crush_internal_type,
            text_type()
        );
        // A named list argument takes one list of textual values...
        assert_eq!(
            field("Vec<Text>", false, None, None).crush_internal_type,
            types::ValueType::list(text_type())
        );
        // ...while an unnamed collector takes each textual value as its own argument.
        assert_eq!(
            field("Vec<Text>", true, None, None).crush_internal_type,
            text_type()
        );
    }

    #[test]
    fn text_fields_describe_their_type_in_the_signature_line() {
        assert_eq!(
            field("Text", false, None, None).signature,
            "field=$(one_of $string $binary)"
        );
        // A default makes the argument optional, the same as for a String.
        assert_eq!(
            field("Text", false, Some("(\"x\")"), None).signature,
            "[field=$(one_of $string $binary)]"
        );
        assert_eq!(
            field("String", false, Some("(\"x\")"), None).signature,
            "[field=string]"
        );
        assert_eq!(
            field("Option<Text>", false, None, None).signature,
            "[field=$(one_of $string $binary)]"
        );
        assert_eq!(
            field("Vec<Text>", false, None, None).signature,
            "[field=$(one_of $string $binary)...]"
        );
    }

    #[test]
    fn text_conversion_remembers_the_argument_name() {
        let tokens = field("Text", false, None, None).mappings.to_string();
        assert!(tokens.contains("Text :: from_argument (_value , \"field\")"), "{}", tokens);
        let tokens = field("Vec<Text>", false, None, None).mappings.to_string();
        assert!(tokens.contains("dump_text (& value , & mut field , \"field\")"), "{}", tokens);
    }

    #[test]
    fn text_default_and_allowed_values_are_honored() {
        let data = field("Text", false, Some("(\"x\")"), Some("(\"x\", \"y\")"));
        assert!(data.allowed_values.is_some());
        let tokens = data.unnamed_mutate.unwrap().to_string();
        assert!(tokens.contains("Text :: from"), "{}", tokens);
        assert!(tokens.contains("_field_allowed_values . contains (& _string . as_str ())"), "{}", tokens);
    }

    #[test]
    fn file_completion_attribute_sets_the_parameter_flag() {
        let with = expand(
            "dummy",
            "struct Foo {
                #[file_completion]
                program: Text,
            }",
        )
        .ok()
        .unwrap()
        .to_string();
        assert!(with.contains("file_completion : true"), "{}", with);
        let without = expand("dummy", "struct Foo { program: Text, }")
            .ok()
            .unwrap()
            .to_string();
        assert!(without.contains("file_completion : false"), "{}", without);
    }

    /// A `BinaryInput` gets file completion (its string is a path), unless it is marked
    /// `#[content]` (its string is the data itself).
    #[test]
    fn content_attribute_turns_off_binary_input_file_completion() {
        let path = expand("dummy", "struct Foo { files: Vec<BinaryInput>, }")
            .ok()
            .unwrap()
            .to_string();
        assert!(path.contains("file_completion : true"), "{}", path);
        let content = expand(
            "dummy",
            "struct Foo {
                #[content]
                input: Vec<BinaryInput>,
            }",
        )
        .ok()
        .unwrap()
        .to_string();
        assert!(content.contains("file_completion : false"), "{}", content);
        assert!(
            expand(
                "dummy",
                "struct Foo {
                    #[content]
                    #[file_completion]
                    input: Text,
                }",
            )
            .is_err()
        );
    }
}
