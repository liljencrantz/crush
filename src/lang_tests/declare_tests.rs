//! Relocated from `crush-lang/src/validate/declare.rs`'s own `#[cfg(test)] mod
//! tests` -- see `validate_tests.rs`'s own module doc comment for why: these tests
//! need the real `var.let`/`var.set`/etc. command `Arc`s (`as_declaration` has to
//! recognize them specifically, by `Arc::ptr_eq`, not a stand-in), which only exist
//! once `crate::builtins::declare` runs, and that's `crush`'s own builtins. Pure
//! relocation: every test below is unchanged from its original source.
use crate::lang::any_str::AnyStr;
use crate::lang::ast::lexer::LanguageMode;
use crate::lang::ast::source::{Source, SourceType};
use crate::lang::job::Job;
use crate::lang::parser::Parser;
use crate::lang::state::global_state::{GlobalState, RunMode};
use crate::lang::state::scope::Scope;
use crate::lang::validate::declare::{DeclarationKind, as_declaration};
use crate::lang::value::{Value, ValueDefinition};

/// A minimal `GlobalState` for tests that need to `declare` the real builtins
/// tree -- `builtins::declare` needs one to warn through on a name collision
/// while discovering importable modules.
fn test_global_state() -> GlobalState {
    let (printer, _handle) = crate::lang::printer::noop();
    GlobalState::new(printer, RunMode::NonInteractive, Scope::create_root()).unwrap()
}

/// A real root scope with every real builtin declared, including `var` --
/// `as_declaration` has to identify the *real* `var.let`/etc. command `Arc`s, so a
/// stand-in scope wouldn't exercise anything.
fn root_with_builtins() -> Scope {
    let root = Scope::create_root();
    crate::builtins::declare(&root, &test_global_state()).unwrap();
    root
}

/// Parses `source` against `env` and returns the resulting jobs.
fn jobs(source: &str, env: &Scope) -> Vec<Job> {
    let src = Source::new(SourceType::Input, source);
    Parser::new()
        .parse(&src, env, LanguageMode::Command)
        .unwrap()
}

#[test]
fn sugar_declare_is_recognized() {
    let env = root_with_builtins();
    let job_list = jobs("$x := 5", &env);
    assert_eq!(job_list.len(), 1);
    let invocation = &job_list[0].commands()[0];

    match as_declaration(invocation, &env) {
        Some(DeclarationKind::Let(pairs)) => {
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[0].0, "x");
            match &pairs[0].1 {
                ValueDefinition::Value(Value::Integer(5), _) => {}
                other => panic!("expected literal 5, got {:?}", other.to_string()),
            }
        }
        _ => panic!("expected Some(Let(_))"),
    }
}

#[test]
fn sugar_reassign_is_recognized() {
    let env = root_with_builtins();
    let job_list = jobs("$x := 5\n$x = 6\n", &env);
    assert_eq!(job_list.len(), 2);
    let invocation = &job_list[1].commands()[0];

    match as_declaration(invocation, &env) {
        Some(DeclarationKind::Set(pairs)) => {
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[0].0, "x");
            match &pairs[0].1 {
                ValueDefinition::Value(Value::Integer(6), _) => {}
                other => panic!("expected literal 6, got {:?}", other.to_string()),
            }
        }
        _ => panic!("expected Some(Set(_))"),
    }
}

#[test]
fn sugar_destructure_declare_is_recognized() {
    let env = root_with_builtins();
    let job_list = jobs("[$a $b] := $($list.of 1 2)", &env);
    assert_eq!(job_list.len(), 1);
    let invocation = &job_list[0].commands()[0];

    match as_declaration(invocation, &env) {
        Some(DeclarationKind::LetDestructure(names, _value)) => {
            assert_eq!(names, vec![AnyStr::from("a"), AnyStr::from("b")]);
        }
        _ => panic!("expected Some(LetDestructure(_, _))"),
    }
}

#[test]
fn directly_written_let_with_multiple_names_is_recognized() {
    let env = root_with_builtins();
    let job_list = jobs("$var.let x=1 y=2", &env);
    assert_eq!(job_list.len(), 1);
    let invocation = &job_list[0].commands()[0];

    match as_declaration(invocation, &env) {
        Some(DeclarationKind::Let(pairs)) => {
            assert_eq!(pairs.len(), 2);
            let names: Vec<&AnyStr> = pairs.iter().map(|(n, _)| n).collect();
            assert!(names.contains(&&AnyStr::from("x")));
            assert!(names.contains(&&AnyStr::from("y")));
        }
        _ => panic!("expected Some(Let(_)) with two pairs"),
    }
}

#[test]
fn directly_written_use_is_recognized() {
    let env = root_with_builtins();
    let job_list = jobs("$var.use $fs", &env);
    assert_eq!(job_list.len(), 1);
    let invocation = &job_list[0].commands()[0];

    match as_declaration(invocation, &env) {
        Some(DeclarationKind::Use) => {}
        _ => panic!("expected Some(Use)"),
    }
}

#[test]
fn directly_written_unset_is_recognized() {
    let env = root_with_builtins();
    let job_list = jobs("$var.unset x y", &env);
    assert_eq!(job_list.len(), 1);
    let invocation = &job_list[0].commands()[0];

    match as_declaration(invocation, &env) {
        Some(DeclarationKind::Unset(names)) => {
            assert_eq!(names, vec![AnyStr::from("x"), AnyStr::from("y")]);
        }
        _ => panic!("expected Some(Unset(_)) with two names"),
    }
}

#[test]
fn an_ordinary_command_call_is_not_a_declaration() {
    let env = root_with_builtins();
    let job_list = jobs("echo \"hi\"", &env);
    assert_eq!(job_list.len(), 1);
    let invocation = &job_list[0].commands()[0];

    assert!(as_declaration(invocation, &env).is_none());
}
