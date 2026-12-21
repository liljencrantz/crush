/**
The type representing any value in crush.
 */
mod value_definition;
pub(crate) mod materialize;
pub mod value_type;

use std::cmp::Ordering;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::{DateTime, Local, TimeDelta};
use regex::Regex;

use crate::lang::data::r#struct::{Struct, StructKind};
use crate::lang::data::r#struct::StructReader;
use crate::lang::data::{
    binary::BinaryReader, dict::Dict, dict::DictReader, list::List, table::ColumnType,
    table::ColumnTypeExt, table::TableReader,
};
use crate::lang::argument::Argument;
use crate::lang::value::materialize::{MaterializeResult, Materializer};
use crate::lang::errors::{CrushError, CrushResult, command_error, data_error};
use crate::lang::value::value_type::ValueTypeExt;
use crate::lang::pipe::{Stream, TableInputStream, TableOutputStream, pipe};
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Scope;
use crate::util::time::duration_format;
use crate::{lang::data::table::Table, lang::errors::error, util::file::cwd, util::glob::Glob};
use chrono::Duration;

use crate::data::table::ColumnFormat;
use crate::lang::any_str::AnyStr;
use crate::lang::ast::lexer::regex_literal_end;
use crate::lang::ast::tracked_string::TrackedString;
use crate::lang::command::{Command, CommandBinder};
use crate::lang::help::Help;
use crate::lang::pretty::format_buffer;
use crate::lang::signature::number;
use crate::lang::state::handles::CommandHandle;
use crate::lang::state::id::CommandId;
use crate::lang::state::id::JobId;
use crate::lang::vec_reader::VecReader;
use crate::state::global_state::FormatData;
use crate::state::scope::ScopeReader;
use crate::util::display_non_recursive::DisplayNonRecursive;
use crate::util::escape::{escape, escape_raw_bytes, escape_without_quotes};
use crate::util::identity_arc::Identity;
use crate::util::integer_formater::format_integer;
use crate::util::repr::Repr;
use ordered_map::OrderedMap;
use std::fmt::{Display, Formatter};
use std::io::Read;
use std::ops::Add;
use std::sync::Arc;
use arcstr::ArcStr;
use bytes::Bytes;
pub use value_definition::ValueDefinition;
pub use value_type::ValueType;

pub type BinaryInputStream = Box<dyn BinaryReader + Send + Sync>;

/// Builds a `Value::String` from a string literal with no runtime allocation, via
/// `arcstr::literal!` -- the literal's bytes are embedded as `'static` data and
/// `ArcStr` recognizes that representation (see `ArcStr::is_static`), so even its
/// *clone* never touches the heap or a refcount. Use this in place of
/// `crate::value_literal!("...")` (which goes through `ArcStr::from(&str)`, an ordinary
/// allocating copy) wherever the text is a literal known at compile time.
#[macro_export]
macro_rules! value_literal {
    // `$crate` always names the crate this macro is *defined* in (`crush-lang`
    // itself), never the crate that invokes it (typically `crush`, where
    // `crate::lang` is a `use crush_lang as lang;` alias back to this crate) -- so
    // this has to spell out the path from `crush-lang`'s own crate root
    // (`$crate::value::Value`), not through a `lang` module that only exists, as an
    // alias, in a *different* crate that happens to invoke this macro.
    ($text:expr) => {
        $crate::value::Value::String(arcstr::literal!($text))
    };
}

pub enum Value {
    Empty,
    String(ArcStr),
    Integer(i128),
    Time(DateTime<Local>),
    Duration(Duration),
    Glob(Arc<Glob>),
    Regex(Arc<(String, Regex)>),
    Command(Command),
    TableInputStream(Arc<TableInputStream>),
    TableOutputStream(Arc<TableOutputStream>),
    File(Arc<Path>),
    Table(Arc<Table>),
    Struct(Struct),
    List(Arc<List>),
    Dict(Arc<Dict>),
    Scope(Scope),
    Bool(bool),
    Float(f64),
    BinaryInputStream(BinaryInputStream),
    Binary(Arc<[u8]>),
    Type(Arc<ValueType>),
}

#[derive(Copy, Clone, Debug)]
pub enum ComparisonMode {
    Regular,
    CaseInsensitive,
}

impl DisplayNonRecursive for Value {
    fn fmt_non_recursive(
        &self,
        f: &mut Formatter<'_>,
        seen: &mut HashSet<u64>,
    ) -> std::fmt::Result {
        match self {
            Value::String(val) => std::fmt::Display::fmt(val, f),
            Value::Integer(val) => std::fmt::Display::fmt(val, f),
            Value::Time(val) => f.write_str(&val.format("%Y-%m-%d %H:%M:%S %z").to_string()),
            Value::Glob(val) => std::fmt::Display::fmt(val, f),
            Value::Regex(val) => write_regex_literal(f, &val.0),
            Value::File(val) => f.write_str(&pua_escape::from_path(val)),
            Value::List(l) => l.fmt_non_recursive(f, seen),
            Value::Duration(d) => f.write_str(&duration_format(d)),
            Value::Scope(env) => env.fmt(f),
            Value::Bool(v) => std::fmt::Display::fmt(if *v { "$true" } else { "$false" }, f),
            Value::Dict(d) => d.fmt_non_recursive(f, seen),
            Value::Float(val) => std::fmt::Display::fmt(val, f),
            Value::Binary(v) => f.write_str(&format_buffer(v, true)),
            Value::Type(t) => std::fmt::Display::fmt(t, f),
            Value::Struct(s) => s.fmt_non_recursive(f, seen),
            Value::Command(cmd) => Display::fmt(cmd, f),
            Value::TableInputStream(_)
            | Value::TableOutputStream(_)
            | Value::Table(_)
            | Value::BinaryInputStream(_)
            | Value::Empty => {
                f.write_str("<")?;
                std::fmt::Display::fmt(&self.value_type(), f)?;
                f.write_str(">")
            }
        }
    }
}

/// `Repr`'s contract holds here as everywhere: the text pastes back as an equal value,
/// or `repr` fails. Representable: strings (bare if they are a plain word, else quoted
/// and escaped; see `repr_string`), files (single-quoted),
/// integers and floats (NaN and the infinities as `$($float.nan)`, `$($float.infinity)` and
/// `(-$float.infinity)`; any other float always with a fractional part, so `1.0` doesn't
/// paste back as an integer; a negative number in parentheses, since a bare `-5` isn't a
/// number in command mode), durations, bools, globs, regexes whose pattern the literal
/// syntax can hold (its unescaped parentheses balance; see `repr_regex`), types with a
/// name of their own (`$integer`, `$empty`, the unparametrized `$list` and `$dict`) or
/// built from those by `list`, `dict` and `one_of`, and lists and dicts whose every
/// element (key, value) is representable (see `repr_container`). Not representable: the
/// empty value (`$empty` is the empty *type*), times, structs, binaries, tables and
/// streams, scopes, struct and table types, commands -- a closure literal pasted again
/// is a new closure, not this one, and a builtin is only reachable by a path that can be
/// shadowed or rebound -- and a list or dict that contains itself. A list or dict pastes
/// back as a new one, equal to it: one held in two places pastes back as two.
impl Repr for Value {
    fn repr(&self) -> CrushResult<String> {
        match self {
            Value::String(val) => Ok(repr_string(val)),
            Value::Integer(val) => Ok(negative_in_parens(val.to_string())),
            Value::Float(val) => repr_float(*val),
            Value::File(val) => Ok(format!("'{}'", escape_without_quotes(&pua_escape::from_path(val)))),
            Value::Duration(d) => Ok(negative_in_parens(repr_duration(d)?)),
            Value::Bool(v) => Ok(if *v { "$true" } else { "$false" }.to_string()),
            Value::Glob(val) => Ok(repr_glob(&val.to_string())),
            Value::Regex(val) => repr_regex(&val.0),
            Value::Type(t) => repr_type(t),
            Value::List(_) | Value::Dict(_) => Ok(format!("({})", repr_container(self, &mut Vec::new())?)),
            Value::Empty
            | Value::Time(_)
            | Value::Binary(_)
            | Value::Struct(_)
            | Value::Scope(_)
            | Value::Command(_)
            | Value::TableInputStream(_)
            | Value::TableOutputStream(_)
            | Value::Table(_)
            | Value::BinaryInputStream(_) => data_error(format!(
                "A value of type `{}` has no literal representation",
                self.value_type().brief()
            )),
        }
    }
}

/// A string that pastes back as itself when written bare, bare (`abc`); any other
/// string quoted and escaped (`"a b"`). User decision: "Repr of trivial strings should not
/// use quotes."
fn repr_string(s: &str) -> String {
    if is_bare_word(s) {
        s.to_string()
    } else {
        escape(s)
    }
}

