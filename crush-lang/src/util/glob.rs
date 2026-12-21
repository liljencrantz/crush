use crate::lang::errors::CrushResult;
use crate::util::directory_lister::{Directory, DirectoryLister, directory_lister};
use crate::util::file::home;
use crate::util::glob::CompileState::{
    InitialState, Regular, WasAny, WasDot, WasDotDot, WasSeparator,
};
use std::collections::{HashSet, VecDeque};
use std::fmt::{Display, Formatter};
use std::path::{Path, PathBuf};

#[derive(Clone, PartialEq, Eq, Debug, Hash, PartialOrd, Ord)]
pub struct Glob {
    original: String,
    pattern: Vec<Tile>,
}

#[derive(Clone, PartialEq, Eq, Debug, Hash, PartialOrd, Ord, Copy)]
enum Tile {
    Char(char),
    Single,
    Any,
    Recursive,
    Separator,
    Parent,
    Home,
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
struct GlobResult {
    matches: bool,
    prefix: bool,
}

impl Display for Glob {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.original)
    }
}

#[derive(Clone, Copy)]
enum GlobMode {
    Glob,
    Complete,
}

enum CompileState {
    InitialState,
    WasAny,
    WasSeparator,
    WasDot,
    WasDotDot,
    Regular,
}

/// The characters of a glob's text, each with whether it was `\`-escaped. A `\` makes
/// the character after it literal (`\*`, `\?`, `\\`); a trailing `\` is itself literal.
fn glob_chars(s: &str) -> Vec<(char, bool)> {
    let mut res = Vec::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            res.push((chars.next().unwrap_or('\\'), true));
        } else {
            res.push((c, false));
        }
    }
    res
}

/// `s` with every `*`, `?` and `\` escaped with a `\`: the glob text matching exactly
/// `s`, with no wildcards.
pub fn escape_glob(s: &str) -> String {
    let mut res = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '*' | '?' | '\\') {
            res.push('\\');
        }
        res.push(c);
    }
    res
}

/// Whether a glob's text has a wildcard (an unescaped `*` or `?`).
pub fn has_wildcard(s: &str) -> bool {
    glob_chars(s).iter().any(|(c, escaped)| !escaped && matches!(c, '*' | '?'))
}

/// A glob literal's raw text, as the lexer gives it, made into a glob's text: every
/// escape sequence is decoded (`unescape_raw`), except `\*`, `\?` and `\\`, which stay
/// as they are, since in a glob they mean a literal `*`, `?` or `\` (see `Glob::new`).
pub fn unescape_glob_literal(s: &str) -> CrushResult<String> {
    let mut res = String::with_capacity(s.len());
    let mut segment = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(e @ ('*' | '?' | '\\')) => {
                    res.push_str(&crate::util::escape::unescape_raw(&segment)?);
                    segment.clear();
                    res.push('\\');
                    res.push(e);
                }
                Some(e) => {
                    segment.push('\\');
                    segment.push(e);
                }
                None => segment.push('\\'),
            }
        } else {
            segment.push(c);
        }
    }
    res.push_str(&crate::util::escape::unescape_raw(&segment)?);
    Ok(res)
}

