use crate::lang::ast::lexer::TokenizerMode::SkipComments;
use crate::lang::ast::token::Token;
use crate::lang::ast::lexer::LanguageMode;
use crate::lang::ast::node::TextLiteralStyle;
use crate::lang::ast::{CommandNode, JobListNode, JobNode, node::Node};
use crate::lang::command::{Command, Parameter};
use crate::lang::errors::{CrushResult, command_error, error};
use crate::lang::parser::Parser;
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueType};
use crate::util::escape::{unescape, unescape_raw};
use crate::util::glob::Glob;
use std::cmp::min;
use std::collections::HashSet;
use std::fmt::{Display, Formatter};
use std::ops::Deref;

pub enum CompletionCommand {
    Unknown,
    Known(Command),
}

impl Clone for CompletionCommand {
    fn clone(&self) -> Self {
        match self {
            CompletionCommand::Unknown => CompletionCommand::Unknown,
            CompletionCommand::Known(c) => CompletionCommand::Known(c.clone()),
        }
    }
}

#[derive(Clone)]
pub enum LastArgument {
    Unknown,
    Label(String),
    Field(String),
    Member(Value, String),
    /// A word typed as a path (`./x`, `~/x`, `a.b`), unescaped.
    File(String),
    QuotedString(String),
    Switch(String),
    Glob(String),
}

#[derive(Clone)]
pub enum PreviousArgumentValue {
    Value(Value),
    ValueType(ValueType),
}

#[derive(Clone)]
pub struct PreviousArgument {
    pub name: Option<String>,
    pub value: PreviousArgumentValue,
}

#[derive(Clone)]
pub struct PartialCommandResult {
    pub command: CompletionCommand,
    pub previous_arguments: Vec<PreviousArgument>,
    pub last_argument_name: Option<String>,
    pub last_argument: LastArgument,
    /// The bareword text of the command itself (e.g. `"git"`), when the command
    /// position is a plain, unquoted identifier -- `None` for anything else (a
    /// quoted string, a substitution, ...). Used to decide whether this invocation
    /// is worth asking an external completion source like `fish` about: that only
    /// makes sense for a plain name that might resolve to a real `$PATH` entry,
    /// never for something crush is already evaluating as an expression.
    pub command_name: Option<String>,
    /// The exact source text of this whole command invocation, from its own start
    /// through the cursor (e.g. `"git chec"` for `git chec<cursor>`) -- not just
    /// `command_name`, every argument typed so far too. A verbatim slice of the
    /// original completion line, taken once here rather than reconstructed from
    /// already-parsed arguments (lossy: an argument might be a crush value with no
    /// clean textual form) -- what a whole-command completion hook like `cmd`'s own
    /// (see `#[signature(..., complete = ...)]`/`CrushCommand::complete`) hands to
    /// an external completion engine such as `fish`, which has no notion of
    /// crush's own AST at all and just wants the raw text a real shell would have
    /// on its own command line at this point.
    pub command_line_so_far: String,
}

impl PartialCommandResult {
    pub fn last_argument_description(&self) -> Option<&Parameter> {
        if let CompletionCommand::Known(cmd) = &self.command {
            if let Some(name) = &self.last_argument_name {
                for arg in cmd.completion_data() {
                    if &arg.name == name {
                        return Some(arg);
                    }
                }
                None
            } else {
                if false && cmd.completion_data().len() == 1 {
                    Some(&cmd.completion_data()[0])
                } else {
                    let mut previous_named = HashSet::new();
                    let mut previous_unnamed = 0usize;

                    for arg in &self.previous_arguments {
                        match &arg.name {
                            Some(name) => {
                                previous_named.insert(name.clone());
                            }
                            None => previous_unnamed += 1,
                        }
                    }

                    let mut unnamed_used = 0usize;
                    for arg in cmd.completion_data() {
                        if arg.unnamed {
                            return Some(arg);
                        }
                        if previous_named.contains(arg.name.as_ref()) {
                            continue;
                        } else {
                            unnamed_used += 1;
                        }
                        if previous_unnamed < unnamed_used {
                            return Some(arg);
                        }
                    }

                    None
                }
            }
        } else {
            None
        }
    }

    pub fn last_argument_type(&self) -> ValueType {
        match self.last_argument_description() {
            None => ValueType::Any,
            Some(d) => d.value_type.clone(),
        }
    }