/// Whether `s`, written bare as a command's argument, is the string `s`: decided by the
/// real lexer rather than a list of characters, so it can't disagree with it. `echo <s>`
/// must lex as exactly two plain words (`Token::String`), the second of them `s` itself.
/// That rules out the empty string, numbers and durations, flags (`-x`), files (`a.b`,
/// `/x`, `~`), globs (`*`, `?`), variables, quotes, whitespace, brackets and operators.
/// Two more are ruled out first: a backslash, since the lexer keeps a word's escapes in
/// its text, but they are unescaped when the word becomes a string; and a keyword
/// (`is_keyword`), which is a string as an argument, but not at the start of a statement
/// or in expression mode. (`true` and `false` are plain words; the bools are `$true` and
/// `$false`.)
fn is_bare_word(s: &str) -> bool {
    use crate::lang::ast::lexer::{LanguageMode, Lexer, TokenizerMode, is_keyword};
    use crate::lang::ast::token::Token;
    if s.contains('\\') || is_keyword(s) || pua_escape::has_raw_bytes(s) {
        return false;
    }
    let code = format!("echo {}", s);
    let mut tokens = Lexer::new(&code, LanguageMode::Command, TokenizerMode::SkipComments);
    matches!(
        (tokens.next(), tokens.next(), tokens.next()),
        (
            Some(Ok((_, Token::String(_, _), _))),
            Some(Ok((_, Token::String(word, _), _))),
            None,
        ) if word.as_ref() as &str == s
    )
}

/// `s` as a string inside an expression-mode literal (a list's element, a dict's key or
/// value): bare only when it is a plain word both as a command's argument
/// (`is_bare_word`) and on its own in expression mode, where `a-b` is a subtraction and
/// `not` an operator, so those are quoted.
pub fn repr_string_in_expression(s: &str) -> String {
    if is_bare_word(s) && is_bare_expression_word(s) {
        s.to_string()
    } else {
        escape(s)
    }
}

/// Whether `s`, written bare in expression mode, lexes as exactly one plain word that is
/// `s` itself.
fn is_bare_expression_word(s: &str) -> bool {
    use crate::lang::ast::lexer::{LanguageMode, Lexer, TokenizerMode};
    use crate::lang::ast::token::Token;
    let mut tokens = Lexer::new(s, LanguageMode::Expression, TokenizerMode::SkipComments);
    matches!(
        (tokens.next(), tokens.next()),
        (Some(Ok((_, Token::String(word, _), _))), None) if word.as_ref() as &str == s
    )
}

/// A bare `-5` (or `-5s`) is a word in command mode, not a number; `(-5)` is a number in
/// both modes.
fn negative_in_parens(text: String) -> String {
    if text.starts_with('-') {
        format!("({})", text)
    } else {
        text
    }
}

/// A float literal needs a fractional part (`1.0`, not `1`, which is an integer), and no
/// exponent, which the lexer doesn't read: `f64`'s `Display` never writes one, and writes
/// the shortest text that parses back to the same `f64`.
fn repr_float(val: f64) -> CrushResult<String> {
    // No literal for these. `$float.nan` and `$float.infinity` are commands, so the bare
    // ones need `$()`; in an expression, negation calls `$float.infinity` itself.
    if val.is_nan() {
        return Ok("$($float.nan)".to_string());
    }
    if val == f64::INFINITY {
        return Ok("$($float.infinity)".to_string());
    }
    if val == f64::NEG_INFINITY {
        return Ok("(-$float.infinity)".to_string());
    }
    let mut text = val.to_string();
    if !text.contains('.') {
        text.push_str(".0");
    }
    Ok(negative_in_parens(text))
}

/// A glob literal, when the pattern is one the lexer reads as a glob: only bareword
/// characters (so nothing needs escaping), not starting with a digit or a `-` (the lexer
/// doesn't start a word with either), and with a wildcard (else it would be a string or
/// a file). Otherwise it's built from a string.
fn repr_glob(pattern: &str) -> String {
    let word_char = |ch: char| ch.is_ascii_alphanumeric() || "*?_-.~/".contains(ch);
    let is_literal = pattern.contains(['*', '?'])
        && pattern.chars().all(word_char)
        && !pattern.starts_with(|ch: char| ch.is_ascii_digit() || ch == '-');
    if is_literal {
        pattern.to_string()
    } else {
        format!("$($glob.new {})", escape(pattern))
    }
}

/// A regex literal `^(<pattern>)` holds its pattern verbatim, so a regex has one iff
/// `<pattern>)` scans back, by the lexer's own rule (`regex_literal_end`), as exactly
/// `<pattern>`. That rule counts unescaped parentheses and skips the character after a
/// `\`, but knows nothing of character classes: `[(]` is a fine regex, but its `(` would
/// be counted, so it has no literal (`[\(]` means the same and has one). Neither has a
/// pattern ending in a lone `\`, which would escape the closing `)`.
///
/// A raw byte (a reserved character, see the `pua-escape` crate) is written as `\yXX`,
/// which the literal reads back as the same byte. (A regex value already stores its
/// pattern that way, see `util::regex::regex_value`; this keeps `repr` right regardless.)
fn repr_regex(pattern: &str) -> CrushResult<String> {
    let pattern = &*escape_raw_bytes(pattern);
    let literal = format!("^({})", pattern);
    if regex_literal_end(&literal[2..]) == Some(pattern.len()) {
        Ok(literal)
    } else {
        data_error("A regex whose parentheses the literal syntax would miscount has no literal representation")
    }
}

/// A list or dict as an expression (it is inside parentheses, or another list or dict),
/// in the first of these forms that pastes back as an equal value of the same type:
///
/// - a literal, `[1, 2]` or `{a: 1, b: 2}`, when it isn't empty and the types a literal
///   infers from its elements (as `$list.of` and `$dict.of` do on the unparametrized
///   type) are its own;
/// - for an empty one, `$list($integer).new()` or `$dict($string, $integer).new()`;
/// - otherwise its type's `.of`, which gives exactly that type:
///   `$list($one_of($integer, $float)).of(2, 3)`, `$dict($string, $any).of(a, 1, b, 2)`.
///
/// Elements are written by `repr_element`. `path` holds the lists and dicts being
/// written, outermost first: one that contains itself fails, rather than recursing
/// forever.
fn repr_container(value: &Value, path: &mut Vec<usize>) -> CrushResult<String> {
    let id = match value {
        Value::List(l) => Arc::as_ptr(l) as *const () as usize,
        Value::Dict(d) => Arc::as_ptr(d) as *const () as usize,
        _ => return value.repr(),
    };
    if path.contains(&id) {
        return data_error("A list or dict that contains itself has no literal representation");
    }
    path.push(id);
    let res = match value {
        Value::List(l) => {
            let cells: Vec<Value> = l.iter().collect();
            let element_type = l.element_type();
            let elements = cells
                .iter()
                .map(|c| repr_element(c, path))
                .collect::<CrushResult<Vec<_>>>()
                .map(|e| e.join(", "));
            elements.and_then(|elements| {
                if cells.is_empty() {
                    Ok(format!("$list({}).new()", repr_type_in_expression(&element_type)?))
                } else if crate::lang::data::list::infer_element_type(cells.iter().map(|c| c.value_type()))
                    == element_type
                {
                    Ok(format!("[{}]", elements))
                } else {
                    Ok(format!("$list({}).of({})", repr_type_in_expression(&element_type)?, elements))
                }
            })
        }
        Value::Dict(d) => {
            let entries = d.elements();
            let (key_type, value_type) = (d.key_type(), d.value_type());
            let written = entries
                .iter()
                .map(|(k, v)| Ok((repr_element(k, path)?, repr_element(v, path)?)))
                .collect::<CrushResult<Vec<_>>>();
            written.and_then(|written| {
                let types = || -> CrushResult<String> {
                    Ok(format!(
                        "{}, {}",
                        repr_type_in_expression(&key_type)?,
                        repr_type_in_expression(&value_type)?
                    ))
                };
                if entries.is_empty() {
                    Ok(format!("$dict({}).new()", types()?))
                } else if Dict::infer_types(entries.iter().map(|(k, v)| (k, v)))
                    == Some((key_type.clone(), value_type.clone()))
                {
                    Ok(format!(
                        "{{{}}}",
                        written.iter().map(|(k, v)| format!("{}: {}", k, v)).collect::<Vec<_>>().join(", ")
                    ))
                } else {
                    Ok(format!(
                        "$dict({}).of({})",
                        types()?,
                        written.iter().map(|(k, v)| format!("{}, {}", k, v)).collect::<Vec<_>>().join(", ")
                    ))
                }
            })
        }
        _ => unreachable!(),
    };
    path.pop();
    res
}

