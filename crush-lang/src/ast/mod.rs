use super::argument::ArgumentDefinition;
use super::command_invocation::CommandInvocation;
use super::errors::{CrushResult, compile_error};
use super::job::Job;
use super::state::scope::Scope;
use super::value::ValueDefinition;
use crate::lang::ast::source::Source;
use crate::util::user_map::get_current_username;
use crate::util::user_map::home_dir_for_user;
use location::Location;
use node::Node;
use parameter_node::ParameterNode;
use tracked_string::TrackedString;

pub mod lexer;
pub mod location;
pub mod node;
pub mod parameter_node;
pub mod source;
pub mod token;
pub mod tracked_string;

pub struct NodeContext {
    env: Scope,
    source: Source,
}

impl NodeContext {
    pub fn new(env: Scope, source: Source) -> NodeContext {
        NodeContext { env, source }
    }
}

/// How many `Node`-to-`Node` steps (a `GetAttr`'s parent, a `Substitution`'s own
/// top-level expressions, a `ParameterNode`'s type/default, ...) a parsed expression
/// may nest before `check_nesting_depth` refuses it. Deliberately counts only genuine
/// parent/child steps between `Node`s, not every intermediate `JobListNode`/`JobNode`/
/// `CommandNode` wrapper layer a `Substitution`/`Closure` is built from -- those are
/// siblings-of-convenience in the grammar's own desugaring, not something a person
/// reading the script would call "another level of nesting" (a chain of a given
/// length -- `1+1+1+...`, since `+` desugars to repeated `.__add__` -- produces
/// noticeably more raw struct-nesting edges than this number, since each step through
/// those wrapper layers is itself a real edge in the type graph; only the edges this
/// walk actually increments on are counted).
///
/// This exists because every one of `compile()`'s own mutually-recursive functions
/// (`Node::compile`, `CommandNode::compile`, `JobNode::compile`, `JobListNode::compile`)
/// mirrors the raw tree's nesting 1:1 with no tail-call elimination, as does the
/// `Job`/`ValueDefinition` tree's own eval, and (separately, see
/// `crate::lang::validate::checks::job_output_type`'s own memoization) the validator's
/// first descent to the bottom of a chain before anything gets cached -- so a
/// sufficiently deep input overflows the Rust call stack and aborts the whole process
/// with no catchable error at all. 64 was measured to leave a large, comfortable
/// margin below where that overflow was actually observed to happen (a plain `+` chain
/// crashed somewhere under 200 terms, each contributing several raw nesting edges).
pub(crate) const MAX_NESTING_DEPTH: usize = 64;

/// Refuses a parsed script with a clean, catchable error the moment any expression in
/// it nests deeper than `MAX_NESTING_DEPTH` -- see that constant's own doc comment for
/// why this exists and exactly what "one level" means here. Must run once, on the raw,
/// freshly-parsed tree, before `JobListNode::compile` (or anything else that walks it
/// recursively) ever gets a chance to -- see `Parser::parse`, the only call site.
///
/// Safe to write as plain recursion, unlike everything it's protecting against: this
/// function checks the depth limit *before* making its own next recursive call, so its
/// own stack usage is always bounded by `MAX_NESTING_DEPTH`, never by the input.
pub(crate) fn check_nesting_depth(jobs: &JobListNode, source: &Source) -> CrushResult<()> {
    check_job_list_depth(jobs, 0, source)
}

fn check_job_list_depth(jobs: &JobListNode, depth: usize, source: &Source) -> CrushResult<()> {
    for job in &jobs.jobs {
        for command in &job.commands {
            for expr in &command.expressions {
                check_node_depth(expr, depth, source)?;
            }
        }
    }
    Ok(())
}

