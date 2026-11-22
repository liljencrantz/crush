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