/// A list's element, or a dict's key or value, as code inside an expression-mode
/// literal or argument list: a nested list or dict bare (it is already inside an
/// expression), a string as `repr_string_in_expression` writes it, a glob built by
/// `$glob.new`, a negative number or duration without the parentheses its repr has
/// (`-5` is a number in expression mode), and anything else as its repr. Fails if the element has no repr.
fn repr_element(value: &Value, path: &mut Vec<usize>) -> CrushResult<String> {
    match value {
        Value::List(_) | Value::Dict(_) => repr_container(value, path),
        Value::String(s) => Ok(repr_string_in_expression(s)),
        // A glob literal (`*.txt`) is only one in command mode.
        Value::Glob(g) => Ok(format!("$($glob.new {})", escape(&g.to_string()))),
        Value::Integer(_) | Value::Float(_) | Value::Duration(_) => {
            Ok(crate::lang::data::r#struct::without_negative_parens(&value.repr()?).to_string())
        }
        _ => value.repr(),
    }
}

/// A type as code inside an expression: like `repr_type`, but a type built by `list`,
/// `dict` or `one_of` is written as a call, `$list($integer)`,
/// `$dict($string, $one_of($integer, $float))`.
fn repr_type_in_expression(t: &ValueType) -> CrushResult<String> {
    match t {
        ValueType::List(Some(element)) => Ok(format!("$list({})", repr_type_in_expression(element)?)),
        ValueType::Dict(Some((key, value))) => Ok(format!(
            "$dict({}, {})",
            repr_type_in_expression(key)?,
            repr_type_in_expression(value)?
        )),
        ValueType::OneOf(types) if !types.is_empty() => Ok(format!(
            "$one_of({})",
            types.iter().map(repr_type_in_expression).collect::<CrushResult<Vec<_>>>()?.join(", ")
        )),
        other => repr_type(other),
    }
}

/// A type as code: `$integer` for one with a name of its own (including the
/// unparametrized `$list` and `$dict`), `$(list $integer)` for one built by `list`,
/// `dict` or `one_of`.
fn repr_type(t: &ValueType) -> CrushResult<String> {
    match t {
        ValueType::List(Some(element)) => Ok(format!("$(list {})", repr_type(element)?)),
        ValueType::Dict(Some((key, value))) => Ok(format!("$(dict {} {})", repr_type(key)?, repr_type(value)?)),
        ValueType::OneOf(types) => Ok(format!(
            "$(one_of{})",
            types
                .iter()
                .map(|t| Ok(format!(" {}", repr_type(t)?)))
                .collect::<CrushResult<Vec<_>>>()?
                .concat()
        )),
        other => match other.simple_name() {
            Some(name) => Ok(format!("${}", name)),
            None => data_error(format!("The type `{}` has no literal representation", other.brief())),
        },
    }
}

/// Writes a regex as `Display` shows it, in its literal syntax (`^(<pattern>)`). Unlike
/// `repr_regex`, this doesn't check that the literal would lex back.
fn write_regex_literal(f: &mut Formatter<'_>, pattern: &str) -> std::fmt::Result {
    f.write_str("^(")?;
    f.write_str(pattern)?;
    f.write_str(")")
}

/// Renders a duration back as a single duration literal (see the lexer's
/// `match_duration_suffix` and `Node::parse_duration_literal`), choosing the largest
/// unit that reproduces the duration exactly -- e.g. `5s` rather than `5000ms`, both of
/// which round-trip, but only one of which a human would have actually written. Falls
/// back to nanoseconds, chrono's own finest granularity, which always divides evenly --
/// unless the duration is too long to count in nanoseconds, which has no literal.
fn repr_duration(d: &Duration) -> CrushResult<String> {
    let whole = |ctor: fn(i64) -> Duration, count: i64| (ctor(count) == *d).then_some(count);
    Ok(if let Some(h) = whole(Duration::hours, d.num_hours()) {
        format!("{}h", h)
    } else if let Some(m) = whole(Duration::minutes, d.num_minutes()) {
        format!("{}m", m)
    } else if let Some(s) = whole(Duration::seconds, d.num_seconds()) {
        format!("{}s", s)
    } else if let Some(ms) = whole(Duration::milliseconds, d.num_milliseconds()) {
        format!("{}ms", ms)
    } else if let Some(ns) = d.num_nanoseconds() {
        format!("{}ns", ns)
    } else {
        return data_error("A duration this long that isn't whole milliseconds has no literal representation");
    })
}

impl Display for Value {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.fmt_from_root(f)
    }
}

fn add_keys<T>(map: &OrderedMap<AnyStr, T>, res: &mut Vec<AnyStr>) {
    res.append(&mut map.keys().cloned().collect());
}

impl From<&str> for Value {
    fn from(s: &str) -> Value {
        Value::String(ArcStr::from(s))
    }
}

impl From<&CrushError> for Value {
    fn from(err: &CrushError) -> Value {
        Value::Struct(Struct::new(
            vec![
                ("message", Value::from(err.message())),
                ("type", Value::from(err.error_type().type_name())),
                (
                    "command",
                    err.command()
                        .clone()
                        .map(Value::from)
                        .unwrap_or(Value::Empty),
                ),
            ],
            None,
        ))
    }
}

impl From<JobId> for Value {
    fn from(s: JobId) -> Value {
        Value::from(usize::from(s))
    }
}

impl From<CommandId> for Value {
    fn from(s: CommandId) -> Value {
        Value::from(usize::from(s))
    }
}

impl From<Vec<u8>> for Value {
    fn from(s: Vec<u8>) -> Value {
        Value::Binary(Arc::from(s))
    }
}

impl From<&[Box<[u8]>]> for Value {
    fn from(s: &[Box<[u8]>]) -> Value {
        Value::Binary(Arc::from(s.concat()))
    }
}

impl From<&Vec<u8>> for Value {
    fn from(s: &Vec<u8>) -> Value {
        Value::Binary(Arc::from(s.as_ref()))
    }
}

impl From<TimeDelta> for Value {
    fn from(d: TimeDelta) -> Value {
        Value::Duration(d)
    }
}

impl From<&[u8]> for Value {
    fn from(s: &[u8]) -> Value {
        Value::Binary(Arc::from(s))
    }
}

impl From<&String> for Value {
    fn from(s: &String) -> Value {
        Value::String(ArcStr::from(s.as_str()))
    }
}

impl From<&TrackedString> for Value {
    // `AnyStr::to_arc_str()`, not `ArcStr::from(s.string.as_str())`: the latter always
    // allocates a fresh `ArcStr` regardless of what `s.string` already is, where
    // `to_arc_str()` is a free refcount bump for the common `AnyStr::Owned` case (and
    // costs exactly the same as today for every other variant, so this is never worse).
    // Hit on every `.member`/`[index]` compile via `Node::GetAttr`'s attribute name --
    // a very hot path, see `tests/getattr_substitution_parent.crush`'s own history this
    // session for just how hot `.member` access can get.
    fn from(s: &TrackedString) -> Value {
        Value::String(s.string.to_arc_str())
    }
}

impl From<TrackedString> for Value {
    fn from(s: TrackedString) -> Value {
        Value::from(s.string)
    }
}

impl From<String> for Value {
    fn from(s: String) -> Value {
        Value::String(ArcStr::from(s))
    }
}

impl From<AnyStr> for Value {
    fn from(s: AnyStr) -> Value {
        Value::String(s.to_arc_str())
    }
}

impl From<&AnyStr> for Value {
    fn from(s: &AnyStr) -> Value {
        Value::String(s.to_arc_str())
    }
}

impl From<char> for Value {
    fn from(v: char) -> Value {
        Value::String(ArcStr::from(v.to_string()))
    }
}

impl From<i128> for Value {
    fn from(v: i128) -> Value {
        Value::Integer(v)
    }
}

impl From<u16> for Value {
    fn from(v: u16) -> Value {
        Value::Integer(v as i128)
    }
}

impl From<usize> for Value {
    fn from(v: usize) -> Value {
        Value::Integer(v as i128)
    }
}

impl From<number::Number> for Value {
    fn from(v: number::Number) -> Value {
        match v {
            number::Number::Integer(i) => Value::Integer(i),
            number::Number::Float(f) => Value::Float(f),
        }
    }
}

impl From<u32> for Value {
    fn from(v: u32) -> Value {
        Value::Integer(v as i128)
    }
}

impl From<sysinfo::Uid> for Value {
    fn from(v: sysinfo::Uid) -> Value {
        Value::from(v.add(0))
    }
}

impl From<sysinfo::Gid> for Value {
    fn from(v: sysinfo::Gid) -> Value {
        Value::from(v.add(0))
    }
}

impl From<u64> for Value {
    fn from(v: u64) -> Value {
        Value::Integer(v as i128)
    }
}

impl From<i32> for Value {
    fn from(v: i32) -> Value {
        Value::Integer(v as i128)
    }
}

impl From<f64> for Value {
    fn from(v: f64) -> Value {
        Value::Float(v)
    }
}

impl From<f32> for Value {
    fn from(v: f32) -> Value {
        Value::Float(v as f64)
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Value {
        Value::Bool(v)
    }
}

impl From<Struct> for Value {
    fn from(v: Struct) -> Value {
        Value::Struct(v)
    }
}

impl From<Command> for Value {
    fn from(v: Command) -> Value {
        Value::Command(Arc::from(v))
    }
}

impl From<PathBuf> for Value {
    fn from(s: PathBuf) -> Value {
        Value::File(Arc::from(s))
    }
}

impl From<&PathBuf> for Value {
    fn from(s: &PathBuf) -> Value {
        Value::File(Arc::from(s.as_path()))
    }
}

impl From<&Path> for Value {
    fn from(s: &Path) -> Value {
        Value::File(Arc::from(s))
    }
}

impl From<&Bytes> for Value {
    fn from(s: &Bytes) -> Value {
        Value::Binary(Arc::from(s.to_vec()))
    }
}

impl Value {
    pub fn bind(self, this: Value) -> Value {
        match self {
            Value::Command(cmd) => Value::Command(cmd.bind(this)),
            v => v,
        }
    }

    pub fn field(&self, name: &str) -> CrushResult<Option<Value>> {
        Ok(match self {
            Value::Struct(s) => s.get(name),
            Value::Scope(subenv) => subenv.get(name)?.or_else(|| {
                self.value_type()
                    .fields()
                    .get(name)
                    .map(|m| Value::Command(m.clone()))
            }),
            // Check ValueType::Type's own methods (e.g. `__is__`, a type-level operation)
            // before falling back to the wrapped type's own instance methods (e.g. `$list.of`,
            // a constructor) -- otherwise a name both define, like `__is__`, would silently
            // resolve to the wrong one (an instance method expecting a real instance as
            // `this`, not a bare type value).
            Value::Type(t) => self
                .value_type()
                .fields()
                .get(name)
                .or_else(|| t.fields().get(name))
                .map(|m| Value::Command(m.clone())),
            _ => self
                .value_type()
                .fields()
                .get(name)
                .map(|m| Value::Command(m.clone())),
        })
    }

