/*!
Declaration-identity resolution: answers "is this `CommandInvocation` a declaration
(`:=`/`=`/destructuring, or `use`), and if so which kind, with what names/values?"

This is the one place that knows how to recognize all five `var.*` builtins
(`let`/`set`/`let_destructure`/`set_destructure`/`use`) regardless of how the
invocation that calls one of them was actually written:

- The `:=`/`=` sugar (`$x := 5`, `[$a $b] := ...`) is desugared by
  `Node::compile_standalone_assignment` directly into a `CommandInvocation` whose
  command position is already a resolved `ValueDefinition::Value(Value::Command(_), _)`
  -- the real command `Arc`, pre-baked at parse time.
- A directly-written call (`$var.let x=1 y=2`, `$var.use $fs`) never goes through that
  desugaring at all: its command position is a `ValueDefinition::GetAttr(...)` that
  only resolves to the same command `Arc` via `resolve_through_namespace`.

Both shapes are handled uniformly here by always resolving through
`resolve_through_namespace` (whose own first match arm is exactly "already a `Value`,
return it" -- so an already-resolved sugar invocation costs nothing extra) and then
comparing the result against the five real command `Arc`s via `Arc::ptr_eq`.
*/

use crate::lang::any_sequence::AnySequence;
use crate::lang::any_str::AnyStr;
use crate::lang::argument::ArgumentDefinition;
use crate::lang::argument::ArgumentType;
use crate::lang::command::Command;
use crate::lang::command_invocation::{CommandInvocation, resolve_through_namespace};
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueDefinition};
use std::sync::Arc;

/// Which of the five `var.*` declaration-shaped builtins a `CommandInvocation`
/// resolves to, plus the names/value(s) it declares -- see `as_declaration`.
pub enum DeclarationKind {
    /// `var.let`: one or more `(name, value)` pairs, each declaring a new variable.
    /// Always exactly one pair for the `:=` sugar, but a directly-written
    /// `$var.let x=1 y=2` can declare more than one name in a single call.
    Let(Vec<(AnyStr, ValueDefinition)>),
    /// `var.set`: same shape as `Let`, but reassigning rather than declaring.
    Set(Vec<(AnyStr, ValueDefinition)>),
    /// `var.let_destructure`: the names to declare, in order, plus the single value
    /// to destructure into them.
    LetDestructure(Vec<AnyStr>, ValueDefinition),
    /// `var.set_destructure`: same shape as `LetDestructure`, but reassigning.
    SetDestructure(Vec<AnyStr>, ValueDefinition),
    /// `var.use`: no names/values to extract -- the only thing that matters here is
    /// that the invocation's identity matched, so it's a legal module-root statement.
    Use,
    /// `var.unset`: the names being removed from scope.
    Unset(Vec<AnyStr>),
}

/// The five real `var.*` commands, resolved once per `as_declaration` call and reused
/// for every `Arc::ptr_eq` comparison below, rather than re-resolving one path lookup
/// per candidate.
struct DeclarationCommands {
    r#let: Command,
    set: Command,
    let_destructure: Command,
    set_destructure: Command,
    r#use: Command,
    unset: Command,
}

fn var_path(name: &'static str) -> AnySequence<AnyStr> {
    AnySequence::Owned(vec![
        AnyStr::Borrowed("global"),
        AnyStr::Borrowed("var"),
        AnyStr::Borrowed(name),
    ])
}

fn declaration_commands(env: &Scope) -> Option<DeclarationCommands> {
    Some(DeclarationCommands {
        r#let: env.global_static_cmd(var_path("let")).ok()?,
        set: env.global_static_cmd(var_path("set")).ok()?,
        let_destructure: env.global_static_cmd(var_path("let_destructure")).ok()?,
        set_destructure: env.global_static_cmd(var_path("set_destructure")).ok()?,
        r#use: env.global_static_cmd(var_path("use")).ok()?,
        unset: env.global_static_cmd(var_path("unset")).ok()?,
    })
}

