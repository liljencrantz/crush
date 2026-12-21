use crate::lang::any_sequence::AnySequence;
use crate::lang::any_str::AnyStr;
use crate::lang::argument::{ArgumentValue, SwitchStyle, ValidationArgument};
use crate::lang::ast::source::{Source, SourceType};
use crate::lang::ast::expand_user;
use crate::lang::ast::lexer::is_keyword;
use crate::lang::ast::node::TextLiteralStyle;
use crate::lang::ast::node::TextLiteralStyle::{Quoted, Unquoted};
use crate::lang::command::Parameter;
use crate::util::escape::escape_raw_bytes;
use crate::lang::command_invocation::is_runnable_as_command;
use crate::lang::command_invocation::resolve_external_command;
use crate::lang::completion::parse::{
    CompletionCommand, LastArgument, ParseResult, ParsedLine, PartialCommandResult, PreviousArgumentValue, parse_line,
};
use crate::lang::errors::CrushResult;
use crate::lang::help::Help;
use crate::lang::helper::protocol::Candidate;
use crate::lang::parser::Parser;
/**
  Main entry point for tab completion code
*/
use crate::lang::state::scope::Scope;
use crate::lang::value::value_type::ValueTypeExt;
use crate::lang::value::{Value, ValueType};
use crate::util::directory_lister::DirectoryLister;
use crate::util::escape::{escape, escape_unquoted_word, escape_without_quotes};
use crate::util::file::cwd;
use crate::util::glob::Glob;
use nix::NixPath;
use std::collections::HashSet;
use std::ops::Deref;
use std::path::PathBuf;

pub mod parse;

pub struct Completion {
    completion: String,
    display: String,
    position: usize,
    /// A one-line explanation of this candidate, shown alongside it where the
    /// editor has room for one (e.g. reedline's description menu) -- `None` for
    /// every completion source that has nothing to say beyond the candidate text
    /// itself. Populated from whatever each source's own natural source of
    /// documentation is: a fish completion script's own description column for an
    /// external command's arguments (see `fish_complete_cmd` in
    /// `builtins/control/cmd.rs`), a builtin command's `short_help()` for a
    /// command-name/namespace candidate, or a `Parameter`'s own `description` for
    /// a named-argument/option candidate.
    description: Option<String>,
    /// How many bytes of the line right before `position` this completion replaces --
    /// usually none: most completions only append to what was typed. A completed file
    /// name that has to be written differently from how its start was typed (quoted, or
    /// with a `./` in front) replaces the whole word typed so far instead.
    replaced: usize,
}

impl Completion {
    pub fn new(
        completion: impl Into<String>,
        display: impl Into<String>,
        position: usize,
    ) -> Completion {
        Completion {
            completion: completion.into(),
            display: display.into(),
            position,
            description: None,
            replaced: 0,
        }
    }

    /// The same completion, replacing the `replaced` bytes of the line right before its
    /// position (the word typed so far) instead of only inserting after them.
    pub fn replacing(mut self, replaced: usize) -> Completion {
        self.replaced = replaced;
        self
    }

    /// How many bytes right before the cursor this completion replaces: see `replacing`.
    pub fn replaced(&self) -> usize {
        self.replaced
    }

    /// Attaches a description to this completion -- see the field's own doc
    /// comment for what each completion source actually has available to put
    /// here. Takes `self` by value so it reads as a suffix on the `Completion::new`
    /// call at each of the few sites that have a description to attach, rather
    /// than needing every other call site (the overwhelming majority, which have
    /// nothing to say) to pass an explicit `None`.
    pub fn with_description(mut self, description: impl Into<String>) -> Completion {
        self.description = Some(description.into());
        self
    }

    pub fn complete(&self, line: &str) -> String {
        let mut res = line.to_string();
        res.replace_range(self.position - self.replaced..self.position, &self.completion);
        res
    }

    pub fn display(&self) -> &str {
        &self.display
    }

    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    pub fn replacement(&self) -> &str {
        &self.completion
    }
}

fn is_or_has_type(value: &Value, pattern: &ValueType, max_depth: i8) -> bool {
    if pattern.is(value) {
        return true;
    }
    has_type(value, pattern, max_depth)
}

