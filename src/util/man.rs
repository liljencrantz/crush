//! Extracts a one-line description and a usage synopsis for an *external*
//! command from its own man page, for Alt-H's own help display (see
//! `interactive::show_help_for_current_command`) -- the counterpart to that
//! function's internal-command path, which gets the same two things straight
//! off a `CrushCommand`'s own `Help::short_help`/`Help::signature`.
//!
//! Man pages have no machine-readable structure to speak of (groff/mandoc
//! source, rendered to plain text by the time `man` hands it to us) and their
//! exact rendering genuinely differs by toolchain -- confirmed directly
//! against both macOS's native mandoc (en-dash NAME separator, backspace
//! overstrike for bold/underline even over a pipe, 5-space body indent) and
//! Linux's man-db/groff (plain hyphen, no overstrike over a pipe, 7-space
//! indent) -- but two conventions hold across every page tested on both: a
//! top-level section header (`NAME`, `SYNOPSIS`, `DESCRIPTION`, ...) always
//! starts at column 0, with every line of its body indented under it; and a
//! page documenting several programs at once (`gzip`/`gunzip`/`zcat`,
//! BSD's shared `man`/`apropos`/`whatis`) gives each its own SYNOPSIS line(s)
//! that start with that program's own name, rather than one page's worth of
//! text applying equally to all of them.

use crate::util::subprocess::run_with_timeout;
use std::process::Command;
use std::time::Duration;

const MAN_TIMEOUT: Duration = Duration::from_millis(500);

pub struct ManInfo {
    pub description: String,
    pub synopsis: String,
}

/// Looks up `name`'s own man page and extracts its NAME-section description
/// and (just the part of) its SYNOPSIS that's actually `name`'s own, not a
/// different program sharing the same page. `None` on any failure -- no man
/// page, a timeout, output that doesn't parse as expected -- same
/// best-effort contract as `util::whatis`: this is an enhancement over
/// showing nothing, never something a caller depends on succeeding.
pub fn lookup(name: &str) -> Option<ManInfo> {
    let mut cmd = Command::new("man");
    // Defensive, not required by anything observed directly: stdin is
    // already `/dev/null` (see `run_with_timeout`), which every pager
    // encountered treats as "not interactive" and so doesn't block on, but
    // forcing the pager to `cat` removes the question entirely rather than
    // relying on that behavior.
    cmd.env("MANPAGER", "cat").env("PAGER", "cat").arg(name);
    let raw = run_with_timeout(cmd, MAN_TIMEOUT)?;
    let text = strip_formatting(&raw);
    let lines: Vec<&str> = text.lines().collect();

    let name_section = section_body(&lines, "NAME")?;
    let (aliases, description) = parse_name_section(&name_section)?;

    let synopsis = match section_body(&lines, "SYNOPSIS") {
        Some(synopsis_lines) => filter_synopsis(&synopsis_lines, &aliases, name),
        None => String::new(),
    };

    if description.is_empty() && synopsis.is_empty() {
        return None;
    }
    Some(ManInfo {
        description,
        synopsis,
    })
}

/// Strips the two formatting encodings observed in practice: backspace
/// overstrike (`X\x08X` for bold, `_\x08X` for underline -- mandoc's own
/// rendering, confirmed emitted even when stdout isn't a terminal) and plain
/// ANSI SGR sequences (`\x1b[...m`), the latter not actually observed from
/// either toolchain tested but cheap to guard against in case some
/// configuration (`GROFF_SGR`, a colorized pager) enables it.
fn strip_formatting(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\u{1b}' && chars.get(i + 1) == Some(&'[') {
            let mut j = i + 2;
            while j < chars.len() && chars[j] != 'm' {
                j += 1;
            }
            i = (j + 1).min(chars.len());
        } else if i + 2 < chars.len() && chars[i + 1] == '\u{8}' {
            out.push(chars[i + 2]);
            i += 3;
        } else if chars[i] == '\u{8}' {
            i += 1;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// The lines between a top-level section header (a line with no leading
/// whitespace, exactly matching `header`) and the next one (or EOF) --
/// confirmed on both toolchains tested that every section header starts at
/// column 0 and every body line is indented under it, so that alone is
/// enough to find the boundary without hardcoding either one's specific
/// indentation width.
fn section_body<'a>(lines: &[&'a str], header: &str) -> Option<Vec<&'a str>> {
    let start = lines.iter().position(|l| l.trim_end() == header)?;
    let mut out = Vec::new();
    for line in &lines[start + 1..] {
        if is_section_header(line) {
            break;
        }
        out.push(*line);
    }
    Some(out)
}