    pub fn last_argument_file_completion(&self) -> bool {
        match self.last_argument_description() {
            None => false,
            Some(d) => d.file_completion,
        }
    }

    pub fn last_argument_executable(&self) -> bool {
        match self.last_argument_description() {
            None => false,
            Some(d) => d.executable,
        }
    }

    pub fn last_argument_dirs_only(&self) -> bool {
        match self.last_argument_description() {
            None => false,
            Some(d) => d.dirs_only,
        }
    }
}

#[derive(Clone)]
pub enum ParseResult {
    Nothing,
    PartialLabel(String),
    PartialField(String),
    PartialMember(Value, String),
    PartialFile(String),
    PartialQuotedString(String),
    PartialArgument(PartialCommandResult),
}

impl Display for ParseResult {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseResult::Nothing => f.write_str("nothing"),
            ParseResult::PartialLabel(l) => {
                f.write_str("label ")?;
                f.write_str(l)
            }
            ParseResult::PartialField(l) => {
                f.write_str("field ")?;
                f.write_str(l)
            }
            ParseResult::PartialMember(_p, m) => {
                f.write_str("member ")?;
                f.write_str(m)
            }
            ParseResult::PartialFile(p) => {
                f.write_str("file ")?;
                f.write_str(p)
            }
            ParseResult::PartialQuotedString(s) => {
                f.write_str("string ")?;
                f.write_str(s)
            }
            ParseResult::PartialArgument(_a) => f.write_str("command"),
        }
    }
}

fn find_command_in_expression<'input>(
    exp: &Node,
    cursor: usize,
) -> CrushResult<Option<CommandNode>> {
    match exp {
        Node::Assignment { value, .. } => find_command_in_expression(value, cursor),

        Node::Substitution(jl) => {
            for j in &jl.jobs {
                if j.location.contains(cursor) {
                    return Ok(Some(find_command_in_job(j.clone(), cursor)?));
                }
            }
            Ok(None)
        }

        Node::Closure(_, joblist, _) => {
            if joblist.location.contains(cursor) {
                Ok(Some(find_command_in_job_list(joblist.clone(), cursor)?))
            } else {
                Ok(None)
            }
        }

        _ => Ok(None),
    }
}

fn find_command_in_command(ast: CommandNode, cursor: usize) -> CrushResult<CommandNode> {
    for exp in &ast.expressions {
        if let Some(res) = find_command_in_expression(exp, cursor)? {
            return Ok(res);
        }
    }
    Ok(ast)
}

fn find_command_in_job(job: JobNode, cursor: usize) -> CrushResult<CommandNode> {
    for cmd in &job.commands {
        if cmd.location.contains(cursor) {
            return find_command_in_command(cmd.clone(), cursor);
        }
    }
    Ok(job.commands.last().ok_or("Nothing to complete")?.clone())
}

/// A bare `(expr)` used as a command argument is desugared by the parser into a synthetic
/// two-expression command invoking the hidden `$global.types.val` builtin on `expr` (see
/// `Node::val`), so that e.g. `(1 + 1)` evaluates the expression and returns its value. That
/// desugaring reuses `expr`'s own source location for the synthetic `val` reference, which a
/// user-typed identifier never does, so it doubles as a reliable marker for detecting it here.
fn is_synthetic_val_wrapper(node: &Node) -> bool {
    match node {
        Node::GetAttr(parent, field) if field.string == "val" => match parent.as_ref() {
            Node::GetAttr(grandparent, field2) if field2.string == "types" => {
                matches!(grandparent.as_ref(), Node::Identifier(id) if id.string == "global")
            }
            _ => false,
        },
        _ => false,
    }
}

fn find_command_in_job_list(ast: JobListNode, cursor: usize) -> CrushResult<CommandNode> {
    for job in &ast.jobs {
        if job.location.contains(cursor) {
            return find_command_in_job(job.clone(), cursor);
        }
    }
    Ok(ast
        .jobs
        .last()
        .and_then(|j| j.commands.last().map(|c| c.clone()))
        .ok_or("Nothing to complete")?)
}

/// An unquoted word being completed, with its escapes (`\yXX` a raw byte, see the
/// language reference) resolved the way compiling it would, so that `broken\yff`
/// completes names starting with that raw byte. A word that doesn't unescape yet
/// (being typed, like a lone trailing `\y`) is matched as typed.
fn unescape_partial(s: &str) -> String {
    unescape_raw(s).unwrap_or_else(|_| s.to_string())
}