fn compile(s: &str) -> Vec<Tile> {
    let mut res = Vec::new();
    let mut state = InitialState;
    for (c, escaped) in glob_chars(s) {
        // An escaped character is always just itself, whatever it is.
        if escaped {
            match state {
                InitialState | Regular | WasSeparator => {}
                WasAny => res.push(Tile::Any),
                WasDot => res.push(Tile::Char('.')),
                WasDotDot => {
                    res.push(Tile::Char('.'));
                    res.push(Tile::Char('.'));
                }
            }
            res.push(Tile::Char(c));
            state = Regular;
            continue;
        }
        match state {
            InitialState => {
                state = Regular;
                match c {
                    '~' => res.push(Tile::Home),
                    '.' => state = WasDot,
                    '*' => state = WasAny,
                    '/' => {
                        state = WasSeparator;
                        res.push(Tile::Separator)
                    }
                    '?' => res.push(Tile::Single),
                    c => res.push(Tile::Char(c)),
                }
            }

            Regular => match c {
                '*' => state = WasAny,
                '/' => {
                    state = WasSeparator;
                    res.push(Tile::Separator)
                }
                '?' => res.push(Tile::Single),
                c => res.push(Tile::Char(c)),
            },
            WasAny => {
                state = Regular;
                match c {
                    '*' => res.push(Tile::Recursive),
                    '?' => {
                        res.push(Tile::Any);
                        res.push(Tile::Single);
                    }
                    '/' => {
                        state = WasSeparator;
                        res.push(Tile::Any);
                        res.push(Tile::Separator);
                    }
                    c => {
                        res.push(Tile::Any);
                        res.push(Tile::Char(c));
                    }
                }
            }
            WasSeparator => {
                state = Regular;
                match c {
                    '.' => state = WasDot,
                    '*' => state = WasAny,
                    '/' => {
                        state = WasSeparator;
                        res.push(Tile::Separator)
                    }
                    '?' => res.push(Tile::Single),
                    c => res.push(Tile::Char(c)),
                }
            }
            WasDot => {
                state = Regular;
                match c {
                    '*' => {
                        res.push(Tile::Char('.'));
                        state = WasAny
                    }
                    '/' => {
                        state = WasSeparator;
                    }
                    '?' => {
                        res.push(Tile::Char('.'));
                        res.push(Tile::Single)
                    }
                    '.' => state = WasDotDot,
                    c => {
                        res.push(Tile::Char('.'));
                        res.push(Tile::Char(c))
                    }
                }
            }
            WasDotDot => match c {
                '*' => {
                    res.push(Tile::Char('.'));
                    res.push(Tile::Char('.'));
                    state = WasAny
                }
                '/' => {
                    res.push(Tile::Parent);
                    state = WasSeparator;
                }
                '?' => {
                    res.push(Tile::Char('.'));
                    res.push(Tile::Char('.'));
                    res.push(Tile::Single);
                    state = Regular
                }
                c => {
                    res.push(Tile::Char('.'));
                    res.push(Tile::Char('.'));
                    res.push(Tile::Char(c));
                    state = Regular
                }
            },
        }
    }

    match state {
        InitialState => {}
        WasAny => res.push(Tile::Any),
        WasSeparator => {}
        Regular => {}
        WasDot => {}
        WasDotDot => res.push(Tile::Parent),
    }
    res
}

impl Glob {
    /// The glob with the text `def`: `*` matches any run of characters within a path
    /// component, `**` any run across components, `?` any one character, and a `\`
    /// makes the character after it literal (`\*`, `\?`, `\\`). The text is kept as it
    /// is, escapes and all, as the glob's display.
    pub fn new(def: &str) -> Glob {
        Glob {
            original: def.to_string(),
            pattern: compile(def),
        }
    }

    pub fn matches(&self, v: &str) -> bool {
        glob_match(&self.pattern, v).matches
    }

    pub fn glob_files(&self, cwd: &Path, out: &mut Vec<PathBuf>) -> CrushResult<()> {
        self.glob_internal(cwd, out, GlobMode::Glob)
    }

    fn glob_internal(&self, cwd: &Path, out: &mut Vec<PathBuf>, mode: GlobMode) -> CrushResult<()> {
        match self.pattern.get(0) {
            Some(Tile::Separator) => glob_files(
                &self.pattern[1..],
                &PathBuf::from("/"),
                out,
                &directory_lister(),
                mode,
            ),

            Some(Tile::Home) => glob_files(
                &insert_home(&self.pattern, &home()?)?,
                &PathBuf::from("/"),
                out,
                &directory_lister(),
                mode,
            ),

            _ => glob_files(&self.pattern, cwd, out, &directory_lister(), mode),
        }
    }

    pub fn complete(&self, cwd: &Path, out: &mut Vec<String>) -> CrushResult<()> {
        let mut res = Vec::new();
        self.glob_internal(cwd, &mut res, GlobMode::Complete)?;
        let mut strs: Vec<_> = res
            .iter()
            .map(|p| pua_escape::from_path(p).into_owned())
            .collect();

        out.append(&mut strs);
        Ok(())
    }
}

struct GlobState<'s> {
    pattern: &'s [Tile],
    directory: PathBuf,
}

fn insert_home(glob: &[Tile], home: &Path) -> CrushResult<Vec<Tile>> {
    let mut res = Vec::new();
    // A home directory that isn't valid UTF-8 still globs: its raw bytes are
    // reserved characters, matched against the listed names' own.
    for c in pua_escape::from_path(home).chars().skip(1) {
        match c {
            '/' => res.push(Tile::Separator),
            cc => res.push(Tile::Char(cc)),
        }
    }
    res.extend_from_slice(&glob[1..]);
    Ok(res)
}

