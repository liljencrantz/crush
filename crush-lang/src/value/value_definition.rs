use crate::lang::ast::location::Location;
use crate::lang::ast::source::Source;
/// The definition of a value, as found in a Job.
use crate::lang::command::ParameterDefinition;
use crate::lang::pipe::black_hole;
use crate::lang::state::contexts::EvalContext;
use crate::lang::value::ValueType;
use crate::lang::value::value_type::ValueTypeExt;
use crate::lang::{command::CrushCommand, job::Job};
use crate::util::repr::Repr;
use crate::{
    lang::errors::CrushResult, lang::pipe::empty_channel, lang::pipe::pipe,
    lang::pipe::substitution_input_channel, lang::value::Value,
};
use std::fmt::{Display, Formatter};
use std::sync::Arc;

/// The definition of a value, as found in a Job.
#[derive(Clone)]
pub enum ValueDefinition {
    Value(Value, Source),
    /// A path-like bareword (`./foo`, `/etc`, `~/bin/x`, see `Node::Path`) written as a
    /// statement's command. It evaluates to its value, always a `Value::String` (the path
    /// with `~` expanded), like `Value` does; what sets it apart is that
    /// `command_invocation` runs the file it names (or `cd`s into it, for a directory
    /// with no arguments), where any other string in command position is just output.
    /// Only a literal written that way runs: a string that merely results from some
    /// expression (a variable, a member) never does.
    Path(Value, Source),
    ClosureDefinition {
        name: Option<Source>,
        signature: Option<Arc<[ParameterDefinition]>>,
        jobs: Arc<[Job]>,
        source: Source,
    },
    JobDefinition(Arc<Job>),
    JobListDefinition(Arc<[Job]>, Source),
    /// A name resolved by scope lookup. The `bool` is whether it was written with an
    /// explicit `$` sigil (`$pwd`) as opposed to a bare word promoted to a command
    /// name by command-position syntax (`pwd`) -- see `Node::compile`'s
    /// `Node::Identifier`/`Node::String` branches, the only two places this is
    /// constructed. Consulted by `command_invocation.rs` to decide whether a failed
    /// lookup may fall back to an external process: only the bare case may (matching
    /// a plain shell's own `$VAR` vs bare-word distinction), since an explicit `$`
    /// sigil is a deliberate, unambiguous request for a real binding.
    Identifier(Source, bool),
    // Arc, not Rc: a ValueDefinition ends up embedded in a Closure (directly, via
    // ClosureDefinition/JobDefinition/JobListDefinition, or transitively through Job/
    // CommandInvocation), which must stay Send + Sync to be usable as a Command
    // (Arc<dyn CrushCommand + Send + Sync>). Still just a refcount bump on clone.
    GetAttr(Arc<ValueDefinition>, Source),
    /// A reference (`Identifier`, or the root `Identifier` of a `GetAttr` chain) whose
    /// lookup the static validation pass permanently baked in, because it resolved
    /// through a *read-only* scope frame (see `crate::lang::validate::rewrite`).
    /// Evaluates to `value` directly, with no scope lookup at all -- but everywhere the
    /// node is *shown* or *sent* (`Display`/`Repr`, `source()`/`location()`, pup
    /// serialization) it behaves exactly like `reference`, the original node it
    /// replaced: rendering a value instead would not re-parse to the same reference
    /// (a namespace prints as a bare name), and `Repr` can't render every value type at
    /// all. A closure serialized across a process boundary therefore carries the
    /// original, dynamically-resolved reference, exactly as before early binding.
    Bound {
        value: Value,
        reference: Arc<ValueDefinition>,
    },
}