#[cfg(test)]
mod raw_byte_tests {
    use super::*;

    #[test]
    fn unescape_partial_resolves_raw_bytes() {
        assert_eq!(unescape_partial(r"broken\yff"), "broken\u{10FFFF}");
        // Not complete yet: matched as typed.
        assert_eq!(unescape_partial(r"broken\y"), r"broken\y");
        // A typed glob is unescaped the same way, so it matches the raw byte.
        let glob = Glob::new(&unescape_partial(r"broken\yff*"));
        assert!(glob.matches("broken\u{10FFFF}name"));
        assert!(!glob.matches("broken\u{10FFFE}name"));
    }
}

fn fetch_value(node: &Node, scope: &Scope, is_command: bool) -> CrushResult<Option<Value>> {
    match node {
        Node::Identifier(l) => scope.get(&l.string),

        // An earlier argument that doesn't unescape (`echo "\xff" <TAB>`) is simply not
        // known: completion degrades instead of failing.
        Node::String(s, TextLiteralStyle::Quoted) => Ok(unescape(&s.string).ok().map(Value::from)),

        Node::String(l, TextLiteralStyle::Unquoted) => {
            if is_command {
                scope.get(&l.string)
            } else {
                Ok(None)
            }
        }

        Node::GetAttr(n, l) => match fetch_value(n, scope, is_command)? {
            Some(parent) => parent.field(&l.string),
            None => Ok(None),
        },

        Node::Integer(s) => Ok(Some(Value::Integer(
            s.string.replace("_", "").parse::<i128>()?,
        ))),

        Node::Float(s) => Ok(Some(Value::Float(
            s.string.replace("_", "").parse::<f64>()?,
        ))),

        // Like a string, a duration or regex literal that doesn't parse (`echo 99999999999999999999h
        // <TAB>`, `echo ^(() <TAB>`) is simply not known: completion degrades instead.
        Node::Duration(s) => Ok(Node::parse_duration_literal(&s.string).ok().map(Value::Duration)),

        // Unescaped like `Node::compile` does, so `\yXX` in a typed glob is its raw byte.
        Node::Glob(f) => Ok(crate::util::glob::unescape_glob_literal(&f.string)
            .ok()
            .map(|s| Value::Glob(Glob::new(&s).into()))),

        Node::Regex(r) => Ok(crate::util::regex::regex_value(&r.string).ok()),

        // A parenthesized expression used as a `GetAttr`'s own receiver (`(1h).seconds`)
        // desugars to exactly the same synthetic `$global.types.val` wrapper
        // `is_synthetic_val_wrapper` already unwraps at the top level -- just reached
        // through `Node::Substitution` here instead of sitting at `cmd.expressions[0]`
        // directly, since a `GetAttr`'s parent is one bare `Node`, not a whole
        // `CommandNode`. Mirrors `Node::unwrap_val` in `ast/node.rs` (private to that
        // module, so not reusable directly) rather than actually running the inner
        // job: evaluating an arbitrary substitution for completion purposes would mean
        // executing arbitrary code just to offer a completion list, which nothing else
        // in this file does either. Without this, `fetch_value` fell through to the
        // catch-all below for every parenthesized literal receiver, and completion on
        // `(1h).s` failed outright with "Unknown value".
        Node::Substitution(jl) if jl.jobs.len() == 1 && jl.jobs[0].commands.len() == 1 => {
            let exprs = &jl.jobs[0].commands[0].expressions;
            if exprs.len() == 2 && is_synthetic_val_wrapper(&exprs[0]) {
                fetch_value(&exprs[1], scope, is_command)
            } else {
                Ok(None)
            }
        }

        _ => Ok(None),
    }
}

fn parse_command_node(node: &Node, scope: &Scope) -> CrushResult<CompletionCommand> {
    match fetch_value(node, scope, true)? {
        Some(Value::Command(command)) => Ok(CompletionCommand::Known(command)),
        Some(Value::Struct(struc)) => {
            match struc.get("__call__") {
                Some(Value::Command(command)) => Ok(CompletionCommand::Known(command)),
                _ => Ok(CompletionCommand::Unknown)
            }
        },
        _ => Ok(CompletionCommand::Unknown),
    }
}

