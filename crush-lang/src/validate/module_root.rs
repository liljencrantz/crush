/*!
Module command-file restriction: a module command file (`crush-lang/src/modules.rs`'s own
one-command-per-file loader, `execute::file(..., is_module_root: true)`) must contain
*exactly* one top-level expression -- a single closure definition, written bare, with
no arguments (`{|| ...}`, `{|$x: $integer| ...}`, etc.) -- and nothing else. Its whole
purpose is to *define* the command the file is named after; anything else at its own
top level (a declaration, an ordinary command call, a second closure, a bare block
with no signature at all) has no meaning there, since this job list is never actually
run -- the loader extracts the closure definition itself as a value (see
`modules.rs`'s own loading function) instead of evaluating this job the normal way,
which would just *call* the closure with zero arguments rather than exporting it.

Deliberately simple and non-recursive, same as the restriction this replaces: only the
one top-level `Job`'s own single `CommandInvocation` matters. The closure's own body is
still fully walked by the rest of the static validation pass (`validate()`'s own
recursive `walk_jobs`), exactly as it would be for a closure literal written anywhere
else -- this check only constrains the file's own *outer* shape.

`jobs` is assumed non-empty here: `modules.rs`'s loader (the only caller of
`is_module_root: true`) checks for a completely empty file itself, before parsing ever
reaches `validate()`, since there's no `Job` in that case to attach a location to.
*/

use super::ValidationError;
use crate::lang::job::Job;
use crate::lang::state::scope::Scope;
use crate::lang::value::ValueDefinition;

/// Checks that `jobs` -- a module command file's own top-level job list -- is exactly
/// one bare closure definition, invoked with no arguments. Called by `validate()` only
/// when `is_module_root` is true; `jobs` here is always a module command file's own
/// top-level job list, never anything nested inside it.
pub(super) fn check_module_root(jobs: &[Job], _env: &Scope) -> Vec<ValidationError> {
    if jobs.len() != 1 {
        // More than one top-level statement -- `modules.rs` already ruled out zero.
        // `jobs[0]`'s own source is as good a place as any to point at: the file has
        // too much in it, starting right after whatever's first.
        return vec![ValidationError::new(
            format!(
                "A module command file must contain exactly one top-level expression (a single closure definition), found {}",
                jobs.len()
            ),
            jobs[0].source(),
        )];
    }
    let job = &jobs[0];
    let Some(invocation) = job.commands().first() else {
        // Not something the real parser produces (a job always has at least one
        // command), but if it ever did, there's nothing here to call a closure
        // definition either.
        return vec![ValidationError::new(
            "A module command file must contain exactly one closure definition",
            job.source(),
        )];
    };
    if job.commands().len() != 1 {
        return vec![ValidationError::new(
            "A module command file's closure definition must not be part of a pipeline",
            job.source(),
        )];
    }
    if !invocation.arguments().is_empty() {
        return vec![ValidationError::new(
            "A module command file's closure definition must be written bare, with no arguments -- \
             it defines the command, it doesn't call it",
            job.source(),
        )];
    }
    match invocation.command() {
        ValueDefinition::ClosureDefinition { signature: Some(_), .. } => Vec::new(),
        ValueDefinition::ClosureDefinition { signature: None, .. } => vec![ValidationError::new(
            "A module command file's closure must declare a signature, even an empty one \
             (`{|| ...}`), not a bare block (`{...}`)",
            job.source(),
        )],
        _ => vec![ValidationError::new(
            "A module command file must contain exactly one closure definition (e.g. `{|| ...}`), \
             nothing else",
            job.source(),
        )],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::ast::lexer::LanguageMode;
    use crate::lang::ast::source::{Source as AstSource, SourceType};
    use crate::lang::errors::CrushResult;
    use crate::lang::parser::Parser;
    use crate::lang::state::contexts::CommandContext;
    use crate::lang::value::Value;
    use signature::signature;

    fn fake_echo(_context: CommandContext) -> CrushResult<()> {
        Ok(())
    }

    #[signature(fake_echo)]
    struct FakeEchoSignature {}

    fn r#let(_context: CommandContext) -> CrushResult<()> {
        Ok(())
    }

    #[signature(var.r#let)]
    struct FakeLetSignature {}

    /// A root scope with just enough declared -- a stand-in `echo`, and a
    /// stand-in `global.var.let` (the real path `$x := 5` sugar resolves
    /// directly through, by its own absolute path, at parse time -- see
    /// `declare.rs`'s own `var_path`) -- for these tests to parse their own
    /// snippets. `check_module_root` itself never even looks at `env` (its own
    /// parameter is `_env`), so there's no need for the *real* builtins tree
    /// here, unlike `validate/mod.rs`'s/`declare.rs`'s own tests (now in
    /// `crush`'s own test suite -- see their doc comments for why). No real
    /// builtins are declared here -- just these two fakes -- so this is named
    /// for what it actually contains, not for "builtins".
    fn fake_command_root() -> Scope {
        let root = Scope::create_root();
        root.declare("echo", Value::Command(FakeEchoSignature::create_command()))
            .unwrap();
        root
            .create_namespace(
                "var",
                "fake var namespace for module-root tests",
                None,
                Box::new(|env| {
                    FakeLetSignature::declare(env)?;
                    Ok(())
                }),
            )
            .unwrap();
        root
    }

    /// Parses `source` against `env` and returns the resulting jobs.
    fn jobs(source: &str, env: &Scope) -> Vec<Job> {
        let src = AstSource::new(SourceType::Input, source);
        Parser::new().parse(&src, env, LanguageMode::Command).unwrap()
    }

    /// Asserts `source` is accepted as a module command file's own top level.
    fn assert_accepted(source: &str) {
        let env = fake_command_root();
        let job_list = jobs(source, &env);
        let errors = check_module_root(&job_list, &env);
        assert!(
            errors.is_empty(),
            "expected {:?} to be accepted at module root, got {} error(s)",
            source,
            errors.len()
        );
    }

    /// Asserts `source` is rejected at a module command file's own top level.
    fn assert_rejected(source: &str) {
        let env = fake_command_root();
        let job_list = jobs(source, &env);
        let errors = check_module_root(&job_list, &env);
        assert!(!errors.is_empty(), "expected {:?} to be rejected at module root", source);
    }

    #[test]
    fn a_bare_closure_with_empty_signature_is_accepted() {
        assert_accepted("{|| \"hello\"}");
    }

    #[test]
    fn a_bare_closure_with_parameters_is_accepted() {
        assert_accepted("{|$name: $string| \"hello {}\".format $name}");
    }

    #[test]
    fn a_bare_block_with_no_signature_is_rejected() {
        assert_rejected("{\"hello\"}");
    }

    #[test]
    fn a_declaration_is_rejected() {
        assert_rejected("$x := 5");
    }

    #[test]
    fn an_ordinary_command_is_rejected() {
        assert_rejected("echo \"side effect\"");
    }

    #[test]
    fn two_top_level_statements_are_rejected() {
        assert_rejected("{|| 1}\n{|| 2}");
    }

    #[test]
    fn a_closure_invoked_with_arguments_is_rejected() {
        assert_rejected("{|$x: $integer| $x} 5");
    }

    #[test]
    fn a_closure_piped_into_something_is_rejected() {
        assert_rejected("{|| 5} | echo");
    }
}
