use super::location::Location;
use super::token::Token;
use crate::lang::any_str::AnyStr;
use arcstr::ArcStr;
use std::fmt::{Display, Formatter, Write};
use std::iter::Peekable;
use std::str::CharIndices;

#[derive(Clone, Copy, Debug)]
pub enum LanguageMode {
    Command,
    Expression,
}

#[derive(Clone, Copy, Debug)]
pub enum TokenizerMode {
    SkipComments,
    IncludeComments,
}

pub struct Lexer<'input> {
    mode: Vec<LanguageMode>,
    tokenizer_mode: TokenizerMode,
    full_str: &'input str,
    /// The same text as `full_str`, but owned/shared rather than borrowed -- every
    /// text-bearing `Token` this lexer produces is a zero-copy `AnyStr::OwnedSlice`
    /// of this one `ArcStr` (see `text_at`), so the whole lex pays for exactly one
    /// allocation (building this field, here, once) instead of one per token the
    /// way building a fresh `String` per token used to.
    shared: ArcStr,
    chars: Peekable<CharIndices<'input>>,
    /// Byte offset right after the end of the last token returned. Used, together with
    /// `prev_item_end`, to decide whether a bare `.` encountered in command mode is
    /// immediately adjacent to something a member can be accessed on (e.g. `$foo.bar`)
    /// rather than the start of an unrelated bareword/path literal (e.g. `.crush`,
    /// `cat.txt`) -- those already consume any embedded `.` themselves before control
    /// ever returns here, so this only matters for a `.` encountered as the very first
    /// character of a fresh token.
    prev_end: usize,
    /// Whether the last token returned is something a member can be accessed on
    /// (a `$variable`, a closing `)`/`]`/`}`, a quoted literal, or a number) -- see
    /// `prev_end`. A number followed by `.` and a member name never gets this far, as
    /// `scan_number` rejects it (see `member_of_number_literal`); a number is still
    /// listed so a `.` after one that isn't followed by a name (`1.`) lexes as it did.
    prev_item_end: bool,
    /// Whether the last token returned was a `MemberOperator`. The token immediately
    /// following it is the member name, and must be scanned with a narrower,
    /// identifier-style charset that excludes `.` -- otherwise `$foo.bar.baz` would
    /// swallow `bar.baz` as a single member name instead of stopping at the second
    /// `.` so it can chain.
    prev_was_member_operator: bool,
    /// Whether the last token returned can end an expression-mode operand (see
    /// `ends_operand`). In expression mode, a `-` directly followed by a digit is the
    /// sign of a number literal unless it comes right after one, where it's the binary
    /// minus: `(-5)` is the literal -5, but `(a -5)` and `($x-5)` subtract.
    prev_ends_operand: bool,
}

pub type Spanned = Result<(usize, Token, usize), LexicalError>;