fn parse_previous_argument(arg: &Node) -> PreviousArgument {
    match arg {
        Node::Assignment {
            target,
            operation,
            value,
            ..
        } => match (target.as_ref(), operation.as_str()) {
            (Node::String(name, TextLiteralStyle::Unquoted), "=") => {
                let inner = parse_previous_argument(value.as_ref());
                return PreviousArgument {
                    name: Some(name.string.to_string()),
                    value: inner.value,
                };
            }
            _ => {}
        },

        _ => {
            if let Some(value) = literal_value(arg) {
                return PreviousArgument { name: None, value: PreviousArgumentValue::Value(value) };
            }
        }
    }
    PreviousArgument {
        name: None,
        value: PreviousArgumentValue::ValueType(ValueType::Any),
    }
}

/// The value of a literal argument, evaluated the way `Node` evaluates it when it
/// isn't in command position: a quoted or unquoted string, an integer or a float.
/// `None` for anything that needs running or looking up.
fn literal_value(node: &Node) -> Option<Value> {
    match node {
        Node::String(t, TextLiteralStyle::Quoted) => unescape(&t.string).ok().map(Value::from),
        Node::String(t, TextLiteralStyle::Unquoted) => unescape_raw(&t.string).ok().map(Value::from),
        Node::Integer(t) => t.string.replace("_", "").parse::<i128>().ok().map(Value::Integer),
        Node::Float(t) => t.string.replace("_", "").parse::<f64>().ok().map(Value::Float),
        _ => None,
    }
}

/// `line` with every complete single-quoted span (`'...'`, reserved for future binary
/// literals, so never valid crush) that ends by `cursor` replaced by a bareword of the
/// same length in bytes: such a span is an error to run, but needn't stop completing the
/// rest of the line, where it is then just an unknown argument. A span still open at the
/// cursor (`ls 'ab<TAB>`) is left alone, so that line still fails to parse and gets no
/// completions: there is nothing valid to complete it to.
fn mask_single_quoted(parser: &Parser, line: &str, cursor: usize) -> String {
    let Ok(tokens) = parser.tokenize(line, LanguageMode::Command, SkipComments) else {
        return line.to_string();
    };
    let mut res = line.to_string();
    for token in tokens {
        if let Token::SingleQuoted(_, location) = token {
            if location.end <= cursor {
                res.replace_range(location.start..location.end, &"_".repeat(location.end - location.start));
            }
        }
    }
    res
}

pub fn parse(
    line: &str,
    cursor: usize,
    scope: &Scope,
    parser: &Parser,
) -> CrushResult<ParseResult> {
    Ok(parse_line(line, cursor, scope, parser)?.result)
}

/// What completing at a cursor position works on: the `ParseResult`, and where the word
/// being completed starts in the line, if one is (see `word_start`).
pub struct ParsedLine {
    pub result: ParseResult,
    pub word_start: Option<usize>,
}

/// `parse`, plus where the word being completed starts.
pub fn parse_line(
    line: &str,
    cursor: usize,
    scope: &Scope,
    parser: &Parser,
) -> CrushResult<ParsedLine> {
    // Clamped rather than trusted outright: reedline's own `Completer::complete`
    // can be called with a `cursor` that no longer matches `line` (e.g. a stale
    // completion request racing a buffer change) -- confirmed directly, a `cursor`
    // past an empty `line`'s own length crashed the whole interactive session with
    // an out-of-bounds slice panic. There's no real text past the end of `line`
    // either way, so clamping to `line.len()` is the correct reading, not a hack.
    let cursor = cursor.min(line.len());
    let ast = parser.ast(
        &mask_single_quoted(parser, &parser.close_command(&line[0..cursor])?, cursor),
        LanguageMode::Command,
    )?;

    if ast.jobs.len() == 0 {
        return Ok(ParsedLine { result: ParseResult::Nothing, word_start: None });
    }

    let cmd = find_command_in_job_list(ast, cursor)?;

    // Complete `(expr` the same way as `$(expr` and top-level `expr`, rather than as an
    // argument to the hidden `val` command it desugars to (see `is_synthetic_val_wrapper`).
    let cmd = if cmd.expressions.len() == 2 && is_synthetic_val_wrapper(&cmd.expressions[0]) {
        CommandNode {
            expressions: vec![cmd.expressions[1].clone()],
            location: cmd.location,
        }
    } else {
        cmd
    };

    let word_start = word_start(&cmd, cursor);
    Ok(ParsedLine { result: parse_command(cmd, line, cursor, scope)?, word_start })
}

