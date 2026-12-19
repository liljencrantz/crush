use crate::lang::data::list::List;
use crate::lang::errors::{CrushError, CrushResult, command_error};
use crate::lang::value::Value;
use arcstr::ArcStr;
use std::convert::TryFrom;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/**
A type representing a value with a textual representation. It is used in the signature of builtin commands that
accept any type of text value as arguments, e.g. the string matching functions in globs and regexes, separators,
prefixes, host names and the like.

Its static type (the type the validator and completion see) is `one_of $string $file $binary`. The
`#[signature(...)]` macro supports it as a plain field (`Text`), as an optional field (`Option<Text>`), as a list
(`Vec<Text>`, both as a named list argument and as an `#[unnamed()]` collector), with a string `#[default(...)]`
and with `#[values(...)]`.

A `Text` bound by the macro remembers the name of the argument it was bound to, so that a failed conversion (a
binary or a file name that isn't valid UTF-8) can say which argument it was.
*/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    value: TextValue,
    origin: Option<Origin>,
}

/// Where a `Text` came from, named in a failed conversion's error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// The argument of this name.
    Argument(&'static str),
    /// The command's piped-in input.
    Input,
}

impl Origin {
    fn error<T>(origin: Option<Origin>, message: String) -> CrushResult<T> {
        match origin {
            Some(Origin::Argument(argument)) => {
                command_error(format!("Argument `{}`: {}", argument, message))
            }
            Some(Origin::Input) => command_error(format!("Input: {}", message)),
            None => command_error(message),
        }
    }
}

/// The value a `Text` holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextValue {
    File(Arc<Path>),
    String(ArcStr),
    Binary(Arc<[u8]>),
}

impl Text {
    pub fn new(value: TextValue) -> Text {
        Text {
            value,
            origin: None,
        }
    }

    /// Convert `value`, the value of the argument named `argument`, to a `Text`. Fails if
    /// the value isn't textual.
    pub fn from_argument(value: Value, argument: &'static str) -> CrushResult<Text> {
        Text::with_origin(value, Origin::Argument(argument))
    }

    /// Convert `value`, piped into a command as its input, to a `Text`. A binary stream
    /// is read to its end, as a binary. Fails if the value isn't textual; a failure here or
    /// in a later conversion is reported as the input's, not an argument's.
    pub fn from_input(value: Value) -> CrushResult<Text> {
        let value = match value {
            Value::BinaryInputStream(mut reader) => {
                let mut bytes = Vec::new();
                std::io::Read::read_to_end(&mut reader, &mut bytes)?;
                Value::Binary(Arc::from(bytes))
            }
            v => v,
        };
        Text::with_origin(value, Origin::Input)
    }

    fn with_origin(value: Value, origin: Origin) -> CrushResult<Text> {
        match Text::try_from(value) {
            Ok(t) => Ok(Text {
                origin: Some(origin),
                ..t
            }),
            Err(e) => Origin::error(Some(origin), e.message()),
        }
    }

    pub fn value(&self) -> &TextValue {
        &self.value
    }

    /// The name of the argument this value was bound to, if any.
    pub fn argument(&self) -> Option<&'static str> {
        match self.origin {
            Some(Origin::Argument(argument)) => Some(argument),
            _ => None,
        }
    }

    fn conversion_error<T>(&self, message: String) -> CrushResult<T> {
        Origin::error(self.origin, message)
    }

    /// The text as a string. A file's path and a binary's bytes must be valid UTF-8;
    /// neither is lossily converted.
    pub fn as_string(&self) -> CrushResult<String> {
        match &self.value {
            TextValue::File(p) => match p.to_str() {
                Some(s) => Ok(s.to_string()),
                None => self.conversion_error(format!(
                    "the file name `{}` is not valid UTF-8",
                    p.to_string_lossy()
                )),
            },
            TextValue::Binary(b) => match std::str::from_utf8(b) {
                Ok(s) => Ok(s.to_string()),
                Err(e) => self.conversion_error(e.to_string()),
            },
            TextValue::String(s) => Ok(s.to_string()),
        }
    }

    /// The text as a string, replacing anything that isn't valid UTF-8 with U+FFFD, for
    /// when some text is better than an error (e.g. the message of an error being raised).
    pub fn as_string_lossy(&self) -> String {
        match &self.value {
            TextValue::File(p) => p.to_string_lossy().into_owned(),
            TextValue::Binary(b) => String::from_utf8_lossy(b).into_owned(),
            TextValue::String(s) => s.to_string(),
        }
    }

    pub fn as_path(&self) -> PathBuf {
        match &self.value {
            TextValue::File(p) => p.to_path_buf(),
            TextValue::Binary(b) => PathBuf::from(OsStr::from_bytes(b)),
            TextValue::String(s) => PathBuf::from(s.to_string()),
        }
    }
}

impl TryFrom<Value> for Text {
    type Error = CrushError;

    fn try_from(value: Value) -> CrushResult<Self> {
        match value {
            Value::String(s) => Ok(Text::new(TextValue::String(s))),
            Value::File(f) => Ok(Text::new(TextValue::File(f))),
            Value::Binary(b) => Ok(Text::new(TextValue::Binary(b))),
            v => command_error(format!(
                "expected a textual value (`one_of $string $file $binary`), was of type `{}`",
                v.value_type().brief()
            )),
        }
    }
}

