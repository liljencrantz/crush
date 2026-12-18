//! `Repr`'s contract, checked end to end: every value `repr` gives text for pastes back
//! through the real parser and evaluator, with every real builtin declared (`$integer`,
//! `$glob.new`, `list`, ...), as an equal value; every other value is an error.
use crate::lang::ast::lexer::LanguageMode;
use crate::lang::data::dict::Dict;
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
use ordered_map::OrderedMap;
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

fn lv(l: List) -> Value {
    l.into()
}

fn dv(d: Dict) -> Value {
    d.into()
}

fn ty(t: ValueType) -> Value {
    Value::Type(Arc::new(t))
}

/// Equal, and of the same type (an integer equals the float with its value). Files
/// compare by path: `Value`'s own equality compares where an existing file leads, so it
/// would accept another path to the same file.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::File(a), Value::File(b)) => a == b,
        // NaN is never equal to itself.
        (Value::Float(a), Value::Float(b)) if a.is_nan() => b.is_nan(),
        _ => a == b && a.value_type() == b.value_type(),
    }
}

/// `same`, and for a list or dict, of the same type with `same` elements.
fn same_deep(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::List(a), Value::List(b)) => {
            a.element_type() == b.element_type()
                && a.len() == b.len()
                && a.iter().zip(b.iter()).all(|(a, b)| same_deep(&a, &b))
        }
        (Value::Dict(a), Value::Dict(b)) => {
            a.key_type() == b.key_type()
                && a.value_type() == b.value_type()
                && a.len() == b.len()
                && a.elements()
                    .iter()
                    .zip(b.elements().iter())
                    .all(|((ak, av), (bk, bv))| same_deep(ak, bk) && same_deep(av, bv))
        }
        _ => same(a, b),
    }
}

fn check_pastes_back(value: &Value, root: &Scope, state: &GlobalState) {
    let code = value
        .repr()
        .unwrap_or_else(|e| panic!("`{}` has no repr: {}", value, e.message()));
    let back = paste(&code, root, state);
    assert!(
        same_deep(&back, value),
        "`{}` pasted back as `{}` of type `{}`, not `{}` of type `{}`",
        code,
        back,
        back.value_type(),
        value,
        value.value_type()
    );
}

#[test]
fn every_representable_value_pastes_back_as_itself() {
    let (root, state) = root_with_real_builtins();
    for value in representable_values() {
        check_pastes_back(&value, &root, &state);
    }
}

/// Each representable value pastes back as itself as a list's element, in each of a
/// list's forms, and as a dict's value and (if it can be one) key.
#[test]
fn every_representable_value_pastes_back_inside_a_list_or_dict() {
    let (root, state) = root_with_real_builtins();
    for value in representable_values() {
        let t = value.value_type();
        // The literal form, and the `.of` form (of `any`, so not what a literal infers).
        check_pastes_back(&List::new(t.clone(), vec![value.clone()]).into(), &root, &state);
        check_pastes_back(
            &List::new(ValueType::Any, vec![value.clone(), value.clone()]).into(),
            &root,
            &state,
        );
        let mut entries = OrderedMap::new();
        entries.insert(Value::from("k"), value.clone());
        check_pastes_back(
            &Dict::new_with_data(ValueType::String, t.clone(), entries.clone()).unwrap().into(),
            &root,
            &state,
        );
        check_pastes_back(
            &Dict::new_with_data(ValueType::String, ValueType::Any, entries).unwrap().into(),
            &root,
            &state,
        );
        if t.is_hashable() && !matches!(value, Value::Float(f) if f.is_nan()) {
            let mut entries = OrderedMap::new();
            entries.insert(value.clone(), Value::Integer(1));
            check_pastes_back(
                &Dict::new_with_data(t.clone(), ValueType::Integer, entries).unwrap().into(),
                &root,
                &state,
            );
        }
    }
}

#[test]
fn lists_and_dicts_paste_back_as_themselves() {
    let (root, state) = root_with_real_builtins();
    let integers = || List::new(ValueType::Integer, vec![Value::Integer(1), Value::Integer(-2)]);
    let mut entries = OrderedMap::new();
    entries.insert(Value::from("a b"), lv(integers()));
    let values: Vec<Value> = vec![
        integers().into(),
        List::new(ValueType::Integer, vec![]).into(),
        List::new(ValueType::Any, vec![]).into(),
        List::new(ValueType::Any, vec![Value::Integer(1), Value::Float(2.0)]).into(),
        List::new(ValueType::Any, vec![Value::Integer(1)]).into(),
        List::new(
            ValueType::one_of(vec![ValueType::Integer, ValueType::Float]),
            vec![Value::Integer(1)],
        )
        .into(),
        List::new(
            ValueType::list(ValueType::Integer),
            vec![integers().into(), List::new(ValueType::Integer, vec![]).into()],
        )
        .into(),
        List::new(ValueType::list(ValueType::Any), vec![integers().into()]).into(),
        Dict::new(ValueType::String, ValueType::Integer).unwrap().into(),
        Dict::new_with_data(ValueType::String, ValueType::list(ValueType::Integer), entries.clone())
            .unwrap()
            .into(),
        Dict::new_with_data(ValueType::Any, ValueType::Any, entries).unwrap().into(),
        ty(ValueType::List(None)),
        ty(ValueType::Dict(None)),
        ty(ValueType::list(ValueType::List(None))),
        ty(ValueType::OneOf(vec![].into())),
        List::new(ValueType::OneOf(vec![].into()), vec![]).into(),
    ];
    for value in values {
        check_pastes_back(&value, &root, &state);
    }
}