    pub fn fields(&self) -> Vec<AnyStr> {
        let mut res = Vec::new();
        match self {
            Value::Struct(s) => res.append(&mut s.keys()),
            Value::Scope(scope) => {
                // `dump()`, not `dump_local()`: this must enumerate exactly the names
                // `Value::field()` above can actually resolve for this same scope, which
                // walks up through `parent_scope`/`uses` via `Scope::get()`. A scope
                // created via `create_child` (e.g. the interactive session's own
                // top-level scope, a child of the scope every builtin is declared into)
                // has that link; a scope created via `create_namespace` (e.g. `fs`) has
                // `parent_scope: None`, so `dump()` is identical to `dump_local()` there
                // -- this only changes behavior where there's actually a parent to see.
                res.append(&mut scope.dump().unwrap().iter().map(|(k, _)| k.clone()).collect());
                add_keys(self.value_type().fields(), &mut res);
            }
            Value::Type(t) => add_keys(t.fields(), &mut res),
            _ => add_keys(self.value_type().fields(), &mut res),
        }
        res.sort_by(|x, y| x.cmp(y));

        res
    }

    pub fn get_recursive(&self, path: &[AnyStr]) -> CrushResult<Value> {
        match path.len() {
            0 => error("Invalid path"),
            1 => Ok(self.clone()),
            2 => Ok(self.field(&path[1])?.ok_or("Invalid path")?),
            _ => self
                .field(&path[1])?
                .ok_or("Invalid path")?
                .get_recursive(&path[1..]),
        }
    }

    pub fn alignment(&self) -> Alignment {
        match self {
            Value::Time(_) | Value::Duration(_) | Value::Integer(_) | Value::Float(_) => {
                Alignment::Right
            }
            _ => Alignment::Left,
        }
    }

    pub fn stream(&self, handle: &CommandHandle) -> CrushResult<Stream> {
        Ok(match self {
            Value::TableInputStream(s) => {
                let (interruptible, controller) = s.interruptible();
                handle.register(controller);
                Box::from(interruptible)
            }
            Value::Table(r) => Box::from(TableReader::new(r.clone())),
            Value::List(l) => l.stream(),
            Value::Dict(d) => Box::from(DictReader::new(d.clone())),
            Value::Struct(s) => Box::from(StructReader::new(s.clone())),
            Value::Scope(s) => Box::from(ScopeReader::new(s.clone())),
            Value::Glob(l) => {
                let mut paths = Vec::<PathBuf>::new();
                l.glob_files(&cwd()?, &mut paths)?;
                Box::from(VecReader::new(
                    paths.iter().map(|e| Value::from(e.to_path_buf())).collect(),
                    ValueType::File,
                ))
            }
            v => {
                return data_error(format!(
                    "Expected a streamable value, got a value of type `{}`, which is not streamable.",
                    v.value_type().brief()
                ));
            }
        })
    }

    /// The type this value stands for wherever a type is expected (a closure parameter's
    /// annotation, `cast`, `one_of`, `list`/`dict`, any `#[signature]` field declared as a
    /// `ValueType`): a type is itself; a class stands for the type of its instances (its
    /// pattern: its members, then its declared fields); a mixin stands for the type of an
    /// instance of any class that includes it (its members, then the fields it
    /// contributes). Anything else, a plain data struct included, is an error -- a data
    /// struct is a value, not a type; `typeof` gives its type.
    ///
    /// Returns an `Arc` because both cases that succeed already have one to share: a
    /// `Value::Type` holds an `Arc<ValueType>`, and a class's or mixin's pattern is an
    /// `Arc<StructType>` computed once when it was created, so neither clones a type.
    pub fn as_type(&self) -> CrushResult<Arc<ValueType>> {
        match self {
            Value::Type(t) => Ok(t.clone()),
            Value::Struct(s) => match s.kind() {
                StructKind::Class | StructKind::Mixin => {
                    Ok(Arc::new(ValueType::Struct(s.pattern_type())))
                }
                StructKind::Data => command_error(
                    "Expected a type or a class, got a data struct. A data struct is a value, not a type; use `typeof` for its type.",
                ),
                StructKind::Instance => command_error(
                    "Expected a type or a class, got an instance of a class. Use the class itself, or `typeof` for the instance's type.",
                ),
            },
            v => command_error(format!(
                "Expected a type or a class, got a value of type `{}`.",
                v.value_type().brief()
            )),
        }
    }

    pub fn value_type(&self) -> ValueType {
        match self {
            Value::String(_) => ValueType::String,
            Value::Integer(_) => ValueType::Integer,
            Value::Time(_) => ValueType::Time,
            Value::Glob(_) => ValueType::Glob,
            Value::Regex(_) => ValueType::Regex,
            Value::Command(_) => ValueType::Command,
            Value::File(_) => ValueType::File,
            Value::TableInputStream(s) => ValueType::TableInputStream(s.column_types().clone()),
            Value::TableOutputStream(s) => ValueType::TableOutputStream(s.column_types().clone()),
            Value::Table(t) => ValueType::Table(t.column_types().clone()),
            Value::Struct(s) => ValueType::Struct(s.struct_type()),
            Value::List(l) => l.list_type(),
            Value::Duration(_) => ValueType::Duration,
            Value::Scope(_) => ValueType::Scope,
            Value::Bool(_) => ValueType::Bool,
            Value::Dict(d) => d.dict_type(),
            Value::Float(_) => ValueType::Float,
            Value::Empty => ValueType::Empty,
            Value::BinaryInputStream(_) => ValueType::BinaryInputStream,
            Value::Binary(_) => ValueType::Binary,
            Value::Type(_) => ValueType::Type,
        }
    }

    pub fn matches(&self, value: &str) -> CrushResult<bool> {
        match self {
            Value::String(s) => Ok(*value == **s),
            Value::Glob(pattern) => Ok(pattern.matches(value)),
            Value::Regex(re) => Ok(re.1.is_match(value)),
            _ => return command_error("Invalid value for match"),
        }
    }

    /// Check whether `subject` matches this value, used as a pattern -- the shared
    /// mechanism behind `like`, the `=~`/`!~` operators (which desugar to calling
    /// `__is__`/`__is_not__` on the pattern), and `match`'s `is` arm. Dispatches to this
    /// value's own `__is__` method rather than hardcoding a fixed set of matchable types,
    /// so any type (string, glob, regex, `type`, or a user's own class) can be used as a
    /// pattern simply by implementing `__is__` itself.
    pub fn is(&self, subject: &Value, context: &CommandContext) -> CrushResult<bool> {
        match self.field("__is__")? {
            Some(Value::Command(cmd)) => {
                let (output, input) = pipe();
                cmd.eval(context.empty().with_output(output).with_args(
                    vec![Argument::unnamed(subject.clone(), &context.source)],
                    Some(self.clone()),
                ))?;
                match input.recv()? {
                    Value::Bool(b) => Ok(b),
                    v => command_error(format!(
                        "`__is__` should return a bool, got a value of type `{}`.",
                        v.value_type().brief()
                    )),
                }
            }
            _ => command_error(format!(
                "Value of type `{}` has no `__is__` method and can't be used as a pattern.",
                self.value_type().brief()
            )),
        }
    }

    /// This value, with a stream read: a table stream becomes a table of the rows it
    /// sends, as they are (nothing in them is materialized or copied, so a class or an
    /// instance in a row is kept), a binary stream a binary. Any other value is returned
    /// as it is, unread, even if a stream is nested in it. For a caller that only needs
    /// a stream read, to find out whether reading it fails or to display it, unlike
    /// `materialize`.
    pub fn read_stream(self) -> CrushResult<Value> {
        Ok(match self {
            Value::TableInputStream(output) => {
                let mut rows = Vec::new();
                read_rows(&output, |r| {
                    rows.push(r);
                    CrushResult::Ok(())
                })?;
                Table::from((output.column_types().clone(), rows)).into()
            }
            Value::BinaryInputStream(s) => read_binary(s)?,
            v => v,
        })
    }

    /// A copy of this value with every stream in it read, at any depth, and every list,
    /// dict, table, data struct and instance in it copied. Fails on a class or a mixin
    /// anywhere in it, on an instance whose fields' declared types wouldn't accept their
    /// materialized values, and on a value that contains itself (see `materialize.rs`).
    pub fn materialize(self) -> CrushResult<Value> {
        Ok(self.materialize_in(&mut Materializer::new())?)
    }

