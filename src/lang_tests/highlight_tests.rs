//! Relocated from `crush-lang/src/util/highlight.rs`'s own `#[cfg(test)] mod
//! tests` -- see `validate_tests.rs`'s own module doc comment for why: these
//! tests need a real builtin's own `dynamic_output` (`string.format`'s, in
//! particular) exercised through the highlighter exactly as a real session would
//! see it, which means `crate::builtins::declare` -- `crush`'s own builtins, not
//! `crush-lang`'s. Pure relocation: every test below, and the one private helper
//! only they used, are unchanged from their original source (`classify_tokens`
//! itself stayed `pub(crate)` inside `crush-lang` for everything else that uses
//! it -- it was widened to plain `pub` only so these relocated tests can still
//! call it directly from here).
use crate::lang::ast::lexer::LanguageMode;
use crate::lang::state::global_state::{GlobalState, RunMode};
use crate::lang::state::scope::Scope;
use crate::util::highlight::classify_tokens;

/// A real root scope with every real builtin declared -- unlike
/// `scope_with_dynamic_output_commands`'s fake, minimal test fixtures (still in
/// `crush-lang` itself), this is for exercising a real builtin's own
/// `dynamic_output` (e.g. `string.format`) through the highlighter exactly as a
/// real session would see it.
fn root_with_real_builtins() -> Scope {
    let root = Scope::create_root();
    let (printer, _handle) = crate::lang::printer::noop();
    let global_state = GlobalState::new(printer, RunMode::NonInteractive, root.clone()).unwrap();
    crate::builtins::declare(&root, &global_state).unwrap();
    root
}

/// The bug this whole fix is for: a method call directly on a literal (`"{".
/// format`) used to never even recognize `format` as a command at all --
/// `command_context` was only ever seeded from `Value::Scope`, so `.format`'s
/// own name fell through to being colored as a plain string, and
/// `string.format`'s own `dynamic_output` (which rejects `"{"` as an invalid
/// format string -- unbalanced `{`) never even ran. `string.format` is a real
/// builtin with a real `dynamic_output`, not a test fixture, so this exercises
/// the fix end to end exactly the way `"{".format 1` typed at a real prompt
/// would be colored.
#[test]
fn method_call_on_a_quoted_string_literal_is_recognized_as_a_command() {
    let scope = Some(root_with_real_builtins());
    // A *valid* format string here -- `"{".format` is also a command, but its own
    // dynamic_output rejects it as an invalid format string (see
    // `an_invalid_format_string_literal_is_flagged_as_an_error` below), which would
    // make this assertion and that one contradict each other on the same input.
    let classified = classify_tokens("\"{0}\".format 1", &scope, LanguageMode::Command).0;
    // tokens: QuotedString("{0}") . format 1
    assert_eq!(classified[2].1, Some("command"));
}

/// `string.format`'s own `dynamic_output` rejects an unbalanced `{` as an
/// invalid format string -- the validator already catches this (see
/// `tests/validate_format_string_checked.crush`); the highlighter now does too.
/// The error lands on `format` itself (the resolved command token), same place
/// `literal_argument_rejected_by_dynamic_output_is_an_error` checks it for a
/// top-level command.
#[test]
fn an_invalid_format_string_literal_is_flagged_as_an_error() {
    let scope = Some(root_with_real_builtins());
    let classified = classify_tokens("\"{\".format 1", &scope, LanguageMode::Command).0;
    assert_eq!(classified[2].1, Some("error"));
}

/// A well-formed format string must not be flagged -- the counterpart to the
/// rejection case above.
#[test]
fn a_valid_format_string_literal_is_not_flagged() {
    let scope = Some(root_with_real_builtins());
    let classified = classify_tokens("\"{0}\".format 1", &scope, LanguageMode::Command).0;
    for (tok, category) in &classified {
        assert_ne!(*category, Some("error"), "{:?}", tok);
    }
}

/// The same fix must work for a method call on a parenthesized integer literal
/// too, not just strings. (A bare `5.__add__` is a lexer error -- see the test
/// below.)
#[test]
fn method_call_on_an_integer_literal_is_recognized_as_a_command() {
    let scope = Some(root_with_real_builtins());
    let classified = classify_tokens("(5).__add__ 1", &scope, LanguageMode::Command).0;
    // tokens: ExprModeStart Integer("5") SubEnd MemberOperator String("__add__") Integer("1")
    assert_eq!(classified[4].1, Some("command"), "{:?}", classified);
}

