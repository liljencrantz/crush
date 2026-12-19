use proc_macro2::{Ident, Literal, Span, TokenStream};
use quote::quote;
use std::convert::TryFrom;

pub enum SimpleSignature {
    String,
    Bool,
    I128,
    Usize,
    U64,
    I64,
    U32,
    I32,
    ValueType,
    F64,
    Char,
    Command,
    Duration,
    Struct,
    Stream,
    Value,
    Dict,
    PathBuf,
    Scope,
    BinaryInput,
    Files,
    /// `crate::lang::signature::text::Text`: any of `one_of $string $file $binary`.
    Text,
}

impl TryFrom<&Ident> for SimpleSignature {
    type Error = String;

    fn try_from(value: &Ident) -> Result<Self, Self::Error> {
        match value.to_string().as_str() {
            "String" => Ok(SimpleSignature::String),
            "bool" => Ok(SimpleSignature::Bool),
            "i128" => Ok(SimpleSignature::I128),
            "usize" => Ok(SimpleSignature::Usize),
            "u64" => Ok(SimpleSignature::U64),
            "i64" => Ok(SimpleSignature::I64),
            "u32" => Ok(SimpleSignature::U32),
            "i32" => Ok(SimpleSignature::I32),
            "ValueType" => Ok(SimpleSignature::ValueType),
            "f64" => Ok(SimpleSignature::F64),
            "char" => Ok(SimpleSignature::Char),
            "Command" => Ok(SimpleSignature::Command),
            "Duration" => Ok(SimpleSignature::Duration),
            "Struct" => Ok(SimpleSignature::Struct),
            "Stream" => Ok(SimpleSignature::Stream),
            "Value" => Ok(SimpleSignature::Value),
            "Dict" => Ok(SimpleSignature::Dict),
            "PathBuf" => Ok(SimpleSignature::PathBuf),
            "Scope" => Ok(SimpleSignature::Scope),
            "BinaryInput" => Ok(SimpleSignature::BinaryInput),
            "Files" => Ok(SimpleSignature::Files),
            "Text" => Ok(SimpleSignature::Text),
            _ => Err("Unknown type".to_string()),
        }
    }
}

impl SimpleSignature {
    pub fn literal(&self) -> Literal {
        Literal::string(self.name())
    }

    pub fn ident(&self, span: Span) -> Ident {
        Ident::new(self.name(), span)
    }

    pub fn name(&self) -> &str {
        match self {
            SimpleSignature::String => "String",
            SimpleSignature::Bool => "bool",
            SimpleSignature::I128 => "i128",
            SimpleSignature::Usize => "usize",
            SimpleSignature::U64 => "u64",
            SimpleSignature::I64 => "i64",
            SimpleSignature::U32 => "u32",
            SimpleSignature::I32 => "i32",
            SimpleSignature::ValueType => "ValueType",
            SimpleSignature::F64 => "f64",
            SimpleSignature::Char => "char",
            SimpleSignature::Command => "Command",
            SimpleSignature::Duration => "Duration",
            SimpleSignature::Struct => "Struct",
            SimpleSignature::Stream => "Stream",
            SimpleSignature::Value => "Value",
            SimpleSignature::Dict => "Dict",
            SimpleSignature::PathBuf => "PathBuf",
            SimpleSignature::Scope => "Scope",
            SimpleSignature::BinaryInput => "BinaryInput",
            SimpleSignature::Files => "Files",
            SimpleSignature::Text => "Text",
        }
    }

    pub fn value(&self) -> TokenStream {
        match self {
            SimpleSignature::String => quote! {crate::lang::value::Value::String(_value)},
            SimpleSignature::Bool => quote! {crate::lang::value::Value::Bool(_value)},
            SimpleSignature::I128 => quote! {crate::lang::value::Value::Integer(_value)},
            SimpleSignature::Usize => quote! {crate::lang::value::Value::Integer(_value)},
            SimpleSignature::U64 => quote! {crate::lang::value::Value::Integer(_value)},
            SimpleSignature::I64 => quote! {crate::lang::value::Value::Integer(_value)},
            SimpleSignature::U32 => quote! {crate::lang::value::Value::Integer(_value)},
            SimpleSignature::I32 => quote! {crate::lang::value::Value::Integer(_value)},
            // A class or mixin is accepted wherever a type is (`Value::as_type`, in the
            // mutator); a plain data struct is matched here too, so `as_type` rejects it
            // with its own message rather than a generic type mismatch.
            SimpleSignature::ValueType => quote! {_value @ (crate::lang::value::Value::Type(_) | crate::lang::value::Value::Struct(_))},
            SimpleSignature::F64 => quote! {crate::lang::value::Value::Float(_value)},
            SimpleSignature::Char => quote! {crate::lang::value::Value::String(_value)},
            SimpleSignature::Command => quote! {crate::lang::value::Value::Command(_value)},
            SimpleSignature::Duration => quote! {crate::lang::value::Value::Duration(_value)},
            SimpleSignature::Struct => quote! {crate::lang::value::Value::Struct(_value)},
            SimpleSignature::Dict => quote! {crate::lang::value::Value::Dict(_value)},
            SimpleSignature::Stream => quote! {_value},
            SimpleSignature::Value => quote! {_value},
            SimpleSignature::PathBuf => quote! {crate::lang::value::Value::File(_value)},
            SimpleSignature::Scope => quote! {crate::lang::value::Value::Scope(_value)},
            SimpleSignature::BinaryInput => quote! {_value},
            SimpleSignature::Files => quote! {_value},
            SimpleSignature::Text => quote! {_value},
        }
    }

