/*!
Permanent early-binding (Task 7): the tree-rebuilding half of the static validation pass.

`walk_jobs` (in `mod.rs`) decides *where* a reference may be baked in -- it alone knows
the current `TypeEnv` frame, the per-job-list `source`/`eval`/`use` suppression state, and
whether it's walking an unknown-schema row-binding body. This module holds the two things
that decision then needs:

- `bake_reference`: given a reference (`ValueDefinition::Identifier`, or the root
  `Identifier` of a `GetAttr` chain) that `walk_jobs` has already cleared for baking,
  replaces it with a `ValueDefinition::Bound` holding the value it resolves to *now*
  (and the original reference, for display/serialization) -- but only when the
  scope frame that actually answered the lookup is read-only
  (`Scope::get_with_read_only_origin`), never an ordinary writable frame.
- The `rebuild_*`/`with_closure_jobs` helpers that reconstruct an enclosing
  `CommandInvocation`/`Job`/job list/`ClosureDefinition` around whatever changed below it.

Every function here returns `Option<_>`: `None` means "nothing below this point changed",
so the caller keeps reusing its original (cheap, `Arc`-shared) node as-is -- an unchanged
`CommandInvocation` in particular is never rebuilt, so its originally computed `can_block`
is never recomputed for no reason. Each is `#[must_use]`, as is every `walk_jobs`-family
function in `mod.rs` that returns one of these, so a call site that forgets to thread a
rewrite back up is a compiler warning, not a silently-lost rewrite.
*/

use crate::lang::argument::ArgumentDefinition;
use crate::lang::command_invocation::CommandInvocation;
use crate::lang::job::Job;
use crate::lang::state::scope::Scope;
use crate::lang::value::ValueDefinition;
use std::sync::Arc;

use super::env::TypeEnv;

/// If `value_def` is a reference that resolves through a *read-only* scope frame right
/// now, returns the same reference with that lookup permanently baked in:
///
/// - An `Identifier` that `type_env` has no local binding for at all (so at runtime it
///   could only ever resolve through the real scope chain) and that
///   `Scope::get_with_read_only_origin` reports as `(value, true)` becomes
///   `ValueDefinition::Bound { value, reference }`, `reference` being the original
///   `Identifier` -- not a plain `ValueDefinition::Value`, which would render (closure
///   `definition`, `Display`/`Repr`, pup serialization) as the *value* rather than the
///   reference written: that doesn't re-parse (`$struct.of` would print as `struct.of`)
///   and `Repr` has no literal for several value types. A writable origin (`(value, false)` -- an
///   interactive session's own `:=` variable, say) or no match at all leaves it
///   untouched: it stays an ordinary, dynamically-resolved reference, exactly as before.
/// - A `GetAttr` has only its *parent* recursed into, so `$fs.files` becomes
///   `GetAttr(Bound(<the fs scope>), "files")`, never a bound `files` command --
///   the `.files` member access on an already-resolved, read-only scope is itself
///   already immutable, so the whole chain is just as permanently bound either way, but
///   keeping the `GetAttr` node keeps evaluation's `this` binding (`ValueDefinition::eval`
///   returns the parent as `this` for a `GetAttr`, which a closure stored in a module
///   sees as `$this`) exactly as it was.
///
/// Anything else -- a literal, a closure, a substitution -- returns `None`; the caller
/// (`mod.rs`'s `recurse_into_argument_value`) handles recursion into those itself.
#[must_use]
pub(super) fn bake_reference(
    value_def: &ValueDefinition,
    type_env: &TypeEnv,
    env: &Scope,
) -> Option<ValueDefinition> {
    match value_def {
        ValueDefinition::Identifier(name, _) => {
            let name_text = name.text();
            let name_str: &str = name_text.as_ref();
            if type_env.lookup(name_str).is_some() {
                return None;
            }
            match env.get_with_read_only_origin(name_str) {
                Ok(Some((value, true))) => Some(ValueDefinition::Bound {
                    value,
                    reference: Arc::new(value_def.clone()),
                }),
                _ => None,
            }
        }
        ValueDefinition::GetAttr(parent, entry) => {
            let new_parent = bake_reference(parent, type_env, env)?;
            Some(ValueDefinition::GetAttr(Arc::new(new_parent), entry.clone()))
        }
        _ => None,
    }
}