fn representable_values() -> Vec<Value> {
    vec![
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
        ty(ValueType::list(ValueType::Integer)),
        ty(ValueType::dict(ValueType::String, ValueType::list(ValueType::Integer))),
        ty(ValueType::OneOf(vec![ValueType::Integer, ValueType::String].into())),
    ]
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
        List::new(
            ValueType::Any,
            vec![Value::Integer(1), Value::Struct(Struct::new(vec![("a", Value::Integer(1))], None))],
        )
        .into(),
        Value::Struct(Struct::new(vec![("a", Value::Integer(1))], None)),
        Value::Binary(Arc::from(vec![1u8, 2, 3])),
        Value::Scope(root.clone()),
        closure,
        regex("[(]"),
        Value::Empty,
        ty(ValueType::empty_struct()),
        ty(ValueType::list(ValueType::empty_struct())),
    ];
    for value in values {
        assert!(value.repr().is_err(), "`{}` has a repr", value);
    }
}

/// A list or dict that contains itself has no repr, rather than one that never ends.
#[test]
fn a_list_or_dict_containing_itself_is_an_error() {
    let list = Arc::new(List::new(ValueType::Any, vec![Value::Integer(1)]));
    list.append(&mut vec![Value::List(list.clone())]).unwrap();
    assert!(Value::List(list.clone()).repr().is_err());
    let dict = Arc::new(Dict::new(ValueType::String, ValueType::Any).unwrap());
    dict.insert(Value::from("l"), Value::List(list.clone())).unwrap();
    assert!(Value::Dict(dict.clone()).repr().is_err());
    // Shared, but not containing itself: fine.
    let shared = lv(List::new(ValueType::Integer, vec![Value::Integer(1)]));
    let outer = lv(List::new(ValueType::list(ValueType::Integer), vec![shared.clone(), shared]));
    assert_eq!(outer.repr().unwrap(), "([[1], [1]])");
    // Break the cycle so the list is freed.
    list.clear();
}

#[test]
fn list_and_dict_repr_forms() {
    let integers = lv(List::new(ValueType::Integer, vec![Value::Integer(1), Value::Integer(-2)]));
    assert_eq!(integers.repr().unwrap(), "([1, -2])");
    assert_eq!(lv(List::new(ValueType::Integer, vec![])).repr().unwrap(), "($list($integer).new())");
    assert_eq!(
        lv(List::new(
            ValueType::one_of(vec![ValueType::Integer, ValueType::Float]),
            vec![Value::Integer(2), Value::Integer(3)]
        ))
        .repr()
        .unwrap(),
        "($list($one_of($integer, $float)).of(2, 3))"
    );
    let mut entries = OrderedMap::new();
    entries.insert(Value::from("a"), Value::Integer(1));
    entries.insert(Value::from("b"), Value::Integer(2));
    assert_eq!(
        dv(Dict::new_with_data(ValueType::String, ValueType::Integer, entries.clone()).unwrap())
            .repr()
            .unwrap(),
        "({a: 1, b: 2})"
    );
    assert_eq!(
        dv(Dict::new_with_data(ValueType::String, ValueType::Any, entries).unwrap())
            .repr()
            .unwrap(),
        "($dict($string, $any).of(a, 1, b, 2))"
    );
    assert_eq!(
        dv(Dict::new(ValueType::String, ValueType::Integer).unwrap()).repr().unwrap(),
        "($dict($string, $integer).new())"
    );
    // An empty `one_of` has no stray space.
    let empty_one_of = ValueType::OneOf(vec![].into());
    assert_eq!(ty(empty_one_of.clone()).repr().unwrap(), "$(one_of)");
    assert_eq!(
        lv(List::new(empty_one_of, vec![])).repr().unwrap(),
        "($list($(one_of)).new())"
    );
    assert_eq!(ty(ValueType::List(None)).repr().unwrap(), "$list");
    assert_eq!(ty(ValueType::Dict(None)).repr().unwrap(), "$dict");
}