fn is_section_header(line: &str) -> bool {
    !line.is_empty() && !line.starts_with(char::is_whitespace)
}

/// Splits "name1, name2 - some description" into (["name1", "name2"],
/// "some description"). Handles both the plain hyphen Linux's man-db uses
/// and the en dash macOS's mandoc renders instead -- confirmed directly on
/// both ("ls - list directory contents" vs. "gzip, gunzip, zcat –
/// compression/decompression tool..."). Lines are joined with a single
/// space first since a long name list or description can wrap across
/// several physical lines (confirmed: macOS's own gzip entry wraps its
/// description onto a second line).
fn parse_name_section(lines: &[&str]) -> Option<(Vec<String>, String)> {
    let joined = lines
        .iter()
        .map(|l| l.trim())
        .collect::<Vec<_>>()
        .join(" ");
    const SEPARATORS: [&str; 3] = [" - ", " \u{2013} ", " \u{2014} "];
    let (pos, sep_len) = SEPARATORS
        .iter()
        .filter_map(|sep| joined.find(sep).map(|pos| (pos, sep.len())))
        .min_by_key(|(pos, _)| *pos)?;
    let aliases = joined[..pos]
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let description = joined[pos + sep_len..].trim().to_string();
    Some((aliases, description))
}

/// Keeps only the SYNOPSIS lines that are actually `target`'s own, for a page
/// documenting several programs at once. Groups the section's lines into
/// entries -- a line starting (after trimming) with one of `aliases` as its
/// first whole word begins a new entry; anything else (an option-continuation
/// line, confirmed on both `git`'s and BSD `man`'s own multi-line synopses)
/// extends the entry it followed -- then keeps only the entries whose own
/// leading word is exactly `target`. Falls back to the whole section
/// verbatim if nothing matched (an unparsed-as-expected page shows something
/// rather than nothing).
fn filter_synopsis(lines: &[&str], aliases: &[String], target: &str) -> String {
    let mut entries: Vec<(&str, Vec<String>)> = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let first_word = trimmed.split_whitespace().next().unwrap_or("");
        if aliases.iter().any(|a| a == first_word) {
            entries.push((first_word, vec![trimmed.to_string()]));
        } else if let Some(last) = entries.last_mut() {
            last.1.push(trimmed.to_string());
        } else {
            entries.push(("", vec![trimmed.to_string()]));
        }
    }
    let matched: Vec<String> = entries
        .iter()
        .filter(|(alias, _)| *alias == target)
        .map(|(_, body)| body.join("\n"))
        .collect();
    if matched.is_empty() {
        lines
            .iter()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        matched.join("\n\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_macos_overstrike_bold_and_unicode_dash() {
        let raw = "N\u{8}NA\u{8}AM\u{8}ME\u{8}E\nl\u{8}ls\u{8}s \u{2013} list directory contents";
        let stripped = strip_formatting(raw);
        assert_eq!(stripped, "NAME\nls \u{2013} list directory contents");
    }

    #[test]
    fn strips_ansi_sgr() {
        assert_eq!(strip_formatting("\u{1b}[1mNAME\u{1b}[0m"), "NAME");
    }

    #[test]
    fn parses_gnu_single_program_name() {
        let lines = vec!["       ls - list directory contents"];
        let (aliases, desc) = parse_name_section(&lines).unwrap();
        assert_eq!(aliases, vec!["ls".to_string()]);
        assert_eq!(desc, "list directory contents");
    }

    #[test]
    fn parses_macos_wrapped_multi_name_with_en_dash() {
        let lines = vec![
            "     gzip, gunzip, zcat \u{2013} compression/decompression tool using Lempel-Ziv",
            "     coding (LZ77)",
        ];
        let (aliases, desc) = parse_name_section(&lines).unwrap();
        assert_eq!(aliases, vec!["gzip", "gunzip", "zcat"]);
        assert_eq!(
            desc,
            "compression/decompression tool using Lempel-Ziv coding (LZ77)"
        );
    }

    #[test]
    fn filters_shared_synopsis_to_just_the_target_program() {
        let lines = vec![
            "       gzip [ -acdfhklLnNrtvV19 ] [-S suffix] [ name ...  ]",
            "       gunzip [ -acfhklLnNrtvV ] [-S suffix] [ name ...  ]",
            "       zcat [ -fhLV ] [ name ...  ]",
        ];
        let aliases = vec!["gzip".to_string(), "gunzip".to_string(), "zcat".to_string()];
        assert_eq!(
            filter_synopsis(&lines, &aliases, "gunzip"),
            "gunzip [ -acfhklLnNrtvV ] [-S suffix] [ name ...  ]"
        );
    }

    #[test]
    fn filters_bsd_man_apropos_whatis_shared_synopsis() {
        let lines = vec![
            "     man [-adho] [-t | -w] [-M manpath] [-P pager] [-S mansect]",
            "         [-m arch[:machine]] [-p [eprtv]] [mansect] page ...",
            "",
            "     man -f [-d] [-M manpath] [-P pager] [-S mansect] keyword ...",
            "     whatis [-d] [-s mansect] keyword ...",
            "",
            "     man -k [-d] [-M manpath] [-P pager] [-S mansect] keyword ...",
            "     apropos [-d] [-s mansect] keyword ...",
        ];
        let aliases = vec!["man".to_string(), "apropos".to_string(), "whatis".to_string()];
        assert_eq!(
            filter_synopsis(&lines, &aliases, "whatis"),
            "whatis [-d] [-s mansect] keyword ..."
        );
        assert_eq!(
            filter_synopsis(&lines, &aliases, "apropos"),
            "apropos [-d] [-s mansect] keyword ..."
        );
        let man_only = filter_synopsis(&lines, &aliases, "man");
        assert!(man_only.contains("man [-adho]"));
        assert!(man_only.contains("[-m arch[:machine]]"));
        assert!(man_only.contains("man -f [-d]"));
        assert!(man_only.contains("man -k [-d]"));
        assert!(!man_only.contains("whatis ["));
        assert!(!man_only.contains("apropos ["));
    }

    #[test]
    fn keeps_multi_line_single_program_synopsis_together() {
        let lines = vec![
            "       git [-v | --version] [-h | --help] [-C <path>] [-c <name>=<value>]",
            "           [--exec-path[=<path>]] [--html-path] [--man-path] [--info-path]",
            "           <command> [<args>]",
        ];
        let aliases = vec!["git".to_string()];
        let result = filter_synopsis(&lines, &aliases, "git");
        assert_eq!(result.lines().count(), 3);
        assert!(result.contains("<command> [<args>]"));
    }

    #[test]
    fn falls_back_to_whole_section_when_nothing_matches() {
        let lines = vec!["   something unexpected here"];
        let aliases = vec!["foo".to_string()];
        assert_eq!(
            filter_synopsis(&lines, &aliases, "foo"),
            "something unexpected here"
        );
    }

    #[test]
    fn section_body_stops_at_next_header() {
        let text = "NAME\n     ls - list directory contents\n\nSYNOPSIS\n     ls [OPTION]...\n";
        let lines: Vec<&str> = text.lines().collect();
        let name = section_body(&lines, "NAME").unwrap();
        assert_eq!(name, vec!["     ls - list directory contents", ""]);
        let synopsis = section_body(&lines, "SYNOPSIS").unwrap();
        assert_eq!(synopsis, vec!["     ls [OPTION]..."]);
    }
}