/// Collects every *named* argument of `arguments` as a `(name, value)` pair, in
/// argument order -- the shape `var.let`/`var.set` take (`#[named()] variables:
/// OrderedStringMap<Value>`): each named argument given is one more name to declare/
/// reassign, and there is no other, non-collected field they could otherwise bind to.
fn named_pairs(arguments: &[ArgumentDefinition]) -> Vec<(AnyStr, ValueDefinition)> {
    arguments
        .iter()
        .filter_map(|arg| match &arg.argument_type {
            ArgumentType::Named(name) => Some((name.text(), arg.value.clone())),
            _ => None,
        })
        .collect()
}

/// Collects the names and value of a `var.let_destructure`/`var.set_destructure`
/// call: every *unnamed* argument (each a plain string literal naming one target, in
/// position order) plus the one argument named `value`. Returns `None` if the
/// expected shape isn't actually there (an unnamed argument that isn't a string
/// literal, or no `value` argument at all) -- this should never happen for a real
/// call to either builtin, since their own signature enforces it, but `as_declaration`
/// has no business panicking over it either way.
fn destructure_names_and_value(
    arguments: &[ArgumentDefinition],
) -> Option<(Vec<AnyStr>, ValueDefinition)> {
    let mut names = Vec::new();
    let mut value = None;
    for arg in arguments {
        match &arg.argument_type {
            ArgumentType::Unnamed => match &arg.value {
                ValueDefinition::Value(Value::String(s), _) => names.push(AnyStr::from(s.clone())),
                _ => return None,
            },
            ArgumentType::Named(name) if name.text() == "value" => {
                value = Some(arg.value.clone());
            }
            _ => {}
        }
    }
    Some((names, value?))
}

/// Collects the names a `var.unset` call removes: every *unnamed* argument, each a
/// plain string literal (`#[unnamed()] name: Vec<String>` -- see `Unset` in
/// `src/builtins/var.rs`). Returns `None` if an unnamed argument isn't a string
/// literal, the same "shouldn't happen for a real call, but don't panic over it"
/// reasoning as `destructure_names_and_value`.
fn unset_names(arguments: &[ArgumentDefinition]) -> Option<Vec<AnyStr>> {
    arguments
        .iter()
        .filter(|arg| matches!(arg.argument_type, ArgumentType::Unnamed))
        .map(|arg| match &arg.value {
            ValueDefinition::Value(Value::String(s), _) => Some(AnyStr::from(s.clone())),
            _ => None,
        })
        .collect()
}

/// Resolves `invocation.command()` to a real, concrete `Command`, whether it's
/// already baked in (the `:=`/`=` sugar) or only resolves through a read-only
/// namespace chain (a directly-written `$var.let`/`$var.use`/... call).
fn resolved_command(invocation: &CommandInvocation, env: &Scope) -> Option<Command> {
    match resolve_through_namespace(invocation.command(), env)? {
        Value::Command(cmd) => Some(cmd),
        _ => None,
    }
}

/// Is `invocation` a declaration (`var.let`/`var.set`/`var.let_destructure`/
/// `var.set_destructure`/`var.use`, however it was written), and if so, which kind?
/// The one function the rest of the static validation pass calls to answer that
/// question -- see this module's own doc comment for the two shapes it has to
/// recognize uniformly.
pub fn as_declaration(invocation: &CommandInvocation, env: &Scope) -> Option<DeclarationKind> {
    let resolved = resolved_command(invocation, env)?;
    let known = declaration_commands(env)?;

    if Arc::ptr_eq(&resolved, &known.r#let) {
        Some(DeclarationKind::Let(named_pairs(invocation.arguments())))
    } else if Arc::ptr_eq(&resolved, &known.set) {
        Some(DeclarationKind::Set(named_pairs(invocation.arguments())))
    } else if Arc::ptr_eq(&resolved, &known.let_destructure) {
        let (names, value) = destructure_names_and_value(invocation.arguments())?;
        Some(DeclarationKind::LetDestructure(names, value))
    } else if Arc::ptr_eq(&resolved, &known.set_destructure) {
        let (names, value) = destructure_names_and_value(invocation.arguments())?;
        Some(DeclarationKind::SetDestructure(names, value))
    } else if Arc::ptr_eq(&resolved, &known.r#use) {
        Some(DeclarationKind::Use)
    } else if Arc::ptr_eq(&resolved, &known.unset) {
        Some(DeclarationKind::Unset(unset_names(invocation.arguments())?))
    } else {
        None
    }
}