    /// `materialize`, as part of the materialization `m`.
    pub(crate) fn materialize_in(self, m: &mut Materializer) -> MaterializeResult<Value> {
        Ok(match self {
            Value::TableInputStream(output) => {
                let mut rows = Vec::new();
                read_rows(&output, |r| {
                    let idx = rows.len();
                    rows.push(r.materialize_in(m, output.types(), idx)?);
                    MaterializeResult::Ok(())
                })?;
                Table::from((ColumnType::materialize(output.types())?, rows)).into()
            }
            Value::BinaryInputStream(s) => read_binary(s)?,
            Value::Table(t) => t.materialize_in(m)?.into(),
            Value::Dict(d) => {
                let original = Value::Dict(d.clone());
                m.shared(d.id(), &original, "a dict", |m| Ok(d.materialize_in(m)?.into()))?
            }
            Value::List(l) => {
                let original = Value::List(l.clone());
                m.shared(l.id(), &original, "a list", |m| Ok(l.materialize_in(m)?.into()))?
            }
            Value::Struct(s) => Value::Struct(s.materialize_in(m)?),
            Value::TableOutputStream(_) => {
                return Err(error::<()>("Value of type table_output_stream can't be materialized")
                    .unwrap_err()
                    .into());
            }
            Value::Empty
            | Value::String(_)
            | Value::Integer(_)
            | Value::Time(_)
            | Value::Duration(_)
            | Value::Glob(_)
            | Value::Regex(_)
            | Value::Command(_)
            | Value::File(_)
            | Value::Scope(_)
            | Value::Bool(_)
            | Value::Float(_)
            | Value::Binary(_)
            | Value::Type(_) => self,
        })
    }

    pub fn convert(self, new_type: ValueType) -> CrushResult<Value> {
        if self.value_type() == new_type {
            return Ok(self);
        }
        // The unparametrized `$list` (`$dict`) is every list's (dict's) type.
        if matches!(
            (&self, &new_type),
            (Value::List(_), ValueType::List(None)) | (Value::Dict(_), ValueType::Dict(None))
        ) {
            return Ok(self);
        }

        match (&self, &new_type) {
            (Value::Integer(i), ValueType::Bool) => return Ok(Value::Bool(*i != 0)),
            (Value::Float(f), ValueType::Integer) => return Ok(Value::Integer(*f as i128)),
            _ => {}
        }

        let str_val = match self {
            // Bytes become a string losslessly: bytes that aren't valid UTF-8 become
            // reserved characters (see the `pua-escape` crate).
            Value::BinaryInputStream(mut reader) => {
                let mut res = Vec::new();
                reader.read_to_end(&mut res)?;
                pua_escape::decode_vec(res)
            }
            Value::Binary(b) => pua_escape::decode(&b).into_owned(),
            v => v.to_string(),
        };

        match new_type {
            ValueType::File => Ok(Value::from(pua_escape::to_path_buf(&str_val))),
            ValueType::Glob => Ok(Value::Glob(Arc::from(Glob::new(str_val.as_str())))),
            ValueType::Integer => Ok(str_val.parse::<i128>().map(Value::Integer)?),
            ValueType::Regex => {
                crate::util::regex::regex_value(&str_val)
            }
            ValueType::Binary => Ok(Value::Binary(pua_escape::encode(&str_val).into())),
            ValueType::Float => Ok(Value::Float(f64::from_str(&str_val)?)),
            ValueType::Bool => Ok(Value::Bool(match str_val.as_str() {
                "true" => true,
                "false" => false,
                _ => {
                    return error(format!("Can't convert value '{}' to boolean", str_val).as_str());
                }
            })),
            ValueType::String => Ok(Value::from(str_val)),
            // `try_seconds`, not `seconds`: the latter panics for a count chrono can't represent.
            ValueType::Duration => match Duration::try_seconds(i64::from_str(&str_val)?) {
                Some(d) => Ok(Value::Duration(d)),
                None => error(format!("Duration `{}s` is out of range", str_val)),
            },
            ValueType::Time
            | ValueType::Command
            | ValueType::TableInputStream(_)
            | ValueType::TableOutputStream(_)
            | ValueType::Table(_)
            | ValueType::Struct(_)
            | ValueType::List(_)
            | ValueType::Dict(_)
            | ValueType::Scope
            | ValueType::Empty
            | ValueType::Any
            | ValueType::BinaryInputStream
            | ValueType::Type => error("invalid convert"),
            ValueType::OneOf(_) => error("Can't convert to multiple types"),
        }
    }

    /**
    Format this value in a way appropriate for use in the pretty printer.

    * Escape non-printable strings
    * Respect integer grouping, but use _ instead of whatever number group
      separator the locale prescribes, so that the number can be copied
      and pasted into the terminal again.
     */
    pub fn to_pretty_string(
        &self,
        format_data: &FormatData,
        format: &ColumnFormat,
        table: bool,
    ) -> String {
        match self {
            // A string's raw bytes (reserved characters, see the `pua-escape` crate)
            // print as the bytes they stand for, like `ls` printing a file name that
            // isn't valid UTF-8 -- except in a table, where they're written as `\yXX`,
            // as `repr` does: a terminal shows an invalid byte as some replacement
            // glyph, or merges it with its neighbours into one character, either way
            // breaking the column widths, which count one character per raw byte.
            Value::String(val) => {
                if has_non_printable(val) || (table && pua_escape::has_raw_bytes(val)) {
                    escape(val)
                } else {
                    val.to_string()
                }
            }

            Value::File(val) if table => escape_raw_bytes(&pua_escape::from_path(val)).into_owned(),

            Value::Float(f) => match format {
                ColumnFormat::ByteUnit | ColumnFormat::None => {
                    if table {
                        format!("{:.*}", format_data.float_precision(), f)
                    } else {
                        format!("{}", f)
                    }
                }
                ColumnFormat::Percentage => {
                    format!("{:.*}%", format_data.percentage_precision(), f * 100.0)
                }
                ColumnFormat::Temperature => format!(
                    "{:.*} {}",
                    format_data.temperature_precision(),
                    format_data.temperature().format(*f),
                    format_data.temperature().unit()
                ),
            },

            Value::Integer(i) => match format {
                ColumnFormat::Percentage | ColumnFormat::Temperature | ColumnFormat::None => {
                    format_integer(*i, format_data.grouping())
                }
                ColumnFormat::ByteUnit => {
                    format_data.byte_unit().format(*i, format_data.grouping())
                }
            },

            _ => self.to_string(),
        }
    }

