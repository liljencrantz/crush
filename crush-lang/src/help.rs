/// A trait that descibes anything that the `help` command of Crush can operate on to provide
/// usage information for.

pub trait Help {
    /// The signature for this item. For a command, this will be a listing of the arguments to the command. Supports markdown.
    fn signature(&self) -> String;
    /// A single-line description of the item. Supports markdown.
    fn short_help(&self) -> String;
    /// A multi-line description of the item. Supports markdown.
    fn long_help(&self) -> Option<String>;
}

/// The column `wrap_signature` tries to keep every line within -- a plain
/// convention, not a hard rule anywhere else in the codebase, matching the
/// width most terminals/doc tooling already wrap plain text at.
const SIGNATURE_WRAP_WIDTH: usize = 80;

/// Splits a `Help::signature()` string into its own top-level groups: the
/// command name itself, then one group per parameter -- `$name`, `$name: $type`,
/// `$name = default`, `$name: $type = default`, or the `@`/`@@` collector forms
/// (see `Parameter`'s own `Display` impl in `command/mod.rs` for exactly which of
/// these each parameter renders as). Splitting naively on every space would often
/// break a single parameter's own `name`/`type`/`default` apart across lines --
/// this instead tracks, token by token, how many further tokens the *current*
/// group is still owed (a name ending in `:` owes its type; a bare `=` owes its
/// default), so a parameter only ever breaks at its own boundary, never inside it.
fn split_signature_groups(signature: &str) -> Vec<String> {
    let mut groups: Vec<String> = Vec::new();
    let mut owed = 0usize;
    for token in signature.split(' ') {
        let is_continuation = owed > 0 || token == "=";
        if is_continuation && !groups.is_empty() {
            let current = groups.last_mut().unwrap();
            current.push(' ');
            current.push_str(token);
            owed = owed.saturating_sub(1);
        } else {
            groups.push(token.to_string());
            owed = 0;
        }
        if token == "@" || token == "@@" || token.ends_with(':') {
            owed += 1;
        } else if token == "=" {
            owed += 1;
        }
    }
    groups
}

/// Wraps a long `Help::signature()` string across multiple lines once it would
/// otherwise exceed `SIGNATURE_WRAP_WIDTH`: every line but the last ends with
/// `` \``, and every line but the first starts with two spaces -- the same
/// shell-style continuation convention a `.crush` script itself uses for a long
/// command line. A short signature is returned unchanged, with no trailing
/// backslash or indentation at all.
pub fn wrap_signature(signature: &str) -> String {
    let groups = split_signature_groups(signature);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for group in groups {
        let candidate_len = if current.is_empty() {
            group.len()
        } else {
            current.len() + 1 + group.len()
        };
        if !current.is_empty() && candidate_len + 2 > SIGNATURE_WRAP_WIDTH {
            lines.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(&group);
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.len() <= 1 {
        return signature.to_string();
    }
    let last = lines.len() - 1;
    lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| match (i == 0, i == last) {
            (true, true) => line,
            (true, false) => format!("{line} \\"),
            (false, true) => format!("  {line}"),
            (false, false) => format!("  {line} \\"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}