/// Where a regex literal ends: given the text right after its opening `^(`, the byte
/// offset of the `)` that closes it, or `None` if nothing does. Parentheses nest, and a
/// `\` escapes the character after it, so `\(` and `\)` don't count; every other
/// character, `/` included, is ordinary. The pattern is the text before that offset,
/// verbatim -- escapes are only skipped over here, the regex engine reads them itself.
pub fn regex_literal_end(body: &str) -> Option<usize> {
    let mut depth = 1usize;
    let mut chars = body.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '\\' => {
                chars.next()?;
            }
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

impl<'input> Lexer<'input> {
    pub fn new(
        input: &'input str,
        initial_mode: LanguageMode,
        tokenizer_mode: TokenizerMode,
    ) -> Self {
        Lexer {
            mode: vec![initial_mode],
            tokenizer_mode,
            full_str: input,
            shared: ArcStr::from(input),
            chars: input.char_indices().peekable(),
            prev_end: 0,
            prev_item_end: false,
            prev_was_member_operator: false,
            prev_ends_operand: false,
        }
    }

    /// Zero-copy: an `AnyStr` referencing `self.shared[location.start..location.end]`
    /// -- an `ArcStr` clone (an atomic refcount bump) plus `location` itself, not a
    /// fresh allocation.
    fn text_at(&self, location: Location) -> AnyStr {
        AnyStr::slice_of(self.shared.clone(), location)
    }

    fn next_command(&mut self) -> Option<Spanned> {
        loop {
            let cc = self.chars.next();
            match cc {
                Some((i, '{')) => return Some(Token::BlockStart(Location::from(i)).into()),
                Some((i, '}')) => return Some(Token::BlockEnd(Location::from(i)).into()),
                Some((i, ':')) => return Some(self.scan_colon(i)),

                Some((i, '(')) => return Some(self.scan_expr_mode_start(i)),

                Some((i, ')')) => return Some(self.scan_sub_end(i)),

                Some((i, '[')) => return Some(Token::GetItemStart(Location::from(i)).into()),
                Some((i, '&')) => return Some(Token::Background(Location::from(i)).into()),
                Some((i, ']')) => return Some(Token::GetItemEnd(Location::from(i)).into()),
                Some((i, '|')) => return Some(Token::Pipe(Location::from(i)).into()),
                Some((i, ';')) => {
                    return Some(Token::Separator(AnyStr::Borrowed(";"), Location::from(i)).into());
                }
                Some((i, '\n')) => {
                    return Some(Token::Separator(AnyStr::Borrowed("\n"), Location::from(i)).into());
                }
                Some((i, '\\')) => match self.chars.peek() {
                    Some((_, '\n')) => {
                        self.chars.next();
                        continue;
                    }
                    // A `\` immediately followed by anything other than a newline
                    // starts a bareword/glob/path literal with that escaped
                    // character, e.g. `\ hello` (a literal leading space) -- see
                    // `scan_string_or_file_or_glob`.
                    Some(_) => {
                        // The last byte of the escaped character, which may be more
                        // than one byte long (`\ö`).
                        let (idx2, ch) = self.chars.next().unwrap();
                        return self.scan_string_or_file_or_glob(i, idx2 + ch.len_utf8() - 1);
                    }
                    None => return Some(Err(LexicalError::UnexpectedEOFWithSuggestion('\n'))),
                },

                Some((_, '!')) => return Some(Err(LexicalError::UnexpectedCharacter('!'))),

                Some((i, '@')) => return Some(self.scan_at(i)),

                Some((i, '=')) => return Some(Token::Equals(Location::from(i)).into()),

                Some((i, '#')) => {
                    let mut end_idx = i;
                    loop {
                        let cc2 = self.chars.peek();
                        match cc2 {
                            None => {
                                self.chars.next();
                                break;
                            }
                            Some((_, '\n')) => {
                                break;
                            }
                            // The comment's last byte: a character may be more than
                            // one byte long (`# ö`).
                            Some((i2, ch)) => {
                                end_idx = *i2 + ch.len_utf8() - 1;
                                self.chars.next();
                            }
                        }
                    }
                    if matches!(self.tokenizer_mode, TokenizerMode::IncludeComments) {
                        let loc = Location::new(i, end_idx + 1);
                        return Some(Token::Comment(self.text_at(loc), loc).into());
                    }
                }

                Some((i, ch)) if number_char(ch) => {
                    return Some(self.scan_number(i, string_or_file_or_glob_char));
                }

                Some((i, '$')) => {
                    if let Some((_, '(')) = self.chars.peek() {
                        self.mode.push(LanguageMode::Command);
                        self.chars.next();
                        return Some(Token::SubStart(Location::new(i, i + 2)).into());
                    }

                    let mut end_idx = i;

                    loop {
                        let cc2 = self.chars.peek();
                        match cc2 {
                            Some((_, ch2)) if identifier_char(*ch2) => {
                                end_idx = self.chars.next().unwrap().0;
                            }
                            _ => break,
                        }
                    }
                    let loc = Location::new(i, end_idx + 1);
                    return Some(Token::Identifier(self.text_at(loc), loc).into());
                }

                Some((i, '^')) => return Some(self.scan_regex(i)),

                Some((i, '-')) => {
                    let mut end_idx = i;
                    // The optional second `-` (`--foo`/bare `--`) is consumed here
                    // unconditionally -- `end_idx` must track it explicitly, since
                    // nothing else will: if nothing follows (a bare `--`), the loop
                    // below never runs at all, and the token's own reported span
                    // would otherwise still end at the first dash, one character
                    // short of what was actually consumed from `self.chars`.
                    if let Some((i2, '-')) = self.chars.peek() {
                        end_idx = *i2;
                        self.chars.next();
                    }

                    loop {
                        let cc2 = self.chars.peek();
                        match cc2 {
                            Some((_, ch2)) if identifier_char(*ch2) || *ch2 == '-' => {
                                end_idx = self.chars.next().unwrap().0;
                            }
                            _ => break,
                        }
                    }
                    let loc = Location::new(i, end_idx + 1);
                    return Some(Token::Flag(self.text_at(loc), loc).into());
                }

                // A `.` immediately following something a member can be accessed on
                // (no whitespace gap -- `prev_end` is exactly `i`) is member access, e.g.
                // `$foo.bar`. Checked before the generic bareword arm below, which would
                // otherwise swallow it as the start of a path literal like `.crush`; if
                // the guard fails, match falls through to that arm as usual, so `.crush`
                // and `cat.txt` are completely unaffected -- this only ever fires for a
                // `.` encountered as the very first character of a fresh token.
                Some((i, '.')) if i == self.prev_end && self.prev_item_end => {
                    return Some(Token::MemberOperator(Location::from(i)).into());
                }

                // The member name right after a `MemberOperator` (see
                // `prev_was_member_operator`'s doc comment): a narrower, identifier-style
                // scan so a second `.` isn't swallowed into the same token, letting
                // `$foo.bar.baz` chain instead of reading `bar.baz` as one member name.
                Some((i, ch)) if self.prev_was_member_operator && identifier_first_char(ch) => {
                    let mut end_idx = i;
                    loop {
                        let cc2 = self.chars.peek();
                        match cc2 {
                            Some((_, ch2)) if identifier_char(*ch2) => {
                                end_idx = self.chars.next().unwrap().0;
                            }
                            _ => break,
                        }
                    }
                    let loc = Location::new(i, end_idx + 1);
                    return Some(Token::String(self.text_at(loc), loc).into());
                }

                Some((i, ch)) if string_or_file_or_glob_first_char(ch) => {
                    return self.scan_string_or_file_or_glob(i, i);
                }

                Some((i, '"')) => return Some(self.scan_quoted_string(i)),

                Some((i, '\'')) => return Some(self.scan_single_quoted(i)),

                Some((_, ch)) if whitespace_char(ch) => continue,
                Some((_, ch)) => return Some(Err(LexicalError::UnexpectedCharacter(ch))),
                None => return None, // End of file
            }
        }
    }

    fn scan_colon(&mut self, i: usize) -> Spanned {
        match self.chars.peek() {
            Some((_, '=')) => {
                self.chars.next();
                Token::Declare(Location::new(i, i + 2)).into()
            }
            // `:` is no longer the member-access operator (`.` is) -- its
            // only remaining job is a closure parameter's type annotation
            // (`|x: integer|`), a distinct token so removing `.`'s dual
            // role here doesn't take that unrelated use of `:` away too.
            _ => Token::TypeAnnotationColon(Location::from(i)).into(),
        }
    }

    fn scan_expr_mode_start(&mut self, i: usize) -> Spanned {
        self.mode.push(LanguageMode::Expression);
        Token::ExprModeStart(Location::from(i)).into()
    }

    fn scan_sub_end(&mut self, i: usize) -> Spanned {
        if self.mode.len() == 1 {
            return Err(LexicalError::MismatchedSubEnd);
        }
        self.mode.pop();
        Token::SubEnd(Location::from(i)).into()
    }

    fn scan_at(&mut self, i: usize) -> Spanned {
        match self.chars.peek() {
            Some((_, '@')) => {
                self.chars.next();
                Token::Named(Location::new(i, i + 2)).into()
            }
            _ => Token::Unnamed(Location::from(i)).into(),
        }
    }

    /// Scans a `^(...)` regex literal, given that the `^` has already been consumed
    /// from `self.chars` at byte offset `i`. Shared verbatim between `next_command`
    /// and `next_expr` -- regex literals have exactly one shape regardless of mode.
    /// Where the literal ends is `regex_literal_end`'s call, the one rule `repr` also
    /// uses to decide whether a regex has a literal.
    fn scan_regex(&mut self, i: usize) -> Spanned {
        match self.chars.peek() {
            Some((_, '(')) => {
                self.chars.next();
                let body_start = i + 2;
                let end = match regex_literal_end(&self.full_str[body_start..]) {
                    Some(offset) => body_start + offset,
                    None => return Err(LexicalError::UnexpectedEOFWithSuggestion(')')),
                };
                // Consume up to and including the closing `)`.
                while let Some((j, _)) = self.chars.next() {
                    if j == end {
                        break;
                    }
                }
                let text = self.text_at(Location::new(body_start, end));
                Token::Regex(text, Location::new(i, end + 1)).into()
            }
            Some((_, ch2)) => Err(LexicalError::UnexpectedCharacterWithSuggestion(*ch2, '(')),
            _ => Err(LexicalError::UnexpectedEOFWithSuggestion('(')),
        }
    }

    /// Scans a numeric literal (integer, float, or duration), given that its first
    /// character -- a digit, or the `-` sign of a negative literal in expression mode,
    /// with a digit next -- has already been consumed from `self.chars` at byte offset `i`.
    /// `duration_word_char` is the continuation-character predicate
    /// `match_duration_suffix` uses to confirm a recognized duration suffix (`5s`,
    /// `3h`, ...) isn't itself the start of a longer word -- `next_command` passes
    /// `string_or_file_or_glob_char` (a bareword/file/glob may follow), `next_expr`
    /// passes `identifier_char` (only an identifier may).
    fn scan_number(&mut self, i: usize, duration_word_char: fn(char) -> bool) -> Spanned {
        let mut end_idx = i;
        let mut had_period = false;
        loop {
            let cc2 = self.chars.peek().copied();
            match cc2 {
                // Only consume the `.` as the start of a fractional part
                // if a digit actually follows -- `5.3` is a real float,
                // but `5.__neg__` is a number followed by member access,
                // which `member_of_number_literal` rejects below.
                // `Peekable` only looks one character ahead directly, so
                // check the one after that via a cloned iterator instead
                // of consuming the `.` before knowing which case this is.
                Some((_, '.'))
                    if !had_period && {
                        let mut lookahead = self.chars.clone();
                        lookahead.next();
                        matches!(lookahead.peek(), Some((_, ch3)) if number_char(*ch3))
                    } =>
                {
                    had_period = true;
                    end_idx = self.chars.next().unwrap().0;
                }
                Some((_, ch2)) if number_or_underscore_char(ch2) => {
                    end_idx = self.chars.next().unwrap().0;
                }
                _ => break,
            }
        }

        if !had_period {
            if let Some((n_chars, suffix_end)) =
                match_duration_suffix(&self.chars, duration_word_char)
            {
                for _ in 0..n_chars {
                    self.chars.next();
                }
                if let Some(err) = self.member_of_number_literal(i, suffix_end + 1, duration_word_char) {
                    return Err(err);
                }
                let loc = Location::new(i, suffix_end + 1);
                return Token::Duration(self.text_at(loc), loc).into();
            }
        }

        if let Some(err) = self.member_of_number_literal(i, end_idx + 1, duration_word_char) {
            return Err(err);
        }

        // A letter/digit/underscore glued directly onto the end of a
        // number, with no recognized duration suffix to explain it (e.g.
        // `123abc`), is one malformed token, not a number immediately
        // followed by an unrelated word -- consume the rest of it too, so
        // the error names the whole thing rather than just its leading
        // digits.
        if let Some((_, ch2)) = self.chars.peek() {
            if identifier_first_char(*ch2) {
                let mut err_end = end_idx;
                loop {
                    match self.chars.peek() {
                        Some((_, ch3)) if identifier_char(*ch3) => {
                            err_end = self.chars.next().unwrap().0;
                        }
                        _ => break,
                    }
                }
                return Err(LexicalError::InvalidNumericLiteral(
                    self.full_str[i..err_end + 1].to_string(),
                ));
            }
        }

        let loc = Location::new(i, end_idx + 1);
        if had_period {
            Token::Float(self.text_at(loc), loc).into()
        } else {
            Token::Integer(self.text_at(loc), loc).into()
        }
    }

    /// The error for a member accessed directly on the number literal that spans
    /// `start..end` (`5.__add__`, `1.5.is_nan`, `3s.seconds`, `-5.__neg__`), if a `.`
    /// and a member name follow it. A human can't tell whether `-5.__neg__` is
    /// `-(5.__neg__)` or `(-5).__neg__`, nor whether `1.5.is_nan` is `(1.5).is_nan` or
    /// `1.(5.is_nan)`, so neither reading is picked: the literal must be
    /// parenthesised, `(5).__add__`. Both modes, and the duration suffix, end up here.
    /// A `.` that starts a fractional part (`1.5`) has already been consumed into the
    /// literal by now, and one followed by anything but a member name (`1.`, `1..2`)
    /// is left alone. Nor is a number that is itself a member name (`$x.5.y`) checked.
    /// The error names the whole word (every following `word_char` or `.`, so all of
    /// `10.0.0.1` or `5.txt`), since it may as well have been meant as a path or a string.
    fn member_of_number_literal(
        &mut self,
        start: usize,
        end: usize,
        word_char: fn(char) -> bool,
    ) -> Option<LexicalError> {
        if self.prev_was_member_operator {
            return None;
        }
        let mut lookahead = self.chars.clone();
        match lookahead.next() {
            Some((_, '.')) => {}
            _ => return None,
        }
        let member_start = match lookahead.peek() {
            Some((j, ch)) if identifier_char(*ch) => *j,
            _ => return None,
        };
        let mut member_end = member_start;
        while let Some((j, ch)) = lookahead.peek().copied() {
            if !(identifier_char(ch) || word_char(ch) || ch == '.') {
                break;
            }
            member_end = j + ch.len_utf8();
            lookahead.next();
        }
        self.chars = lookahead;
        Some(LexicalError::MemberOfNumberLiteral {
            literal: self.full_str[start..end].to_string(),
            rest: self.full_str[member_start..member_end].to_string(),
        })
    }

    fn scan_quoted_string(&mut self, i: usize) -> Spanned {
        let end_idx;
        loop {
            let cc2 = self.chars.next();
            match cc2 {
                Some((i2, '"')) => {
                    end_idx = i2;
                    break;
                }

                Some((_, '\\')) => {
                    self.chars.next();
                }

                None => return Err(LexicalError::MismatchedDoubleQuote),

                _ => {}
            }
        }

        let loc = Location::new(i, end_idx + 1);
        Token::QuotedString(self.text_at(loc), loc).into()
    }

    /// A single-quoted span, `'...'`. Reserved for future binary literals: the parser
    /// rejects the `SingleQuoted` token with a message saying so (see `CrushError`'s
    /// `From<ParseError>`), but the lexer still recognizes the whole span, so that the
    /// error points at it and highlighting doesn't fall apart after it.
    fn scan_single_quoted(&mut self, i: usize) -> Spanned {
        let end_idx;
        loop {
            let cc2 = self.chars.next();
            match cc2 {
                Some((i2, '\'')) => {
                    end_idx = i2;
                    break;
                }

                Some((_, '\\')) => {
                    self.chars.next();
                }

                None => return Err(LexicalError::MismatchedSingleQuote),

                _ => {}
            }
        }

        let loc = Location::new(i, end_idx + 1);
        Token::SingleQuoted(self.text_at(loc), loc).into()
    }

    /// Scans the rest of a bareword/glob/path literal in command mode, given that
    /// the token's first character has already been consumed from `self.chars` at
    /// byte offset `start` -- `end_idx` is the offset of that character's last byte,
    /// or, if the first character was itself the second half of a `\`-escape (see
    /// the two call sites), of the escaped character's last byte.
    ///
    /// Continues consuming ordinary bareword characters (`string_or_file_or_glob_char`)
    /// and `\`-escape pairs -- a backslash followed by any other character at all,
    /// consumed as an atomic, never-terminating unit the same way a quoted
    /// string's own `\`-escapes are -- until a real terminator. This is what lets
    /// `\ ` embed a literal space in an otherwise bare token instead of ending it
    /// early, the same escape syntax (`\n`, `\xHH`, `\uHHHH`, `\UHHHHHHHH`, `\` +
    /// anything else literally) `unescape` gives a *quoted*
    /// string -- actually decoding those escapes happens later, once this
    /// raw, still-escaped text is turned into a value (`Node::compile`), exactly
    /// like it already does for a quoted literal.
    ///
    /// Classifying the result as `Glob`/`Path`/`String` happens on this raw text. Only
    /// an *unescaped* `*` or `?` makes it a glob: `ex\*ec` is a word holding a literal
    /// `*`, so a file name with one can be written bare. A `.` or `/` makes it a path
    /// escaped or not, and a leading `~` only unescaped (`\~x` is the plain word
    /// `~x`, not expanded).
    fn scan_string_or_file_or_glob(
        &mut self,
        start: usize,
        mut end_idx: usize,
    ) -> Option<Spanned> {
        loop {
            match self.chars.peek() {
                Some((_, '\\')) => {
                    self.chars.next();
                    match self.chars.next() {
                        // The last byte of the escaped character, which may be
                        // more than one byte long (`\ö`).
                        Some((idx2, ch)) => end_idx = idx2 + ch.len_utf8() - 1,
                        None => return Some(Err(LexicalError::UnexpectedEOF)),
                    }
                }
                Some((_, ch2)) if string_or_file_or_glob_char(*ch2) => {
                    end_idx = self.chars.next().unwrap().0;
                }
                _ => break,
            }
        }

        let s = &self.full_str[start..end_idx + 1];
        let loc = Location::new(start, end_idx + 1);

        Some(if has_unescaped_wildcard(s) {
            Token::Glob(self.text_at(loc), loc).into()
        } else if s.contains('/') || s.contains('.') || s.starts_with('~') {
            Token::Path(self.text_at(loc), loc).into()
        } else {
            Token::String(self.text_at(loc), loc).into()
        })
    }

    fn next_expr(&mut self) -> Option<Spanned> {
        loop {
            let cc = self.chars.next();
            match cc {
                Some((i, '{')) => return Some(Token::BlockStart(Location::from(i)).into()),
                Some((i, '}')) => return Some(Token::BlockEnd(Location::from(i)).into()),
                Some((i, '.')) => return Some(Token::MemberOperator(Location::from(i)).into()),
                Some((i, ':')) => return Some(self.scan_colon(i)),

                Some((i, '(')) => return Some(self.scan_expr_mode_start(i)),

                Some((i, '$')) => match self.chars.peek() {
                    Some((_, '(')) => {
                        self.chars.next();
                        self.mode.push(LanguageMode::Command);
                        return Some(Token::SubStart(Location::new(i, i + 2)).into());
                    }
                    Some((_, ch2)) if identifier_first_char(*ch2) => {
                        let mut end_idx = i;
                        loop {
                            let cc2 = self.chars.peek();
                            match cc2 {
                                Some((_, ch3)) if identifier_char(*ch3) => {
                                    end_idx = self.chars.next().unwrap().0;
                                }
                                _ => break,
                            }
                        }

                        let loc = Location::new(i, end_idx + 1);
                        return Some(Token::Identifier(self.text_at(loc), loc).into());
                    }
                    Some((_, ch2)) => {
                        return Some(Err(LexicalError::UnexpectedCharacterWithSuggestion(
                            *ch2, '(',
                        )));
                    }
                    _ => return Some(Err(LexicalError::UnexpectedEOF)),
                },

                Some((i, '^')) => return Some(self.scan_regex(i)),

                Some((i, ')')) => return Some(self.scan_sub_end(i)),

                Some((i, '[')) => return Some(Token::GetItemStart(Location::from(i)).into()),
                Some((i, ']')) => return Some(Token::GetItemEnd(Location::from(i)).into()),
                Some((i, '|')) => return Some(Token::Pipe(Location::from(i)).into()),
                Some((i, ';')) => return Some(Token::Separator(AnyStr::Borrowed(";"), Location::from(i)).into()),
                Some((i, ',')) => return Some(Token::Separator(AnyStr::Borrowed(","), Location::from(i)).into()),
                Some((i, '\n')) => return Some(Token::Separator(AnyStr::Borrowed("\n"), Location::from(i)).into()),
                Some((_, '\\')) => match self.chars.peek() {
                    Some((_, '\n')) => {
                        self.chars.next();
                        continue;
                    }
                    Some((_, ch)) => return Some(Err(LexicalError::UnexpectedCharacter(*ch))),
                    None => return Some(Err(LexicalError::UnexpectedEOFWithSuggestion('\n'))),
                },

                Some((i, '<')) => match self.chars.peek() {
                    Some((_, '=')) => {
                        self.chars.next();
                        return Some(
                            Token::ComparisonOperator(AnyStr::Borrowed("<="), Location::new(i, i + 2)).into(),
                        );
                    }
                    _ => return Some(Token::ComparisonOperator(AnyStr::Borrowed("<"), Location::from(i)).into()),
                },

                Some((i, '>')) => match self.chars.peek() {
                    Some((_, '=')) => {
                        self.chars.next();
                        return Some(
                            Token::ComparisonOperator(AnyStr::Borrowed(">="), Location::new(i, i + 2)).into(),
                        );
                    }
                    _ => return Some(Token::ComparisonOperator(AnyStr::Borrowed(">"), Location::from(i)).into()),
                },

                Some((i, '!')) => match self.chars.peek() {
                    Some((_, '=')) => {
                        self.chars.next();
                        return Some(
                            Token::ComparisonOperator(AnyStr::Borrowed("!="), Location::new(i, i + 2)).into(),
                        );
                    }
                    Some((_, '~')) => {
                        self.chars.next();
                        return Some(
                            Token::ComparisonOperator(AnyStr::Borrowed("!~"), Location::new(i, i + 2)).into(),
                        );
                    }
                    _ => return Some(Token::Bang(Location::from(i)).into()),
                },
                Some((i, '@')) => return Some(self.scan_at(i)),
                Some((i, '+')) => return Some(Token::Plus(Location::from(i)).into()),
                // A sign is part of the literal, so the most negative integer
                // (whose magnitude doesn't fit) is one, and `-5` reads as -5 rather
                // than 5 negated. Only where an operand may start, though: after
                // one, `-` is the binary minus. `-$x` and `-(1)` stay unary minus.
                Some((i, '-'))
                    if !self.prev_ends_operand
                        && matches!(self.chars.peek(), Some((_, ch2)) if number_char(*ch2)) =>
                {
                    return Some(self.scan_number(i, identifier_char));
                }
                Some((i, '-')) => return Some(Token::Minus(Location::from(i)).into()),
                Some((i, '*')) => return Some(Token::Star(Location::from(i)).into()),
                Some((i, '/')) => return Some(Token::Slash(Location::from(i)).into()),

                Some((i, '=')) => {
                    let cc2 = self.chars.peek();
                    match cc2 {
                        Some((_, '=')) => {
                            self.chars.next();
                            return Some(
                                Token::LogicalOperator(AnyStr::Borrowed("=="), Location::new(i, i + 2)).into(),
                            );
                        }
                        Some((_, '~')) => {
                            self.chars.next();
                            return Some(
                                Token::ComparisonOperator(AnyStr::Borrowed("=~"), Location::new(i, i + 2)).into(),
                            );
                        }
                        _ => return Some(Token::Equals(Location::from(i)).into()),
                    }
                }

                Some((_, '#')) => loop {
                    let cc2 = self.chars.next();
                    match cc2 {
                        Some((_, '\n')) | None => break,
                        Some((_, _)) => {}
                    }
                },

                Some((i, ch)) if number_char(ch) => {
                    return Some(self.scan_number(i, identifier_char));
                }

                Some((i, ch)) if identifier_first_char(ch) => {
                    let mut end_idx = i;
                    loop {
                        let cc2 = self.chars.peek();
                        match cc2 {
                            Some((_, ch2)) if identifier_char(*ch2) => {
                                end_idx = self.chars.next().unwrap().0;
                            }
                            _ => break,
                        }
                    }

                    let s = &self.full_str[i..end_idx + 1];
                    let loc = Location::new(i, end_idx + 1);

                    // A member name is never a keyword, so `$x.class` is member access.
                    return match keyword_token(s, loc) {
                        Some(token) if !self.prev_was_member_operator => Some(token.into()),
                        _ => Some(Token::String(self.text_at(loc), loc).into()),
                    };
                }

                Some((i, '"')) => return Some(self.scan_quoted_string(i)),

                Some((i, '\'')) => return Some(self.scan_single_quoted(i)),

                Some((_, ch)) if whitespace_char(ch) => continue,
                Some((_, ch)) => return Some(Err(LexicalError::UnexpectedCharacter(ch))),
                None => return None, // End of file
            }
        }
    }
}

/// Whether the raw text of a bareword has a `*` or `?` that isn't `\`-escaped.
fn has_unescaped_wildcard(s: &str) -> bool {
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '*' | '?' => return true,
            _ => {}
        }
    }
    false
}

