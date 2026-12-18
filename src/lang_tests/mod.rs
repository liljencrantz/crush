//! Unit tests that were relocated here from `crush-lang` after the `lang`/
//! `builtins` crate split -- each one needs `crate::builtins::declare` (the
//! *real* builtin command tree) to exercise the production code it's testing
//! realistically, and `builtins` lives in `crush`, not `crush-lang`. See each
//! submodule's own doc comment for the specific reason its own tests couldn't
//! stay in `crush-lang` (a dev-dependency cycle back onto `crush` was tried
//! first and found to be genuinely unworkable -- see `validate_tests.rs`).
mod completion_tests;
mod declare_tests;
mod highlight_tests;
mod repr_tests;
mod validate_tests;
