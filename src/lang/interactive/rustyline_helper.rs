use crate::lang::ast::lexer::LanguageMode;
use crate::lang::ast::lexer::LanguageMode::Command;
use crate::lang::errors::CrushResult;
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::scope::Scope;
use crate::util::directory_lister::directory_lister;
use crate::util::highlight::highlight_colors;
use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::{CmdKind, Highlighter};
use rustyline::hint::{Hinter, HistoryHinter};
use rustyline::validate::{ValidationResult, Validator};
use rustyline::{Context, validate};
use rustyline_derive::Helper;
use std::borrow::Cow;
use std::borrow::Cow::{Borrowed, Owned};

#[derive(Helper)]
pub struct RustylineHelper {
    state: GlobalState,
    scope: Scope,
    hinter: HistoryHinter,
    // Only read by the real multi-line validation logic currently commented out in
    // Validator::validate below; kept so that logic can be reinstated without also
    // having to re-thread the mode through from construction.
    #[allow(dead_code)]
    mode: LanguageMode,
}

impl RustylineHelper {
    pub fn new(state: GlobalState, scope: Scope) -> RustylineHelper {
        RustylineHelper {
            state,
            scope,
            hinter: HistoryHinter {},
            mode: Command,
        }
    }

    fn complete_internal(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> CrushResult<(usize, Vec<Pair>)> {
        let mut res = crate::lang::completion::complete(
            line,
            pos,
            &self.scope,
            &self.state.parser(),
            &directory_lister(),
        )?;
        let crunched = res
            .drain(..)
            .map(|c| Pair {
                display: c.display().to_string(),
                replacement: c.replacement().to_string(),
            })
            .collect();
        Ok((pos, crunched))
    }

    fn highlight_internal(&self, line: &str, _cursor: usize) -> CrushResult<String> {
        let map = highlight_colors(&self.scope);
        // Not `self.mode` (stale, set once at construction and never updated -- see
        // that field's own doc comment): the real, currently-in-effect mode is
        // tracked on `GlobalState` instead, toggled by the interactive loop itself
        // (see `interactive::run`) whenever a line is *just* a bare `(`/`)` by
        // itself. Reading it here is what makes a continuation line -- typed after
        // such a `(`, now in `Expression` mode for as long as the session stays
        // there -- get lexed (and so highlighted) with expression-mode rules
        // instead of being assumed to start a fresh command every time.
        crate::util::highlight::syntax_highlight(
            line,
            &map,
            &Some(self.scope.clone()),
            self.state.language_mode(),
        )
    }
}

impl Completer for RustylineHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        ctx: &Context<'_>,
    ) -> Result<(usize, Vec<Pair>), ReadlineError> {
        // A completion failure (e.g. `$foo.` completed while `$foo` isn't bound to
        // anything yet -- an "Unknown value" error from the completion engine, not
        // anything wrong with the line itself) is routine while the user is still
        // typing, not a reason to disturb what they've typed. `ReadlineError` has no
        // "ignore and keep editing" variant of its own, only ones rustyline's outer
        // edit loop treats as ending the line (e.g. `Interrupted`, handled the same
        // as Ctrl-C -- discarding the in-progress line and starting a fresh prompt,
        // which is what used to happen here). Reporting no completions at all, the
        // same way a line that simply has nothing to complete does, is the only
        // option that leaves the line alone.
        Ok(self.complete_internal(line, pos, ctx).unwrap_or((pos, vec![])))
    }
}

impl Hinter for RustylineHelper {
    type Hint = String;
    fn hint(&self, line: &str, pos: usize, ctx: &Context<'_>) -> Option<String> {
        self.hinter.hint(line, pos, ctx)
    }
}

impl Highlighter for RustylineHelper {
    fn highlight<'l>(&self, line: &'l str, pos: usize) -> Cow<'l, str> {
        match self.highlight_internal(line, pos) {
            Ok(s) => Cow::Owned(s),
            Err(_) => Cow::Borrowed(line),
        }
    }

    fn highlight_prompt<'b, 's: 'b, 'p: 'b>(
        &'s self,
        prompt: &'p str,
        _default: bool,
    ) -> Cow<'b, str> {
        Borrowed(prompt)
    }

    fn highlight_hint<'h>(&self, hint: &'h str) -> Cow<'h, str> {
        Owned("\x1b[1m".to_owned() + hint + "\x1b[m")
    }

    fn highlight_char(&self, _line: &str, _pos: usize, _forced: CmdKind) -> bool {
        true
    }
}

impl Validator for RustylineHelper {
    fn validate(
        &self,
        _ctx: &mut validate::ValidationContext,
    ) -> rustyline::Result<validate::ValidationResult> {
        Ok(ValidationResult::Valid(None))
        /*
        let input = _ctx.input().to_string();
        if input.trim() == "!!" {
            return Ok(ValidationResult::Valid(None));
        }
        if let Ok(closed) = self.state.parser().close_command(&input) {
            match self.state.parser().ast(&closed, self.mode) {
                Ok(_) => Ok(if closed == input {
                    ValidationResult::Valid(None)
                } else {
                    ValidationResult::Incomplete
                }),
                Err(_) => Ok(ValidationResult::Invalid(None)),
            }
        } else {
            Ok(ValidationResult::Invalid(None))
        }
        */
    }

    fn validate_while_typing(&self) -> bool {
        true
    }
}