    /// Compares two values. Same-type pairs compare by content, when that
    /// type is orderable at all (an unorderable same-type pair, e.g. two
    /// `Dict`s whose own `PartialOrd` impl says "incomparable", or two
    /// `Struct`s/`Scope`s/closures/streams, which have no ordering at all,
    /// returns `None`). A `Float`/`Integer` pair is the one cross-type
    /// exception: numeric columns routinely mix exact integers and floats,
    /// and comparing them *numerically* is far more useful than ordering by
    /// type name regardless of value, so that pairing is still handled
    /// as a genuine numeric comparison, not type-name ordering.
    ///
    /// Every *other* cross-type pair orders by type name instead of
    /// erroring: this is what makes a `one_of(X, Y)` column actually
    /// sortable when it holds a genuine mix of `X` and `Y` values (e.g. a
    /// nullable `one_of(integer, empty)` CSV column) -- `bool` sorts before
    /// `integer` sorts before `string`, purely by the type's own name,
    /// regardless of either value's content. This is why `ValueType::OneOf`
    /// is comparable exactly when every member type is (see
    /// `ValueType::is_comparable`/`is_hashable`'s own `OneOf` arm): ordering
    /// across the member types is always possible by name, so the only way
    /// a `OneOf` can fail to be orderable is if one of its OWN member types
    /// is never orderable even against its own kind -- see `is_never_orderable`
    /// below for exactly which variants that is, kept in lockstep with
    /// `ValueType::is_hashable`/`is_comparable`.
    ///
    /// Structured as one exhaustive match on `self` alone -- with no
    /// trailing wildcard arm -- specifically so adding a new `Value`
    /// variant fails to *compile* here until this function is updated to
    /// say how it sorts, the same guarantee
    /// `value_variants_are_all_accounted_for_in_serialization_crush` already
    /// uses for serialization. Each arm then inspects `other` with a plain
    /// `if let` (not matching on the `(self, other)` pair as a whole),
    /// which needs no `_ => None` catch-all of its own: the two outcomes --
    /// "it's the same type" and "it's some other type" -- are already
    /// exhaustive on their own.
    pub fn param_partial_cmp(&self, other: &Value, mode: ComparisonMode) -> Option<Ordering> {
        // Some variants have no ordering at all, not even against another value of
        // their own kind (see the `Value::Command(_) | ...` arm below) -- but until
        // this check existed, that rule only actually held for a *same-type* pair.
        // A cross-type pair involving one of them (e.g. comparing an uncalled
        // `command` value -- `$x.len` without calling it -- against an `integer`)
        // fell through to `cmp_by_type_name` below like any other genuinely orderable
        // cross-type pair, silently returning a bogus ordering instead of reporting
        // "not comparable". Checked here, up front and on both operands, so it's
        // correct regardless of which side `self`/`other` ends up being -- the
        // `match self` below only ever sees this arm when `self` is one of these
        // types, so it can't by itself cover the case where `self` is some *other*
        // type being compared against one of these (that pair never even reaches
        // this arm).
        if is_never_orderable(self) || is_never_orderable(other) {
            return None;
        }
        match self {
            Value::String(val1) => {
                if let Value::String(val2) = other {
                    match mode {
                        ComparisonMode::Regular => Some(val1.cmp(val2)),
                        ComparisonMode::CaseInsensitive => {
                            Some(val1.to_lowercase().cmp(&val2.to_lowercase()))
                        }
                    }
                } else {
                    cmp_by_type_name(self, other)
                }
            }
            Value::Integer(val1) => match other {
                Value::Integer(val2) => Some(val1.cmp(val2)),
                Value::Float(val2) => (*val1 as f64).partial_cmp(val2),
                _ => cmp_by_type_name(self, other),
            },
            Value::Float(val1) => match other {
                Value::Float(val2) => val1.partial_cmp(val2),
                Value::Integer(val2) => val1.partial_cmp(&(*val2 as f64)),
                _ => cmp_by_type_name(self, other),
            },
            Value::Time(val1) => {
                if let Value::Time(val2) = other {
                    Some(val1.cmp(val2))
                } else {
                    cmp_by_type_name(self, other)
                }
            }
            Value::Duration(val1) => {
                if let Value::Duration(val2) = other {
                    Some(val1.cmp(val2))
                } else {
                    cmp_by_type_name(self, other)
                }
            }
            Value::Glob(val1) => {
                if let Value::Glob(val2) = other {
                    Some(val1.cmp(val2))
                } else {
                    cmp_by_type_name(self, other)
                }
            }
            Value::Regex(val1) => {
                if let Value::Regex(val2) = other {
                    Some(val1.0.cmp(&val2.0))
                } else {
                    cmp_by_type_name(self, other)
                }
            }
            Value::File(val1) => {
                if let Value::File(val2) = other {
                    match mode {
                        ComparisonMode::Regular => Some(val1.cmp(val2)),
                        ComparisonMode::CaseInsensitive => Some(
                            pua_escape::from_path(val1)
                                .to_lowercase()
                                .cmp(&pua_escape::from_path(val2).to_lowercase()),
                        ),
                    }
                } else {
                    cmp_by_type_name(self, other)
                }
            }
            Value::Bool(val1) => {
                if let Value::Bool(val2) = other {
                    Some(val1.cmp(val2))
                } else {
                    cmp_by_type_name(self, other)
                }
            }
            Value::Binary(val1) => {
                if let Value::Binary(val2) = other {
                    Some(val1.cmp(val2))
                } else {
                    cmp_by_type_name(self, other)
                }
            }
            Value::Type(val1) => {
                if let Value::Type(val2) = other {
                    Some(val1.cmp(val2))
                } else {
                    cmp_by_type_name(self, other)
                }
            }
            // `empty` is a hashable/comparable type by its own right (not in
            // `ValueType::is_hashable`'s exclusion list), and a Hash/Eq
            // implementation must be reflexive -- so this has to agree with
            // `PartialEq`'s own `(Empty, Empty) => true` arm, which doesn't go
            // through here at all.
            Value::Empty => {
                if let Value::Empty = other {
                    Some(Ordering::Equal)
                } else {
                    cmp_by_type_name(self, other)
                }
            }
            // No ordering at all, against anything -- the guard at the top of this
            // function already returns `None` before `self` could ever actually be
            // one of these variants here; kept only so the match stays exhaustive.
            Value::Command(_)
            | Value::TableInputStream(_)
            | Value::TableOutputStream(_)
            | Value::Struct(_)
            | Value::List(_)
            | Value::Scope(_)
            | Value::Dict(_)
            | Value::Table(_)
            | Value::BinaryInputStream(_) => None,
        }
    }
}

/// The variants `param_partial_cmp` never orders -- not against another value of
/// their own kind, and not against any other type either (unlike every other
/// cross-type pair, which orders by type name so a column with a genuine mix of
/// types can still sort consistently; see `param_partial_cmp`'s own doc comment).
/// Kept in exact lockstep with `ValueType::is_comparable`/`is_hashable`
/// (`types/src/value_type.rs`) -- see that function's own doc comment for why.
fn is_never_orderable(value: &Value) -> bool {
    matches!(
        value,
        Value::Command(_)
            | Value::TableInputStream(_)
            | Value::TableOutputStream(_)
            | Value::Struct(_)
            | Value::List(_)
            | Value::Scope(_)
            | Value::Dict(_)
            | Value::Table(_)
            | Value::BinaryInputStream(_)
    )
}

/// Orders two values purely by their own type's name (`bool` < `integer` <
/// `string`, ...), ignoring content entirely -- the fallback
/// `param_partial_cmp` uses for any cross-type pair other than the
/// `Integer`/`Float` numeric exception. Always succeeds: two distinct
/// types never have the same name, so this is never `Ordering::Equal`
/// for a genuinely cross-type pair.
fn cmp_by_type_name(a: &Value, b: &Value) -> Option<Ordering> {
    Some(a.value_type().to_string().cmp(&b.value_type().to_string()))
}

fn has_non_printable(s: &str) -> bool {
    for c in s.chars() {
        if c < '\x20' {
            return true;
        }
    }
    false
}

impl Clone for Value {
    fn clone(&self) -> Self {
        match self {
            Value::String(v) => Value::String(v.clone()),
            Value::Integer(v) => Value::Integer(*v),
            Value::Time(v) => Value::Time(*v),
            Value::Glob(v) => Value::Glob(v.clone()),
            Value::Regex(v) => Value::Regex(v.clone()),
            Value::Command(v) => Value::Command(v.clone()),
            Value::File(v) => Value::File(v.clone()),
            Value::Table(r) => Value::Table(r.clone()),
            Value::Struct(r) => Value::Struct(r.clone()),
            Value::TableInputStream(s) => Value::TableInputStream(s.clone()),
            Value::TableOutputStream(s) => Value::TableOutputStream(s.clone()),
            Value::List(l) => Value::List(l.clone()),
            Value::Duration(d) => Value::Duration(*d),
            Value::Scope(e) => Value::Scope(e.clone()),
            Value::Bool(v) => Value::Bool(*v),
            Value::Dict(d) => Value::Dict(d.clone()),
            Value::Float(f) => Value::Float(*f),
            Value::Empty => Value::Empty,
            Value::BinaryInputStream(v) => Value::BinaryInputStream(v.as_ref().clone()),
            Value::Binary(v) => Value::Binary(v.clone()),
            Value::Type(t) => Value::Type(t.clone()),
        }
    }
}

fn integer_decode(val: f64) -> (u64, i16, i8) {
    let bits: u64 = f64::to_bits(val);
    let sign: i8 = if bits >> 63 == 0 { 1 } else { -1 };
    let mut exponent: i16 = ((bits >> 52) & 0x7ff) as i16;
    let mantissa = if exponent == 0 {
        (bits & 0xf_ffff_ffff_ffff) << 1
    } else {
        (bits & 0xf_ffff_ffff_ffff) | 0x10_0000_0000_0000
    };

    exponent -= 1023 + 52;
    (mantissa, exponent, sign)
}

/// Hashes `v` via its own `integer_decode`-based bit representation -- shared by
/// `Hash for Value`'s `Integer` and `Float` arms, since `PartialEq`'s one
/// deliberate cross-type numeric exception (`Integer(n) == Float(f)` whenever
/// `(n as f64) == f`) requires both to hash identically whenever that holds.
/// Canonicalizes -0.0 to 0.0 first: they're `==` per IEEE 754 (and per this
/// type's `PartialEq`, which just delegates to `f64`'s `==`), but
/// `integer_decode` distinguishes the sign bit even for zero, which would
/// otherwise violate the Hash/Eq contract (`a == b` must imply `hash(a) ==
/// hash(b)`).
fn hash_canonical_float<H: Hasher>(v: f64, state: &mut H) {
    let v = if v == 0.0 { 0.0 } else { v };
    let (m, x, s) = integer_decode(v);
    m.hash(state);
    x.hash(state);
    s.hash(state);
}

impl Hash for Value {
    fn hash<H: Hasher>(&self, state: &mut H) {
        if !self.value_type().is_hashable() {
            panic!("Can't hash mutable cell types!");
        }
        match self {
            Value::String(v) => v.hash(state),
            Value::Time(v) => v.hash(state),
            Value::Glob(v) => v.hash(state),
            Value::Regex(v) => v.0.hash(state),
            Value::File(v) => v.hash(state),
            Value::Duration(d) => d.hash(state),
            Value::Bool(v) => v.hash(state),
            Value::Binary(v) => v.hash(state),
            Value::Struct(_)
            | Value::Command(_)
            | Value::Scope(_)
            | Value::Dict(_)
            | Value::Table(_)
            | Value::List(_)
            | Value::TableInputStream(_)
            | Value::TableOutputStream(_)
            | Value::BinaryInputStream(_) => panic!("Can't hash output"),
            // Integer and Float hash through the exact same canonical-float path:
            // `eq` treats `Integer(n) == Float(f)` whenever `(n as f64) == f` (see
            // `PartialEq`'s own `(Integer, Float)` arm), so both variants must hash
            // identically whenever that holds, per the Hash/Eq contract (`a == b`
            // must imply `hash(a) == hash(b)`). Converting the integer to `f64`
            // first, then hashing it exactly the way a `Float` already does, is what
            // guarantees that.
            Value::Integer(v) => hash_canonical_float(*v as f64, state),
            Value::Float(v) => hash_canonical_float(*v, state),
            Value::Empty => {}
            Value::Type(v) => v.to_string().hash(state),
        }
    }
}

/// Whether two paths name the same file: where they lead, if both exist; otherwise
/// (a path that doesn't exist leads nowhere) whether they are the same path, so that a
/// file value that doesn't exist still equals itself.
fn file_result_compare(f1: &Path, f2: &Path) -> bool {
    match (f1.canonicalize(), f2.canonicalize()) {
        (Ok(p1), Ok(p2)) => p1 == p2,
        _ => f1 == f2,
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::String(val1), Value::String(val2)) => val1 == val2,
            (Value::Integer(val1), Value::Integer(val2)) => val1 == val2,
            // The one deliberate cross-type numeric exception -- see
            // `param_partial_cmp`'s own doc comment, which already treats this pair
            // as numerically comparable. Without this arm, `eq` fell through to the
            // trailing `_ => false`, while `PartialOrd`/`param_partial_cmp` already
            // said `5 >= 5.0` and `5 <= 5.0` are both true -- a value simultaneously
            // "not equal, not less, not greater" than another. `Hash`'s own
            // `Integer`/`Float` arms hash through the same canonical-float path for
            // exactly this reason: this arm being true must imply equal hashes.
            (Value::Integer(i), Value::Float(f)) | (Value::Float(f), Value::Integer(i)) => {
                (*i as f64) == *f
            }
            (Value::Time(val1), Value::Time(val2)) => val1 == val2,
            (Value::Duration(val1), Value::Duration(val2)) => val1 == val2,
            (Value::Glob(val1), Value::Glob(val2)) => val1 == val2,
            (Value::Regex(val1), Value::Regex(val2)) => val1.0 == val2.0,
            (Value::File(val1), Value::String(val2)) | (Value::String(val2), Value::File(val1)) => {
                file_result_compare(&pua_escape::to_path_buf(val2), val1.as_ref())
            }
            (Value::File(val1), Value::File(val2)) => file_result_compare(val1, val2),
            (Value::Empty, Value::Empty) => true,
            // Table's own PartialEq (types and rows match) is independent of its
            // PartialOrd -- deliberately not routed through param_partial_cmp/
            // partial_cmp, which now always returns None for a table (see
            // is_never_orderable) and would otherwise make every table compare as
            // unequal to itself, including to its own clone -- and, worse, a table
            // with any never-orderable *column* (e.g. a `dict`-typed one) would
            // report unequal to an identical copy of itself even before this fix,
            // since a single None cell short-circuits the whole derived Vec/Row
            // comparison to None, regardless of how many other cells matched.
            (Value::Table(val1), Value::Table(val2)) => val1 == val2,
            (Value::Struct(val1), Value::Struct(val2)) => val1 == val2,
            (Value::List(val1), Value::List(val2)) => val1 == val2,
            (Value::Dict(val1), Value::Dict(val2)) => val1 == val2,
            (Value::Bool(val1), Value::Bool(val2)) => val1 == val2,
            (Value::Float(val1), Value::Float(val2)) => val1 == val2,
            (Value::Binary(val1), Value::Binary(val2)) => val1 == val2,
            (Value::Scope(val1), Value::Scope(val2)) => val1.id() == val2.id(),
            (Value::Type(val1), Value::Type(val2)) => val1 == val2,
            _ => false,
        }
    }
}

