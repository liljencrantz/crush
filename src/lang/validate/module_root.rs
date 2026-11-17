/*!
Module root-level restriction (Task 8): a module's own top level -- the job list a
`*.crush` file lazily loaded as a namespace (`src/lang/modules.rs`'s own
`execute::file(..., is_module_root: true)` call) runs directly against a fresh child
scope, as opposed to an ordinary script, `source`d file, `eval`d string, or interactive
line -- may only ever contain declarations (`var.let`/`var.set`/`var.let_destructure`/
`var.set_destructure`/`var.use`, however written -- see `super::declare::as_declaration`).
A module's whole purpose is to export names into a namespace; anything else at its own
top level (an ordinary command call, a bare expression, any other side effect) has no
runtime meaning there -- the module's own namespace is never itself invoked as a
command, so nothing written to its stdout, or any other side effect, is ever visible to
whatever later `var.use`s it.

Deliberately simple and non-recursive: only each top-level `Job`'s own *last*
`CommandInvocation` matters (a job is a pipeline; the `:=`/`=` sugar, and a
directly-written `var.let`/etc. call, always compile to a job whose last command is the
declaration itself -- see `declare`'s own doc comment). Control flow (`if`/`for`/...)
wrapping a declaration is deliberately *not* exempted: `if (1 == 1) { $x := 5 }` is
rejected even though `$x := 5` alone would be accepted, since whether `$x` actually gets
declared at all then depends on a runtime condition this pass has no way to evaluate --
a module's own exports must be simple and unconditional enough to be read directly off
its own top level, with no nested-closure/carve-out walk needed at all. The escape hatch
for a genuinely conditional *value* is to compute it as a substitution nested inside the
declaration's own value argument instead (`$x := $(if (1 == 1) {5} else {10})`) -- the
declaration itself is still present, unconditionally, at the module's own top level; only
the value it captures is conditional.

The one non-`var.*` form also accepted is attribute/item assignment on a name an
*earlier* top-level declaration already declared -- `$Point.describe = {...}`/
`$table["key"] = ...`, which compile to a `__setattr__`/`__setitem__` call on that name
(`Node::compile_standalone_assignment`), not to `var.set`. This is the documented way to
build a class (`docs/language_reference.md`, "Creating custom types"): its methods are
attached one assignment at a time, so a module exporting a class can't be written any
other way. It's still an unconditional, top-level part of building something the module
exports -- only ever mutating a value the module itself declared, never anything else.
*/

use super::ValidationError;
use super::declare::{DeclarationKind, as_declaration};
use crate::lang::any_str::AnyStr;
use crate::lang::command_invocation::CommandInvocation;
use crate::lang::job::Job;
use crate::lang::state::scope::Scope;
use crate::lang::value::ValueDefinition;
use std::collections::HashSet;

/// Whether `invocation` is an attribute/item assignment (`$name.attr = ...`/
/// `$name[key] = ...`, i.e. a `__setattr__`/`__setitem__` call directly on a bare
/// `$name`) on one of `declared` -- see this module's own doc comment.
fn is_member_assignment_on(invocation: &CommandInvocation, declared: &HashSet<AnyStr>) -> bool {
    match invocation.command() {
        ValueDefinition::GetAttr(parent, entry) => {
            let method = entry.text();
            (method.as_ref() as &str == "__setattr__" || method.as_ref() as &str == "__setitem__")
                && matches!(parent.as_ref(), ValueDefinition::Identifier(name, _) if declared.contains(&name.text()))
        }
        _ => false,
    }
}