impl ValueDefinition {
    /// Whether the variable `name` is referred to anywhere in this code, as a variable
    /// (`$name`) or the root of a member access (`$name.member`), including inside
    /// substitutions and closure literals (their parameter types and defaults too).
    /// Purely syntactic: a nested closure parameter of the same name still counts.
    pub fn refers_to(&self, name: &str) -> bool {
        let in_jobs = |jobs: &[Job]| {
            jobs.iter().any(|job| {
                job.commands().iter().any(|c| {
                    c.command().refers_to(name) || c.arguments().iter().any(|a| a.value.refers_to(name))
                })
            })
        };
        match self {
            ValueDefinition::Value(_, _) | ValueDefinition::Path(_, _) => false,
            ValueDefinition::Identifier(id, _) => id.text() == name,
            ValueDefinition::GetAttr(parent, _) => parent.refers_to(name),
            ValueDefinition::Bound { reference, .. } => reference.refers_to(name),
            ValueDefinition::JobDefinition(job) => in_jobs(std::slice::from_ref(job.as_ref())),
            ValueDefinition::JobListDefinition(jobs, _) => in_jobs(jobs),
            ValueDefinition::ClosureDefinition { signature, jobs, .. } => {
                signature.iter().flat_map(|s| s.iter()).any(|p| match p {
                    ParameterDefinition::Normal(_, value_type, default, _) => {
                        value_type.as_ref().is_some_and(|t| t.refers_to(name)) || default.as_ref().is_some_and(|d| d.refers_to(name))
                    }
                    ParameterDefinition::Named { value_type, .. }
                    | ParameterDefinition::Unnamed { value_type, .. } => {
                        value_type.as_ref().is_some_and(|t| t.refers_to(name))
                    }
                    ParameterDefinition::Meta(_, _) => false,
                }) || in_jobs(jobs)
            }
        }
    }
}

impl ValueDefinition {
    pub fn location(&self) -> Location {
        match self {
            ValueDefinition::Value(_, source) | ValueDefinition::Path(_, source) => source.location(),
            ValueDefinition::ClosureDefinition { source, .. } => source.location(),
            ValueDefinition::JobDefinition(j) => j.location(),
            ValueDefinition::Identifier(l, _) => l.location(),
            ValueDefinition::GetAttr(p, a) => p.location().union(a.location()),
            ValueDefinition::JobListDefinition(_, source) => source.location(),
            ValueDefinition::Bound { reference, .. } => reference.location(),
        }
    }

    pub fn source(&self) -> &Source {
        match self {
            ValueDefinition::Identifier(source, _)
            | ValueDefinition::GetAttr(_, source)
            | ValueDefinition::Value(_, source)
            | ValueDefinition::Path(_, source)
            | ValueDefinition::ClosureDefinition { source, .. } => source,
            ValueDefinition::JobDefinition(j) => j.source(),
            ValueDefinition::JobListDefinition(_, source) => source,
            ValueDefinition::Bound { reference, .. } => reference.source(),
        }
    }

    /// Whether evaluating this `ValueDefinition` itself necessarily dispatches a real
    /// job (and so needs a thread) -- purely a property of its own AST shape, computed
    /// once when the enclosing `CommandInvocation`/`Job` is constructed (see
    /// `CommandInvocation::can_block`), never re-checked at eval time. Every nested
    /// `Job` this recurses into has already had its own `can_block` computed the same
    /// way, bottom-up, during that same construction pass, so no `Scope`/`EvalContext`
    /// is needed here at all.
    pub fn can_block(&self) -> bool {
        match self {
            ValueDefinition::JobDefinition(j) => j.can_block(),
            // A `$(stmt1; stmt2; ...)` substitution with more than one statement --
            // every one of its jobs actually gets dispatched (the non-last ones into
            // `black_hole()`, see `eval` below), so any of them blocking makes
            // evaluating this substitution block too. This arm was missing entirely
            // until the `GetAttr` fix below made it actually matter: recursing into a
            // `JobListDefinition` through the silent `_ => false` catch-all made
            // `CommandInvocation::can_block()` believe a substitution like
            // `$(jobs | where {...} | select status)` never blocks, which made it fall
            // through to that function's `self.command.eval(context)` fallback --
            // *speculatively* dispatching the entire pipeline a second time, for real,
            // purely to answer a "might this block" question. Confirmed directly: that
            // extra dispatch raced the real one and silently consumed `jobs_for_listing`'s
            // one-time terminated-job snapshot (see `GlobalState::jobs_for_listing`)
            // before the statement's own, real evaluation ever got to see it.
            ValueDefinition::JobListDefinition(jl, _) => jl.iter().any(|j| j.can_block()),
            // The attribute name itself is a static string, never blocking -- whether
            // *evaluating* a `.member`/`[index]` access can block is entirely a
            // property of its parent expression (plain field lookup is a synchronous,
            // in-memory `Value::field()` call; see `eval` below), so this recurses into
            // it instead of the unconditional `true` this used to be. That blanket
            // `true` dates back to a 2020 refactor that folded the then-separate
            // `GetItem` variant into `GetAttr` as operator sugar for `x[y]` and dropped
            // `GetItem`'s own correctly-recursive check along the way (see git history
            // on this function) -- six years of every `.member` access unconditionally
            // spawning a thread and a job-control channel for it, even for something as
            // trivial as `$host.name`. Safe now that `CommandInvocation::eval` mints its
            // `CommandHandle` once and threads it down explicitly (see that function's
            // own comment) instead of a separate thread peeking a *predicted* id here
            // and a separate mint elsewhere coincidentally agreeing with it -- that
            // peek/mint race is what made an earlier, structurally-identical version of
            // this exact change break real job-control signal delivery.
            ValueDefinition::GetAttr(inner1, _inner2) => inner1.can_block(),
            _ => false,
        }
    }