pub enum Alignment {
    Left,
    Right,
}

impl PartialOrd for Value {
    fn partial_cmp(&self, other: &Value) -> Option<Ordering> {
        self.param_partial_cmp(other, ComparisonMode::Regular)
    }
}

impl Eq for Value {}

impl Value {
    /// Shared by `Help for Value`'s three methods below: dispatches to whichever
    /// inner value actually owns real help text of its own (a `Scope`, `Command`,
    /// `Type` or `Struct`), falling back to this value's own `ValueType`'s help
    /// otherwise -- the three methods previously repeated this exact same 5-arm
    /// dispatch, differing only in which trailing `Help` method each then called.
    fn help_dispatch<T>(&self, f: impl FnOnce(&dyn Help) -> T) -> T {
        match self {
            Value::Scope(s) => f(s),
            Value::Command(s) => f(s.as_ref()),
            Value::Type(s) => f(s.as_ref()),
            Value::Struct(s) => f(s),
            v => f(&v.value_type()),
        }
    }
}

impl Help for Value {
    fn signature(&self) -> String {
        self.help_dispatch(|h| h.signature())
    }

    fn short_help(&self) -> String {
        self.help_dispatch(|h| h.short_help())
    }

    fn long_help(&self) -> Option<String> {
        self.help_dispatch(|h| h.long_help())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn as_type_of_a_type_is_the_same_arc() {
        let t = Arc::new(ValueType::Integer);
        let value = Value::Type(t.clone());
        assert!(Arc::ptr_eq(&value.as_type().unwrap(), &t));
    }

    #[test]
    fn as_type_of_a_class_or_mixin_is_its_shared_pattern() {
        let field = || vec![ColumnType::new("x", ValueType::Integer, "x")];
        let class = Struct::new_class(vec![("len", Value::Integer(1))], field()).unwrap();
        match &*Value::Struct(class.clone()).as_type().unwrap() {
            ValueType::Struct(st) => assert!(Arc::ptr_eq(st, &class.pattern_type())),
            other => panic!("expected a struct type, got {}", other),
        }
        let mixin = Struct::new_mixin(vec![("len", Value::Integer(1))], field(), vec![]).unwrap();
        match &*Value::Struct(mixin.clone()).as_type().unwrap() {
            ValueType::Struct(st) => assert!(Arc::ptr_eq(st, &mixin.pattern_type())),
            other => panic!("expected a struct type, got {}", other),
        }
    }

    #[test]
    fn as_type_rejects_anything_else() {
        let data = Value::Struct(Struct::new(vec![(AnyStr::from("x"), Value::Integer(1))], None));
        assert!(data.as_type().unwrap_err().message().contains("got a data struct"));
        assert!(Value::Integer(1).as_type().unwrap_err().message().contains("got a value of type `integer`"));
        assert!(Value::Empty.as_type().is_err());
    }

    #[test]
    fn empty_partial_cmp_is_consistent_with_eq() {
        assert!(Value::Empty == Value::Empty);
        assert_eq!(Value::Empty.partial_cmp(&Value::Empty), Some(Ordering::Equal));
        // Cross-type: ordered by type name ("empty" < "integer"), not None --
        // see cross_type_values_order_by_type_name below.
        assert_eq!(Value::Empty.partial_cmp(&Value::Integer(1)), Some(Ordering::Less));
    }

    #[test]
    fn cross_type_values_order_by_type_name() {
        // "bool" < "integer" < "string" alphabetically, regardless of content.
        assert_eq!(Value::Bool(true).partial_cmp(&Value::Integer(0)), Some(Ordering::Less));
        assert_eq!(
            Value::Integer(999).partial_cmp(&Value::String("a".into())),
            Some(Ordering::Less)
        );
        assert_eq!(
            Value::String("a".into()).partial_cmp(&Value::Bool(false)),
            Some(Ordering::Greater)
        );
        // Symmetric: swapping the operands flips the ordering.
        assert_eq!(
            Value::Integer(0).partial_cmp(&Value::Bool(true)),
            Some(Ordering::Greater)
        );
    }

    #[test]
    fn integer_and_float_still_compare_numerically_not_by_type_name() {
        // The one deliberate exception to "cross-type orders by name": mixed
        // numeric columns should sort by value, not have every float sort
        // before/after every integer regardless of magnitude.
        assert_eq!(Value::Integer(1).partial_cmp(&Value::Float(2.5)), Some(Ordering::Less));
        assert_eq!(Value::Float(2.5).partial_cmp(&Value::Integer(1)), Some(Ordering::Greater));
        assert_eq!(Value::Integer(5).partial_cmp(&Value::Float(5.0)), Some(Ordering::Equal));
    }

    #[test]
    fn unorderable_types_are_still_none_against_their_own_kind() {
        // Same-type pairs that have no ordering at all stay None -- only
        // cross-type pairs get the type-name fallback.
        assert_eq!(
            Value::Scope(Scope::create_root()).partial_cmp(&Value::Scope(Scope::create_root())),
            None
        );
    }

    #[test]
    fn unorderable_type_stays_unorderable_against_a_different_type_too() {
        // A type with no ordering at all (Scope) must report "not comparable"
        // against *any* other value, not just another Scope -- previously, a
        // cross-type pair involving one of these fell through to the generic
        // "order by type name" fallback meant for genuinely orderable types,
        // silently returning a bogus ordering (e.g. a closure value compared
        // against an integer, like `$x.len > 0` when `.len` was never actually
        // called, used to evaluate instead of erroring). Checked in both
        // directions, since the two sides go through different match arms.
        assert_eq!(Value::Scope(Scope::create_root()).partial_cmp(&Value::Integer(1)), None);
        assert_eq!(Value::Integer(1).partial_cmp(&Value::Scope(Scope::create_root())), None);
    }

    #[test]
    fn every_never_orderable_variant_stays_none_against_every_other_type() {
        use crate::lang::any_sequence::AnySequence;
        use crate::lang::any_str::AnyStr;
        use crate::lang::command::CrushCommand;
        use crate::lang::command::OutputType::Unknown;
        use crate::lang::data::list::List;
        use crate::lang::data::r#struct::Struct;
        use crate::lang::pipe::streams;

        fn noop(_context: crate::lang::state::contexts::CommandContext) -> CrushResult<()> {
            Ok(())
        }

        let (output, input) = streams(Vec::new()).unwrap();
        let (_binary_writer, binary_reader) = crate::lang::data::binary::binary_channel();
        let cmd: Command = <dyn CrushCommand>::command(
            noop,
            true,
            true,
            AnySequence::Borrowed(&[AnyStr::Borrowed("global"), AnyStr::Borrowed("test")]),
            "test",
            "does nothing",
            None::<&str>,
            Unknown,
            AnySequence::Borrowed(&[]),
            None,
            None,
        );

        let never_orderable = vec![
            Value::Command(cmd),
            Value::TableInputStream(std::sync::Arc::new(input)),
            Value::TableOutputStream(std::sync::Arc::new(output)),
            Value::Struct(Struct::new(vec![("a", Value::Integer(1))], None)),
            Value::List(std::sync::Arc::new(List::new(ValueType::Integer, vec![Value::Integer(1)]))),
            Value::Scope(Scope::create_root()),
            Value::BinaryInputStream(binary_reader),
            Value::Dict(std::sync::Arc::new(crate::lang::data::dict::Dict::new(ValueType::Integer, ValueType::Integer).unwrap())),
            Value::Table(std::sync::Arc::new(crate::lang::data::table::Table::from((
                vec![ColumnType::new("a", ValueType::Integer, "")],
                Vec::new(),
            )))),
        ];

        // Every one of these must report "not comparable" (None) against a plain
        // Integer -- in both directions -- and against another never-orderable
        // value of a *different* kind (e.g. Command vs Scope), not just against
        // another value of its own exact kind (already covered above for Scope).
        for value in &never_orderable {
            assert_eq!(
                value.partial_cmp(&Value::Integer(1)),
                None,
                "{} vs integer should not be comparable",
                value.value_type()
            );
            assert_eq!(
                Value::Integer(1).partial_cmp(value),
                None,
                "integer vs {} should not be comparable",
                value.value_type()
            );
        }
        assert_eq!(
            never_orderable[0].partial_cmp(&never_orderable[5]),
            None,
            "two different never-orderable kinds (command vs scope) should not be comparable either"
        );
    }

    #[test]
    fn table_equality_is_independent_of_its_now_removed_ordering() {
        use crate::lang::data::dict::Dict;
        use crate::lang::data::table::{Row, Table};

        // A `dict`-typed column: comparing two equal dict cells via partial_cmp now
        // always returns None (dict is never-orderable), which would otherwise
        // short-circuit a derived Vec/Row-based equality check to "not equal" --
        // even for two rows whose dict cell is the exact same value.
        let columns = vec![ColumnType::new(
            "a",
            ValueType::dict(ValueType::Integer, ValueType::Integer),
            "",
        )];
        let empty_dict = || Value::Dict(Arc::new(Dict::new(ValueType::Integer, ValueType::Integer).unwrap()));
        let rows1 = vec![Row::new(vec![empty_dict()])];
        let rows2 = vec![Row::new(vec![empty_dict()])];
        let t1 = Value::Table(Arc::new(Table::from((columns.clone(), rows1))));
        let t2 = Value::Table(Arc::new(Table::from((columns, rows2))));

        assert!(
            t1 == t2,
            "two tables with an identical dict-typed column should be equal, not just \
             superficially different because dict cells can't be ordered"
        );
        assert_eq!(
            t1.partial_cmp(&t2),
            None,
            "tables have no ordering at all, even two otherwise-identical ones"
        );
    }

    #[test]
    fn value_variants_are_all_accounted_for_in_serialization_crush() {
        // An exhaustive match with no wildcard arm: this function fails to *compile* the
        // moment a new Value variant is added, until a decision is made here about
        // whether/how tests/serialization.crush's `$check` closure needs to cover it
        // too. The match is what matters -- the compiler checks its exhaustiveness
        // regardless of how many variants are actually passed through it at runtime, so
        // this doesn't need real instances of every hard-to-construct type.
        fn assert_accounted_for(v: &Value) {
            match v {
                Value::Empty
                | Value::String(_)
                | Value::Integer(_)
                | Value::Time(_)
                | Value::Duration(_)
                | Value::Glob(_)
                | Value::Regex(_)
                | Value::File(_)
                | Value::Table(_)
                | Value::Struct(_)
                | Value::List(_)
                | Value::Dict(_)
                | Value::Bool(_)
                | Value::Float(_)
                | Value::Binary(_)
                | Value::Type(_) => {
                    // Round-tripped and checked with == in tests/serialization.crush.
                }
                Value::Command(_) | Value::Scope(_) => {
                    // Also round-tripped in tests/serialization.crush, but checked by
                    // behavior (calling the restored closure; typeof on the restored
                    // scope) rather than == -- see the comment there for why.
                }
                Value::TableInputStream(_)
                | Value::TableOutputStream(_)
                | Value::BinaryInputStream(_) => {
                    // Deliberately not serializable at all: materialize() converts a
                    // TableInputStream/BinaryInputStream to Table/Binary before
                    // Serializable<Value>::serialize ever sees them, and a
                    // TableOutputStream can't be materialized in the first place --
                    // value_serializer.rs's own serialize() errors on all three
                    // explicitly rather than attempting it.
                }
            }
        }
        assert_accounted_for(&Value::Empty);
    }

    #[test]
    fn value_type_variants_are_all_accounted_for_in_serialization_crush() {
        // Same idea as value_variants_are_all_accounted_for_in_serialization_crush
        // above, but for ValueType itself -- Value::Type(_) being round-tripped there
        // only exercises ValueType::String (via the plain $string type value); the
        // variants that actually carry subtypes (List, Dict, Table*, OneOf) have their
        // own recursive serialization logic in value_type_serializer.rs that a single
        // simple-type round trip never touches. This match fails to *compile* the
        // moment a new ValueType variant is added, until tests/serialization.crush's
        // $check_type closure is updated to cover it too.
        fn assert_accounted_for(t: &ValueType) {
            match t {
                ValueType::String
                | ValueType::Integer
                | ValueType::Time
                | ValueType::Duration
                | ValueType::Glob
                | ValueType::Regex
                | ValueType::Command
                | ValueType::File
                | ValueType::Struct(_)
                | ValueType::Scope
                | ValueType::Bool
                | ValueType::Float
                | ValueType::Empty
                | ValueType::Any
                | ValueType::BinaryInputStream
                | ValueType::Binary
                | ValueType::Type => {
                    // A "simple" type with no subtypes of its own -- $string alone
                    // already exercises this whole family of match arms in
                    // value_type_serializer.rs, so tests/serialization.crush's
                    // existing single simple-type check covers it.
                }
                ValueType::TableInputStream(_)
                | ValueType::TableOutputStream(_)
                | ValueType::Table(_)
                | ValueType::List(_)
                | ValueType::Dict(_)
                | ValueType::OneOf(_) => {
                    // Carries a subtype (or a whole column schema), exercising
                    // value_type_serializer.rs's recursive cases -- round-tripped and
                    // checked with == in tests/serialization.crush's $check_type calls.
                }
            }
        }
        assert_accounted_for(&ValueType::Empty);
    }

    #[test]
    fn text_casts() {
        assert_eq!(
            crate::value_literal!("112432").convert(ValueType::Integer).is_err(),
            false
        );
        assert_eq!(crate::value_literal!("1d").convert(ValueType::Integer).is_err(), true);
        assert_eq!(crate::value_literal!("1d").convert(ValueType::Glob).is_err(), false);
        assert_eq!(crate::value_literal!("1d").convert(ValueType::File).is_err(), false);
        assert_eq!(crate::value_literal!("1d").convert(ValueType::Time).is_err(), true);
    }

    #[test]
    fn test_duration_format() {
        assert_eq!(duration_format(&Duration::microseconds(0)), "0".to_string());
        assert_eq!(
            duration_format(&Duration::microseconds(1)),
            "0.000001".to_string()
        );
        assert_eq!(
            duration_format(&Duration::microseconds(100)),
            "0.0001".to_string()
        );
        assert_eq!(
            duration_format(&Duration::milliseconds(1)),
            "0.001".to_string()
        );
        assert_eq!(
            duration_format(&Duration::milliseconds(1000)),
            "1".to_string()
        );
        assert_eq!(
            duration_format(&Duration::milliseconds(1000 * 61)),
            "1:01".to_string()
        );
        assert_eq!(
            duration_format(&Duration::milliseconds(1000 * 3601)),
            "1:00:01".to_string()
        );
        assert_eq!(
            duration_format(&Duration::milliseconds(1000 * (3600 * 24 * 3 + 1))),
            "3d0:00:01".to_string()
        );
        assert_eq!(
            duration_format(&Duration::milliseconds(1000 * (3600 * 24 * 365 * 10 + 1))),
            "10y0d0:00:01".to_string()
        );
        assert_eq!(
            duration_format(&Duration::milliseconds(
                1000 * (3600 * 24 * 365 * 10 + 1) + 1
            )),
            "10y0d0:00:01".to_string()
        );
    }
}

/// Calls `row` with each row `stream` sends, until it ends. `while let Ok(r) =
/// stream.recv()` would silently treat *any* Err -- including a real, late-discovered
/// error a producer job only reports once the stream is actually drained this far (see
/// TableInputStream::recv's own doc comment) -- as if it were just clean end-of-stream,
/// discarding it. `is_disconnected()` is what tells the two apart: recv() only reports a
/// genuine disconnection that way, never a real command error it recovered instead of
/// that generic disconnection.
fn read_rows<E: From<CrushError>>(
    stream: &TableInputStream,
    mut row: impl FnMut(crate::lang::data::table::Row) -> Result<(), E>,
) -> Result<(), E> {
    loop {
        match stream.recv() {
            Ok(r) => row(r)?,
            Err(e) if e.is_disconnected() => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
}

/// Everything `stream` sends, as a binary.
fn read_binary(mut stream: BinaryInputStream) -> CrushResult<Value> {
    let mut vec = Vec::new();
    std::io::copy(stream.as_mut(), &mut vec).map_err(CrushError::from)?;
    Ok(Value::from(vec))
}