    /// The real `types::ValueType` value this field type corresponds to -- the single
    /// source of truth `value_type()` (the generated code's `Parameter.value_type`) and
    /// the `#[signature(...)]` macro's own argument-bullet text (rendered once, at macro
    /// expansion time, via this value's real `Display` impl) both derive from, so there's
    /// no longer a hand-written string anywhere that could drift from the real type.
    pub fn value_type_real(&self) -> types::ValueType {
        use types::ValueType;
        match self {
            SimpleSignature::String => ValueType::String,
            SimpleSignature::Bool => ValueType::Bool,
            SimpleSignature::I128 => ValueType::Integer,
            SimpleSignature::Usize => ValueType::Integer,
            SimpleSignature::U64 => ValueType::Integer,
            SimpleSignature::I64 => ValueType::Integer,
            SimpleSignature::U32 => ValueType::Integer,
            SimpleSignature::I32 => ValueType::Integer,
            SimpleSignature::ValueType => ValueType::Type,
            SimpleSignature::F64 => ValueType::Float,
            SimpleSignature::Char => ValueType::String,
            SimpleSignature::Command => ValueType::Command,
            SimpleSignature::Duration => ValueType::Duration,
            SimpleSignature::Struct => ValueType::empty_struct(),
            SimpleSignature::Dict => ValueType::dict(ValueType::Any, ValueType::Any),
            SimpleSignature::Stream => ValueType::Any,
            SimpleSignature::Value => ValueType::Any,
            SimpleSignature::PathBuf => ValueType::File,
            SimpleSignature::Scope => ValueType::Scope,
            SimpleSignature::BinaryInput => ValueType::OneOf(std::borrow::Cow::Owned(vec![
                ValueType::File,
                ValueType::Glob,
                ValueType::Regex,
                ValueType::String,
                ValueType::Binary,
                ValueType::BinaryInputStream,
            ])),
            SimpleSignature::Files => ValueType::OneOf(std::borrow::Cow::Owned(vec![
                ValueType::String,
                ValueType::File,
                ValueType::Glob,
                ValueType::Regex,
            ])),
            SimpleSignature::Text => ValueType::OneOf(std::borrow::Cow::Owned(vec![
                ValueType::String,
                ValueType::File,
                ValueType::Binary,
            ])),
        }
    }

    pub fn description(&self) -> &str {
        match self {
            SimpleSignature::String | SimpleSignature::Char => "string",
            SimpleSignature::Bool => "bool",
            SimpleSignature::I128
            | SimpleSignature::Usize
            | SimpleSignature::U64
            | SimpleSignature::I64
            | SimpleSignature::U32
            | SimpleSignature::I32 => "integer",
            SimpleSignature::ValueType => "type",
            SimpleSignature::F64 => "float",
            SimpleSignature::Command => "command",
            SimpleSignature::Duration => "duration",
            SimpleSignature::Value => "any",
            SimpleSignature::Stream => "stream",
            SimpleSignature::Struct => "struct",
            SimpleSignature::Dict => "dict",
            SimpleSignature::PathBuf => "file",
            SimpleSignature::Scope => "scope",
            SimpleSignature::BinaryInput => {
                "one_of $file $string $binary $binary_input_stream $glob $re"
            }
            SimpleSignature::Files => "one_of $string $file $glob $re",
            SimpleSignature::Text => "$(one_of $string $file $binary)",
        }
    }

