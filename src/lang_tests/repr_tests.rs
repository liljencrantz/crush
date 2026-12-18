//! `Repr`'s contract, checked end to end: every value `repr` gives text for pastes back
//! through the real parser and evaluator, with every real builtin declared (`$integer`,
//! `$glob.new`, `list`, ...), as an equal value; every other value is an error.
use crate::lang::ast::lexer::LanguageMode;
use crate::lang::data::list::List;
use crate::lang::data::r#struct::Struct;
use crate::lang::pipe::black_hole;
use crate::lang::state::global_state::{GlobalState, RunMode};
use crate::lang::state::handles::JobType;
use crate::lang::state::scope::{Scope, ScopeType};
use crate::lang::value::{Value, ValueType};
use crate::util::glob::Glob;
use crate::util::repr::Repr;
use chrono::Duration;
use regex::Regex;
use std::path::Path;
use std::sync::Arc;

fn root_with_real_builtins() -> (Scope, GlobalState) {
    let root = Scope::create_root();
    let (printer, _handle) = crate::lang::printer::noop();
    let global_state = GlobalState::new(printer, RunMode::NonInteractive, root.clone()).unwrap();
    crate::builtins::declare(&root, &global_state).unwrap();
    (root, global_state)
}

/// Evaluates `code` as the value of a fresh variable, and returns that value.
fn paste(code: &str, root: &Scope, state: &GlobalState) -> Value {
    let scope = root.create_child(root, ScopeType::Block);
    crate::execute::string(
        &scope,
        &format!("$pasted := {}", code),
        LanguageMode::Command,
        &black_hole(),
        state,
        JobType::Background,
        false,
    )
    .unwrap_or_else(|e| panic!("`{}` didn't evaluate: {}", code, e.message()));
    scope.get("pasted").unwrap().expect("no value")
}

fn regex(pattern: &str) -> Value {
    Value::Regex(Arc::new((pattern.to_string(), Regex::new(pattern).unwrap())))
}

fn ty(t: ValueType) -> Value {
    Value::Type(Arc::new(t))
}

/// Equal, and of the same type (an integer equals the float with its value). Files
/// compare by path: `Value`'s own equality compares where they lead, which a file that
/// doesn't exist doesn't.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::File(a), Value::File(b)) => a == b,
        // NaN is never equal to itself.
        (Value::Float(a), Value::Float(b)) if a.is_nan() => b.is_nan(),
        _ => a == b && a.value_type() == b.value_type(),
    }
}