fn glob_file_match<'a>(
    pattern: &'a [Tile],
    path: &[char],
    entry: &Directory,
    out: &mut HashSet<PathBuf>,
    queue: &mut VecDeque<GlobState<'a>>,
    mode: GlobMode,
) -> CrushResult<()> {
    match (pattern.first(), path.first()) {
        (None, None) => match mode {
            GlobMode::Glob => {
                out.insert(entry.full_path.clone());
            }
            GlobMode::Complete => {}
        },
        (Some(Tile::Home), Some('~')) => {}
        (Some(Tile::Home), _) => {}
        (Some(Tile::Char(_)), None) | (Some(Tile::Single), None) => {}
        (Some(Tile::Any), None) => {
            if pattern.len() == 1 {
                match mode {
                    GlobMode::Glob => {
                        out.insert(entry.full_path.clone());
                    }
                    GlobMode::Complete => {}
                }
            }
            if entry.is_directory {
                if pattern[1..] == [Tile::Separator] {
                    out.insert(entry.full_path.clone());
                }

                if let Some(Tile::Separator) = pattern.get(1) {
                    queue.push_back(GlobState {
                        pattern: &pattern[2..],
                        directory: entry.full_path.clone(),
                    });
                }
            }
        }
        (Some(Tile::Recursive), None) => {
            if pattern.len() == 1 {
                out.insert(entry.full_path.clone());
            }
            if entry.is_directory {
                if pattern[1..] == [Tile::Separator] {
                    out.insert(entry.full_path.clone());
                }

                if let Some(Tile::Separator) = pattern.get(1) {
                    queue.push_back(GlobState {
                        pattern: &pattern[2..],
                        directory: entry.full_path.clone(),
                    });
                }

                queue.push_back(GlobState {
                    pattern,
                    directory: entry.full_path.clone(),
                });
            }
        }

        (Some(Tile::Separator), None) => {
            if pattern.len() == 1 {
                if entry.is_directory {
                    out.insert(entry.full_path.clone());
                }
            } else {
                if entry.is_directory {
                    queue.push_back(GlobState {
                        pattern: &pattern[1..],
                        directory: entry.full_path.clone(),
                    });
                }
            }
        }

        (Some(Tile::Parent), _) => {
            // This should be impossible
        }

        (None, Some(_)) => match mode {
            GlobMode::Glob => {}
            GlobMode::Complete => {
                let mut str = path.iter().collect::<String>();
                if entry.is_directory {
                    str.push('/');
                }
                out.insert(pua_escape::to_path_buf(&str));
            }
        },

        (Some(Tile::Char(ch1)), Some(ch2)) if ch1 == ch2 => {
            return glob_file_match(&pattern[1..], &path[1..], entry, out, queue, mode);
        }
        (Some(Tile::Char(_)), Some(_)) => {}
        (Some(Tile::Single), Some(_)) => {
            return glob_file_match(&pattern[1..], &path[1..], entry, out, queue, mode);
        }
        (Some(Tile::Any), Some(_)) | (Some(Tile::Recursive), Some(_)) => {
            glob_file_match(&pattern[1..], path, entry, out, queue, mode)?;
            glob_file_match(pattern, &path[1..], entry, out, queue, mode)?;
        }
        (Some(Tile::Separator), Some(_)) => {}
    }
    Ok(())
}

fn glob_files(
    pattern: &[Tile],
    cwd: &Path,
    out: &mut Vec<PathBuf>,
    lister: &impl DirectoryLister,
    mode: GlobMode,
) -> CrushResult<()> {
    if pattern.is_empty() {
        return Ok(());
    }

    let mut queue = VecDeque::new();
    let mut dedup = HashSet::new();

    queue.push_back(if matches!(pattern[0], Tile::Char('/')) {
        GlobState {
            pattern: &pattern[1..],
            directory: PathBuf::from("/"),
        }
    } else {
        GlobState {
            pattern,
            directory: cwd.to_path_buf(),
        }
    });

    while let Some(state) = queue.pop_front() {
        if state.pattern.starts_with(&[Tile::Parent]) {
            state.directory.parent().inspect(|parent| {
                queue.push_back(GlobState {
                    pattern: &state.pattern[1..],
                    directory: parent.to_path_buf(),
                });
            });
        } else {
            for entry in lister.list(&state.directory)? {
                // A name that isn't valid UTF-8 is matched too: each of its raw
                // bytes is one reserved character (see the `pua-escape` crate), so
                // `?` matches it and `\yXX` in the pattern spells it.
                let path_vec: Vec<char> = pua_escape::from_os_str(entry.name.as_os_str()).chars().collect();
                glob_file_match(
                    state.pattern,
                    &path_vec,
                    &entry,
                    &mut dedup,
                    &mut queue,
                    mode,
                )?;
            }
        }
    }

    for e in dedup.drain() {
        out.push(e);
    }
    Ok(())
}