    /// A restricted sibling of `eval`: resolves `self` to a concrete `Value` only
    /// through shapes that are provably side-effect-free -- a literal, a scope lookup
    /// (`Scope::get` is a plain, synchronous map read), a `.field` access on something
    /// that isn't itself a command (so no invocation is needed to read it), or a
    /// parameterless closure literal (`Closure::block` only computes its own return
    /// type statically; it runs none of its body). `None` for anything whose
    /// evaluation could run arbitrary code -- a job/command invocation anywhere in the
    /// chain, a `.field` access on something that *is* a command (reading it would
    /// mean invoking it first, per `eval`'s own `GetAttr` arm), or a closure declared
    /// with an explicit signature (compiling it would mean evaluating that signature's
    /// own type/default expressions, which is exactly this same problem one level
    /// down) -- never evaluated speculatively to find out, since a caller reaches for
    /// this specifically *because* it must not run anything.
    ///
    /// Exists for the static validation pass, which needs real `Value`s out of a
    /// handful of provably-safe shapes (a closure parameter's own `value_type`/
    /// `default` expression, most commonly) without ever executing part of the script
    /// it's still only checking -- see `crate::lang::command::closure::
    /// compile_signature_pure`, the signature-compiling counterpart to this that a
    /// future caller besides validation could also use.
    pub fn eval_pure(&self, env: &crate::lang::state::scope::Scope) -> Option<Value> {
        match self {
            ValueDefinition::Value(v, _)
            | ValueDefinition::Path(v, _)
            | ValueDefinition::Bound { value: v, .. } => Some(v.clone()),
            ValueDefinition::Identifier(name, _) => env.get(&name.text()).ok().flatten(),
            ValueDefinition::GetAttr(parent, entry) => {
                match parent.eval_pure(env)? {
                    Value::Command(_) => None,
                    parent_val => parent_val.field(&entry.text()).ok().flatten(),
                }
            }
            ValueDefinition::ClosureDefinition {
                signature: None,
                jobs,
                source,
                ..
            } => Some(Value::Command(<dyn CrushCommand>::closure_block(
                jobs.clone(),
                env,
                source.clone(),
            ))),
            ValueDefinition::ClosureDefinition {
                signature: Some(_),
                ..
            }
            | ValueDefinition::JobDefinition(_)
            | ValueDefinition::JobListDefinition(_, _) => None,
        }
    }

    pub fn eval_and_bind(&self, context: &mut EvalContext) -> CrushResult<Value> {
        let (t, v) = self.eval(context)?;
        Ok(t.map(|tt| v.clone().bind(tt)).unwrap_or(v))
    }