#[test]
fn every_representable_value_pastes_back_as_itself() {
    let (root, state) = root_with_real_builtins();
    let values = vec![
        Value::from("plain"),
        Value::from("snake_case_2"),
        Value::from("true"),
        Value::from(""),
        Value::from("a b"),
        Value::from("for"),
        Value::from("if"),
        Value::from("5"),
        Value::from("1.5"),
        Value::from("5s"),
        Value::from("-x"),
        Value::from("--flag"),
        Value::from("a.txt"),
        Value::from(".hidden"),
        Value::from("~"),
        Value::from("/tmp"),
        Value::from("a*"),
        Value::from("a?"),
        Value::from("$x"),
        Value::from("a=b"),
        Value::from("a:b"),
        Value::from("(x)"),
        Value::from("[x]"),
        Value::from("{x}"),
        Value::from("a|b"),
        Value::from("a;b"),
        Value::from("a&"),
        Value::from("a#b"),
        Value::from("@x"),
        Value::from("a\\b"),
        Value::from("'q'"),
        Value::from("ünïcode"),
        Value::from("with \"quotes\", a \\ backslash,\na newline, a tab\t and ünïcode"),
        Value::Integer(0),
        Value::Integer(42),
        Value::Integer(-5),
        Value::Integer(170141183460469231731687303715884105727),
        Value::Integer(i128::MIN),
        Value::Float(1.0),
        Value::Float(-1.5),
        Value::Float(0.1),
        Value::Float(2.5e-7),
        Value::Float(1e300),
        Value::Float(-0.0),
        Value::Float(f64::NAN),
        Value::Float(f64::INFINITY),
        Value::Float(f64::NEG_INFINITY),
        Value::Duration(Duration::seconds(1)),
        Value::Duration(Duration::milliseconds(5000)),
        Value::Duration(Duration::milliseconds(1500)),
        Value::Duration(Duration::minutes(90)),
        Value::Duration(Duration::hours(3)),
        Value::Duration(Duration::nanoseconds(7)),
        Value::Duration(Duration::seconds(-5)),
        Value::Duration(Duration::nanoseconds(i64::MIN)),
        Value::Float(f64::MIN),
        Value::Bool(true),
        Value::Bool(false),
        ty(ValueType::Empty),
        Value::Glob(Arc::new(Glob::new("*.txt"))),
        Value::Glob(Arc::new(Glob::new("dir/?a*"))),
        Value::Glob(Arc::new(Glob::new("with space*"))),
        Value::Glob(Arc::new(Glob::new("1*"))),
        Value::Glob(Arc::new(Glob::new("plain"))),
        Value::Glob(Arc::new(Glob::new("-*"))),
        Value::Glob(Arc::new(Glob::new("--x*"))),
        regex("a(b)c"),
        regex("\\d+\\s*$"),
        regex("a/b"),
        regex("a/"),
        regex("\\("),
        regex("a\\)b"),
        regex("\\\\"),
        Value::File(Arc::from(Path::new("plain.txt"))),
        Value::File(Arc::from(Path::new("/tmp/a b/it's \"here\""))),
        ty(ValueType::Integer),
        ty(ValueType::String),
        ty(ValueType::Float),
        ty(ValueType::Bool),
        ty(ValueType::Duration),
        ty(ValueType::Time),
        ty(ValueType::Glob),
        ty(ValueType::Regex),
        ty(ValueType::File),
        ty(ValueType::Command),
        ty(ValueType::Scope),
        ty(ValueType::Any),
        ty(ValueType::Type),
        ty(ValueType::Binary),
        ty(ValueType::BinaryInputStream),
        ty(ValueType::List(Box::new(ValueType::Integer))),
        ty(ValueType::Dict(
            Box::new(ValueType::String),
            Box::new(ValueType::List(Box::new(ValueType::Integer))),
        )),
        ty(ValueType::OneOf(vec![ValueType::Integer, ValueType::String].into())),
    ];
    for value in values {
        let code = value
            .repr()
            .unwrap_or_else(|e| panic!("`{}` has no repr: {}", value, e.message()));
        let back = paste(&code, &root, &state);
        assert!(
            same(&back, &value),
            "`{}` pasted back as `{}`, not `{}`",
            code,
            back,
            value
        );
    }
}

/// A string that is a plain word is written bare; anything else the lexer would read as
/// something other than that one word is quoted.
#[test]
fn only_a_plain_word_string_is_bare() {
    for bare in ["plain", "snake_case_2", "true", "false", "A1", "_x"] {
        assert_eq!(Value::from(bare).repr().unwrap(), bare);
    }
    for quoted in [
        "", "a b", "for", "if", "and", "mod", "5", "1.5", "5s", "-x", "a.txt", ".hidden", "~", "/tmp", "a*",
        "a?", "$x", "a=b", "(x)", "[x]", "a|b", "a;b", "a#b", "a\\b", "'q'", "\"q\"", "ünïcode",
    ] {
        assert_eq!(Value::from(quoted).repr().unwrap(), crate::util::escape::escape(quoted));
    }
}

#[test]
fn a_float_never_pastes_back_as_an_integer() {
    assert_eq!(Value::Float(1.0).repr().unwrap(), "1.0");
    assert_eq!(Value::Float(-2.0).repr().unwrap(), "(-2.0)");
}

#[test]
fn nan_and_the_infinities_are_the_float_constants() {
    assert_eq!(Value::Float(f64::NAN).repr().unwrap(), "$($float.nan)");
    assert_eq!(Value::Float(f64::INFINITY).repr().unwrap(), "$($float.infinity)");
    assert_eq!(Value::Float(f64::NEG_INFINITY).repr().unwrap(), "(-$float.infinity)");
}

#[test]
fn values_without_a_literal_are_errors() {
    let (root, _state) = root_with_real_builtins();
    let closure = root.get("echo").unwrap().expect("echo");
    let values = vec![
        Value::Time(chrono::Local::now()),
        List::new(ValueType::Integer, vec![Value::Integer(1)]).into(),
        Value::Struct(Struct::new(vec![("a", Value::Integer(1))], None)),
        Value::Binary(Arc::from(vec![1u8, 2, 3])),
        Value::Scope(root.clone()),
        closure,
        regex("[(]"),
        Value::Empty,
        ty(ValueType::empty_struct()),
        ty(ValueType::List(Box::new(ValueType::empty_struct()))),
    ];
    for value in values {
        assert!(value.repr().is_err(), "`{}` has a repr", value);
    }
}