fn has_type(value: &Value, pattern: &ValueType, max_depth: i8) -> bool {
    if max_depth <= 0 {
        return false;
    }
    for name in &value.fields() {
        if value
            .field(name)
            .map(|opt| {
                opt.map(|val| is_or_has_type(&val, pattern, max_depth - 1))
                    .unwrap_or(false)
            })
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

fn completion_suffix(
    maybe_scope: CrushResult<Option<Value>>,
    t: &ValueType,
    allow_dot_chain: bool,
) -> &'static str {
    match t {
        // A completed name that itself resolves to a namespace (`Value::Scope`)
        // invites completing straight into a member of it -- but only with `.` when
        // `allow_dot_chain` says the completed text is (or already is part of) a
        // `$`-rooted reference: a bare (no `$`) namespace name can't be dot-chained
        // into a command the way `$name.member` can (see the dot_member_operator.crush
        // test for why -- it'd be ambiguous with a real external command like
        // `backup.sh`). A bare namespace name is still a complete, valid reference on
        // its own (running it just lists its members), so a plain space -- never
        // wrong, just not inviting the chain -- is the fallback for that case.
        ValueType::Any => match maybe_scope {
            Ok(Some(Value::Scope(_))) => {
                if allow_dot_chain { "." } else { " " }
            }
            Ok(Some(Value::Empty))
            | Ok(Some(Value::Bool(_)))
            | Ok(Some(Value::String(_)))
            | Ok(Some(Value::Command(_))) => " ",
            _ => "",
        },

        target_type => match maybe_scope {
            Ok(Some(completion_target)) => {
                if target_type.is_compatible_with(&completion_target.value_type()) {
                    if has_type(&completion_target, target_type, 8) {
                        ""
                    } else {
                        " "
                    }
                } else if allow_dot_chain {
                    // Same reasoning as the `Value::Scope` case above, just for any
                    // other member-having value (e.g. a struct) found while looking
                    // for something of `target_type` nested inside it: a `$`-rooted
                    // reference can safely be dot-chained into that member.
                    "."
                } else {
                    // This name doesn't directly have the target type, but a bare
                    // (no `$`) reference to it can't be dot-chained into a member
                    // that might, so a plain space -- a complete, valid reference
                    // either way -- is the suggestion that's never wrong.
                    " "
                }
            }
            _ => "",
        },
    }
}

fn prefix_match(prefix: &str, whole: &str) -> bool {
    if prefix.is_empty() && whole.starts_with('_') {
        return false;
    }
    whole.starts_with(prefix)
}

/// A one-line description for a completion candidate that resolved to this value,
/// or `None` if `value` is just ordinary data (a string, a number, a list, ...) --
/// `Value`'s own blanket `Help` impl would still answer `short_help()` for those
/// (falling back to the *type*'s own generic help text, e.g. "A 128-bit signed
/// integer"), but that's a description of the type, not of this specific
/// candidate, and would be noise on every plain variable completion rather than
/// useful. Scoped to the cases that actually carry their own real documentation:
/// a command (builtin or closure), a namespace/scope, a type, or a struct.
fn value_description(value: &Value) -> Option<String> {
    match value {
        Value::Command(_) | Value::Scope(_) | Value::Type(_) | Value::Struct(_) => {
            Some(value.short_help())
        }
        _ => None,
    }
}

fn complete_label(
    value: Value,
    prefix: &str,
    t: &ValueType,
    allow_dot_chain: bool,
    cursor: usize,
    out: &mut Vec<Completion>,
) -> CrushResult<()> {
    out.append(
        &mut value
            .fields()
            .iter()
            .filter(|k| prefix_match(prefix, k))
            .filter(|k| {
                value
                    .field(*k)
                    .map(|opt| opt.map(|val| is_or_has_type(&val, t, 4)).unwrap_or(false))
                    .unwrap_or(false)
            })
            .map(|k| {
                let completion = Completion::new(
                    format!(
                        "{}{}",
                        &k[prefix.len()..],
                        completion_suffix(value.field(k), t, allow_dot_chain)
                    ),
                    k.to_string(),
                    cursor,
                );
                match value.field(k).ok().flatten().and_then(|v| value_description(&v)) {
                    Some(d) => completion.with_description(d),
                    None => completion,
                }
            })
            .collect(),
    );
    Ok(())
}

/// Every runnable `$PATH` entry (see `is_runnable_as_command`) whose name starts with
/// `prefix`, from every directory listed in `path_env` (a `:`-separated `$PATH`-shaped
/// string, e.g. `"/usr/bin:/usr/local/bin"`). Listed through `lister` -- the same
/// injectable `DirectoryLister` regular file completion already uses -- rather than
/// reading the real filesystem directly, so a test using `FakeDirectoryLister` (which
/// errors on any path it wasn't explicitly told about) never sees real, machine-specific
/// `$PATH` entries leak into its expected completion list. `path_env` is likewise a
/// plain argument rather than a real `$PATH` read, for the same reason --
/// `complete_external_commands` below is what reads the real one.
///
/// A name found in more than one directory (a common case: PATH generally has several
/// `bin` directories, and the same tool can exist in more than one) is only offered
/// once, matching how a shell would only ever run the first match.
fn complete_path_entries(
    lister: &impl DirectoryLister,
    path_env: &str,
    prefix: &str,
    cursor: usize,
    out: &mut Vec<Completion>,
) {
    let mut seen = HashSet::new();
    let mut matches = Vec::new();
    for dir in path_env.split(':') {
        if dir.is_empty() {
            continue;
        }
        let Ok(entries) = lister.list(pua_escape::to_path_buf(dir)) else {
            continue;
        };
        for entry in entries {
            let name = pua_escape::from_os_str(entry.name.as_os_str());
            let name: &str = &name;
            if !prefix_match(prefix, name) || !seen.insert(name.to_string()) {
                continue;
            }
            if !is_runnable_as_command(&entry.full_path) {
                continue;
            }
            matches.push(name.to_string());
        }
    }
    // One batched lookup covering every candidate at once -- see
    // `util::whatis`'s own doc comment -- rather than one external-process
    // call per candidate, which would scale badly for a short prefix with
    // many `$PATH` matches (e.g. a single-letter prefix easily matching
    // dozens of entries).
    let descriptions = crate::util::whatis::describe_commands(prefix, &matches);
    for name in matches {
        let completion = Completion::new(format!("{} ", escape_raw_bytes(&name[prefix.len()..])), name.clone(), cursor);
        out.push(match descriptions.get(&name) {
            Some(d) => completion.with_description(d.clone()),
            None => completion,
        });
    }
}

/// Command-position completion's own external-command source: every runnable entry on
/// the real `$PATH`, matching `prefix`. Complements `complete_label`, which only knows
/// about names declared in the crush scope tree (builtins, session variables, ...) --
/// without this, a script or tool that's only ever invoked as a bare external command
/// (never wrapped in a crush builtin) never completed at all.
fn complete_external_commands(
    lister: &impl DirectoryLister,
    prefix: &str,
    cursor: usize,
    out: &mut Vec<Completion>,
) -> CrushResult<()> {
    let path_env = crate::util::env::get("PATH").unwrap_or_default();
    complete_path_entries(lister, &path_env, prefix, cursor, out);
    Ok(())
}

/// How a completed file name is written into the line.
#[derive(Clone, Copy)]
struct FileCompletionStyle {
    /// Whether the name is being typed inside a double-quoted string, which a
    /// completed file name then closes.
    quoted: TextLiteralStyle,
    /// Only offer directories.
    dirs_only: bool,
    /// The argument names a program to run (`cmd`'s command): a file in the current
    /// directory is written `./name`, since a name without a `/` would be looked up on
    /// `$PATH` instead.
    executable: bool,
    /// The length, as written in the line, of the word typed so far, if known: needed
    /// to rewrite that word rather than only append to it (to quote it, or to put `./`
    /// in front of it).
    typed: Option<usize>,
}

/// `prefix` is the (unescaped) text typed so far; a raw byte in it (a reserved
/// character, see the `pua-escape` crate) stands for that byte of the path.
fn complete_file(
    lister: &impl DirectoryLister,
    prefix: &str,
    style: FileCompletionStyle,
    cursor: usize,
    out: &mut Vec<Completion>,
) -> CrushResult<()> {
    let FileCompletionStyle { quoted, dirs_only, executable, typed } = style;
    let prefix = pua_escape::to_path_buf(prefix);
    // Expand a leading `~`/`~user` into the real home directory for the purposes of
    // finding which directory to actually list -- `lister.list("~")` would otherwise
    // just look for a literal directory named `~`, which doesn't exist, so e.g. `~/D`
    // silently completed nothing at all. Only affects which directory gets read:
    // `prefix_str` below (the part matched against each entry's name, and the part of
    // the completion text it replaces) is still taken from the original, unexpanded
    // prefix, so a completion for `~/D` still inserts `~/Documents/`, not the expanded
    // absolute path.
    let prefix_string = pua_escape::from_path(&prefix).into_owned();
    let expanded_prefix = if prefix_string.starts_with('~') {
        expand_user(&prefix_string)
            .map(|s| pua_escape::to_path_buf(&s))
            .unwrap_or_else(|_| prefix.clone())
    } else {
        prefix.clone()
    };
    let last_component = prefix
        .components()
        .last()
        .map(|p| pua_escape::from_os_str(p.as_os_str()).into_owned())
        .unwrap_or_default();
    let (prefix_str, parent) = if prefix.is_empty() {
        ("", PathBuf::from("."))
    } else if prefix_string.ends_with('/') {
        ("", expanded_prefix)
    } else {
        (
            last_component.as_str(),
            expanded_prefix
                .parent()
                .map(|p| p.to_path_buf())
                .map(|p| if p.is_empty() { PathBuf::from(".") } else { p })
                .unwrap_or(PathBuf::from("/")),
        )
    };
    // A program in the current directory typed without any `/` (`foo.s`) is rewritten
    // as `./foo.sh` -- only possible when the typed word's length is known.
    let local_program = executable && !prefix_string.contains('/') && !prefix_string.starts_with('~');
    if let Ok(dirs) = lister.list(parent) {
        out.append(
            &mut dirs
                .map(|k| (pua_escape::from_os_str(k.name.as_os_str()).into_owned(), k))
                .filter(|(name, _)| name.starts_with(prefix_str))
                .filter(|(_, k)| !dirs_only || k.is_directory)
                .map(|(name, k)| {
                    let rest = &name[prefix_str.len()..];
                    let completion = match (quoted, typed) {
                        // In a quoted string, a quote or backslash is escaped, and a
                        // raw byte written as `\yXX`.
                        (TextLiteralStyle::Quoted, Some(typed)) if local_program && !k.is_directory => {
                            Completion::new(format!("\"./{}\" ", escape_without_quotes(&name)), name.clone(), cursor)
                                .replacing(typed)
                        }
                        (TextLiteralStyle::Quoted, _) => Completion::new(
                            format!("{}{}", escape_without_quotes(rest), if k.is_directory { "/" } else { "\" " }),
                            name.clone(),
                            cursor,
                        ),
                        (TextLiteralStyle::Unquoted, typed) => {
                            let suffix = if k.is_directory { "/" } else { " " };
                            match (escape_unquoted_word(&name, false), typed) {
                                (Some(whole), Some(typed)) if local_program && !k.is_directory => {
                                    Completion::new(format!("./{}{}", whole, suffix), name.clone(), cursor)
                                        .replacing(typed)
                                }
                                _ => match (escape_unquoted_word(rest, prefix_string.is_empty()), typed) {
                                    (Some(rest), _) => {
                                        Completion::new(format!("{}{}", rest, suffix), name.clone(), cursor)
                                    }
                                    // A name an unquoted word can't hold (one with a `*`, say)
                                    // is written as a quoted string instead, replacing the
                                    // word typed so far -- unless it starts with a `~`, which
                                    // a quoted string wouldn't expand.
                                    (None, Some(typed)) if !prefix_string.starts_with('~') => {
                                        let program = if local_program && !k.is_directory { "./" } else { "" };
                                        Completion::new(
                                            format!(
                                                "\"{}{}{}{}",
                                                program,
                                                escape_without_quotes(&prefix_string),
                                                escape_without_quotes(rest),
                                                if k.is_directory { "/" } else { "\" " },
                                            ),
                                            name.clone(),
                                            cursor,
                                        )
                                        .replacing(typed)
                                    }
                                    (None, _) => Completion::new(
                                        format!("{}{}", escape_raw_bytes(rest), suffix),
                                        name.clone(),
                                        cursor,
                                    ),
                                },
                            }
                        }
                    };
                    completion
                })
                .collect(),
        );
    }
    Ok(())
}

fn complete_argument_name(
    arguments: &[Parameter],
    prefix: &str,
    cursor: usize,
    out: &mut Vec<Completion>,
    is_switch: bool,
) -> CrushResult<()> {
    out.append(
        &mut arguments
            .iter()
            .filter(|a| prefix_match(prefix, a.name.as_ref()))
            .map(|a| {
                let completion = Completion::new(
                    format!(
                        "{}{}",
                        &a.name[prefix.len()..],
                        if is_switch { " " } else { "=" }
                    ),
                    a.name.to_string(),
                    cursor,
                );
                match &a.description {
                    Some(d) => completion.with_description(d.to_string()),
                    None => completion,
                }
            })
            .collect(),
    );
    Ok(())
}

/// Whether `s` can be written as a bare, unquoted word and still read back as the
/// same string. Deliberately conservative: a name-like word that isn't a keyword.
fn is_bareword(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_') && !is_keyword(s)
}

/// Turns candidate values for the word being completed into completions, filtered by
/// what has been typed of that word so far: a quoted string prefix (`"M`), an
/// unquoted one (`M`), or nothing yet. Crush does the quoting, escaping and trailing
/// space. Only string candidates are offered; an unquoted prefix only gets candidates
/// that can be written unquoted, since the already typed part can't be quoted.
fn complete_candidate_values(
    candidates: &[Candidate],
    parse_result: &PartialCommandResult,
    cursor: usize,
    res: &mut Vec<Completion>,
) {
    for candidate in candidates {
        let Value::String(full) = &candidate.value else {
            continue;
        };
        let completion = match &parse_result.last_argument {
            LastArgument::QuotedString(prefix) if prefix_match(prefix, full) => Completion::new(
                format!("{}\" ", escape_without_quotes(&full[prefix.len()..])),
                full.deref(),
                cursor,
            ),
            LastArgument::Field(prefix) if prefix_match(prefix, full) && is_bareword(full) => {
                Completion::new(format!("{} ", &full[prefix.len()..]), full.deref(), cursor)
            }
            LastArgument::Unknown if prefix_match("", full) => {
                let text = if is_bareword(full) { full.to_string() } else { escape(full) };
                Completion::new(format!("{} ", text), full.deref(), cursor)
            }
            _ => continue,
        };
        res.push(match &candidate.description {
            Some(d) => completion.with_description(d.clone()),
            None => completion,
        });
    }
}

fn complete_argument_description(
    argument_description: &Parameter,
    parse_result: &PartialCommandResult,
    cursor: usize,
    scope: &Scope,
    use_allowed: bool,
    res: &mut Vec<Completion>,
) -> CrushResult<()> {
    if use_allowed {
        if let Some(allowed) = &argument_description.allowed {
            let candidates = allowed
                .iter()
                .map(|value| Candidate { value: value.clone(), description: None })
                .collect::<Vec<_>>();
            complete_candidate_values(&candidates, parse_result, cursor, res);
        }
    }
    if let Some(cmd) = &argument_description.complete {
        cmd(&parse_result, cursor, scope, res)?;
    }
    Ok(())
}

/// Asks a known command for its own candidates for the word being completed (see
/// `CrushCommand::custom_completions`), for the kinds of word a value can be
/// completed in: nothing typed yet, an unquoted word, or a quoted string.
fn custom_completions(parse_result: &PartialCommandResult) -> Option<Vec<Candidate>> {
    let CompletionCommand::Known(cmd) = &parse_result.command else {
        return None;
    };
    let prefix = match &parse_result.last_argument {
        LastArgument::Unknown => "",
        LastArgument::Field(prefix) | LastArgument::QuotedString(prefix) => prefix.as_str(),
        _ => return None,
    };
    let parameter = parse_result
        .last_argument_name
        .clone()
        .or_else(|| parse_result.last_argument_description().map(|p| p.name.to_string()));
    let source = Source::new(SourceType::Input, "");
    let arguments = parse_result
        .previous_arguments
        .iter()
        .map(|arg| ValidationArgument {
            argument_type: arg.name.clone(),
            switch_style: SwitchStyle::None,
            value: match &arg.value {
                PreviousArgumentValue::Value(v) => ArgumentValue::Value(v.clone()),
                PreviousArgumentValue::ValueType(_) => ArgumentValue::Unknown,
            },
            source: source.clone(),
        })
        .collect::<Vec<_>>();
    cmd.custom_completions(parameter.as_deref(), prefix, &arguments)
}

/// Looks up `cmd`'s own whole-command completion hook (see `CrushCommand::complete`
/// and `fish_complete_cmd` in `builtins/control/cmd.rs`) and runs it, once the
/// bareword currently being completed (`parse_result.command_name`) actually
/// resolves as a real `$PATH` executable -- never for a genuine typo, which
/// `resolve_external_command` returning `None` rules out before ever reaching
/// `cmd`'s own hook. Covers both an explicit `cmd git chec` and the far more common
/// bare `git chec`, since crush itself rewrites the latter into the former before
/// ever running it (see `command_invocation.rs`'s `try_external_command`'s own
/// `external_command` helper) -- completion now mirrors that same equivalence,
/// without needing to actually reconstruct a `cmd`-prefixed `PartialCommandResult`:
/// `cmd`'s hook only needs `parse_result.command_line_so_far`/`.last_argument`,
/// already the raw text of the real invocation either way.
fn complete_via_external_command_hook(
    parse_result: &PartialCommandResult,
    cursor: usize,
    scope: &Scope,
    res: &mut Vec<Completion>,
) -> CrushResult<()> {
    let Some(name) = &parse_result.command_name else {
        return Ok(());
    };
    if resolve_external_command(name)?.is_none() {
        return Ok(());
    }
    let cmd_command = scope.global_static_cmd({
        static PATH: [AnyStr; 3] = [
            AnyStr::Borrowed("global"),
            AnyStr::Borrowed("control"),
            AnyStr::Borrowed("cmd"),
        ];
        AnySequence::Borrowed(&PATH)
    })?;
    if let Some(hook) = cmd_command.complete() {
        hook(parse_result, cursor, scope, res)?;
    }
    Ok(())
}

fn complete_partial_argument(
    parse_result: PartialCommandResult,
    typed: Option<usize>,
    cursor: usize,
    scope: &Scope,
    lister: &impl DirectoryLister,
    res: &mut Vec<Completion>,
) -> CrushResult<()> {
    let helper_candidates = custom_completions(&parse_result);
    if let Some(desc) = parse_result.last_argument_description() {
        complete_argument_description(
            desc,
            &parse_result,
            cursor,
            scope,
            helper_candidates.is_none(),
            res,
        )?;
    }
    if let Some(candidates) = &helper_candidates {
        complete_candidate_values(candidates, &parse_result, cursor, res);
    }
    let argument_type = parse_result.last_argument_type();
    // A path is a plain string, so an argument's value type can't say whether it names
    // a file. File names are offered for a word that isn't yet anything in particular
    // only when the argument is declared to take one (`PathBuf`, `Files` or a directory
    // in its Rust signature, or a `Text` marked `#[file_completion]`), or nothing is
    // known about it (an external command, or an argument of type `any`). A word the user
    // starts typing as a path (`./x`, `~/x`, `a.b`; `LastArgument::File`) is completed
    // wherever a string is accepted.
    let path_argument = parse_result.last_argument_file_completion();
    let complete_files =
        helper_candidates.is_none() && (path_argument || matches!(argument_type, ValueType::Any));
    let complete_typed_path = helper_candidates.is_none()
        && (path_argument || argument_type.is_compatible_with(&ValueType::String));
    let dirs_only = parse_result.last_argument_dirs_only();
    let executable = parse_result.last_argument_executable();
    let style = |quoted: TextLiteralStyle| FileCompletionStyle {
        quoted,
        dirs_only,
        executable,
        typed,
    };
    let unquoted_style = style(Unquoted);
    let quoted_style = style(Quoted);
    // Checked by reference, and before the match below moves pieces of
    // `parse_result` out into its arms' bindings -- `complete_via_external_command_hook`
    // itself needs the whole `&PartialCommandResult`, which a partially-moved value
    // can no longer be borrowed as.
    if matches!(parse_result.command, CompletionCommand::Unknown)
        && matches!(parse_result.last_argument, LastArgument::Unknown | LastArgument::Field(_))
    {
        complete_via_external_command_hook(&parse_result, cursor, scope, res)?;
    }
    match parse_result.last_argument {
        LastArgument::Switch(name) => {
            if let CompletionCommand::Known(cmd) = parse_result.command {
                complete_argument_name(cmd.completion_data(), &name, cursor, res, true)?;
            }
        }

        LastArgument::Unknown => {
            complete_label(
                Value::Scope(scope.clone()),
                "",
                &argument_type,
                false,
                cursor,
                res,
            )?;
            if complete_files {
                complete_file(lister, "", unquoted_style, cursor, res)?;
            }
            if parse_result.last_argument_name.is_none() {
                if let CompletionCommand::Known(cmd) = parse_result.command {
                    complete_argument_name(cmd.completion_data(), "", cursor, res, false)?;
                }
            }
        }

        LastArgument::Label(label) => {
            complete_label(
                Value::Scope(scope.clone()),
                &label,
                &argument_type,
                true,
                cursor,
                res,
            )?;
        }

        LastArgument::Field(label) => {
            // The value of a named argument (`files=da`) completes file names as well;
            // only a positional word may also be the start of an argument name.
            if complete_files {
                complete_file(lister, &label, unquoted_style, cursor, res)?;
            }
            if parse_result.last_argument_name.is_none() {
                if let CompletionCommand::Known(cmd) = parse_result.command {
                    complete_argument_name(cmd.completion_data(), &label, cursor, res, false)?;
                }
            }
        }

        LastArgument::Member(parent, field) => {
            complete_label(parent, &field, &argument_type, true, cursor, res)?;
        }

        LastArgument::File(l) => {
            if complete_typed_path {
                complete_file(lister, &l, unquoted_style, cursor, res)?;
            }
        }

        // A file name with spaces or other awkward characters is typed in a quoted
        // string, so a path argument completes there too -- and so does an argument
        // nothing is known about (an external command's), as an unquoted word does.
        LastArgument::QuotedString(prefix) => {
            if complete_files {
                complete_file(lister, &prefix, quoted_style, cursor, res)?;
            }
        }

        LastArgument::Glob(glob) => {
            let mut glob_res = Vec::new();
            Glob::new(&glob).complete(&cwd()?, &mut glob_res)?;
            for comp in glob_res {
                // A raw byte can't appear bare in source text, so it's completed as
                // its `\yXX` escape.
                res.push(Completion::new(escape_raw_bytes(&comp).into_owned(), comp, 0))
            }
        }
    }
    Ok(())
}

pub fn complete(
    line: &str,
    cursor: usize,
    scope: &Scope,
    parser: &Parser,
    lister: &impl DirectoryLister,
) -> CrushResult<Vec<Completion>> {
    let cursor = cursor.min(line.len());
    let ParsedLine { result: parse_result, word_start } = parse_line(line, cursor, scope, parser)?;
    // How much of the line before the cursor the word being completed takes up, as
    // written: what a completion that rewrites the word (`./name`, quoting) replaces.
    let typed = word_start.map(|start| cursor - start);
    let mut res = Vec::new();
    // A file named at the head of a job runs only with a `/` in it (a name without one
    // is looked up on `$PATH`), so one in the current directory completes as `./name`.
    let command_style = FileCompletionStyle {
        quoted: Unquoted,
        dirs_only: false,
        executable: true,
        typed,
    };
    match parse_result {
        ParseResult::Nothing => {
            complete_label(
                Value::Scope(scope.clone()),
                "",
                &ValueType::Any,
                false,
                cursor,
                &mut res,
            )?;
            complete_external_commands(lister, "", cursor, &mut res)?;
            complete_file(lister, "", command_style, cursor, &mut res)?;
        }

        ParseResult::PartialLabel(label) => {
            complete_label(
                Value::Scope(scope.clone()),
                &label,
                &ValueType::Any,
                true,
                cursor,
                &mut res,
            )?;
        }

        ParseResult::PartialField(label) => {
            complete_label(
                Value::Scope(scope.clone()),
                &label,
                &ValueType::Any,
                false,
                cursor,
                &mut res,
            )?;
            complete_external_commands(lister, &label, cursor, &mut res)?;
            // A bare, unprefixed word in command position (e.g. `bur`, as opposed to
            // `./bur`, which the parser already routes to `PartialFile`
            // instead) can also be run as a relative-path external command -- the same
            // reason `ParseResult::Nothing` (nothing typed yet) already offers file
            // completion alongside scope labels and $PATH entries. Without this, typing
            // even one character of a local script/executable's name lost file
            // completion entirely, while a completely empty command position, or the
            // same name prefixed with `./`, both still worked.
            complete_file(lister, &label, command_style, cursor, &mut res)?;
        }

        ParseResult::PartialMember(parent, label) => {
            complete_label(parent, &label, &ValueType::Any, true, cursor, &mut res)?;
        }

        ParseResult::PartialFile(cmd) => {
            complete_file(lister, &cmd, command_style, cursor, &mut res)?
        }

        ParseResult::PartialArgument(parse_result) => {
            complete_partial_argument(parse_result, typed, cursor, scope, lister, &mut res)?
        }

        ParseResult::PartialQuotedString(_) => {}
    }

    // Sorted alphabetically by what the user actually sees, with `completion`/
    // `position` only as tie-breakers for two entries that happen to display the same.
    // This also makes deduplication below trivial: different completion sources (a
    // label, an external command, a file, ...) can independently suggest the exact
    // same completion -- e.g. a directory entry named `ls` and the external command
    // `ls` on $PATH both completing to the same text at the same position -- and once
    // sorted, every such duplicate is adjacent.
    res.sort_by(|a, b| {
        (&a.display, &a.completion, a.position).cmp(&(&b.display, &b.completion, b.position))
    });
    res.dedup_by(|a, b| {
        a.display == b.display && a.completion == b.completion && a.position == b.position
    });

    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::state::contexts::CommandContext;
    use crate::lang::value::Value;
    use crate::util::directory_lister::directory_lister;
    use crate::util::directory_lister::tests::FakeDirectoryLister;
    use crate::lang::signature::text::Text;
    use signature::signature;
    use std::os::unix::fs::PermissionsExt;
    use parking_lot::Mutex;

    fn parser() -> Parser {
        Parser::new()
    }

    // Serializes the one test below that overrides the real process-wide `$PATH` --
    // `cargo test`'s default multi-threaded runner would otherwise let it race against
    // any other test that reads `$PATH`.
    static PATH_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Points `$PATH` at `dir` for as long as the guard is alive, restoring whatever
    /// `$PATH` held before on drop (even if the test body panics).
    struct PathGuard {
        original: Option<String>,
    }

    impl PathGuard {
        fn set(dir: &std::path::Path) -> PathGuard {
            let original = std::env::var("PATH").ok();
            unsafe {
                std::env::set_var("PATH", dir);
            }
            PathGuard { original }
        }
    }

    impl Drop for PathGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.original {
                    Some(p) => std::env::set_var("PATH", p),
                    None => std::env::remove_var("PATH"),
                }
            }
        }
    }

    /// A fresh scratch directory under the OS temp dir, unique per test (by name), so
    /// parallel tests never collide on the same path.
    fn scratch_dir(test_name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "crush_completion_test_{}_{}",
            test_name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_executable(path: &std::path::Path, content: &[u8]) {
        std::fs::write(path, content).unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    fn write_plain_file(path: &std::path::Path, content: &[u8]) {
        std::fs::write(path, content).unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(path, perms).unwrap();
    }

    fn lister() -> FakeDirectoryLister {
        let mut res = FakeDirectoryLister::new("/home/rabbit");
        res.add("burrow", &vec!["carrot", "lettuce"])
            .add("burrow/table", &vec!["water"]);
        res
    }

    fn empty_lister() -> FakeDirectoryLister {
        let mut res = FakeDirectoryLister::new("/home/rabbit");
        res.add("/home/rabbit", &vec![]);
        res
    }

    fn my_cmd(_context: CommandContext) -> CrushResult<()> {
        Ok(())
    }

    fn allowed_cmd(_context: CommandContext) -> CrushResult<()> {
        Ok(())
    }

    fn multi_argument_cmd(_context: CommandContext) -> CrushResult<()> {
        Ok(())
    }

    fn dirs_only_cmd(_context: CommandContext) -> CrushResult<()> {
        Ok(())
    }

    fn text_cmd(_context: CommandContext) -> CrushResult<()> {
        Ok(())
    }

    fn file_cmd(_context: CommandContext) -> CrushResult<()> {
        Ok(())
    }

    #[signature(text_cmd)]
    #[allow(dead_code)]
    struct TextCmdSignature {
        needle: Text,
    }

    fn text_file_cmd(_context: CommandContext) -> CrushResult<()> {
        Ok(())
    }

    #[signature(text_file_cmd)]
    #[allow(dead_code)]
    struct TextFileCmdSignature {
        #[file_completion]
        program: Text,
    }

    #[signature(file_cmd)]
    #[allow(dead_code)]
    struct FileCmdSignature {
        target: PathBuf,
    }

    fn exec_cmd(_context: CommandContext) -> CrushResult<()> {
        Ok(())
    }

    /// Shaped like `cmd`: a program to run, then anything.
    #[signature(exec_cmd)]
    #[allow(dead_code)]
    struct ExecCmdSignature {
        #[executable]
        command: PathBuf,
        #[unnamed()]
        arguments: Vec<Value>,
    }

    // Every field below only exists for `#[signature(...)]`'s own argument-binding/
    // completion machinery to exercise; these tests never read one back afterward.
    #[signature(my_cmd)]
    #[allow(dead_code)]
    struct MyCmdSignature {
        super_fancy_argument: ValueType,
    }

    #[signature(allowed_cmd)]
    #[allow(dead_code)]
    struct AllowedCmdSignature {
        #[values("foo", "bar", "baz")]
        argument: String,
    }

    #[signature(multi_argument_cmd)]
    #[allow(dead_code)]
    struct MultiArgumentCmdSignature {
        #[values("foo")]
        argument1: String,
        #[values("bar")]
        argument2: String,
        #[values("baz")]
        argument3: String,
    }

    #[signature(dirs_only_cmd)]
    #[allow(dead_code)]
    struct DirsOnlyCmdSignature {
        #[directories_only]
        destination: PathBuf,
    }

    fn scope_with_function() -> Scope {
        let root = Scope::create_root();
        let chld = root
            .create_namespace(
                "namespace",
                "bla",
                None,
                Box::new(|env| {
                    MyCmdSignature::declare(env)?;
                    Ok(())
                }),
            )
            .unwrap();
        let _chld2 = root
            .create_namespace(
                "other_namespace",
                "bla",
                None,
                Box::new(|env| {
                    AllowedCmdSignature::declare(env)?;
                    MultiArgumentCmdSignature::declare(env)?;
                    DirsOnlyCmdSignature::declare(env)?;
                    TextCmdSignature::declare(env)?;
                    FileCmdSignature::declare(env)?;
                    ExecCmdSignature::declare(env)?;
                    TextFileCmdSignature::declare(env)?;
                    Ok(())
                }),
            )
            .unwrap();
        root.r#use(&chld);
        root
    }

    #[test]
    fn check_empty() {
        let line = "";
        let cursor = 0;

        let s = Scope::create_root();
        s.declare("abcd", Value::Empty).unwrap();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "abcd ");
    }

    #[test]
    fn check_empty_with_file() {
        let line = "";
        let cursor = 0;

        let s = Scope::create_root();
        let completions = complete(line, cursor, &s, &parser(), &lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "burrow/");
    }

    #[test]
    fn check_argument_completion() {
        let line = "my_cmd super_";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(
            &completions[0].complete(line),
            "my_cmd super_fancy_argument="
        );
    }

    #[test]
    fn check_namespaced_argument_completion() {
        let line = "$namespace.my_cmd super_";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(
            &completions[0].complete(line),
            "$namespace.my_cmd super_fancy_argument="
        );
    }

    #[test]
    fn check_argument_completion_when_cursor_isnt_on_anything() {
        let line = "my_cmd ";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
    }

    #[test]
    fn check_switch_completion() {
        let line = "my_cmd --super_";
        let cursor = line.len();

        let s = scope_with_function();
        s.declare("super_confusing_variable", Value::Empty).unwrap();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(
            &completions[0].complete(line),
            "my_cmd --super_fancy_argument "
        );
    }

    #[test]
    fn test_that_attribute_component_can_be_completed() {
        let line = "$namespace.my";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "$namespace.my_cmd ");
    }

    fn fake_echo_cmd(_context: CommandContext) -> CrushResult<()> {
        Ok(())
    }

    #[signature(fake_echo_cmd)]
    // Only exists for `#[signature(...)]`'s own argument-binding to exercise; this
    // test never reads it back afterward.
    #[allow(dead_code)]
    struct FakeEchoSignature {
        #[unnamed()]
        values: Vec<Value>,
    }

    /// A variable completed as an argument to a command with an unnamed
    /// `Vec<Value>` parameter (shaped exactly like the real `echo`'s own
    /// `values: Vec<Value>`) must not be filtered out just because its own type
    /// isn't a list. `echo`'s `values: Vec<Value>` collects zero or more
    /// *separate* positional arguments, each individually of type `Value` (i.e.
    /// `Any`) -- `echo 1 "a" $true` passes three unrelated arguments, not one list
    /// -- but the signature macro's `value_type` (used only for completion/help,
    /// see `signature/src/signature.rs`'s `vec_type_data`) used to say `List(Any)`
    /// for this case regardless of named vs. unnamed, which made `is_or_has_type`
    /// reject any candidate -- like a plain integer variable -- that wasn't itself
    /// a list. A fake, locally declared command of the same shape (not the real
    /// `echo`, which would need `crate::builtins::declare` -- see
    /// `check_builtin_command_completion_from_real_interactive_session_scope`'s
    /// own doc comment for why that can't live here any more) exercises the exact
    /// same `value_type`/`is_or_has_type` interaction.
    #[test]
    fn test_that_a_non_list_variable_completes_as_an_unnamed_vec_argument() {
        let root = crate::lang::state::scope::Scope::create_root();
        root.declare("echo", Value::Command(FakeEchoSignature::create_command()))
            .unwrap();
        let s = root.create_child(&root, crate::lang::state::scope::ScopeType::Namespace);
        s.declare("foo", Value::Integer(5)).unwrap();
        let line = "echo $f";
        let cursor = line.len();

        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert!(
            completions.iter().any(|c| c.display() == "foo"),
            "expected a completion for the integer variable `foo`, got: {:?}",
            completions.iter().map(|c| c.display()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_that_empty_attribute_component_can_be_completed() {
        let line = "$namespace.";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "$namespace.my_cmd ");
    }

    /// Unlike a bare namespace completion (below), completing a `$`-prefixed
    /// reference to a namespace is always safe to dot-chain -- the `$` is already
    /// there -- so it suggests `.` instead of a space, inviting straight into a
    /// member of it, e.g. `$namespace.my_cmd` next.
    #[test]
    fn test_that_dollar_prefixed_namespace_completion_appends_a_dot() {
        let line = "$namespac";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "$namespace.");
    }

    /// A bare (no `$`) namespace completion can't suggest chaining straight into a
    /// member the way `$namespace.` can (a bare `namespace.command` never resolves,
    /// only `$namespace.command` does -- see dot_member_operator.crush), so it's
    /// offered as a complete, standalone reference instead, exactly like completing
    /// an ordinary command name.
    #[test]
    fn test_that_bare_scope_completion_appends_a_space() {
        let line = "namespac";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "namespace ");
    }

    #[test]
    fn test_that_commands_can_be_completed_in_a_pipeline() {
        let line = "a | ";
        let cursor = line.len();

        let s = Scope::create_root();
        s.declare("abcd", Value::Empty).unwrap();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "a | abcd ");
    }

    #[test]
    fn check_empty_switch_completion() {
        let line = "my_cmd --";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(
            &completions[0].complete(line),
            "my_cmd --super_fancy_argument "
        );
    }

    #[test]
    fn check_empty_token() {
        let line = "a ";
        let cursor = line.len();

        let s = Scope::create_root();
        s.declare("abcd", Value::Empty).unwrap();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "a abcd ");
    }

    #[test]
    fn check_completion_of_subcommand_works() {
        let line = "x $(a";
        let cursor = line.len();

        let s = Scope::create_root();
        s.declare("abcd", Value::Empty).unwrap();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "x $(abcd ");
    }

    /// A member accessed directly on a number literal is a lexer error: completing
    /// one fails cleanly instead of panicking or offering the number's members.
    #[test]
    fn completing_a_member_of_a_number_literal_does_not_panic() {
        let s = Scope::create_root();
        s.declare("abcd", Value::Empty).unwrap();
        for line in ["5.ab", "(5.ab", "x 1.5.ab", "(-5.ab", "3s.ab"] {
            let completions = complete(line, line.len(), &s, &parser(), &empty_lister());
            assert!(completions.map(|c| c.is_empty()).unwrap_or(true), "{}", line);
        }
    }

    #[test]
    fn check_completion_of_expression_subcommand_works() {
        let line = "x (a";
        let cursor = line.len();

        let s = Scope::create_root();
        s.declare("abcd", Value::Empty).unwrap();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "x (abcd ");
    }

    #[test]
    fn complete_simple_command() {
        let line = "ab";
        let cursor = line.len();

        let s = Scope::create_root();
        s.declare("abcd", Value::Empty).unwrap();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "abcd ");
    }

    #[test]
    fn complete_simple_file() {
        let line = "./bur";
        let cursor = line.len();

        let s = Scope::create_root();
        let completions = complete(line, cursor, &s, &parser(), &lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "./burrow/");
    }

    fn raw_byte_lister() -> FakeDirectoryLister {
        let mut res = FakeDirectoryLister::new("/home/rabbit");
        // `broken<ff>name`, a name that isn't valid UTF-8.
        res.add("burrow", &vec!["broken\u{10FFFF}name", "brother"]);
        res
    }

    /// A completed name's raw bytes are inserted as `\yXX` escapes, and a `\yXX`
    /// already typed in the prefix matches the raw byte it names.
    #[test]
    fn complete_file_with_raw_bytes() {
        let s = scope_with_function();
        for (line, expected) in [
            ("./burrow/bro", None),
            ("./burrow/broke", Some(r"./burrow/broken\yffname ")),
            (r"./burrow/broken\yff", Some(r"./burrow/broken\yffname ")),
            (r"./burrow/broken\yffn", Some(r"./burrow/broken\yffname ")),
            (
                r#"$other_namespace.file_cmd "burrow/broken\yff"#,
                Some(r#"$other_namespace.file_cmd "burrow/broken\yffname" "#),
            ),
            (r"./burrow/broken\yfe", Some("")),
        ] {
            let completions = complete(line, line.len(), &s, &parser(), &raw_byte_lister()).unwrap();
            match expected {
                None => assert_eq!(completions.len(), 2, "{}", line),
                Some("") => assert!(completions.is_empty(), "{}", line),
                Some(expected) => {
                    assert_eq!(completions.len(), 1, "{}", line);
                    assert_eq!(&completions[0].complete(line), expected, "{}", line);
                }
            }
        }
    }

    /// A bare word in command position that isn't a path literal (`broken\yff`, no
    /// `./`) is also unescaped before it's matched against file names -- and, being a
    /// file in the current directory at the head of a job, completes as `./name`.
    #[test]
    fn complete_bare_word_with_raw_bytes() {
        let s = Scope::create_root();
        let mut lister = FakeDirectoryLister::new("/home/rabbit");
        lister.add("/home/rabbit", &vec!["broken\u{10FFFF}name"]);
        let line = r"broken\yff";
        let completions = complete(line, line.len(), &s, &parser(), &lister).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), r"./broken\yffname ");
    }

    #[test]
    fn complete_simple_file_with_dot() {
        let line = "./bur";
        let cursor = line.len();

        let s = Scope::create_root();
        let completions = complete(line, cursor, &s, &parser(), &lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "./burrow/");
    }

    /// `~/Doc` (e.g. the second argument to `mv ~/Doc`) must expand `~` to the real
    /// home directory before listing it -- `lister.list("~")` would otherwise look for
    /// a literal directory named `~`, which doesn't exist, so typing `~/<anything>`
    /// silently completed nothing at all. Rooted at the *real* `expand_user("~")` (the
    /// same function the fix itself calls, going through the real OS user database --
    /// not mockable, so this is the only way to test it deterministically) rather than
    /// the fake lister's usual "/home/rabbit", so the fix is exercised end to end.
    #[test]
    fn complete_file_expands_tilde_to_home_directory() {
        let home = PathBuf::from(expand_user("~").unwrap());
        let mut home_lister = FakeDirectoryLister::new(home.clone());
        home_lister.add(home.join("Documents"), &["notes.txt"]);

        let line = "mv ~/Doc";
        let cursor = line.len();

        let s = Scope::create_root();
        let completions = complete(line, cursor, &s, &parser(), &home_lister).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "mv ~/Documents/");
    }

    #[test]
    fn complete_file_with_cursor_after_slash() {
        let line = "./burrow/";
        let cursor = line.len();

        let s = Scope::create_root();
        let completions = complete(line, cursor, &s, &parser(), &lister()).unwrap();
        assert_eq!(completions.len(), 3);
        assert_eq!(&completions[0].complete(line), "./burrow/carrot ");
    }

    #[test]
    fn complete_long_path() {
        let line = "./burrow/car";
        let cursor = line.len();

        let s = Scope::create_root();
        let completions = complete(line, cursor, &s, &parser(), &lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "./burrow/carrot ");
    }

    #[test]
    fn complete_long_quoted_path() {
        // A path argument completes inside a quoted string too, closing it.
        let line = "$other_namespace.file_cmd \"burrow/car";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(
            &completions[0].complete(line),
            "$other_namespace.file_cmd \"burrow/carrot\" "
        );
    }

    fn awkward_lister() -> FakeDirectoryLister {
        let mut res = FakeDirectoryLister::new("/home/rabbit");
        res.add("/home/rabbit", &vec!["carrot.sh", "My Docs (old)", "a*b", "it's"])
            .add("/home/rabbit/cave", &vec![])
            .add("/home/rabbit/sub", &vec!["carrot.sh"]);
        res
    }

    fn completed(line: &str, lister: &FakeDirectoryLister) -> Vec<String> {
        let s = scope_with_function();
        let mut res: Vec<String> = complete(line, line.len(), &s, &parser(), lister)
            .unwrap()
            .iter()
            .map(|c| c.complete(line))
            .collect();
        res.sort();
        res
    }

    /// A program to run (`cmd`'s command) that names a file in the current directory
    /// without a `/` would be looked up on `$PATH` instead, so completion writes it as
    /// `./name`. A directory, or a path that already has a `/`, is completed as usual.
    #[test]
    fn a_local_program_is_completed_with_a_leading_dot_slash() {
        let l = awkward_lister();
        assert_eq!(completed("$other_namespace.exec_cmd carr", &l), vec!["$other_namespace.exec_cmd ./carrot.sh "]);
        assert_eq!(
            completed("$other_namespace.exec_cmd ca", &l),
            vec!["$other_namespace.exec_cmd ./carrot.sh ", "$other_namespace.exec_cmd cave/"]
        );
        assert_eq!(completed("$other_namespace.exec_cmd \"carr", &l), vec!["$other_namespace.exec_cmd \"./carrot.sh\" "]);
        assert_eq!(completed("$other_namespace.exec_cmd My", &l), vec!["$other_namespace.exec_cmd ./My\\ Docs\\ \\(old\\) "]);
        assert_eq!(completed("$other_namespace.exec_cmd ./carr", &l), vec!["$other_namespace.exec_cmd ./carrot.sh "]);
        assert_eq!(completed("$other_namespace.exec_cmd sub/carr", &l), vec!["$other_namespace.exec_cmd sub/carrot.sh "]);
        assert_eq!(completed("$other_namespace.exec_cmd cav", &l), vec!["$other_namespace.exec_cmd cave/"]);
        // Only the program: its arguments are completed as usual.
        assert_eq!(completed("$other_namespace.exec_cmd ls carr", &l), vec!["$other_namespace.exec_cmd ls carrot.sh "]);
        // Nor does an ordinary path argument get one.
        assert_eq!(completed("$other_namespace.file_cmd carr", &l), vec!["$other_namespace.file_cmd carrot.sh "]);
    }

    /// An unquoted file name is written so that it reads back as the same one word: a
    /// space or other special character behind a `\`, and a name no unquoted word can
    /// hold (a `*` would make it a glob) as a quoted string instead.
    #[test]
    fn an_awkward_file_name_completes_as_one_word() {
        let l = awkward_lister();
        assert_eq!(completed("$other_namespace.file_cmd My", &l), vec!["$other_namespace.file_cmd My\\ Docs\\ \\(old\\) "]);
        assert_eq!(completed("$other_namespace.file_cmd it", &l), vec!["$other_namespace.file_cmd it\\'s "]);
        // An escaped `*` isn't a wildcard.
        assert_eq!(completed("$other_namespace.file_cmd a", &l), vec!["$other_namespace.file_cmd a\\*b "]);
        // In a quoted string, only a quote or backslash needs escaping.
        assert_eq!(completed("$other_namespace.file_cmd \"My", &l), vec!["$other_namespace.file_cmd \"My Docs (old)\" "]);
        // What is written parses back as that file name.
        for line in [
            "$other_namespace.file_cmd My\\ Docs\\ \\(old\\)",
            "$other_namespace.file_cmd it\\'s",
            "$other_namespace.file_cmd a\\*b",
        ] {
            let ast = parser().ast(line, crate::lang::ast::lexer::LanguageMode::Command).unwrap();
            assert_eq!(ast.jobs.len(), 1, "{}", line);
            assert_eq!(ast.jobs[0].commands[0].expressions.len(), 2, "{}", line);
        }
    }

    fn styled_lister() -> FakeDirectoryLister {
        let mut res = FakeDirectoryLister::new("/home/rabbit");
        res.add("/home/rabbit", &vec!["say \"hi\"", "back\\slash", "raw\u{10FFFF} x"])
            .add("/home/rabbit/My documents", &vec![]);
        res
    }

    /// Completion keeps the style the name was started in. Typed bare, with or without a
    /// `\` escape so far, every space or other special character inserted is escaped
    /// with a `\`; typed in a double-quoted string, only a quote or backslash is, a
    /// directory leaves the string open and a file closes it. A raw byte is `\yHH` in
    /// both. The same for a path argument and an external command's argument.
    #[test]
    fn completion_keeps_the_quoting_style_typed() {
        let l = styled_lister();
        // `exec_cmd`'s arguments after the program are untyped, like an external command's.
        for cmd in ["$other_namespace.file_cmd", "$other_namespace.exec_cmd ls"] {
            for (typed, wanted) in [
                // Bare, no escape yet: backslash style.
                ("My", "My\\ documents/"),
                // Bare, already backslash-escaped: kept.
                ("My\\ d", "My\\ documents/"),
                ("say", "say\\ \\\"hi\\\" "),
                ("back", "back\\\\slash "),
                ("raw", "raw\\yff\\ x "),
                // Double-quoted: a directory leaves it open, a file closes it.
                ("\"My d", "\"My documents/"),
                ("\"say", "\"say \\\"hi\\\"\" "),
                ("\"back", "\"back\\\\slash\" "),
                ("\"raw", "\"raw\\yff x\" "),
            ] {
                let line = format!("{} {}", cmd, typed);
                assert_eq!(completed(&line, &l), vec![format!("{} {}", cmd, wanted)], "{}", line);
            }
        }
        // What the bare style writes lexes back as one argument holding the name.
        for line in ["ls My\\ documents/", "ls say\\ \\\"hi\\\"", "ls back\\\\slash", "ls raw\\yff\\ x"] {
            let ast = parser().ast(line, crate::lang::ast::lexer::LanguageMode::Command).unwrap();
            assert_eq!(ast.jobs[0].commands[0].expressions.len(), 2, "{}", line);
        }
    }

    /// At the head of a job, a name without a `/` is looked up on `$PATH`, never in the
    /// current directory: a file there completes as `./name`. A directory completes as
    /// `name/`, which `cd`s.
    #[test]
    fn a_file_at_the_head_of_a_job_completes_with_a_leading_dot_slash() {
        let l = awkward_lister();
        assert_eq!(completed("carr", &l), vec!["./carrot.sh "]);
        assert_eq!(completed("cav", &l), vec!["cave/"]);
        assert_eq!(completed("./carr", &l), vec!["./carrot.sh "]);
        assert_eq!(completed("echo a | carr", &l), vec!["echo a | ./carrot.sh "]);
        // A name with a `*` is written escaped, which at the head of a job is a path
        // (not a glob) and so runs.
        assert_eq!(completed("a", &l), vec!["./a\\*b "]);
        let ast = parser().ast("./a\\*b", crate::lang::ast::lexer::LanguageMode::Command).unwrap();
        assert!(matches!(ast.jobs[0].commands[0].expressions[0], crate::lang::ast::node::Node::Path(_)));
    }

    /// A completion that rewrites the word typed (`./name`) replaces only that word,
    /// never whatever came right before it without a space: a substitution's `$(`, a
    /// pipe, a block's `{`, a parenthesis or a `;`.
    #[test]
    fn rewriting_a_word_keeps_what_comes_before_it() {
        let l = awkward_lister();
        for (before, rewritten) in [
            ("echo $(", true),
            ("echo a|", true),
            ("ls|", true),
            ("{", true),
            ("echo a;", true),
            ("(", false),
            ("$other_namespace.exec_cmd $(", true),
            ("$other_namespace.exec_cmd x=", false),
        ] {
            let line = format!("{}carr", before);
            let completions = completed(&line, &l);
            for c in &completions {
                assert!(c.starts_with(before), "`{}` completed to `{}`", line, c);
            }
            if rewritten {
                assert!(
                    completions.contains(&format!("{}./carrot.sh ", before)),
                    "`{}` completed to {:?}",
                    line,
                    completions
                );
            }
        }
        // As an argument to the program `cmd` runs, inside a substitution.
        let line = "echo $($other_namespace.exec_cmd carr";
        assert_eq!(completed(line, &l), vec!["echo $($other_namespace.exec_cmd ./carrot.sh "]);
        // A word already escaped is replaced whole.
        let line = "$other_namespace.file_cmd My\\ Do";
        assert_eq!(completed(line, &l), vec!["$other_namespace.file_cmd My\\ Docs\\ \\(old\\) "]);
    }

    /// An argument nothing is known about (an external command's, or one of type
    /// `any`) completes file names inside a quoted string too, as it does unquoted.
    #[test]
    fn an_untyped_argument_completes_files_in_a_quoted_string() {
        let l = awkward_lister();
        assert_eq!(completed("$other_namespace.exec_cmd ls \"My", &l), vec!["$other_namespace.exec_cmd ls \"My Docs (old)\" "]);
        assert_eq!(completed("ls \"My", &l), vec!["ls \"My Docs (old)\" "]);
    }

    /// A quoted string for an argument that isn't a path isn't completed with files.
    #[test]
    fn quoted_text_argument_gets_no_file_completion() {
        let line = "$other_namespace.text_cmd \"bur";
        let s = scope_with_function();
        let completions = complete(line, line.len(), &s, &parser(), &lister()).unwrap();
        assert!(completions.is_empty());
    }

    /// An earlier argument that doesn't unescape (`\xff` is not a valid escape) doesn't
    /// make completion fail: that argument is just unknown.
    #[test]
    fn a_malformed_earlier_argument_does_not_break_completion() {
        let line = "$other_namespace.file_cmd \"\\xff\" ./bur";
        let s = scope_with_function();
        let completions = complete(line, line.len(), &s, &parser(), &lister()).unwrap();
        assert_eq!(completions.len(), 1);
        let line = "\"\\xff\".len ./bur";
        assert!(complete(line, line.len(), &s, &parser(), &lister()).is_ok());
    }

    /// A single-quoted span (reserved, so an error to run) elsewhere on the line doesn't
    /// stop the rest of it completing: it is just an unknown argument. One still open at
    /// the cursor gets nothing, as there is nothing valid to complete it to.
    #[test]
    fn a_single_quoted_span_elsewhere_does_not_break_completion() {
        let s = scope_with_function();
        let line = "$other_namespace.file_cmd 'x y' ./bur";
        let completions = complete(line, line.len(), &s, &parser(), &lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].complete(line), "$other_namespace.file_cmd 'x y' ./burrow/");
        let line = "echo 'é' | $other_namespace.file_cmd ./bur";
        let completions = complete(line, line.len(), &s, &parser(), &lister()).unwrap();
        assert_eq!(completions.len(), 1);
        let line = "$other_namespace.file_cmd 'bur";
        assert!(complete(line, line.len(), &s, &parser(), &lister()).map(|c| c.is_empty()).unwrap_or(true));
    }

    /// Nor does an earlier regex or duration literal that doesn't parse.
    #[test]
    fn a_malformed_earlier_regex_or_duration_does_not_break_completion() {
        let s = scope_with_function();
        for line in [
            "$other_namespace.file_cmd ^([) ./bur",
            "$other_namespace.file_cmd 999999999999999999999999999999h ./bur",
        ] {
            let completions = complete(line, line.len(), &s, &parser(), &lister());
            assert_eq!(completions.map(|c| c.len()).ok(), Some(1), "{}", line);
        }
    }

    /// A bare, unprefixed word in command position (`bur`, with no `./` or quote) is
    /// how you'd start typing a relative-path external command/script -- it should get
    /// file completion exactly like an empty command position already does (see
    /// `ParseResult::Nothing`'s own handling in `complete`), not just once it's already
    /// unambiguous via `./bur` (which parses to `PartialFile` instead, a
    /// separate case that already worked). Before the fix, `ParseResult::PartialField`
    /// only offered scope labels and `$PATH` entries, silently dropping file completion
    /// the moment a single character was typed.
    #[test]
    fn complete_bare_command_position_offers_file_completion() {
        let line = "bur";
        let cursor = line.len();

        let s = Scope::create_root();
        let completions = complete(line, cursor, &s, &parser(), &lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "burrow/");
    }

    #[test]
    fn complete_directories_only_excludes_plain_files() {
        // Same "./burrow/" listing complete_file_with_cursor_after_slash above uses
        // (carrot, lettuce, and subdirectory table) -- that test shows all 3 get
        // offered normally; #[directories_only] on this fixture command's own
        // parameter should narrow that down to just table.
        let line = "$other_namespace.dirs_only_cmd destination=./burrow/";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(
            &completions[0].complete(line),
            "$other_namespace.dirs_only_cmd destination=./burrow/table/"
        );
    }

    /// A free-form text argument (`Text`) may be a path but needn't be, so the current
    /// directory's files aren't offered for it -- unlike for an argument declared to take
    /// a path. A path the user starts typing is still completed.
    #[test]
    fn text_argument_gets_no_automatic_file_completion() {
        let s = scope_with_function();

        let line = "$other_namespace.text_cmd ";
        let completions = complete(line, line.len(), &s, &parser(), &lister()).unwrap();
        assert!(
            completions.iter().all(|c| !c.complete(line).contains("burrow")),
            "a Text argument shouldn't be offered files"
        );

        let line = "$other_namespace.text_cmd bur";
        let completions = complete(line, line.len(), &s, &parser(), &lister()).unwrap();
        assert!(completions.iter().all(|c| !c.complete(line).contains("burrow")));

        let line = "$other_namespace.file_cmd ";
        let completions = complete(line, line.len(), &s, &parser(), &lister()).unwrap();
        assert!(
            completions.iter().any(|c| c.complete(line) == "$other_namespace.file_cmd burrow/"),
            "a file argument should still be offered files"
        );

        let line = "$other_namespace.text_cmd ./bur";
        let completions = complete(line, line.len(), &s, &parser(), &lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(
            &completions[0].complete(line),
            "$other_namespace.text_cmd ./burrow/"
        );
    }

    /// A `Text` argument marked `#[file_completion]` (one that really names a file,
    /// like `$pty.create`'s `command`) is offered files like a file argument is.
    #[test]
    fn text_argument_with_file_completion_is_offered_files() {
        let s = scope_with_function();
        let line = "$other_namespace.text_file_cmd ";
        let completions = complete(line, line.len(), &s, &parser(), &lister()).unwrap();
        assert!(
            completions.iter().any(|c| c.complete(line) == "$other_namespace.text_file_cmd burrow/"),
            "a #[file_completion] Text argument should be offered files"
        );
    }

    #[test]
    fn complete_namespaced_command() {
        let line = "$abcd.bc";
        let cursor = line.len();

        let s = Scope::create_root();
        s.create_namespace(
            "abcd",
            "bla",
            None,
            Box::new(|env| {
                env.declare("bcde", Value::Empty).unwrap();
                Ok(())
            }),
        )
        .unwrap();

        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "$abcd.bcde ");
    }

    #[test]
    fn complete_namespaced_argument() {
        let line = "xxx $abcd.bc";
        let cursor = line.len();

        let s = Scope::create_root();
        s.create_namespace(
            "abcd",
            "bla",
            None,
            Box::new(|env| {
                env.declare("bcde", Value::Empty).unwrap();
                Ok(())
            }),
        )
        .unwrap();

        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "xxx $abcd.bcde ");
    }

    #[test]
    fn complete_simple_argument() {
        let line = "abcd $ab";
        let cursor = line.len();

        let s = Scope::create_root();
        s.declare("abcd", Value::Empty).unwrap();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "abcd $abcd ");
    }

    #[test]
    fn check_cursor_in_middle_of_token() {
        let line = "ab";
        let cursor = 1;

        let s = Scope::create_root();
        s.declare("abcd", Value::Empty).unwrap();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "abcd b");
    }

    #[test]
    fn check_multiple_token() {
        let line = "ab $cd ef";
        let cursor = 6;

        let s = Scope::create_root();
        s.declare("cdef", Value::Empty).unwrap();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "ab $cdef  ef");
    }

    #[test]
    fn check_named_argument() {
        let line = "ab foo=$cd";
        let cursor = 10;

        let s = Scope::create_root();
        s.declare("cdef", Value::Empty).unwrap();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "ab foo=$cdef ");
    }

    #[test]
    fn check_fake_appended_labels_are_ignored() {
        let line = "a b=";
        let cursor = line.len();

        let s = Scope::create_root();
        s.declare("xxxx", Value::Empty).unwrap();
        s.declare("aaaa", Value::Empty).unwrap();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 2);
    }

    #[test]
    fn check_completion_type_filtering() {
        let line = "my_cmd super_fancy_argument=$t";
        let cursor = line.len();

        let s = scope_with_function();
        s.declare("tumbleweed", Value::Empty).unwrap();
        s.declare("type", Value::Type(ValueType::Empty.into())).unwrap();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(
            &completions[0].complete(line),
            "my_cmd super_fancy_argument=$type "
        );
    }

    #[test]
    fn check_allowed_value_completion() {
        let line = "$other_namespace.allowed_cmd argument=\"f";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(
            &completions[0].complete(line),
            "$other_namespace.allowed_cmd argument=\"foo\" "
        );
    }

    #[test]
    fn check_simple_argument_description_tracking() {
        let line = "$other_namespace.allowed_cmd \"f";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(
            &completions[0].complete(line),
            "$other_namespace.allowed_cmd \"foo\" "
        );
    }

    #[test]
    fn check_unnamed_argument_description_tracking() {
        let line = "$other_namespace.multi_argument_cmd \"foo\" \"";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(
            &completions[0].complete(line),
            "$other_namespace.multi_argument_cmd \"foo\" \"bar\" "
        );
    }

    #[test]
    fn check_many_unnamed_argument_description_tracking() {
        let line = "$other_namespace.multi_argument_cmd \"foo\" \"bar\" \"";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(
            &completions[0].complete(line),
            "$other_namespace.multi_argument_cmd \"foo\" \"bar\" \"baz\" "
        );
    }

    #[test]
    fn check_named_argument_description_tracking() {
        let line = "$other_namespace.multi_argument_cmd \"foo\" argument3=\"baz\" \"";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(
            &completions[0].complete(line),
            "$other_namespace.multi_argument_cmd \"foo\" argument3=\"baz\" \"bar\" "
        );
    }

    #[test]
    fn check_named_and_unnamed_argument_description_tracking() {
        let line = "$other_namespace.multi_argument_cmd argument2=\"bar\" \"foo\" \"";
        let cursor = line.len();

        let s = scope_with_function();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(
            &completions[0].complete(line),
            "$other_namespace.multi_argument_cmd argument2=\"bar\" \"foo\" \"baz\" "
        );
    }

    #[test]
    fn check_method_completion() {
        // Needs a real `string.format` method-table entry to complete against --
        // see `value_type::test_support`'s own doc comment for why this crate's own
        // standalone tests need a fake `FieldsResolver` installed for this at all.
        crate::lang::value::value_type::test_support::install_fake_fields_resolver();
        let line = "\"\".f";
        let cursor = line.len();

        let s = Scope::create_root();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "\"\".format ");
    }

    /// `(1h).s` -- a method completion on a parenthesized literal receiver, the same
    /// shape `check_method_completion` above exercises unparenthesized -- used to fail
    /// outright with "Unknown value": `(1h)` desugars to a `Node::Substitution`
    /// wrapping the synthetic `$global.types.val` call `fetch_value` didn't know to
    /// unwrap, unlike every other literal kind it already handles directly.
    #[test]
    fn check_method_completion_on_parenthesized_literal() {
        // Needs a real `duration.seconds` method-table entry to complete against --
        // see `value_type::test_support`'s own doc comment for why.
        crate::lang::value::value_type::test_support::install_fake_fields_resolver();
        let line = "(1h).s";
        let cursor = line.len();

        let s = Scope::create_root();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "(1h).seconds ");
    }

    // The interactive REPL never completes directly against the scope commands are
    // declared into -- `main.rs` declares every builtin into a root scope, then hands
    // completion a *child* of that scope (`root_scope.create_child(&root_scope,
    // Namespace)`), the same way the top-level session scope always works, so that
    // session-local variables/closures don't pollute the read-only builtins registry.
    // Every test above completes directly against the declaring scope, which is why
    // none of them caught this: name *resolution* (`Scope::get`, used to actually run
    // a typed command) already walks up through `parent_scope`, but name *enumeration*
    // (`Value::fields()`, used for completion) used `Scope::dump_local()`, which
    // doesn't -- so completing from a child scope silently found nothing declared in
    // any ancestor, i.e. no completions at all for a fresh interactive session.
    fn scope_with_command_in_parent() -> Scope {
        let root = Scope::create_root();
        root.declare("my_cmd", Value::Command(MyCmdSignature::create_command()))
            .unwrap();
        root.declare("my_var", Value::Empty).unwrap();
        root.create_child(&root, crate::lang::state::scope::ScopeType::Namespace)
    }

    #[test]
    fn check_command_completion_from_child_scope() {
        let line = "my_c";
        let cursor = line.len();

        let s = scope_with_command_in_parent();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "my_cmd ");
    }

    #[test]
    fn check_variable_completion_from_child_scope() {
        let line = "$my_v";
        let cursor = line.len();

        let s = scope_with_command_in_parent();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "$my_var ");
    }

    /// `complete_path_entries` only offers `$PATH` entries `is_runnable_as_command`
    /// considers valid: a real executable and a real directory, but not a plain,
    /// non-executable file -- exactly the same distinction the earlier syntax-
    /// highlighting fix draws for a bare word used as a command.
    #[test]
    fn complete_path_entries_offers_only_runnable_entries() {
        let dir = scratch_dir("offers_only_runnable");
        write_executable(&dir.join("wh_tool"), b"#!/bin/sh\necho hi\n");
        write_plain_file(&dir.join("wh_data"), b"not a program");
        std::fs::create_dir_all(dir.join("wh_dir")).unwrap();

        let mut res = Vec::new();
        complete_path_entries(&directory_lister(), &dir.display().to_string(), "wh_", 3, &mut res);

        let mut names: Vec<&str> = res.iter().map(|c| c.display()).collect();
        names.sort();
        assert_eq!(names, vec!["wh_dir", "wh_tool"]);
    }

    /// The same tool present on more than one `$PATH` directory (a common real-world
    /// case -- PATH generally has several `bin` directories) is only offered once.
    #[test]
    fn complete_path_entries_deduplicates_across_directories() {
        let dir1 = scratch_dir("dedup_1");
        let dir2 = scratch_dir("dedup_2");
        write_executable(&dir1.join("dup_tool"), b"#!/bin/sh\n");
        write_executable(&dir2.join("dup_tool"), b"#!/bin/sh\n");
        let path_env = format!("{}:{}", dir1.display(), dir2.display());

        let mut res = Vec::new();
        complete_path_entries(&directory_lister(), &path_env, "dup_", 4, &mut res);
        assert_eq!(res.len(), 1);
    }

    /// A `FakeDirectoryLister`-backed test (every other test in this module) never sees
    /// real `$PATH` entries leak in, since the fake lister errors on any path it wasn't
    /// explicitly told about -- confirmed here directly rather than just inferred from
    /// the other tests still passing.
    #[test]
    fn complete_path_entries_ignores_real_path_when_using_fake_lister() {
        let mut res = Vec::new();
        complete_path_entries(&empty_lister(), "/usr/bin:/bin", "", 0, &mut res);
        assert!(res.is_empty());
    }

    /// End-to-end: `complete()` itself, with the real `$PATH` pointed at a scratch
    /// directory holding one real executable -- the exact scenario reported ("`wh`
    /// should complete with external commands too").
    #[test]
    fn check_external_command_completion_end_to_end() {
        let _lock = PATH_TEST_LOCK.lock();
        let dir = scratch_dir("end_to_end");
        write_executable(&dir.join("which_gizmo"), b"#!/bin/sh\n");
        let _guard = PathGuard::set(&dir);

        let line = "which_g";
        let cursor = line.len();
        let s = Scope::create_root();
        let completions = complete(line, cursor, &s, &parser(), &directory_lister()).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(&completions[0].complete(line), "which_gizmo ");
    }

    /// Finds the real `fish` on the test process's own (pre-`PathGuard`) `$PATH`, or
    /// `None` if it isn't installed -- this dev machine has it, but CI or another
    /// contributor's machine might not, so every test that needs it skips gracefully
    /// rather than failing when it's missing.
    fn find_real_fish() -> Option<std::path::PathBuf> {
        let path_var = std::env::var("PATH").ok()?;
        for dir in path_var.split(':') {
            let candidate = std::path::Path::new(dir).join("fish");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    /// End-to-end check of the whole-command completion hook (`cmd`'s own,
    /// `complete_via_external_command_hook`'s dispatch into it, `fish_complete_cmd`
    /// shelling out to a real `fish`): a bareword that resolves as an external
    /// command gets its *argument* completed by consulting fish, not just crush's
    /// own generic file completion. `mytool` has no fish completion script of its
    /// own, so fish falls back to its own generic file completion for the argument
    /// -- confirmed directly to offer `probe_target_dir/` for this exact invocation
    /// -- which is enough to prove the plumbing actually calls out to a real fish
    /// process and threads its answer back into crush's own `Completion` list,
    /// without depending on any specific command's bundled completion script.
    #[test]
    fn fish_completes_external_command_arguments() {
        let _lock = PATH_TEST_LOCK.lock();
        let Some(real_fish) = find_real_fish() else {
            eprintln!("skipping fish_completes_external_command_arguments: fish not installed");
            return;
        };
        let dir = scratch_dir("fish_complete");
        write_executable(&dir.join("mytool"), b"#!/bin/sh\n");
        std::os::unix::fs::symlink(&real_fish, dir.join("fish")).unwrap();
        let probe_dir = dir.join("probe_target_dir");
        std::fs::create_dir(&probe_dir).unwrap();
        let _guard = PathGuard::set(&dir);

        let line = format!("mytool {}/probe_target_d", dir.display());
        let cursor = line.len();
        let s = Scope::create_root();
        let completions = complete(&line, cursor, &s, &parser(), &directory_lister()).unwrap();
        assert!(
            completions
                .iter()
                .any(|c| c.complete(&line).contains("probe_target_dir")),
            "expected a completion mentioning probe_target_dir, got {:?}",
            completions.iter().map(|c| c.complete(&line)).collect::<Vec<_>>()
        );
    }

    /// The exact scenario this guards: a name that's *both* a scope function and a
    /// runnable `$PATH` entry (easily happens -- a builtin and a real tool sharing a
    /// name, or just two different completion sources genuinely agreeing) must still
    /// only be offered once, not once per source that happened to suggest it.
    #[test]
    fn check_completion_deduplicates_across_sources() {
        let _lock = PATH_TEST_LOCK.lock();
        let dir = scratch_dir("dedup_across_sources");
        write_executable(&dir.join("which_gizmo"), b"#!/bin/sh\n");
        let _guard = PathGuard::set(&dir);

        let line = "which_g";
        let cursor = line.len();
        let s = Scope::create_root();
        s.declare("which_gizmo", Value::Command(MyCmdSignature::create_command()))
            .unwrap();
        let completions = complete(line, cursor, &s, &parser(), &directory_lister()).unwrap();
        assert_eq!(
            completions.len(),
            1,
            "expected one deduplicated completion, got {:?}",
            completions.iter().map(|c| c.display()).collect::<Vec<_>>()
        );
        assert_eq!(&completions[0].complete(line), "which_gizmo ");
    }

    /// Completions from unrelated sources (here, two scope variables) come back sorted
    /// alphabetically by what's actually displayed, regardless of declaration order.
    #[test]
    fn check_completions_are_sorted_alphabetically() {
        let line = "";
        let cursor = 0;

        let s = Scope::create_root();
        s.declare("zebra", Value::Empty).unwrap();
        s.declare("apple", Value::Empty).unwrap();
        s.declare("mango", Value::Empty).unwrap();
        let completions = complete(line, cursor, &s, &parser(), &empty_lister()).unwrap();
        let displays: Vec<&str> = completions.iter().map(|c| c.display()).collect();
        let mut sorted = displays.clone();
        sorted.sort();
        assert_eq!(displays, sorted);
        assert_eq!(displays, vec!["apple", "mango", "zebra"]);
    }

    fn partial(last_argument: LastArgument) -> PartialCommandResult {
        PartialCommandResult {
            command: CompletionCommand::Unknown,
            previous_arguments: vec![],
            last_argument_name: Some("record_type".to_string()),
            last_argument,
            command_name: None,
            command_line_so_far: String::new(),
        }
    }

    fn candidate(value: &str, description: Option<&str>) -> Candidate {
        Candidate { value: Value::from(value), description: description.map(|d| d.to_string()) }
    }

    #[test]
    fn candidate_values_complete_a_quoted_prefix() {
        let line = "q record_type=\"M";
        let mut res = Vec::new();
        complete_candidate_values(
            &[candidate("MX", None), candidate("NS", None)],
            &partial(LastArgument::QuotedString("M".to_string())),
            line.len(),
            &mut res,
        );
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].replacement(), "X\" ");
        assert_eq!(res[0].display(), "MX");
    }

    #[test]
    fn candidate_values_complete_an_unquoted_prefix() {
        let line = "q record_type=M";
        let mut res = Vec::new();
        complete_candidate_values(
            &[candidate("MX", None), candidate("NS", None), candidate("M Y", None)],
            &partial(LastArgument::Field("M".to_string())),
            line.len(),
            &mut res,
        );
        // `M Y` can't be written unquoted, and the typed `M` can't be quoted after the
        // fact, so only `MX` is offered.
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].complete(line), "q record_type=MX ");
    }

    #[test]
    fn candidate_values_complete_an_empty_word() {
        let line = "q record_type=";
        let mut res = Vec::new();
        complete_candidate_values(
            &[candidate("MX", None), candidate("M Y", None)],
            &partial(LastArgument::Unknown),
            line.len(),
            &mut res,
        );
        let mut lines: Vec<String> = res.iter().map(|c| c.complete(line)).collect();
        lines.sort();
        assert_eq!(lines, vec!["q record_type=\"M Y\" ", "q record_type=MX "]);
    }

    #[test]
    fn keywords_are_not_barewords() {
        for keyword in [
            "and", "or", "mod", "rem", "for", "while", "loop", "if", "else", "match", "default",
            "try", "catch", "return", "break", "continue",
        ] {
            assert!(!is_bareword(keyword), "{}", keyword);
        }
        assert!(is_bareword("MX"));
        assert!(is_bareword("defaults"));
    }

    #[test]
    fn keyword_candidates_are_quoted_or_skipped() {
        let candidates = [candidate("default", None), candidate("delta", None)];
        let mut res = Vec::new();
        complete_candidate_values(&candidates, &partial(LastArgument::Unknown), 0, &mut res);
        let mut texts: Vec<&str> = res.iter().map(|c| c.replacement()).collect();
        texts.sort();
        assert_eq!(texts, vec!["\"default\" ", "delta "]);

        let mut res = Vec::new();
        complete_candidate_values(
            &candidates,
            &partial(LastArgument::Field("de".to_string())),
            0,
            &mut res,
        );
        let texts: Vec<&str> = res.iter().map(|c| c.replacement()).collect();
        assert_eq!(texts, vec!["lta "]);
    }

    #[test]
    fn candidate_descriptions_are_kept() {
        let line = "q record_type=\"";
        let mut res = Vec::new();
        complete_candidate_values(
            &[candidate("MX", Some("Mail exchange")), candidate("NS", None)],
            &partial(LastArgument::QuotedString(String::new())),
            line.len(),
            &mut res,
        );
        assert_eq!(res.len(), 2);
        assert_eq!(res[0].description(), Some("Mail exchange"));
        assert_eq!(res[1].description(), None);
    }

    /// `allowed_cmd`, but its `argument` parameter is completed by a fake helper.
    struct HelperCompletedCmd {
        inner: crate::lang::command::Command,
    }

    impl std::fmt::Display for HelperCompletedCmd {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("helper_cmd")
        }
    }

    impl Help for HelperCompletedCmd {
        fn signature(&self) -> String {
            self.inner.signature()
        }
        fn short_help(&self) -> String {
            self.inner.short_help()
        }
        fn long_help(&self) -> Option<String> {
            None
        }
    }

    impl crate::lang::command::CrushCommand for HelperCompletedCmd {
        fn eval(&self, _context: CommandContext) -> CrushResult<()> {
            Ok(())
        }
        fn might_block(&self, _arguments: &[crate::lang::argument::ArgumentDefinition]) -> bool {
            false
        }
        fn name(&self) -> AnyStr {
            AnyStr::Borrowed("helper_cmd")
        }
        fn serialize(
            &self,
            _elements: &mut Vec<crate::lang::serialization::model::Element>,
            _state: &mut crate::lang::serialization::SerializationState,
        ) -> CrushResult<usize> {
            crate::lang::errors::serialization_error("no")
        }
        fn output_type(&self, _input: &crate::lang::command::OutputType) -> Option<ValueType> {
            None
        }
        fn completion_data(&self) -> &[Parameter] {
            self.inner.completion_data()
        }
        fn definition(&self) -> Option<String> {
            None
        }
        fn custom_completions(
            &self,
            parameter: Option<&str>,
            prefix: &str,
            arguments: &[ValidationArgument],
        ) -> Option<Vec<Candidate>> {
            if parameter != Some("argument") {
                return None;
            }
            // Echoes what it was asked, so the test can see it.
            let previous = arguments
                .iter()
                .map(|a| match &a.value {
                    ArgumentValue::Value(v) => format!("{:?}={}", a.argument_type, v),
                    ArgumentValue::Type(t) => format!("{:?}:{}", a.argument_type, t),
                    ArgumentValue::Unknown => format!("{:?}?", a.argument_type),
                })
                .collect::<Vec<_>>()
                .join(",");
            Some(vec![
                Candidate {
                    value: Value::from(format!("{}helper", prefix)),
                    description: Some(previous),
                },
                candidate("zzz", None),
            ])
        }
    }

    #[test]
    fn helper_candidates_replace_allowed_values_and_files() {
        let s = Scope::create_root();
        s.declare(
            "helper_cmd",
            Value::Command(std::sync::Arc::new(HelperCompletedCmd {
                inner: AllowedCmdSignature::create_command(),
            })),
        )
        .unwrap();
        let line = "helper_cmd x=\"a\" argument=\"f";
        let completions = complete(line, line.len(), &s, &parser(), &lister()).unwrap();
        assert_eq!(completions.len(), 1, "{:?}", completions.iter().map(|c| c.display()).collect::<Vec<_>>());
        assert_eq!(completions[0].complete(line), "helper_cmd x=\"a\" argument=\"fhelper\" ");
        assert_eq!(completions[0].description(), Some("Some(\"x\")=a"));
    }

    #[test]
    fn helper_candidates_keep_argument_names() {
        let s = Scope::create_root();
        s.declare(
            "helper_cmd",
            Value::Command(std::sync::Arc::new(HelperCompletedCmd {
                inner: AllowedCmdSignature::create_command(),
            })),
        )
        .unwrap();
        let line = "helper_cmd ";
        let completions = complete(line, line.len(), &s, &parser(), &lister()).unwrap();
        let displays: Vec<&str> = completions.iter().map(|c| c.display()).collect();
        assert!(displays.contains(&"argument"), "{:?}", displays);
        assert!(displays.contains(&"helper"), "{:?}", displays);
        assert!(!displays.contains(&"foo"), "{:?}", displays);
        assert!(!displays.iter().any(|d| d.starts_with("burrow")), "{:?}", displays);
    }

    #[test]
    fn completion_suffix_checks_the_target_type_against_the_completed_value() {
        use crate::lang::data::r#struct::Struct;
        use crate::lang::data::table::ColumnType;
        // A struct with an extra field is of the target struct type, so it's a
        // complete argument; with the check reversed it would look like it isn't and
        // be offered a `.` to chain into instead.
        let value = Value::Struct(Struct::new(
            vec![("a", Value::from(1i32)), ("b", Value::from(2i32))],
            None,
        ));
        let target = ValueType::struct_of(&[ColumnType::new("a", ValueType::Integer, "")]);
        assert_eq!(completion_suffix(Ok(Some(value)), &target, true), " ");
    }
}