fn check_node_depth(node: &Node, depth: usize, source: &Source) -> CrushResult<()> {
    if depth > MAX_NESTING_DEPTH {
        return compile_error(
            format!(
                "Expression is nested more than {} levels deep.",
                MAX_NESTING_DEPTH
            ),
            &source.substring(node.location()),
        );
    }
    match node {
        Node::Glob(_)
        | Node::Identifier(_)
        | Node::Regex(_)
        | Node::String(_, _)
        | Node::File(_, _)
        | Node::Integer(_)
        | Node::Float(_)
        | Node::Duration(_) => Ok(()),
        Node::Assignment { target, value, .. } => {
            check_node_depth(target, depth + 1, source)?;
            check_node_depth(value, depth + 1, source)
        }
        Node::Unary(_, inner) => check_node_depth(inner, depth + 1, source),
        Node::GetItem(a, b) => {
            check_node_depth(a, depth + 1, source)?;
            check_node_depth(b, depth + 1, source)
        }
        Node::GetAttr(parent, _) => check_node_depth(parent, depth + 1, source),
        Node::Substitution(jobs) => check_job_list_depth(jobs, depth + 1, source),
        Node::Closure(params, jobs, _) => {
            if let Some(params) = params {
                for param in params {
                    check_parameter_depth(param, depth + 1, source)?;
                }
            }
            check_job_list_depth(jobs, depth + 1, source)
        }
        Node::Destructure(nodes, _) => {
            for n in nodes {
                check_node_depth(n, depth + 1, source)?;
            }
            Ok(())
        }
        Node::DictLiteral(pairs, _) => {
            for (k, v) in pairs {
                check_node_depth(k, depth + 1, source)?;
                check_node_depth(v, depth + 1, source)?;
            }
            Ok(())
        }
    }
}

fn check_parameter_depth(param: &ParameterNode, depth: usize, source: &Source) -> CrushResult<()> {
    match param {
        ParameterNode::Parameter {
            parameter_type,
            default,
            ..
        } => {
            if let Some(t) = parameter_type {
                check_node_depth(t, depth, source)?;
            }
            if let Some(d) = default {
                check_node_depth(d, depth, source)?;
            }
            Ok(())
        }
        ParameterNode::Named(_, ty, _) | ParameterNode::Unnamed(_, ty, _) => {
            if let Some(t) = ty {
                check_node_depth(t, depth, source)?;
            }
            Ok(())
        }
        ParameterNode::Meta(_, _) => Ok(()),
    }
}

#[derive(Clone, Debug)]
pub struct JobListNode {
    pub jobs: Vec<JobNode>,
    pub location: Location,
}

impl JobListNode {
    pub fn compile(&self, ctx: &NodeContext) -> CrushResult<Vec<Job>> {
        self.jobs.iter().map(|j| j.compile(ctx)).collect()
    }
}

impl From<JobNode> for JobListNode {
    fn from(job: JobNode) -> JobListNode {
        JobListNode {
            location: job.location,
            jobs: vec![job],
        }
    }
}

#[derive(Clone, Debug)]
pub struct JobNode {
    pub commands: Vec<CommandNode>,
    pub location: Location,
    /// True only for a job parsed with a trailing `&`. See `Job`'s own field of the
    /// same name in `crush-lang/src/job.rs` for why this needs to survive into the runtime
    /// job at all, rather than being inferred from what the last command looks like.
    pub is_background: bool,
}

impl JobNode {
    pub fn compile(&self, ctx: &NodeContext) -> CrushResult<Job> {
        Ok(Job::new(
            self.commands
                .iter()
                .map(|c| c.compile(ctx))
                .collect::<CrushResult<Vec<CommandInvocation>>>()?,
            ctx.source.substring(self.location),
            self.is_background,
        ))
    }
}

impl From<Node> for JobNode {
    fn from(node: Node) -> JobNode {
        let location = node.location();
        match node {
            Node::Substitution(mut s) if s.jobs.len() == 1 => s.jobs.remove(0),
            Node::Assignment { .. } => JobNode {
                commands: vec![CommandNode {
                    expressions: vec![node],
                    location,
                }],
                location,
                is_background: false,
            },
            _ => {
                let expressions = vec![Node::val(location), node];
                JobNode {
                    commands: vec![CommandNode {
                        expressions,
                        location,
                    }],
                    location,
                    is_background: false,
                }
            }
        }
    }
}

