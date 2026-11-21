//! reedline-based replacement for the old rustyline_helper.rs, built as a migration
//! spike (see docs/superpowers/... discussion) -- validating whether reedline is a
//! viable swap for rustyline, primarily to get fish-style per-candidate completion
//! descriptions. Unlike rustyline's single `#[derive(Helper)]` struct implementing
//! four traits at once, reedline wires each concern in separately via its own
//! `Box<dyn Trait>` builder methods (`with_completer`/`with_highlighter`/
//! `with_validator`; hinting uses reedline's own built-in `DefaultHinter` directly,
//! see `interactive::run` -- crush never did anything beyond rustyline's built-in
//! `HistoryHinter` either, so there's nothing custom to port there).
//!
//! KNOWN PROTOTYPE GAP: completion descriptions are NOT actually wired up here --
//! crush's own `Completion` struct (src/lang/completion/mod.rs) has no description
//! field yet (see todo.md's "Completion descriptions" entry), so `Suggestion.
//! description` below is always `None`. Threading a real description through (e.g.
//! from fish's own tab-separated output, already discarded today -- see
//! `fish_complete_cmd` in builtins/control/cmd.rs) is follow-up work once the editor
//! swap itself is validated.

use crate::lang::errors::CrushResult;
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::scope::Scope;
use crate::util::directory_lister::directory_lister;
use crate::util::highlight::{classify_tokens, highlight_colors};
use nu_ansi_term::{Color, Style};
use reedline::{Completer, CompletionResult, Highlighter, Span, StyledText, Suggestion, ValidationResult, Validator};
use std::cmp::min;

pub struct CrushCompleter {
    state: GlobalState,
    scope: Scope,
}

impl CrushCompleter {
    pub fn new(state: GlobalState, scope: Scope) -> Self {
        CrushCompleter { state, scope }
    }

    fn complete_internal(&self, line: &str, pos: usize) -> CrushResult<Vec<Suggestion>> {
        let mut res = crate::lang::completion::complete(
            line,
            pos,
            &self.scope,
            &self.state.parser(),
            &directory_lister(),
        )?;
        Ok(res
            .drain(..)
            .map(|c| Suggestion {
                value: c.replacement().to_string(),
                display_override: Some(c.display().to_string()),
                description: None,
                style: None,
                extra: None,
                span: Span::new(pos, pos),
                append_whitespace: false,
                match_indices: None,
            })
            .collect())
    }
}

impl Completer for CrushCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
        // Same reasoning as the old rustyline Completer impl's own doc comment: a
        // completion failure (e.g. `$foo.` completed before `$foo` is bound to
        // anything) is routine while the user is still typing, not a reason to
        // disturb the line -- reedline's own `Completer::complete` has no `Result`
        // to propagate an error through anyway (unlike rustyline's), so an empty
        // suggestion list is the only sensible fallback either way.
        let suggestions = self.complete_internal(line, pos).unwrap_or_default();
        CompletionResult::fresh(suggestions)
    }
}

pub struct CrushHighlighter {
    state: GlobalState,
    scope: Scope,
}

impl CrushHighlighter {
    pub fn new(state: GlobalState, scope: Scope) -> Self {
        CrushHighlighter { state, scope }
    }
}

/// Parses one of crush's own highlight color values (always a plain `"\x1b[<code>
/// (;<code>)*m"` SGR escape sequence -- see `builtins/term.rs`'s `$term.*`
/// constants, which is all `highlight_colors`' entries are ever built from, default
/// or user-reassigned) into a real `nu_ansi_term::Style`, instead of treating it as
/// opaque text to embed in a span -- reedline measures a `StyledText` span's
/// on-screen width from the span's own string length, with no notion of "these
/// bytes are an invisible escape code", so handing it a pre-colored string (this
/// function's previous shape, kept achival for the prototype's own commit history)
/// corrupted its line-wrap math. A real `Style` lets reedline do its own painting
/// and accounting correctly.
///
/// Covers exactly the codes crush's own built-in color constants use (plain
/// foreground SGR codes, `1` bold, `4` underline, `0` reset) -- an arbitrary
/// user-supplied escape sequence using a code outside that set is silently
/// ignored for that one code (falls back to the style accumulated so far), not an
/// error: this mirrors `syntax_highlight`'s own existing tolerance for "whatever
/// the user put in `$crush.highlight`", which never tried to validate it either.
fn ansi_to_style(ansi: &str) -> Style {
    let mut style = Style::new();
    let Some(codes) = ansi.strip_prefix("\x1b[").and_then(|s| s.strip_suffix('m')) else {
        return style;
    };
    for code in codes.split(';') {
        style = match code {
            "0" => Style::new(),
            "1" => style.bold(),
            "4" => style.underline(),
            "30" => style.fg(Color::Black),
            "31" => style.fg(Color::Red),
            "32" => style.fg(Color::Green),
            "33" => style.fg(Color::Yellow),
            "34" => style.fg(Color::Blue),
            "35" => style.fg(Color::Magenta),
            "36" => style.fg(Color::Cyan),
            "37" => style.fg(Color::White),
            "90" => style.fg(Color::DarkGray),
            "91" => style.fg(Color::LightRed),
            "92" => style.fg(Color::LightGreen),
            "93" => style.fg(Color::LightYellow),
            "94" => style.fg(Color::LightBlue),
            "95" => style.fg(Color::LightMagenta),
            "96" => style.fg(Color::LightCyan),
            "97" => style.fg(Color::White),
            _ => style,
        };
    }
    style
}

impl Highlighter for CrushHighlighter {
    fn highlight(&self, line: &str, _cursor: usize) -> StyledText {
        let map = highlight_colors(&self.scope);
        // `classify_tokens` is the same structured (token, category) pass
        // `syntax_highlight` itself calls before ever touching ANSI strings (see
        // util/highlight.rs) -- reused directly here instead of parsing back out
        // of `syntax_highlight`'s own already-colored output.
        let (classified, had_lexer_error) =
            classify_tokens(line, &Some(self.scope.clone()), self.state.language_mode());
        let mut styled = StyledText::new();
        let mut pos = 0;
        for (tok, category) in classified {
            let start = min(tok.location().start, line.len());
            let end = min(tok.location().end, line.len());
            if pos < start {
                styled.push((Style::default(), line[pos..start].to_string()));
            }
            let style = category
                .and_then(|c| map.get(c))
                .map(|c| ansi_to_style(c))
                .unwrap_or_default();
            styled.push((style, line[start..end].to_string()));
            pos = end;
        }
        if pos < line.len() {
            let style = if had_lexer_error {
                map.get("error").map(|c| ansi_to_style(c)).unwrap_or_default()
            } else {
                Style::default()
            };
            styled.push((style, line[pos..].to_string()));
        }
        styled
    }
}

pub struct CrushValidator;

impl Validator for CrushValidator {
    fn validate(&self, _line: &str) -> ValidationResult {
        // Matches the old rustyline Validator impl, which was also always Valid --
        // the real multiline validation logic was already commented out there
        // before this migration spike, so there's nothing live to port.
        ValidationResult::Complete
    }
}