    pub fn eval(&self, context: &mut EvalContext) -> CrushResult<(Option<Value>, Value)> {
        Ok(match self {
            ValueDefinition::Value(v, _) | ValueDefinition::Path(v, _) => (None, v.clone()),
            ValueDefinition::Bound { value, .. } => (None, value.clone()),
            ValueDefinition::JobDefinition(def) => {
                let first_input = substitution_input_channel();
                let (last_output, last_input) = pipe();
                let job_context = context.job_context(first_input, last_output);
                let job = job_context.handle.clone();
                let handles = def.eval(job_context)?;
                (
                    None,
                    context.global_state.recv_job_result(&job, &last_input, handles)?,
                )
            }
            ValueDefinition::JobListDefinition(defs, _) => {
                for def in defs[..defs.len() - 1].iter() {
                    def.eval(context.job_context(substitution_input_channel(), black_hole()))?;
                }
                let (last_output, last_input) = pipe();
                let last_def = &defs[defs.len() - 1];
                let job_context = context.job_context(substitution_input_channel(), last_output);
                let job = job_context.handle.clone();
                let handles = last_def.eval(job_context)?;
                (
                    None,
                    context.global_state.recv_job_result(&job, &last_input, handles)?,
                )
            }

            ValueDefinition::ClosureDefinition {
                name,
                signature,
                jobs,
                source,
                ..
            } => (
                None,
                Value::Command(match signature {
                    None => <dyn CrushCommand>::closure_block(
                        jobs.clone(),
                        &context.env,
                        source.clone(),
                    ),
                    Some(signature) => <dyn CrushCommand>::closure_command(
                        name.clone(),
                        signature.clone(),
                        jobs.clone(),
                        &context.env,
                        &context.global_state,
                        source.clone(),
                    )?,
                }),
            ),
            ValueDefinition::Identifier(s, _) => (
                None,
                context
                    .env
                    .get(&s.text())?
                    .ok_or(&format!("Unknown variable `{}`", s.text()))?,
            ),

            ValueDefinition::GetAttr(parent_def, entry) => {
                let (grand_parent, mut parent) = parent_def.eval(context)?;
                // A member of a command is a member of its output, so the command is
                // invoked first -- except for a method of commands themselves (`bind`),
                // which is a member of the command.
                let is_command_method = matches!(parent, Value::Command(_))
                    && ValueType::Command.fields().contains_key(entry.text().as_ref());
                parent = if let (Value::Command(parent_cmd), false) = (&parent, is_command_method) {
                    let first_input = empty_channel();
                    let (last_output, last_input) = pipe();
                    parent_cmd.eval(
                        context
                            .job_context(first_input, last_output)
                            .command_context(parent_def.source(), vec![], grand_parent)?,
                    )?;
                    last_input.recv()?
                } else {
                    parent
                };
                // Note: parent_cmd.eval() above returns CrushResult<()>, not a thread
                // handle -- it always runs the command synchronously in this thread, so
                // there is no join gap here. The gap that matters is in the *caller*: a
                // GetAttr used as a job's command (e.g. `(5).no_such_method`) goes through
                // CommandInvocation::eval() instead of this method, and that's where the
                // actual bug lives (see the CommandInvocation::eval fix below).
                let val = parent.field(&entry.text())?.ok_or_else(|| {
                    format!(
                        "Missing field `{}` in value of type `{}`",
                        entry.text(),
                        parent.value_type().brief()
                    )
                })?;
                (Some(parent), val)
            }
        })
    }
}

impl Display for ValueDefinition {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match &self {
            ValueDefinition::Value(v, _location) => v.fmt(f),
            ValueDefinition::Path(_, source) => f.write_str(&source.text()),
            ValueDefinition::Bound { reference, .. } => Display::fmt(reference.as_ref(), f),
            ValueDefinition::Identifier(v, _) => v.fmt(f),
            ValueDefinition::ClosureDefinition {
                signature, jobs, ..
            } => {
                f.write_str("{ ")?;
                if let Some(params) = signature {
                    f.write_str("| ")?;
                    for p in params.iter() {
                        p.fmt(f)?;
                        f.write_str(" ")?
                    }
                    f.write_str("| ")?;
                }

                for j in jobs.iter() {
                    j.fmt(f)?;
                    f.write_str(";\n")?;
                }
                f.write_str(" }")
            }
            ValueDefinition::JobDefinition(j) => Display::fmt(j.as_ref(), f),
            ValueDefinition::GetAttr(v, l) => {
                std::fmt::Display::fmt(&v, f)?;
                f.write_str(".")?;
                l.fmt(f)
            }
            ValueDefinition::JobListDefinition(jl, _) => {
                let mut first = true;
                for j in jl.iter() {
                    if !first {
                        f.write_str("; ")?;
                    }
                    first = false;
                    j.fmt(f)?;
                }
                Ok(())
            }
        }
    }
}

impl ValueDefinition {
    /// `repr`, for a definition where a bare word isn't a string: a statement's command
    /// (`a` runs the command `a`, `"a"` is the string) or the parent of a member access
    /// (`a.upper` is a path, `"a".upper` the string's method). A string literal is quoted
    /// there even if it is a plain word, which `Value`'s `repr` writes bare.
    pub fn repr_quoting_strings(&self) -> CrushResult<String> {
        match self {
            ValueDefinition::Value(Value::String(s), _) => Ok(crate::util::escape::escape(s)),
            ValueDefinition::Bound { reference, .. } => reference.repr_quoting_strings(),
            other => other.repr(),
        }
    }
}