/// `original` with its own body replaced by `new_jobs` -- `original` must be a
/// `ClosureDefinition`. Every field is listed explicitly, not via `..` struct-update
/// syntax: Rust's struct-update syntax only works on a struct, not an enum variant (an
/// enum variant's fields are always exactly as visible as the enum itself, so all four
/// are reachable from here regardless).
pub(super) fn with_closure_jobs(original: &ValueDefinition, new_jobs: Vec<Job>) -> ValueDefinition {
    match original {
        ValueDefinition::ClosureDefinition {
            name,
            signature,
            source,
            ..
        } => ValueDefinition::ClosureDefinition {
            name: name.clone(),
            signature: signature.clone(),
            jobs: Arc::from(new_jobs),
            source: source.clone(),
        },
        _ => unreachable!("with_closure_jobs called on a non-closure ValueDefinition"),
    }
}

/// Rebuilds `original` around a rewritten command position and/or rewritten argument
/// values -- `new_arguments` must have exactly one entry per `original.arguments()`
/// entry, in order (`None` for each one that didn't change). Returns `None` if nothing
/// changed at all. Uses `CommandInvocation::new`, which recomputes `can_block` from the
/// rewritten parts -- the only way to build one from outside its own module, and also
/// the correct thing to do, since a baked-in command position is exactly what that
/// computation can resolve more precisely than it could a bareword.
#[must_use]
pub(super) fn rebuild_invocation(
    original: &CommandInvocation,
    new_command: Option<ValueDefinition>,
    new_arguments: Vec<Option<ValueDefinition>>,
    env: &Scope,
) -> Option<CommandInvocation> {
    debug_assert_eq!(new_arguments.len(), original.arguments().len());
    if new_command.is_none() && new_arguments.iter().all(Option::is_none) {
        return None;
    }
    let arguments: Vec<ArgumentDefinition> = original
        .arguments()
        .iter()
        .zip(new_arguments)
        .map(|(arg, new_value)| match new_value {
            Some(value) => ArgumentDefinition {
                value,
                ..arg.clone()
            },
            None => arg.clone(),
        })
        .collect();
    let rebuilt = CommandInvocation::new(
        new_command.unwrap_or_else(|| original.command().clone()),
        original.source().clone(),
        arguments,
        env,
    );
    Some(match original.invocation() {
        Some(invocation) => rebuilt.with_invocation(invocation.clone()),
        None => rebuilt,
    })
}

/// Rebuilds `original` from `new_commands` -- exactly one entry per
/// `original.commands()` entry, in order (`None` for each unchanged one). Returns `None`
/// if nothing changed.
#[must_use]
pub(super) fn rebuild_job(original: &Job, new_commands: Vec<Option<CommandInvocation>>) -> Option<Job> {
    let commands = rebuild_all(original.commands(), new_commands)?;
    Some(Job::new(commands, original.source().clone(), original.is_background()))
}

/// Rebuilds a whole job list from `new_jobs` -- exactly one entry per `original` entry,
/// in order (`None` for each unchanged one). Returns `None` if nothing changed.
#[must_use]
pub(super) fn rebuild_jobs(original: &[Job], new_jobs: Vec<Option<Job>>) -> Option<Vec<Job>> {
    rebuild_all(original, new_jobs)
}

/// Shared shape behind `rebuild_job`/`rebuild_jobs`: `new` must have exactly one entry
/// per `original` entry, in order (`None` for each one that didn't change). Returns
/// `None` if every entry is `None` (nothing changed at all), otherwise `original` with
/// each changed entry replacing its slot and every unchanged one cloned as-is.
#[must_use]
fn rebuild_all<T: Clone>(original: &[T], new: Vec<Option<T>>) -> Option<Vec<T>> {
    debug_assert_eq!(new.len(), original.len());
    if new.iter().all(Option::is_none) {
        return None;
    }
    Some(
        original
            .iter()
            .zip(new)
            .map(|(item, new_item)| new_item.unwrap_or_else(|| item.clone()))
            .collect(),
    )
}