/// Where the word the cursor is in starts in the line: the start of the expression of
/// `cmd` that holds the cursor (for `name=value`, of the name or the value), or the
/// cursor itself if it starts a new word. Taken from the parsed node rather than by
/// scanning the text back to whitespace, which would also take in whatever came right
/// before the word without a space: `$(`, `|`, `{`, `(`, `;`.
fn word_start(cmd: &CommandNode, cursor: usize) -> Option<usize> {
    let last = cmd.expressions.last()?;
    if !last.location().contains(cursor) {
        return Some(cursor);
    }
    let node = match last {
        Node::Assignment { target, value, .. } => {
            if target.location().contains(cursor) {
                target.as_ref()
            } else {
                value.as_ref()
            }
        }
        node => node,
    };
    Some(node.location().start.min(cursor))
}

/// The `ParseResult` for completing inside `cmd`, the command the cursor is in.
fn parse_command(cmd: CommandNode, line: &str, cursor: usize, scope: &Scope) -> CrushResult<ParseResult> {
    // Mirrors the two node shapes `fetch_value`/`parse_command_node` already treat
    // as "a command name" for scope-resolution purposes: `Node::Identifier` (a
    // `$`-prefixed-style reference) and a plain bareword command, which is lexed as
    // `Node::String(_, Unquoted)`, not `Node::Identifier` -- confirmed directly that
    // omitting the second arm here left `command_name` `None` for an entirely
    // ordinary bareword command like `git`, the single most common case this
    // exists for at all.
    let command_name = match cmd.expressions.first() {
        Some(Node::Identifier(name)) => Some(name.string.to_string()),
        Some(Node::String(name, TextLiteralStyle::Unquoted)) => Some(name.string.to_string()),
        _ => None,
    };
    // Clamped rather than trusted outright: an empty pipeline stage (e.g. completing
    // right after "a | ", where this command node has no expressions at all) can
    // report a `location.start` past `cursor`/the line's own length -- there's no
    // real text for this stage yet either way, so clamping to `cursor` correctly
    // yields an empty string rather than panicking on an out-of-bounds slice.
    let command_line_so_far = line[cmd.location.start.min(cursor)..cursor].to_string();

    match cmd.expressions.len() {
        0 => Ok(ParseResult::Nothing),
        1 => {
            let cmd = &cmd.expressions[0];
            if cmd.location().contains(cursor) {
                match cmd {
                    Node::Identifier(label) => {
                        Ok(ParseResult::PartialLabel(label.prefix(cursor).string.to_string()))
                    }

                    Node::String(string, TextLiteralStyle::Quoted) => Ok(
                        ParseResult::PartialQuotedString(string.prefix(cursor).string.to_string()),
                    ),

                    Node::String(label, TextLiteralStyle::Unquoted) => {
                        Ok(ParseResult::PartialField(unescape_partial(&label.prefix(cursor).string)))
                    }

                    Node::GetAttr(parent, field) => Ok(ParseResult::PartialMember(
                        fetch_value(parent, scope, true)?.ok_or("Unknown value")?,
                        field.prefix(cursor).string.to_string(),
                    )),

                    Node::Path(path) => Ok(ParseResult::PartialFile(unescape_partial(&path.string))),

                    Node::GetItem(_, _) => {
                        panic!("AAA");
                    }

                    _ => error(format!(
                        "Can't extract command to complete. Unknown node type {}",
                        cmd.type_name()
                    )),
                }
            } else {
                Ok(ParseResult::PartialArgument(PartialCommandResult {
                    command: parse_command_node(cmd, scope)?,
                    previous_arguments: vec![],
                    last_argument: LastArgument::Unknown,
                    last_argument_name: None,
                    command_name,
                    command_line_so_far: command_line_so_far.clone(),
                }))
            }
        }
        _ => {
            let c = parse_command_node(&cmd.expressions[0], scope)?;

            // With whitespace between the last argument and the cursor, that argument
            // is finished: it's a previous argument, and a new one starts at the cursor.
            if !cmd.expressions.last().unwrap().location().contains(cursor) {
                return Ok(ParseResult::PartialArgument(PartialCommandResult {
                    command: c,
                    previous_arguments: cmd.expressions[1..]
                        .iter()
                        .map(|arg| parse_previous_argument(arg))
                        .collect(),
                    last_argument: LastArgument::Unknown,
                    last_argument_name: None,
                    command_name,
                    command_line_so_far,
                }));
            }

            let previous_arguments = cmd.expressions[1..(cmd.expressions.len() - 1)]
                .iter()
                .map(|arg| parse_previous_argument(arg))
                .collect::<Vec<_>>();
            let (arg, last_argument_name, argument_complete) =
                if let Node::Assignment { target, value, .. } = cmd.expressions.last().unwrap() {
                    if target.location().contains(cursor) {
                        (Box::from(target.prefix(cursor)?), None, true)
                    } else {
                        // The name is a bare word: in command mode, an unquoted string.
                        match target.as_ref() {
                            Node::Identifier(name) | Node::String(name, TextLiteralStyle::Unquoted) => {
                                (value.clone(), Some(name.string.to_string()), false)
                            }
                            _ => (value.clone(), None, false),
                        }
                    }
                } else {
                    (
                        Box::from(cmd.expressions.last().unwrap().clone()),
                        None,
                        false,
                    )
                };

            if argument_complete {
                match arg.deref() {
                    Node::String(l, TextLiteralStyle::Unquoted) => {
                        let substring =
                            &l.string[0..min(l.string.len(), cursor - l.location.start)];
                        Ok(ParseResult::PartialArgument(PartialCommandResult {
                            command: c,
                            previous_arguments,
                            last_argument: LastArgument::Switch(substring.to_string()),
                            last_argument_name,
                            command_name: command_name.clone(),
                            command_line_so_far: command_line_so_far.clone(),
                        }))
                    }

                    _ => command_error(format!("Invalid argument name {}", arg.type_name())),
                }
            } else {
                if arg.location().contains(cursor) {
                    match arg.as_ref() {
                        Node::Identifier(l) => {
                            Ok(ParseResult::PartialArgument(PartialCommandResult {
                                command: c,
                                previous_arguments,
                                last_argument: LastArgument::Label(l.string.to_string()),
                                last_argument_name,
                                command_name: command_name.clone(),
                                command_line_so_far: command_line_so_far.clone(),
                            }))
                        }

                        Node::String(l, TextLiteralStyle::Unquoted) => {
                            Ok(ParseResult::PartialArgument(PartialCommandResult {
                                command: c,
                                previous_arguments,
                                last_argument: LastArgument::Field(unescape_partial(&l.string)),
                                last_argument_name,
                                command_name: command_name.clone(),
                                command_line_so_far: command_line_so_far.clone(),
                            }))
                        }

                        Node::GetAttr(parent, field) => {
                            Ok(ParseResult::PartialArgument(PartialCommandResult {
                                command: c,
                                previous_arguments,
                                last_argument: LastArgument::Member(
                                    fetch_value(parent, scope, false)?.ok_or("unknown value")?,
                                    field.prefix(cursor).string.to_string(),
                                ),
                                last_argument_name,
                                command_name: command_name.clone(),
                                command_line_so_far: command_line_so_far.clone(),
                            }))
                        }

                        Node::Path(path) => {
                            Ok(ParseResult::PartialArgument(PartialCommandResult {
                                command: c,
                                previous_arguments,
                                last_argument: LastArgument::File(unescape_partial(&path.string)),
                                last_argument_name,
                                command_name: command_name.clone(),
                                command_line_so_far: command_line_so_far.clone(),
                            }))
                        }

                        Node::String(s, TextLiteralStyle::Quoted) => {
                            Ok(ParseResult::PartialArgument(PartialCommandResult {
                                command: c,
                                previous_arguments,
                                last_argument: LastArgument::QuotedString(unescape(&s.string)?),
                                last_argument_name,
                                command_name: command_name.clone(),
                                command_line_so_far: command_line_so_far.clone(),
                            }))
                        }

                        Node::Glob(s) => Ok(ParseResult::PartialArgument(PartialCommandResult {
                            command: c,
                            previous_arguments,
                            last_argument: LastArgument::Glob(unescape_partial(&s.string)),
                            last_argument_name,
                            command_name: command_name.clone(),
                            command_line_so_far: command_line_so_far.clone(),
                        })),

                        _ => error(format!(
                            "Can't extract argument to complete. Node type {}.",
                            arg.type_name()
                        )),
                    }
                } else {
                    Ok(ParseResult::PartialArgument(PartialCommandResult {
                        command: c,
                        previous_arguments,
                        last_argument: LastArgument::Unknown,
                        last_argument_name,
                        command_name: command_name.clone(),
                        command_line_so_far: command_line_so_far.clone(),
                    }))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::ast::lexer::Lexer;
    use crate::lang::ast::lexer::TokenizerMode::SkipComments;
    use crate::lang::ast::location::Location;
    use crate::lang::parser::lalrparser;

    fn ast(s: &str) -> CrushResult<JobListNode> {
        let lexer = Lexer::new(s, LanguageMode::Command, SkipComments);
        Ok(lalrparser::JobListParser::new().parse(lexer)?)
    }

    #[test]
    fn find_command_in_substitution_test() {
        let ast = ast("a (b)").unwrap();
        let cmd = find_command_in_job_list(ast, 4).unwrap();
        assert_eq!(cmd.location, Location::new(3, 4))
    }

    #[test]
    fn find_command_in_closure_test() {
        let ast = ast("a {b}").unwrap();
        let cmd = find_command_in_job_list(ast, 4).unwrap();
        assert_eq!(cmd.location, Location::new(3, 4))
    }

    #[test]
    fn find_command_in_complicated_mess_test() {
        let ast = ast("a | b {$c.d $(e $f=g) h=$(i j)}").unwrap();
        let cmd = find_command_in_job_list(ast, 29).unwrap();
        assert_eq!(cmd.location, Location::new(26, 29))
    }

    #[test]
    fn find_command_in_operator() {
        let ast = ast("ps | where {(cpu == $(max_))}").unwrap();
        let cmd = find_command_in_job_list(ast, 26).unwrap();
        assert_eq!(cmd.location, Location::new(22, 26))
    }

    /// After a finished argument and a space, that argument is a previous argument
    /// and the new word belongs to no parameter yet. The bug was dropping it, so the
    /// new word was mapped to the parameter it had already filled (after
    /// `$test.shape mode=integer `, Tab offered `mode`'s values again).
    #[test]
    fn a_finished_argument_before_the_cursor_is_a_previous_argument() {
        let line = "$io.echo foo=bar ";
        let scope = Scope::create_root();
        match parse(line, line.len(), &scope, &Parser::new()).unwrap() {
            ParseResult::PartialArgument(r) => {
                assert_eq!(r.previous_arguments.len(), 1);
                assert_eq!(r.previous_arguments[0].name.as_deref(), Some("foo"));
                assert_eq!(r.last_argument_name, None);
                assert!(matches!(r.last_argument, LastArgument::Unknown));
            }
            _ => panic!("expected a partial argument"),
        }
    }

    #[test]
    fn finished_positional_arguments_before_the_cursor_are_previous_arguments() {
        let args = previous_arguments("$io.echo a b ");
        assert_eq!(args.len(), 2);
        assert!(known_value(&args[1]) == Value::from("b"));
    }

    fn previous_arguments(line: &str) -> Vec<PreviousArgument> {
        let scope = Scope::create_root();
        match parse(line, line.len(), &scope, &Parser::new()).unwrap() {
            ParseResult::PartialArgument(r) => r.previous_arguments,
            _ => panic!("expected a partial argument"),
        }
    }

    fn known_value(arg: &PreviousArgument) -> Value {
        match &arg.value {
            PreviousArgumentValue::Value(v) => v.clone(),
            PreviousArgumentValue::ValueType(t) => panic!("expected a value, got type {}", t),
        }
    }

    #[test]
    fn literal_previous_arguments_are_values() {
        let args = previous_arguments("$io.echo x=\"a\\n\" n=3 f=1.5 b=word \"pos\" $y z");
        assert_eq!(args.len(), 6);
        assert_eq!(args[0].name.as_deref(), Some("x"));
        assert!(known_value(&args[0]) == Value::from("a\n"));
        assert_eq!(args[1].name.as_deref(), Some("n"));
        assert!(known_value(&args[1]) == Value::Integer(3));
        assert!(known_value(&args[2]) == Value::Float(1.5));
        assert!(known_value(&args[3]) == Value::from("word"));
        assert_eq!(args[4].name, None);
        assert!(known_value(&args[4]) == Value::from("pos"));
        assert!(matches!(args[5].value, PreviousArgumentValue::ValueType(_)));
    }
}