/// `value` without its first character, which may be more than one byte long (any
/// non-ASCII character, a raw byte's reserved character included).
fn skip_char(value: &str) -> &str {
    let mut chars = value.chars();
    chars.next();
    chars.as_str()
}

/// Match a glob against a given static string.
/// Internally, it recursively calls itself.
/// This is used for matching against given strings, but can't really be
/// used to match against files in a directory.
fn glob_match(pattern: &[Tile], value: &str) -> GlobResult {
    let tile = pattern.first();
    match &tile {
        Some(Tile::Recursive) => match value.chars().next() {
            Some(_) => {
                let r = glob_match(&pattern[1..], value);
                if r.matches {
                    GlobResult {
                        matches: true,
                        prefix: true,
                    }
                } else {
                    glob_match(pattern, skip_char(value))
                }
            }
            None => GlobResult {
                matches: pattern.len() == 1,
                prefix: true,
            },
        },

        Some(Tile::Any) => match value.chars().next() {
            Some('/') => glob_match(&pattern[1..], &value),
            Some(_) => {
                let r = glob_match(&pattern[1..], value);
                if r.matches {
                    r
                } else {
                    glob_match(pattern, skip_char(value))
                }
            }
            None => GlobResult {
                matches: pattern.len() == 1,
                prefix: true,
            },
        },

        None => match value.chars().next() {
            None => GlobResult {
                matches: true,
                prefix: false,
            },
            Some(_) => GlobResult {
                matches: false,
                prefix: false,
            },
        },

        Some(Tile::Single) => match value.chars().next() {
            Some('/') => GlobResult {
                matches: false,
                prefix: false,
            },
            Some(_) => glob_match(&pattern[1..], skip_char(value)),
            None => GlobResult {
                matches: false,
                prefix: false,
            },
        },

        Some(Tile::Char(g)) => match value.chars().next() {
            Some(v) => {
                if *g == v {
                    glob_match(&pattern[1..], skip_char(value))
                } else {
                    GlobResult {
                        matches: false,
                        prefix: false,
                    }
                }
            }

            None => GlobResult {
                matches: false,
                prefix: false,
            },
        },

        Some(Tile::Separator) => match value.chars().next() {
            Some('/') => glob_match(&pattern[1..], skip_char(value)),
            Some(_) => GlobResult {
                matches: false,
                prefix: false,
            },
            None => GlobResult {
                matches: false,
                prefix: true,
            },
        },
        // `Tile::Parent` is only ever a literal component here -- `glob_match` matches
        // against a plain string, not a real filesystem path, so there's no directory
        // to actually walk up to (that's `glob_file_match`'s own job, where this same
        // tile is handled structurally and genuinely can't appear by the time it gets
        // there -- see that function's own `(Some(Tile::Parent), _)` arm). Ambiguous in
        // one specific way worth spelling out: `compile`'s own `WasDotDot` state folds
        // a following separator straight into this same tile (`'/' => { push(Parent);
        // ... }`, no separate `Tile::Separator` pushed) rather than emitting one
        // afterwards the way every other tile's own trailing separator does -- so a
        // bare ".." and a "../" with more pattern after it compile to the exact same
        // single `Tile::Parent` when it's the pattern's last tile (`compile("..")` and
        // `compile("../")` are indistinguishable Vec<Tile>s), but a `Tile::Parent`
        // anywhere *before* the last position can only have come from "../" (more
        // pattern follows it in the source, which only happens when a real separator
        // was there to continue past). Accept either shape of value when this is the
        // last tile; require the separator otherwise.
        Some(Tile::Parent) => {
            let mut chars = value.chars();
            match (chars.next(), chars.next()) {
                (Some('.'), Some('.')) => {
                    let rest = &value[2..];
                    match rest.strip_prefix('/') {
                        Some(after_slash) => glob_match(&pattern[1..], after_slash),
                        None if pattern.len() == 1 => glob_match(&pattern[1..], rest),
                        None => GlobResult {
                            matches: false,
                            prefix: rest.is_empty(),
                        },
                    }
                }
                (Some('.'), None) | (None, _) => GlobResult {
                    matches: false,
                    prefix: true,
                },
                _ => GlobResult {
                    matches: false,
                    prefix: false,
                },
            }
        }
        Some(Tile::Home) => match value.chars().next() {
            Some('~') => glob_match(&pattern[1..], skip_char(value)),
            Some(_) => GlobResult {
                matches: false,
                prefix: false,
            },
            None => GlobResult {
                matches: false,
                prefix: true,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::directory_lister::tests::FakeDirectoryLister;
    use itertools::Itertools;

    #[test]
    fn escaped_wildcards_are_literal() {
        let g = Glob::new("a\\*b*");
        assert!(g.matches("a*b1"));
        assert!(g.matches("a*b"));
        assert!(!g.matches("aXb1"));
        assert!(Glob::new("x\\?").matches("x?"));
        assert!(!Glob::new("x\\?").matches("xy"));
        assert!(Glob::new("a\\\\*").matches("a\\bc"));
        assert!(!Glob::new("a\\\\*").matches("abc"));
        assert_eq!(Glob::new("a\\*b*").to_string(), "a\\*b*");
        assert!(Glob::new(&escape_glob("we*ird?\\name")).matches("we*ird?\\name"));
        assert!(!Glob::new(&escape_glob("we*ird")).matches("weXird"));
        assert!(has_wildcard("a\\*b*"));
        assert!(!has_wildcard("a\\*b"));
        assert_eq!(unescape_glob_literal("a\\*b\\x41*\\ c").unwrap(), "a\\*bA* c");
        assert_eq!(unescape_glob_literal("a\\\\b\\?").unwrap(), "a\\\\b\\?");
    }

    #[test]
    fn test_glob_match() {
        assert_eq!(
            glob_match(&compile("**"), "a"),
            GlobResult {
                matches: true,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("**"), "a/b/c/d"),
            GlobResult {
                matches: true,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("**"), "a/b/c/d/"),
            GlobResult {
                matches: true,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("**/"), "a/"),
            GlobResult {
                matches: true,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("**/"), "a/b/c/d/"),
            GlobResult {
                matches: true,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("**/"), "a"),
            GlobResult {
                matches: false,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("**/"), "a/b/c/d"),
            GlobResult {
                matches: false,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("**a"), "aaa"),
            GlobResult {
                matches: true,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("**a/"), "aaa/"),
            GlobResult {
                matches: true,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("**a"), "aaa/"),
            GlobResult {
                matches: false,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("aaa/*"), "aaa"),
            GlobResult {
                matches: false,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("a/*/c"), "a/bbbb"),
            GlobResult {
                matches: false,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("?"), "a"),
            GlobResult {
                matches: true,
                prefix: false,
            }
        );
        assert_eq!(
            glob_match(&compile("a/"), "a"),
            GlobResult {
                matches: false,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("?/"), "a"),
            GlobResult {
                matches: false,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("a/?/c"), "a/b"),
            GlobResult {
                matches: false,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("a/?/c"), "a/bb"),
            GlobResult {
                matches: false,
                prefix: false,
            }
        );
        assert_eq!(
            glob_match(&compile("**a"), "bbb"),
            GlobResult {
                matches: false,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("*"), "a/b"),
            GlobResult {
                matches: false,
                prefix: false,
            }
        );
        assert_eq!(
            glob_match(&compile("**c"), "a/b"),
            GlobResult {
                matches: false,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile("a/*/c"), "a/b/c"),
            GlobResult {
                matches: true,
                prefix: false,
            }
        );
        assert_eq!(
            glob_match(&compile("a/b*/c"), "a/b/c"),
            GlobResult {
                matches: true,
                prefix: false,
            }
        );
        assert_eq!(
            glob_match(&compile("a/*b/c"), "a/d/c"),
            GlobResult {
                matches: false,
                prefix: false,
            }
        );
        assert_eq!(
            glob_match(&compile("a/*/c/"), "a/b/c/"),
            GlobResult {
                matches: true,
                prefix: false,
            }
        );
    }

    // Regression test: `glob_match` used to unconditionally panic on a `..` component
    // (`Tile::Parent`) instead of matching it. `..` is only ever a literal two-character
    // component here -- `glob_match` matches a plain string, not a real filesystem path
    // (that's `glob_file_match`'s own job, which handles `..` structurally and never
    // reaches this case) -- so it's matched literally, the same way `Tile::Home`'s
    // single-char `~` is.
    #[test]
    fn test_glob_match_parent() {
        assert_eq!(
            glob_match(&compile(".."), ".."),
            GlobResult {
                matches: true,
                prefix: false,
            }
        );
        assert_eq!(
            glob_match(&compile(".."), "../foo"),
            GlobResult {
                matches: false,
                prefix: false,
            }
        );
        assert_eq!(
            glob_match(&compile("../foo"), "../foo"),
            GlobResult {
                matches: true,
                prefix: false,
            }
        );
        // A strict prefix of ".." (one dot, or nothing yet) is itself a prefix match --
        // could still be extended to match, same as any other tile running out of value.
        assert_eq!(
            glob_match(&compile(".."), "."),
            GlobResult {
                matches: false,
                prefix: true,
            }
        );
        assert_eq!(
            glob_match(&compile(".."), ""),
            GlobResult {
                matches: false,
                prefix: true,
            }
        );
        // Anything that isn't ".." or a prefix of it is a flat non-match.
        assert_eq!(
            glob_match(&compile(".."), "a"),
            GlobResult {
                matches: false,
                prefix: false,
            }
        );
        // "../foo"'s own Tile::Parent is *not* the pattern's last tile, so (unlike the
        // bare ".." cases above) it can only have come from "../" -- a value missing
        // the separator is a flat non-match, not a prefix, once there's a wrong
        // character to point at.
        assert_eq!(
            glob_match(&compile("../foo"), "..foo"),
            GlobResult {
                matches: false,
                prefix: false,
            }
        );
        // Value ran out right after the two dots, before the required separator --
        // still extendable to a match, so this is a prefix.
        assert_eq!(
            glob_match(&compile("../foo"), ".."),
            GlobResult {
                matches: false,
                prefix: true,
            }
        );
    }

    fn lister() -> FakeDirectoryLister {
        let mut res = FakeDirectoryLister::new("/home/rabbit");
        res.add("tree", &vec!["a"]).add("tree/sub", &vec!["b", "c"]);
        res
    }

    fn check_file_glob_count(glob: &str, count: usize) {
        let mut out = Vec::new();
        glob_files(
            &compile(glob),
            &PathBuf::from(""),
            &mut out,
            &lister(),
            GlobMode::Glob,
        ).unwrap();
        assert_eq!(out.len(), count);
    }

    fn check_file_glob(glob: &str, matches: &[&str]) {
        let mut out = Vec::new();
        glob_files(
            &compile(glob),
            &PathBuf::from(""),
            &mut out,
            &lister(),
            GlobMode::Glob,
        ).unwrap();
        let set: HashSet<String> = out
            .drain(..)
            .map(|e| e.to_str().unwrap().to_string())
            .collect();
        assert_eq!(set.len(), matches.len());
        for el in matches {
            assert!(
                set.contains(*el),
                "The element '{}' wasn't present in glob result. The following items were found: {}",
                el,
                set.iter().map(|e| format!("'{}'", e)).join(", ")
            );
        }
    }

    #[test]
    fn test_glob_files_literal() {
        check_file_glob("tree", &["tree"]);
    }
    #[test]
    fn test_glob_files_single() {
        check_file_glob("tre?", &["tree"]);
    }
    #[test]
    fn test_glob_files_any() {
        check_file_glob("*", &["tree"]);
    }
    #[test]
    fn test_glob_files_recursive() {
        check_file_glob_count("**", 5);
    }
    #[test]
    fn test_glob_files_recursive_directories() {
        check_file_glob("**/", &["tree", "tree/sub"]);
    }

    #[test]
    fn test_glob_files_with_separator() {
        check_file_glob("tree/s*", &["tree/sub"]);
    }

    #[test]
    fn test_glob_files_leading_dot() {
        check_file_glob("./tree/s*", &["tree/sub"]);
    }

    #[test]
    fn test_glob_files_recursive_any() {
        check_file_glob_count("**/*", 4);
    }

    #[test]
    fn test_glob_files_recursive_any_directory() {
        check_file_glob("**/*/", &["tree/sub"]);
    }

    #[test]
    fn test_glob_files_single_recursive_any() {
        check_file_glob_count("?**/*", 4);
    }

    #[test]
    fn test_glob_files_trailing_letter() {
        check_file_glob("**b", &["tree/sub/b", "tree/sub"]);
    }
}
