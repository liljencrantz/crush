use proc_macro2::{Literal, TokenStream};
use quote::quote;

/// The single bridge from a real `types::ValueType` value back to the Rust code that
/// reconstructs it at the `crush` crate's runtime (used for a command's `Parameter.value_type`
/// field). `SimpleSignature::value_type_real()` and the handful of hand-built `OneOf`/`List`
/// values in `signature.rs` are the only places that *construct* a `ValueType`; this is the
/// only place that turns one back into tokens, so there's exactly one implementation of each
/// direction instead of a hand-written token tree duplicating what the real value already is.
///
/// Every variant a `#[signature(...)]` field can actually produce is handled directly; the
/// composite variants that no signature field constructs today (`Table`/`TableInputStream`/
/// `TableOutputStream`/a non-empty `Struct`, which would need `ColumnType`'s own name/help text reconstructed
/// too) panic with a clear message instead of silently mishandling them, so adding a new
/// signature field type that does need one of these is a loud compile-time-adjacent failure,
/// not a subtly wrong runtime type.
pub fn value_type_to_tokens(vt: &types::ValueType) -> TokenStream {
    match vt {
        types::ValueType::String => quote! { crate::lang::value::ValueType::String },
        types::ValueType::Integer => quote! { crate::lang::value::ValueType::Integer },
        types::ValueType::Time => quote! { crate::lang::value::ValueType::Time },
        types::ValueType::Duration => quote! { crate::lang::value::ValueType::Duration },
        types::ValueType::Glob => quote! { crate::lang::value::ValueType::Glob },
        types::ValueType::Regex => quote! { crate::lang::value::ValueType::Regex },
        types::ValueType::Command => quote! { crate::lang::value::ValueType::Command },
        types::ValueType::File => quote! { crate::lang::value::ValueType::File },
        types::ValueType::Struct(struct_type) if struct_type.is_empty() => {
            quote! { crate::lang::value::ValueType::empty_struct() }
        }
        types::ValueType::Scope => quote! { crate::lang::value::ValueType::Scope },
        types::ValueType::Bool => quote! { crate::lang::value::ValueType::Bool },
        types::ValueType::Float => quote! { crate::lang::value::ValueType::Float },
        types::ValueType::Empty => quote! { crate::lang::value::ValueType::Empty },
        types::ValueType::Any => quote! { crate::lang::value::ValueType::Any },
        types::ValueType::BinaryInputStream => {
            quote! { crate::lang::value::ValueType::BinaryInputStream }
        }
        types::ValueType::Binary => quote! { crate::lang::value::ValueType::Binary },
        types::ValueType::Type => quote! { crate::lang::value::ValueType::Type },
        types::ValueType::List(None) => quote! { crate::lang::value::ValueType::List(None) },
        types::ValueType::Dict(None) => quote! { crate::lang::value::ValueType::Dict(None) },
        types::ValueType::List(Some(inner)) => {
            let inner_tokens = value_type_to_tokens(inner);
            // `Box::new`, not `Box::from` -- `Box::new` has special compiler support that
            // makes it usable in a const context; `Box::from` is an ordinary (non-const)
            // trait method that happens to call `Box::new` internally, so swapping it in
            // here would make this whole value non-const, defeating
            // `completion_data_const_eligible`'s rvalue static promotion.
            quote! { crate::lang::value::ValueType::List(Some(Box::new(#inner_tokens))) }
        }
        types::ValueType::OneOf(items) => {
            let item_tokens: Vec<TokenStream> = items.iter().map(value_type_to_tokens).collect();
            quote! {
                crate::lang::value::ValueType::OneOf(std::borrow::Cow::Borrowed(&[#(#item_tokens),*]))
            }
        }
        types::ValueType::Dict(Some((key, value))) => {
            let key_tokens = value_type_to_tokens(key);
            let value_tokens = value_type_to_tokens(value);
            quote! { crate::lang::value::ValueType::Dict(Some((Box::new(#key_tokens), Box::new(#value_tokens)))) }
        }
        types::ValueType::Struct(_)
        | types::ValueType::Table(_)
        | types::ValueType::TableInputStream(_)
        | types::ValueType::TableOutputStream(_) => {
            let msg = Literal::string(&format!(
                "value_type_to_tokens: no #[signature(...)] field constructs a `{}` today -- \
                 add support for reconstructing its ColumnTypes' name/help text here first",
                vt
            ));
            quote! { panic!(#msg) }
        }
    }
}