/// Checks that every top-level job in `jobs` -- a module's own top-level job list -- is a
/// declaration (see this module's own doc comment). Called by `validate()` only when
/// `is_module_root` is true; `jobs` here is always a module's own top-level job list,
/// never anything nested inside it (closure bodies and substitutions are left alone --
/// this check never recurses).
pub(super) fn check_module_root(jobs: &[Job], env: &Scope) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    let mut declared: HashSet<AnyStr> = HashSet::new();
    for job in jobs {
        // A zero-command job isn't something the real parser produces; nothing to check.
        let Some(last) = job.commands().last() else {
            continue;
        };
        match as_declaration(last, env) {
            Some(DeclarationKind::Let(pairs)) => declared.extend(pairs.into_iter().map(|(name, _)| name)),
            Some(DeclarationKind::LetDestructure(names, _)) => declared.extend(names),
            Some(_) => {}
            None if is_member_assignment_on(last, &declared) => {}
            None => errors.push(ValidationError::new(
                "A module's top level may only contain declarations \
                 (`:=`/`=`/destructuring, or `var.use`), not an ordinary command",
                job.source(),
            )),
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::ast::lexer::LanguageMode;
    use crate::lang::ast::source::{Source as AstSource, SourceType};
    use crate::lang::parser::Parser;
    use crate::lang::state::global_state::{GlobalState, RunMode};

    /// A minimal `GlobalState` for tests that need to `declare` the real builtins tree --
    /// `builtins::declare` needs one to warn through on a name collision while
    /// discovering importable modules.
    fn test_global_state() -> GlobalState {
        let (printer, _handle) = crate::lang::printer::noop();
        GlobalState::new(printer, RunMode::NonInteractive).unwrap()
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
        let src = AstSource::new(SourceType::Input, source);
        Parser::new().parse(&src, env, LanguageMode::Command).unwrap()
    }

    /// Asserts `source` is accepted at a module's own top level.
    fn assert_accepted(source: &str) {
        let env = root_with_builtins();
        let job_list = jobs(source, &env);
        let errors = check_module_root(&job_list, &env);
        assert!(
            errors.is_empty(),
            "expected {:?} to be accepted at module root, got {} error(s)",
            source,
            errors.len()
        );
    }

    /// Asserts `source` is rejected at a module's own top level.
    fn assert_rejected(source: &str) {
        let env = root_with_builtins();
        let job_list = jobs(source, &env);
        let errors = check_module_root(&job_list, &env);
        assert!(!errors.is_empty(), "expected {:?} to be rejected at module root", source);
    }

    #[test]
    fn plain_let_sugar_is_accepted() {
        assert_accepted("$x := 5");
    }

    #[test]
    fn directly_written_let_is_accepted() {
        assert_accepted("$var.let x=5");
    }

    #[test]
    fn destructure_declare_is_accepted() {
        assert_accepted("[$a $b] := $($list.of 1 2)");
    }

    #[test]
    fn use_is_accepted() {
        assert_accepted("$var.use $fs");
    }

    #[test]
    fn declaration_with_nested_pipeline_value_is_accepted() {
        assert_accepted("$cfg := $(seq 1 4 | count)");
    }

    #[test]
    fn an_ordinary_command_is_rejected() {
        assert_rejected("echo \"side effect\"");
    }

    #[test]
    fn a_declaration_wrapped_in_control_flow_is_rejected() {
        assert_rejected("if (1 == 1) { $x := 5 }");
    }

    #[test]
    fn the_class_method_idiom_is_accepted() {
        assert_accepted("$Point := $(class)\n$Point.describe = {|| \"a point\"}\n$Point.__short_help__ = \"A point\"");
    }

    #[test]
    fn item_assignment_on_a_declared_name_is_accepted() {
        assert_accepted("$d := $($dict.new $string $integer)\n$d[\"a\"] = 1");
    }

    #[test]
    fn member_assignment_on_an_undeclared_name_is_rejected() {
        // `$crush` is a real global, but not one this module declared.
        assert_rejected("$crush.env[\"X\"] = \"y\"");
        assert_rejected("$Point.describe = {|| \"a point\"}\n$Point := $(class)");
    }

    #[test]
    fn a_last_command_declaration_after_a_pipeline_is_accepted() {
        assert_accepted("echo \"noisy\" | $var.let x=5");
    }

    #[test]
    fn a_declaration_with_a_conditional_substitution_value_is_accepted() {
        assert_accepted("$x := $(if (1 == 1) {5} else {10})");
    }
}