fn string_or_file_or_glob_first_char(ch: char) -> bool {
    (ch >= 'a' && ch <= 'z')
        || (ch >= 'A' && ch <= 'Z')
        || ch == '*'
        || ch == '?'
        || ch == '_'
        || ch == '-'
        || ch == '.'
        || ch == '~'
        || ch == '/'
}

fn string_or_file_or_glob_char(ch: char) -> bool {
    string_or_file_or_glob_first_char(ch) || (ch >= '0' && ch <= '9')
}

fn identifier_first_char(ch: char) -> bool {
    (ch >= '0' && ch <= '9') || (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || ch == '_'
}

fn identifier_char(ch: char) -> bool {
    (ch >= '0' && ch <= '9') || identifier_first_char(ch)
}

fn number_char(ch: char) -> bool {
    ch >= '0' && ch <= '9'
}

fn number_or_underscore_char(ch: char) -> bool {
    (ch >= '0' && ch <= '9') || ch == '_'
}

fn whitespace_char(ch: char) -> bool {
    (ch == ' ') || (ch == '\r')
}

/// If `chars`, positioned right after an integer literal's last digit, begins with one
/// of the duration unit suffixes (nanoseconds/milliseconds/minutes/hours/seconds) and
/// that suffix isn't itself the start of a longer word (e.g. "5seconds" must lex as the
/// integer `5` followed by the bareword `seconds`, not `5s` glued to a stray `econds`,
/// per `is_word_char` -- the same continuation-character predicate the calling mode
/// already uses for barewords/identifiers), returns the suffix's length in chars and
/// the byte index of its last char. Two-char suffixes are tried before their one-char
/// prefixes (`ms`/`ns` before `m`/`s`) so a real `ms`/`ns` is never cut short.
fn match_duration_suffix(
    chars: &Peekable<CharIndices>,
    is_word_char: fn(char) -> bool,
) -> Option<(usize, usize)> {
    for suffix in ["ns", "ms", "h", "m", "s"] {
        let mut lookahead = chars.clone();
        let mut last_idx = None;
        let mut matched = true;
        for expected in suffix.chars() {
            match lookahead.next() {
                Some((idx, ch)) if ch == expected => last_idx = Some(idx),
                _ => {
                    matched = false;
                    break;
                }
            }
        }
        if matched {
            // A `.` followed by a member name doesn't continue the word in command
            // mode either: `5s.x` is the duration `5s` with a member access glued
            // on, so it's reported as that (see `member_of_number_literal`).
            let boundary_ok = match lookahead.peek() {
                Some((_, '.')) => {
                    let mut after_dot = lookahead.clone();
                    after_dot.next();
                    matches!(after_dot.peek(), Some((_, ch)) if identifier_char(*ch))
                        || !is_word_char('.')
                }
                Some((_, ch)) => !is_word_char(*ch),
                None => true,
            };
            if boundary_ok {
                return Some((suffix.chars().count(), last_idx.unwrap()));
            }
        }
    }
    None
}

/// The token for `s` if it is a keyword, i.e. a word that never lexes as a string.
fn keyword_token(s: &str, loc: Location) -> Option<Token> {
    Some(match s {
        "and" => Token::LogicalOperator(AnyStr::Borrowed("and"), loc),
        "or" => Token::LogicalOperator(AnyStr::Borrowed("or"), loc),
        "mod" => Token::Mod(loc),
        "rem" => Token::Rem(loc),
        "for" => Token::For(loc),
        "while" => Token::While(loc),
        "loop" => Token::Loop(loc),
        "if" => Token::If(loc),
        "else" => Token::Else(loc),
        "match" => Token::Match(loc),
        "default" => Token::Default(loc),
        "class" => Token::Class(loc),
        "mixin" => Token::Mixin(loc),
        "try" => Token::Try(loc),
        "catch" => Token::Catch(loc),
        "return" => Token::Return(loc),
        "break" => Token::Break(loc),
        "continue" => Token::Continue(loc),
        _ => return None,
    })
}

/// Whether `s` is a keyword, so a bare word spelled like it doesn't read as a string.
pub fn is_keyword(s: &str) -> bool {
    keyword_token(s, Location::new(0, 0)).is_some()
}

impl<'input> Iterator for Lexer<'input> {
    type Item = Spanned;

    fn next(&mut self) -> Option<Self::Item> {
        let was_after_member_operator = self.prev_was_member_operator;
        let result = match self.mode.last() {
            Some(LanguageMode::Expression) => self.next_expr(),
            Some(LanguageMode::Command) => self.next_command(),
            None => Some(Err(LexicalError::MismatchedSubEnd)),
        };
        if let Some(Ok((_, ref token, end))) = result {
            self.prev_end = end;
            self.prev_was_member_operator = matches!(token, Token::MemberOperator(..));
            self.prev_ends_operand = ends_operand(token);
            // A member name scanned right after a `MemberOperator` is itself eligible
            // to have a further `.member` chained onto it (see
            // `prev_was_member_operator`'s doc comment) -- but only when it's actually
            // that scan's output (a `String`), not some unrelated token that happens
            // to follow a dangling `.` for other reasons (e.g. a lexical error).
            self.prev_item_end = if was_after_member_operator && matches!(token, Token::String(..)) {
                true
            } else {
                is_item_end_token(token)
            };
        }
        result
    }
}

/// Token kinds an expression-mode operand (`ExprItem` in the grammar) can end with, so a
/// `-` after one is the binary minus -- see `Lexer::prev_ends_operand`.
fn ends_operand(token: &Token) -> bool {
    matches!(
        token,
        Token::Identifier(..)
            | Token::String(..)
            | Token::Regex(..)
            | Token::QuotedString(..)
            | Token::Integer(..)
            | Token::Float(..)
            | Token::Duration(..)
            | Token::Return(..)
            | Token::Break(..)
            | Token::Continue(..)
            | Token::SubEnd(..)
            | Token::GetItemEnd(..)
            | Token::BlockEnd(..)
    )
}

/// Token kinds a member can be accessed on with an adjacent `.` -- see
/// `Lexer::prev_item_end`.
fn is_item_end_token(token: &Token) -> bool {
    matches!(
        token,
        Token::Identifier(..)
            | Token::SubEnd(..)
            | Token::GetItemEnd(..)
            | Token::BlockEnd(..)
            | Token::QuotedString(..)
            | Token::Integer(..)
            | Token::Float(..)
            | Token::Duration(..)
            | Token::Regex(..)
    )
}

#[derive(Default, Debug, Clone, PartialEq)]
pub enum LexicalError {
    #[default]
    MismatchedSubEnd,
    MismatchedDoubleQuote,
    MismatchedSingleQuote,
    UnexpectedCharacter(char),
    UnexpectedCharacterWithSuggestion(char, char),
    UnexpectedEOF,
    UnexpectedEOFWithSuggestion(char),
    /// A numeric literal (integer or float) immediately followed by a letter/digit/
    /// underscore with no separator, and not a recognized duration suffix (`5s`,
    /// `3h`, ...) either -- e.g. `123abc`. Previously lexed as two separate tokens (the
    /// number, then a bareword starting right where it left off), silently accepting
    /// what's almost always a typo as two unrelated arguments/values glued together
    /// with nothing between them.
    InvalidNumericLiteral(String),
    /// A member accessed directly on a number literal, e.g. `5.__add__` -- see
    /// `Lexer::member_of_number_literal`. The word is `literal.rest`: `rest` is
    /// everything after the literal's `.`, to the end of the word.
    MemberOfNumberLiteral { literal: String, rest: String },
}

impl Display for LexicalError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            LexicalError::MismatchedSubEnd => f.write_str("Mismatched ) (ending parenthesis)"),
            LexicalError::MismatchedDoubleQuote => f.write_str("Mismatched \" (double quote)"),
            LexicalError::MismatchedSingleQuote => f.write_str("Mismatched ' (single quote)"),
            LexicalError::UnexpectedCharacter(c) => {
                f.write_str("Unexpected character '")?;
                f.write_char(*c)?;
                f.write_str("'")
            }
            LexicalError::UnexpectedCharacterWithSuggestion(actual, expected) => {
                f.write_str("Unexpected character '")?;
                f.write_char(*actual)?;
                f.write_str("', expected ")?;
                f.write_char(*expected)
            }
            LexicalError::UnexpectedEOF => f.write_str("Unexpected end of input"),
            LexicalError::UnexpectedEOFWithSuggestion(expected) => {
                f.write_str("Unexpected end of input, expected ")?;
                f.write_char(*expected)
            }
            LexicalError::InvalidNumericLiteral(s) => {
                f.write_str("Invalid numeric literal `")?;
                f.write_str(s)?;
                f.write_str("`")
            }
            LexicalError::MemberOfNumberLiteral { literal, rest } => write!(
                f,
                "`{literal}.{rest}` isn't valid: to access a member of a number, write `({literal}).{rest}`; \
                 to use it as a string or path, quote it as \"{literal}.{rest}\"",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pattern text of the single regex literal `source` lexes to, in `mode`.
    fn regex_text(source: &str, mode: LanguageMode) -> Result<String, LexicalError> {
        let tokens: Vec<_> = Lexer::new(source, mode, TokenizerMode::IncludeComments)
            .collect::<Result<Vec<_>, _>>()?;
        let regexes: Vec<_> = tokens
            .iter()
            .filter_map(|(start, t, end)| match t {
                Token::Regex(text, _) => Some((text.to_string(), *start, *end)),
                _ => None,
            })
            .collect();
        assert_eq!(regexes.len(), 1, "`{}` lexed to {:?}", source, tokens);
        Ok(regexes[0].0.clone())
    }

    #[test]
    fn regex_literal_end_counts_unescaped_parentheses_only() {
        assert_eq!(regex_literal_end("a)"), Some(1));
        assert_eq!(regex_literal_end("a(b)c)rest"), Some(5));
        assert_eq!(regex_literal_end("a/)"), Some(2));
        assert_eq!(regex_literal_end("\\()"), Some(2));
        assert_eq!(regex_literal_end("\\))"), Some(2));
        assert_eq!(regex_literal_end("\\\\)"), Some(2));
        assert_eq!(regex_literal_end("ä\\é)"), Some("ä\\é".len()));
        assert_eq!(regex_literal_end("a"), None);
        assert_eq!(regex_literal_end("a\\)"), None);
        assert_eq!(regex_literal_end("a\\"), None);
        assert_eq!(regex_literal_end("[(])"), None);
    }

    #[test]
    fn a_backslash_escapes_and_a_slash_does_not_in_both_modes() {
        for mode in [LanguageMode::Command, LanguageMode::Expression] {
            assert_eq!(regex_text("^(a/)", mode).unwrap(), "a/");
            assert_eq!(regex_text("^(a/b)", mode).unwrap(), "a/b");
            assert_eq!(regex_text("^(\\(x\\))", mode).unwrap(), "\\(x\\)");
            assert_eq!(regex_text("^(a\\)b) ", mode).unwrap(), "a\\)b");
            assert_eq!(regex_text("^(a(b)+)", mode).unwrap(), "a(b)+");
            assert_eq!(regex_text("^(a\\\\)", mode).unwrap(), "a\\\\");
            assert_eq!(regex_text("^(a\\(b)", mode).unwrap(), "a\\(b");
            assert!(matches!(
                regex_text("^(a(b)", mode),
                Err(LexicalError::UnexpectedEOFWithSuggestion(')'))
            ));
        }
    }

    /// The tokens `source` lexes to in expression mode, as their text.
    fn expr_tokens(source: &str) -> Vec<String> {
        Lexer::new(source, LanguageMode::Expression, TokenizerMode::IncludeComments)
            .map(|r| {
                let (_, t, _) = r.unwrap();
                match &t {
                    Token::Integer(s, _) => format!("int {}", s),
                    Token::Float(s, _) => format!("float {}", s),
                    Token::Duration(s, _) => format!("duration {}", s),
                    Token::Minus(_) => "minus".to_string(),
                    other => format!("{}", other),
                }
            })
            .collect()
    }

    #[test]
    fn a_minus_before_a_digit_is_a_sign_only_where_an_operand_may_start() {
        assert_eq!(expr_tokens("-5"), ["int -5"]);
        assert_eq!(expr_tokens("-1_000"), ["int -1_000"]);
        assert_eq!(expr_tokens("-1.5"), ["float -1.5"]);
        assert_eq!(expr_tokens("-3s"), ["duration -3s"]);
        assert_eq!(expr_tokens("2 * -3")[2], "int -3");
        assert_eq!(expr_tokens("1 - -3"), ["int 1", "minus", "int -3"]);
        assert_eq!(expr_tokens("1-3"), ["int 1", "minus", "int 3"]);
        assert_eq!(expr_tokens("1 -3"), ["int 1", "minus", "int 3"]);
        assert_eq!(expr_tokens("$x-1")[1..], ["minus", "int 1"]);
        assert_eq!(expr_tokens("a -1")[1..], ["minus", "int 1"]);
        assert_eq!(expr_tokens("(1)-2")[3..], ["minus", "int 2"]);
        assert_eq!(expr_tokens("f()-1")[3..], ["minus", "int 1"]);
        assert_eq!(expr_tokens("[1]-1")[3..], ["minus", "int 1"]);
        assert_eq!(expr_tokens("-$x")[0], "minus");
        assert_eq!(expr_tokens("- 5"), ["minus", "int 5"]);
        assert_eq!(
            expr_tokens("-170141183460469231731687303715884105728"),
            ["int -170141183460469231731687303715884105728"]
        );
        assert!(matches!(
            Lexer::new("-5abc", LanguageMode::Expression, TokenizerMode::IncludeComments).next(),
            Some(Err(LexicalError::InvalidNumericLiteral(s))) if s == "-5abc"
        ));
    }

    /// The error, if any, lexing `source` in `mode` hits.
    fn lex_error(source: &str, mode: LanguageMode) -> Option<LexicalError> {
        Lexer::new(source, mode, TokenizerMode::IncludeComments)
            .find_map(|r| r.err())
    }

    #[test]
    fn a_member_of_a_number_literal_is_rejected_in_both_modes() {
        for mode in [LanguageMode::Command, LanguageMode::Expression] {
            for (source, literal, rest) in [
                ("5.__add__ 3", "5", "__add__"),
                ("1.5.floor", "1.5", "floor"),
                ("5s.x", "5s", "x"),
                ("1_000ms.nanos", "1_000ms", "nanos"),
                ("1.2.3", "1.2", "3"),
                ("10.0.0.1", "10.0", "0.1"),
                ("5.txt", "5", "txt"),
                ("(-5.__sub__(1))", "-5", "__sub__"),
            ] {
                assert_eq!(
                    lex_error(source, mode),
                    Some(LexicalError::MemberOfNumberLiteral {
                        literal: literal.to_string(),
                        rest: rest.to_string()
                    }),
                    "`{}` in {:?}",
                    source,
                    mode
                );
            }
        }
        // The whole word is named, by each mode's own idea of a word.
        assert_eq!(
            lex_error("5.txt/a-b 3", LanguageMode::Command),
            Some(LexicalError::MemberOfNumberLiteral { literal: "5".to_string(), rest: "txt/a-b".to_string() })
        );
        assert_eq!(
            LexicalError::MemberOfNumberLiteral { literal: "5".to_string(), rest: "txt".to_string() }
                .to_string(),
            "`5.txt` isn't valid: to access a member of a number, write `(5).txt`; \
             to use it as a string or path, quote it as \"5.txt\""
        );
        // In expression mode the sign belongs to the literal, so it's named too.
        assert_eq!(
            lex_error("-5.abs", LanguageMode::Expression),
            Some(LexicalError::MemberOfNumberLiteral { literal: "-5".to_string(), rest: "abs".to_string() })
        );
    }

    #[test]
    fn a_digit_then_a_dot_without_a_member_name_lexes_as_before() {
        for mode in [LanguageMode::Command, LanguageMode::Expression] {
            for source in ["1.5", "1.", "1. ", "1..2", "(5).__add__", "$x.len", "1.5 2"] {
                assert_eq!(lex_error(source, mode), None, "`{}` in {:?}", source, mode);
            }
        }
        assert_eq!(expr_tokens("1.5"), ["float 1.5"]);
        assert_eq!(expr_tokens("-1.5"), ["float -1.5"]);
        assert_eq!(expr_tokens("3s"), ["duration 3s"]);
        assert_eq!(expr_tokens("1..2")[0], "int 1");
        // A number that is itself a member name isn't checked.
        assert_eq!(lex_error("$x.5.y", LanguageMode::Expression), None);
        // Command mode: a `-5.abs` is still a word (a flag), not a number.
        assert_eq!(lex_error("echo -5.abs", LanguageMode::Command), None);
    }

    #[test]
    fn a_minus_before_a_digit_is_still_a_word_in_command_mode() {
        let tokens: Vec<_> = Lexer::new("head -5", LanguageMode::Command, TokenizerMode::IncludeComments)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(!tokens.iter().any(|(_, t, _)| matches!(t, Token::Integer(..))));
    }

    #[test]
    fn lexing_resumes_after_a_regex_literal() {
        let tokens: Vec<_> = Lexer::new("^(\\)) x", LanguageMode::Command, TokenizerMode::IncludeComments)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(tokens.len(), 2);
        assert_eq!((tokens[0].0, tokens[0].2), (0, 5));
        assert!(matches!(&tokens[1].1, Token::String(s, _) if s.to_string() == "x"));
    }
}