fn operator_function(
    op: &[&'static str],
    op_location: Location,
    l: Box<Node>,
    r: Box<Node>,
) -> Box<Node> {
    let location = op_location.union(l.location()).union(r.location());
    let cmd = attr(op, op_location);
    Box::from(Node::Substitution(
        JobNode {
            commands: vec![CommandNode {
                expressions: vec![cmd, *l, *r],
                location: location,
            }],
            location: location,
            is_background: false,
        }
        .into(),
    ))
}

pub fn operator_method(op: &'static str, op_location: Location, l: Box<Node>, r: Box<Node>) -> Box<Node> {
    let location = op_location.union(l.location()).union(r.location());
    let cmd = Node::GetAttr(l, TrackedString::new(op, op_location));
    Box::from(Node::Substitution(
        JobNode {
            commands: vec![CommandNode {
                expressions: vec![cmd, *r],
                location: location,
            }],
            location: location,
            is_background: false,
        }
        .into(),
    ))
}

pub fn unary_operator_method(op: &'static str, op_location: Location, n: Box<Node>) -> Box<Node> {
    let location = op_location.union(n.location());
    let cmd = Node::GetAttr(n, TrackedString::new(op, op_location));
    Box::from(Node::Substitution(
        JobNode {
            commands: vec![CommandNode {
                expressions: vec![cmd],
                location: location,
            }],
            location: location,
            is_background: false,
        }
        .into(),
    ))
}

pub fn negate(n: Box<Node>) -> Box<Node> {
    let location = n.location();
    let cmd = attr(&["global", "comp", "not"], location);
    Box::from(Node::Substitution(
        JobNode {
            commands: vec![CommandNode {
                expressions: vec![cmd, *n],
                location,
            }],
            location,
            is_background: false,
        }
        .into(),
    ))
}

pub fn expr_operator(iop: impl Into<TrackedString>, l: Box<Node>, r: Box<Node>) -> Box<Node> {
    let op = iop.into();
    match op.string.as_str() {
        "<" => operator_function(&["global", "comp", "lt"], op.location, l, r),
        "<=" => operator_function(&["global", "comp", "lte"], op.location, l, r),
        ">" => operator_function(&["global", "comp", "gt"], op.location, l, r),
        ">=" => operator_function(&["global", "comp", "gte"], op.location, l, r),
        "==" => operator_function(&["global", "comp", "eq"], op.location, l, r),
        "!=" => operator_function(&["global", "comp", "neq"], op.location, l, r),

        "and" => operator_function(&["global", "cond", "and"], op.location, l, r),
        "or" => operator_function(&["global", "cond", "or"], op.location, l, r),

        // Note that these operators reverse the arguments because the method exists on the second argument!
        "=~" => operator_method("__is__", op.location, r, l),
        "!~" => operator_method("__is_not__", op.location, r, l),

        _ => panic!("Unknown operator {}", &op.string),
    }
}

#[derive(Clone, Debug)]
pub struct CommandNode {
    pub expressions: Vec<Node>,
    pub location: Location,
}

impl CommandNode {
    pub fn compile(&self, ctx: &NodeContext) -> CrushResult<CommandInvocation> {
        if let Some(c) = self.expressions[0].compile_as_special_command(ctx)? {
            if self.expressions.len() == 1 {
                Ok(c)
            } else {
                compile_error("Stray arguments", &ctx.source)
            }
        } else {
            let cmd = self.expressions[0].compile_command(ctx)?;
            let arguments = self.expressions[1..]
                .iter()
                .map(|e| e.compile_argument(ctx))
                .collect::<CrushResult<Vec<ArgumentDefinition>>>()?;
            Ok(CommandInvocation::new(
                cmd.unnamed_value()?,
                cmd.source,
                arguments,
                &ctx.env,
            ))
        }
    }
}

fn propose_name(name: &TrackedString, v: ValueDefinition) -> ValueDefinition {
    match v {
        ValueDefinition::ClosureDefinition {
            signature,
            jobs,
            source,
            ..
        } => ValueDefinition::ClosureDefinition {
            name: Some(source.subtrackedstring(name)),
            signature,
            jobs,
            source,
        },
        _ => v,
    }
}

fn attr(parts: &[&'static str], location: Location) -> Node {
    let mut res = Node::Identifier(TrackedString::new(parts[0], location));
    for part in &parts[1..] {
        res = Node::GetAttr(Box::from(res), TrackedString::new(part, location));
    }
    res
}

fn home_as_string(user: &str) -> CrushResult<String> {
    Ok(home_dir_for_user(user)?
        .to_str()
        .ok_or("Bad home directory")?
        .to_string())
}

/// `pub(crate)` (rather than private) so `util::highlight` can resolve a `File`/
/// `QuotedFile` token's real path the same way `Node::File`'s own evaluation does above,
/// e.g. to check whether a bare `~/bin/mytool` used as a command actually exists.
pub(crate) fn expand_user(s: &str) -> CrushResult<String> {
    if !s.starts_with('~') {
        Ok(s.to_string())
    } else {
        let parts: Vec<&str> = s[1..].splitn(2, '/').collect();
        let home = if parts[0].len() > 0 {
            home_as_string(parts[0])
        } else {
            home_as_string(&get_current_username()?)
        };
        if parts.len() == 1 {
            home
        } else {
            home.map(|home| format!("{}/{}", home, parts[1]))
        }
    }
}
