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
//! KNOWN PROTOTYPE GAP: `CrushHighlighter::highlight` wraps crush's existing,
//! already-ANSI-colored `syntax_highlight` output as a single opaque `StyledText`
//! span, rather than translating crush's own tokenization into reedline's
//! structured `(Style, &str)` spans natively. This is a spike shortcut, not a
//! claim that it's the right long-term design -- a real migration would want
//! syntax_highlight (or a caller of it) to build styled spans directly.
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
use crate::util::highlight::highlight_colors;
use nu_ansi_term::Style;
use reedline::{Completer, CompletionResult, Highlighter, Span, StyledText, Suggestion, ValidationResult, Validator};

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

impl Highlighter for CrushHighlighter {
    fn highlight(&self, line: &str, _cursor: usize) -> StyledText {
        let map = highlight_colors(&self.scope);
        let mut styled = StyledText::new();
        match crate::util::highlight::syntax_highlight(
            line,
            &map,
            &Some(self.scope.clone()),
            self.state.language_mode(),
        ) {
            // See this module's own doc comment: the whole already-ANSI-colored
            // string is pushed as one opaque span, relying on the terminal to
            // interpret the embedded escape codes verbatim -- a prototype shortcut.
            Ok(s) => styled.push((Style::default(), s)),
            Err(_) => styled.push((Style::default(), line.to_string())),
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
