use super::location::Location;
use super::token::Token;
use crate::lang::any_str::AnyStr;
use std::fmt::{Display, Formatter};

#[derive(Clone, Debug)]
pub struct TrackedString {
    pub string: AnyStr,
    pub location: Location,
}

impl TrackedString {
    /// For literal, compile-time-known text (keyword/operator markers like "@"/
    /// "true"/":=" the grammar spells out itself, not text read from a script) at a
    /// given source `location` -- zero allocation, since the text itself never
    /// needs to reference the source buffer the way a real lexed token's does.
    pub fn new(string: &'static str, location: Location) -> TrackedString {
        TrackedString {
            string: AnyStr::Borrowed(string),
            location,
        }
    }

    /// Zero-copy: `self.string[from..to]`, sharing the same backing storage (see
    /// `AnyStr::slice`) -- unlike the `String`-backed `TrackedString` this used to
    /// copy for, slicing this one is as cheap as slicing a `&str`.
    pub fn slice(&self, from: usize, to: usize) -> TrackedString {
        TrackedString {
            string: self.string.slice(from..to),
            location: Location::new(self.location.start + from, self.location.start + to),
        }
    }

    /// Zero-copy equivalent of `self.slice(from, self.string.len())`.
    pub fn slice_to_end(&self, from: usize) -> TrackedString {
        TrackedString {
            string: self.string.slice_from(from),
            location: Location::new(self.location.start + from, self.location.end),
        }
    }

    pub fn prefix(&self, pos: usize) -> TrackedString {
        if !self.location.contains(pos) {
            if self.location.start > pos {
                TrackedString {
                    string: AnyStr::Borrowed(""),
                    location: Location::new(self.location.start, self.location.start),
                }
            } else {
                self.clone()
            }
        } else {
            let len = pos - self.location.start;
            TrackedString {
                string: self.string.slice(0..len),
                location: Location::new(self.location.start, self.location.start + len),
            }
        }
    }

    pub fn location(&self) -> Location {
        self.location
    }
}

impl Display for TrackedString {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.string)
    }
}

/// For literal, compile-time-known path segments (e.g. `get_attr`'s `&'static
/// [&'static str]` namespace paths) at a given source `location` -- see
/// `TrackedString::new`'s own doc comment for why this takes `&'static str`, not a
/// genuinely lexed token's text.
impl From<(&'static str, Location)> for TrackedString {
    fn from(value: (&'static str, Location)) -> TrackedString {
        TrackedString::new(value.0, value.1)
    }
}

/// The grammar's own terminal captures (`<l:Identifier>` etc.) unwrap straight to
/// this -- the `extern { enum Token { ... } }` block's `<AnyStr>` field captures
/// mean a captured terminal's value *is* `(AnyStr, Location)` directly, not a
/// `Token`, so this (not `From<Token>` below) is what most of the grammar's own
/// actions actually go through.
impl From<(AnyStr, Location)> for TrackedString {
    fn from(value: (AnyStr, Location)) -> TrackedString {
        TrackedString {
            string: value.0,
            location: value.1,
        }
    }
}

impl From<TrackedString> for String {
    fn from(value: TrackedString) -> String {
        value.string.to_string()
    }
}

/// Trivial, not a copy: a real lexed `Token`'s text-bearing variants already carry
/// an `AnyStr` (built by the `Lexer` as a zero-copy slice of the whole script's
/// shared backing -- see `Lexer::text_at`), so this just moves it over, along with
/// the same `Location` the token itself reports.
impl From<Token> for TrackedString {
    fn from(value: Token) -> TrackedString {
        let location = value.location();
        let string = match value {
            Token::LogicalOperator(s, _)
            | Token::UnaryOperator(s, _)
            | Token::ComparisonOperator(s, _)
            | Token::QuotedString(s, _)
            | Token::String(s, _)
            | Token::Comment(s, _)
            | Token::Path(s, _)
            | Token::Glob(s, _)
            | Token::Identifier(s, _)
            | Token::Flag(s, _)
            | Token::SingleQuoted(s, _)
            | Token::Regex(s, _)
            | Token::Integer(s, _)
            | Token::Float(s, _)
            | Token::Duration(s, _)
            | Token::Separator(s, _) => s,
            Token::MemberOperator(_) => AnyStr::Borrowed("."),
            Token::TypeAnnotationColon(_) => AnyStr::Borrowed(":"),
            Token::Equals(_) => AnyStr::Borrowed("="),
            Token::Declare(_) => AnyStr::Borrowed(":="),
            Token::SubStart(_) => AnyStr::Borrowed("("),
            Token::SubEnd(_) => AnyStr::Borrowed("_"),
            Token::BlockStart(_) => AnyStr::Borrowed("{"),
            Token::BlockEnd(_) => AnyStr::Borrowed("}"),
            Token::GetItemStart(_) => AnyStr::Borrowed("["),
            Token::GetItemEnd(_) => AnyStr::Borrowed("]"),
            Token::Pipe(_) => AnyStr::Borrowed("|"),
            Token::Unnamed(_) => AnyStr::Borrowed("@"),
            Token::Named(_) => AnyStr::Borrowed("@@"),
            Token::Plus(_) => AnyStr::Borrowed("+"),
            Token::Minus(_) => AnyStr::Borrowed("-"),
            Token::Star(_) => AnyStr::Borrowed("*"),
            Token::Slash(_) => AnyStr::Borrowed("/"),
            Token::Mod(_) => AnyStr::Borrowed("mod"),
            Token::Rem(_) => AnyStr::Borrowed("rem"),
            Token::Bang(_) => AnyStr::Borrowed("!"),
            Token::For(_) => AnyStr::Borrowed("for"),
            Token::While(_) => AnyStr::Borrowed("while"),
            Token::Loop(_) => AnyStr::Borrowed("loop"),
            Token::If(_) => AnyStr::Borrowed("if"),
            Token::Else(_) => AnyStr::Borrowed("else"),
            Token::Match(_) => AnyStr::Borrowed("match"),
            Token::Default(_) => AnyStr::Borrowed("default"),
            Token::Class(_) => AnyStr::Borrowed("class"),
            Token::Mixin(_) => AnyStr::Borrowed("mixin"),
            Token::Try(_) => AnyStr::Borrowed("try"),
            Token::Catch(_) => AnyStr::Borrowed("catch"),
            Token::Return(_) => AnyStr::Borrowed("return"),
            Token::Break(_) => AnyStr::Borrowed("break"),
            Token::Continue(_) => AnyStr::Borrowed("continue"),
            Token::ExprModeStart(_) => AnyStr::Borrowed("m("),
            Token::Background(_) => AnyStr::Borrowed("&"),
        };
        TrackedString { string, location }
    }
}