    /// The expression converting the matched `_value` to this type. `argument` is the
    /// argument's name, as a string literal; a `Text` value remembers it, so that a
    /// later failed conversion can say which argument it was.
    pub fn mutator(&self, allowed_values: &Option<Ident>, argument: &Literal) -> TokenStream {
        match allowed_values {
            None => match self {
                SimpleSignature::Char => {
                    quote! {
                        if _value.len() == 1 {
                            _value.chars().next().unwrap()
                        } else {
                            return crate::lang::errors::argument_error("Argument must be exactly one character", &_source)
                        }
                    }
                }
                SimpleSignature::String => quote! { _value.to_string()},
                SimpleSignature::PathBuf => quote! { _value.to_path_buf()},
                SimpleSignature::Usize => {
                    quote! { crate::lang::errors::with_source(usize::try_from(_value), &_source)? }
                }
                SimpleSignature::U64 => {
                    quote! { crate::lang::errors::with_source(u64::try_from(_value), &_source)?}
                }
                SimpleSignature::I64 => {
                    quote! { crate::lang::errors::with_source(i64::try_from(_value), &_source)?}
                }
                SimpleSignature::U32 => {
                    quote! { crate::lang::errors::with_source(u32::try_from(_value), &_source)?}
                }
                SimpleSignature::I32 => {
                    quote! { crate::lang::errors::with_source(i32::try_from(_value), &_source)?}
                }
                SimpleSignature::Stream => {
                    quote! {
                        // Fixme: Losing location information here!
                        crate::lang::errors::with_source(_value.stream(_context.command_id()), &_source)?,
                    }
                }
                SimpleSignature::BinaryInput => {
                    quote! { crate::lang::errors::with_source(crate::lang::signature::binary_input::BinaryInput::try_from(_value), &_source)? }
                }
                SimpleSignature::Files => {
                    quote! { crate::lang::errors::with_source(crate::lang::signature::files::Files::try_from(_value), &_source)? }
                }
                SimpleSignature::Text => {
                    quote! { crate::lang::errors::with_source(crate::lang::signature::text::Text::from_argument(_value, #argument), &_source)? }
                }
                // Value::Dict wraps an Arc<Dict> (a shared, mutable handle) -- a
                // command argument gets its own independent snapshot instead, since
                // nothing here should let a command silently alias the caller's dict.
                SimpleSignature::Dict => quote! { (*_value).copy() },
                // `Value::as_type`: a type is itself, a class or mixin its pattern;
                // anything else is an error. A command argument field is declared as a
                // plain ValueType, so the shared `Arc` is cloned out.
                SimpleSignature::ValueType => quote! {
                    (*crate::lang::errors::with_source(_value.as_type(), &_source)?).clone()
                },
                _ => quote! {_value},
            },
            Some(allowed) => match self {
                SimpleSignature::Char => quote! {
                    if _value.len() == 1 {
                        let c = _value.chars().next().unwrap();
                        if #allowed.contains(&c) {
                            c
                        } else {
                            return crate::lang::errors::argument_error(
                                format!("Only the following values are allowed: {:?}", #allowed),
                                &_source,
                            )
                        }
                    } else {
                        return crate::lang::errors::argument_error(
                            "Argument must be exactly one character",
                            &_source,
                        )
                    }
                },
                SimpleSignature::String => quote! {
                    if #allowed.contains(&_value.deref()) {
                        _value.to_string()
                    } else {
                        return crate::lang::errors::argument_error(
                            format!("Only the following values are allowed: {:?}", #allowed),
                            &_source,
                        )
                    }
                },
                // The allowed values are string literals, compared against the
                // value's text; a value that isn't valid text is an error.
                SimpleSignature::Text => quote! {
                    {
                        let _text = crate::lang::errors::with_source(
                            crate::lang::signature::text::Text::from_argument(_value, #argument),
                            &_source,
                        )?;
                        let _string = crate::lang::errors::with_source(_text.as_string(), &_source)?;
                        if #allowed.contains(&_string.as_str()) {
                            _text
                        } else {
                            return crate::lang::errors::argument_error(
                                format!("Only the following values are allowed: {:?}", #allowed),
                                &_source,
                            )
                        }
                    }
                },
                _ => quote! {
                    if #allowed.contains(&_value) {
                        _value
                    } else {
                        return crate::lang::errors::argument_error(
                            format!("Only the following values are allowed: {:?}", #allowed),
                            &_source,
                        )
                    }
                },
            },
        }
    }

    /// The call that appends every element of the list `list` (an `Arc<List>`) to the
    /// vector `destination`, for a named `Vec<T>` argument given a list.
    pub fn dump_call(
        &self,
        span: Span,
        list: TokenStream,
        destination: TokenStream,
        argument: &Literal,
    ) -> TokenStream {
        match self {
            SimpleSignature::Text => quote! {
                crate::lang::signature::text::dump_text(&#list, #destination, #argument)
            },
            _ => {
                let dump_all = Ident::new(self.dump_list(), span);
                quote! { #list.#dump_all(#destination) }
            }
        }
    }

    pub fn dump_list(&self) -> &str {
        match self {
            SimpleSignature::String => "dump_string",
            SimpleSignature::Bool => "dump_bool",
            SimpleSignature::I128 => "dump_integer",
            SimpleSignature::ValueType => "dump_type",
            SimpleSignature::F64 => "dump_float",
            SimpleSignature::Value => "dump_value",
            SimpleSignature::Dict => "dump_dict",
            SimpleSignature::Scope => "dump_scope",
            SimpleSignature::BinaryInput => "dump_binary_input",
            SimpleSignature::Files => "dump_files",
            SimpleSignature::Command => "dump_command",
            SimpleSignature::Struct => "dump_struct",
            _ => panic!("Unknown type"),
        }
    }
}