impl From<&str> for Text {
    fn from(s: &str) -> Self {
        Text::new(TextValue::String(ArcStr::from(s)))
    }
}

impl From<String> for Text {
    fn from(s: String) -> Self {
        Text::new(TextValue::String(ArcStr::from(s)))
    }
}

/// Every element of `list` as a `Text` bound to the argument named `argument`, for a
/// `Vec<Text>` argument given a list. An element that isn't textual fails, naming its
/// index (the `#[signature(...)]` macro adds the argument name to that error).
pub fn dump_text(list: &List, destination: &mut Vec<Text>, argument: &'static str) -> CrushResult<()> {
    for (idx, el) in list.iter().enumerate() {
        match Text::try_from(el) {
            Ok(t) => destination.push(Text {
                origin: Some(Origin::Argument(argument)),
                ..t
            }),
            Err(e) => {
                return command_error(format!("the element at index {}: {}", idx, e.message()));
            }
        }
    }
    Ok(())
}

/// Convert an optional `Text` to an optional `String`, see `Text::as_string`.
pub fn optional_string(text: &Option<Text>) -> CrushResult<Option<String>> {
    text.as_ref().map(|t| t.as_string()).transpose()
}

/// Convert a list of `Text` to a list of `String`s, see `Text::as_string`.
pub fn strings(texts: &[Text]) -> CrushResult<Vec<String>> {
    texts.iter().map(|t| t.as_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::value::ValueType;

    fn binary(b: &[u8]) -> Value {
        Value::Binary(Arc::from(b))
    }

    #[test]
    fn string_file_and_binary_all_convert_to_string() {
        assert_eq!(Text::from("abc").as_string().unwrap(), "abc");
        assert_eq!(
            Text::try_from(Value::File(Arc::from(Path::new("/tmp/x"))))
                .unwrap()
                .as_string()
                .unwrap(),
            "/tmp/x"
        );
        assert_eq!(
            Text::try_from(binary(b"hello")).unwrap().as_string().unwrap(),
            "hello"
        );
        assert_eq!(Text::from(String::from("s")), Text::from("s"));
    }

    #[test]
    fn invalid_utf8_binary_is_an_error_naming_the_argument() {
        let err = Text::from_argument(binary(&[0xff, 0xfe]), "separator")
            .unwrap()
            .as_string()
            .unwrap_err();
        assert!(err.message().starts_with("Argument `separator`: invalid utf-8"), "{}", err.message());
        // Without an argument name, the message is just the conversion failure.
        let err = Text::try_from(binary(&[0xff])).unwrap().as_string().unwrap_err();
        assert!(err.message().starts_with("invalid utf-8"), "{}", err.message());
    }

    #[test]
    fn input_errors_say_input_not_argument() {
        let err = Text::from_input(binary(&[0xff])).unwrap().as_string().unwrap_err();
        assert!(err.message().starts_with("Input: invalid utf-8"), "{}", err.message());
        let err = Text::from_input(Value::Integer(1)).unwrap_err();
        assert!(err.message().starts_with("Input: expected a textual value"), "{}", err.message());
        assert_eq!(Text::from_input(Value::from("x")).unwrap().argument(), None);
    }

    #[test]
    fn lossy_conversion_never_fails() {
        let t = Text::from_argument(binary(&[b'a', 0xff]), "message").unwrap();
        assert_eq!(t.as_string_lossy(), "a\u{fffd}");
        assert_eq!(Text::from("x").as_string_lossy(), "x");
    }

    #[test]
    fn invalid_utf8_binary_still_works_as_a_path() {
        let t = Text::try_from(binary(&[b'a', 0xff])).unwrap();
        assert_eq!(t.as_path().as_os_str().as_bytes(), &[b'a', 0xff]);
    }

    #[test]
    fn try_from_value_accepts_only_textual_values() {
        assert_eq!(
            Text::try_from(Value::from("x")).unwrap().value(),
            &TextValue::String(ArcStr::from("x"))
        );
        assert!(Text::try_from(Value::Integer(1)).is_err());
        let err = Text::from_argument(Value::Bool(true), "prefix").unwrap_err();
        assert!(err.message().starts_with("Argument `prefix`: expected a textual value"), "{}", err.message());
    }

    #[test]
    fn dump_text_names_the_argument_and_the_bad_element() {
        let list = List::new(ValueType::Any, vec![Value::from("a"), binary(b"b")]);
        let mut out = Vec::new();
        dump_text(&list, &mut out, "header").unwrap();
        assert_eq!(strings(&out).unwrap(), vec!["a", "b"]);
        assert_eq!(out[1].argument(), Some("header"));

        let list = List::new(ValueType::Any, vec![Value::from("a"), Value::Integer(1)]);
        let err = dump_text(&list, &mut Vec::new(), "header").unwrap_err();
        assert!(err.message().starts_with("the element at index 1"), "{}", err.message());
    }

    #[test]
    fn optional_string_converts_some_and_none() {
        assert_eq!(optional_string(&None).unwrap(), None);
        assert_eq!(optional_string(&Some(Text::from("x"))).unwrap(), Some("x".to_string()));
    }
}