/// A member accessed directly on a number literal is a lexer error in either mode:
/// the highlighter stops there, without panicking, and reports the error so the
/// rest of the line is colored as one.
#[test]
fn member_access_on_a_bare_number_literal_is_a_lexer_error() {
    let scope = Some(root_with_real_builtins());
    for (code, mode) in [
        ("5.__add__ 1", LanguageMode::Command),
        ("echo (-5.abs())", LanguageMode::Command),
        ("1.5.is_nan()", LanguageMode::Expression),
        ("3s.nanos", LanguageMode::Expression),
    ] {
        let (_, had_lexer_error) = classify_tokens(code, &scope, mode);
        assert!(had_lexer_error, "{}", code);
    }
}

/// A parenthesized duration literal (`(1h).seconds`, the only way to write one as a
/// method-call receiver -- a bare `1h.seconds` is a lexer error) resolves through `SubEnd`'s own `pending_sub_result_value`
/// hand-off, not through `literal_token_value` directly on the token right before
/// the `.` (that's the closing `)`, not a literal at all) -- see the `SubEnd` arm
/// and its sibling `MemberOperator` arm right below it in `classify_tokens`.
#[test]
fn method_call_on_a_parenthesized_duration_literal_is_recognized_as_a_command() {
    let scope = Some(root_with_real_builtins());
    let classified = classify_tokens("(1h).seconds", &scope, LanguageMode::Command).0;
    // tokens: ExprModeStart Duration("1h") SubEnd MemberOperator String("seconds")
    assert_eq!(classified[4].1, Some("command"), "{:?}", classified);
}

/// A parenthesized expression with more than just one bare literal inside
/// (`1h + 2`, not just `1h`) must not resolve `.seconds` against the literal
/// alone -- the real value of `1h + 2` is different (and may not even be a
/// `Duration` at all), so treating it as if it were just `1h` risks a false
/// positive the other way: a method that doesn't exist on `Duration` but does
/// on whatever `1h + 2` really evaluates to would wrongly flag as an error.
#[test]
fn method_call_on_a_parenthesized_arithmetic_expression_is_unaffected() {
    let scope = Some(root_with_real_builtins());
    let classified = classify_tokens("(1h + 2).seconds", &scope, LanguageMode::Command).0;
    assert_eq!(classified.last().unwrap().1, Some("string_literal"));
}

/// A parenthesized literal whose bracket held something other than a bare
/// literal (a variable reference here) must not spuriously pick up a stale
/// `pending_sub_result_value` from nowhere -- there's no fix for this broader
/// case (the real value isn't known statically), so this must keep behaving
/// exactly as it did before the `(1h).seconds` fix: `upper` colored as a plain
/// string, not promoted to "command" or flagged as an "error" either way.
#[test]
fn method_call_on_a_parenthesized_non_literal_is_unaffected() {
    let scope = Some(root_with_real_builtins());
    let classified = classify_tokens("($a).upper", &scope, LanguageMode::Command).0;
    assert_eq!(classified.last().unwrap().1, Some("string_literal"));
}

/// A method call directly on a quoted file literal (`'./build.rs'.exists`) is the
/// same gap as the other literal kinds, just for `File`/`QuotedFile` -- `file`
/// has real methods (`exists`, `chmod`, `read`, ...), so this is reachable in
/// practice, unlike some of the more exotic literal kinds.
#[test]
fn method_call_on_a_quoted_file_literal_is_recognized_as_a_command() {
    let scope = Some(root_with_real_builtins());
    let classified =
        classify_tokens("'./build.rs'.exists", &scope, LanguageMode::Command).0;
    assert_eq!(classified[2].1, Some("command"), "{:?}", classified);
}

/// An unresolved method name on a literal still correctly flags as an error --
/// this fix must not suppress real errors, only add coverage for real ones.
#[test]
fn an_unknown_method_on_a_literal_is_still_an_error() {
    let scope = Some(root_with_real_builtins());
    let classified = classify_tokens("\"hello\".bogus_method_xyz", &scope, LanguageMode::Command).0;
    assert_eq!(classified[2].1, Some("error"));
}