/// Code that evaluates to the same thing this definition does: `Repr`'s contract, for
/// code. Fails if any value written into it has no literal (see `Value`'s `Repr`).
impl Repr for ValueDefinition {
    fn repr(&self) -> CrushResult<String> {
        Ok(match &self {
            ValueDefinition::Value(v, _location) => v.repr()?,
            // Written back as the bareword it was, which is what makes it run.
            ValueDefinition::Path(_, source) => source.text().to_string(),
            ValueDefinition::Bound { reference, .. } => reference.repr()?,
            ValueDefinition::Identifier(v, _) => format!("${}", v.text()),
            ValueDefinition::ClosureDefinition { signature, jobs, .. } => {
                let mut res = String::from("{ ");
                if let Some(params) = signature {
                    res.push_str("| ");
                    for p in params.iter() {
                        let p = p.repr()?;
                        if !p.is_empty() {
                            res.push_str(&p);
                            res.push(' ');
                        }
                    }
                    res.push_str("| ");
                }
                for j in jobs.iter() {
                    res.push_str(&j.repr()?);
                    res.push_str("; ");
                }
                res.push('}');
                res
            }
            ValueDefinition::JobDefinition(j) => format!("$({})", j.repr()?),
            ValueDefinition::GetAttr(v, l) => format!("{}.{}", v.repr_quoting_strings()?, l.text()),
            ValueDefinition::JobListDefinition(jl, _) => format!(
                "$({})",
                jl.iter().map(|j| j.repr()).collect::<CrushResult<Vec<_>>>()?.join("; ")
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::argument::ArgumentDefinition;
    use crate::lang::ast::source::SourceType;
    use crate::lang::command_invocation::CommandInvocation;
    use crate::lang::state::scope::Scope;

    fn job(text: &str) -> Job {
        let source = Source::new(SourceType::Input, text);
        let env = Scope::create_root();
        let invocation = CommandInvocation::new(
            ValueDefinition::Value(Value::from(text), source.clone()),
            source.clone(),
            Vec::<ArgumentDefinition>::new(),
            &env,
        );
        Job::new(vec![invocation], source, false)
    }

    #[test]
    fn job_list_definition_repr_separates_jobs_with_semicolons() {
        // `Repr`'s own copy of this loop had `first = false;` nested inside the `if
        // !first` branch -- which only runs once `first` is already false -- so it
        // never actually executed, and no "; " separator was ever written for any
        // number of jobs. `Display`'s sibling impl for the same variant gets this
        // right (sets `first = false` unconditionally after the `if` check); `Repr`
        // must match it.
        let jobs: Arc<[Job]> = Arc::from(vec![job("a"), job("b"), job("c")]);
        let source = Source::new(SourceType::Input, "$(a; b; c)");
        let def = ValueDefinition::JobListDefinition(jobs, source);
        // Each job here is a string literal as a command, so it is quoted (a bare `a`
        // would run the command `a`) -- what matters for this test is that every job
        // after the first is preceded by a "; " separator, regardless of how each job
        // itself renders.
        assert_eq!(def.repr().unwrap(), "$(\"a\"; \"b\"; \"c\")");
    }

    /// A plain-word string is bare as an argument, but quoted as a command or as the
    /// parent of a member access, where a bare word isn't a string.
    #[test]
    fn a_string_is_quoted_only_where_a_bare_word_isnt_a_string() {
        let source = Source::new(SourceType::Input, "a");
        let string = |s: &str| ValueDefinition::Value(Value::from(s), source.clone());
        let invocation = CommandInvocation::new(
            string("a"),
            source.clone(),
            vec![ArgumentDefinition::unnamed(string("b"))],
            &Scope::create_root(),
        );
        assert_eq!(invocation.repr().unwrap(), "\"a\" b");
        assert_eq!(invocation.to_string(), "\"a\" b");
        let member = ValueDefinition::GetAttr(Arc::new(string("a")), Source::new(SourceType::Input, "upper"));
        assert_eq!(member.repr().unwrap(), "\"a\".upper");
    }
}
