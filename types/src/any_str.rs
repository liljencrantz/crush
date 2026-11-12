use crate::location::Location;
use arcstr::ArcStr;
use std::borrow::Borrow;
use std::cmp::Ordering;
use std::fmt::{Debug, Display, Formatter};
use std::hash::{Hash, Hasher};
use std::ops::{Deref, Range};

/// A string that's cheap to construct in the common cases and cheap to `Clone` always.
///
/// Four variants, covering every combination of "is the backing storage `'static`
/// or shared/ref-counted" and "is this the whole backing string or a located
/// substring of it":
/// - `Borrowed(&'static str)`: a literal known at compile time (help text, column
///   names, command names, ...) -- zero allocation to construct, and `Clone` is just
///   a pointer copy.
/// - `BorrowedSlice(&'static str, Location)`: a located substring of a `'static`
///   string -- e.g. a token lexed from a script that happens to be baked into the
///   binary as a `&'static str` rather than read from disk at runtime. Zero
///   allocation, same as `Borrowed`, but keeps the exact (start, end) of the
///   substring within the larger static text instead of collapsing to a plain
///   re-slice that would forget it.
/// - `Owned(ArcStr)`: text genuinely built at runtime (a formatted error message,
///   deserialized data, ...). One allocation to construct (same as building a
///   `String` would cost), but `Clone` afterwards is just an atomic refcount bump,
///   not a fresh heap copy -- unlike a plain `String`, which an owned `AnyStr` used
///   to be before this enum replaced the `Cow<'static, str>` type alias it started
///   as. `ArcStr` (not `std::sync::Arc<str>`): a thin pointer, same type `Value::
///   String` already uses, so a `String`/`Value::String`/`AnyStr` round trip never
///   needs to change representation.
/// - `OwnedSlice(ArcStr, Location)`: a located substring of a larger, already-
///   shared string -- zero allocation and zero copying to construct (just an
///   `ArcStr` clone plus two `usize`s), unlike slicing a `String`/`&str` the normal
///   way, which has to copy the substring's bytes into a new owned buffer. This is
///   what lets `Source::text()` hand out the exact span of source text a node came
///   from without copying it every time, and what lets a `Lexer` hand every single
///   token a view into the one `ArcStr` covering the whole script instead of
///   allocating a fresh string per token.
///
/// All four compare, hash, and order by their actual string content (via `Deref`),
/// not by which variant they are -- so a `Borrowed("foo")` and an `OwnedSlice` that
/// happens to also spell "foo" are equal, hash the same, and can stand in for each
/// other as map keys.
#[derive(Clone)]
pub enum AnyStr {
    Borrowed(&'static str),
    BorrowedSlice(&'static str, Location),
    Owned(ArcStr),
    OwnedSlice(ArcStr, Location),
}

impl AnyStr {
    pub fn as_str(&self) -> &str {
        match self {
            AnyStr::Borrowed(s) => s,
            AnyStr::BorrowedSlice(s, location) => &s[location.start..location.end],
            AnyStr::Owned(s) => s.as_str(),
            AnyStr::OwnedSlice(s, location) => &s.as_str()[location.start..location.end],
        }
    }

    /// Builds an `AnyStr` referencing `string[location.start..location.end]` without
    /// copying -- the zero-copy substring case `Cow<'static, str>` had no way to
    /// express.
    pub fn slice_of(string: ArcStr, location: Location) -> AnyStr {
        AnyStr::OwnedSlice(string, location)
    }

    /// An `ArcStr` of this `AnyStr`'s text -- zero-copy (just a clone, an atomic
    /// refcount bump) for the already-`ArcStr`-backed, whole-string `Owned` case;
    /// one allocation otherwise (`Borrowed`/`BorrowedSlice` have no `ArcStr` to
    /// share, and `OwnedSlice`'s `ArcStr` covers more than just this substring, so
    /// `ArcStr` itself -- unlike `arcstr::Substr` -- has no way to reference only
    /// part of it).
    pub fn to_arc_str(&self) -> ArcStr {
        match self {
            AnyStr::Owned(s) => s.clone(),
            other => ArcStr::from(other.as_str()),
        }
    }

    /// Zero-copy: the substring at `range` (byte offsets relative to this `AnyStr`'s
    /// own text, exactly like indexing a `str`), sharing the same backing storage --
    /// an `OwnedSlice`/`BorrowedSlice` narrows its existing `Location`; a whole
    /// `Owned`/`Borrowed` string becomes a newly located slice of itself. Panics
    /// under the same conditions plain `str` indexing would (an out-of-bounds or
    /// non-UTF8-boundary range).
    pub fn slice(&self, range: Range<usize>) -> AnyStr {
        // Validate the range the same way `&self.as_str()[range.clone()]` would,
        // purely for the panic -- the result below never actually borrows through
        // it, since `Location` is computed from offsets, not from re-indexing.
        let _ = &self.as_str()[range.start..range.end];
        match self {
            AnyStr::Borrowed(s) => {
                AnyStr::BorrowedSlice(s, Location::new(range.start, range.end))
            }
            AnyStr::BorrowedSlice(s, location) => AnyStr::BorrowedSlice(
                s,
                Location::new(location.start + range.start, location.start + range.end),
            ),
            AnyStr::Owned(s) => AnyStr::OwnedSlice(s.clone(), Location::new(range.start, range.end)),
            AnyStr::OwnedSlice(s, location) => AnyStr::OwnedSlice(
                s.clone(),
                Location::new(location.start + range.start, location.start + range.end),
            ),
        }
    }

    /// Zero-copy equivalent of `self.as_str()[from..]`.
    pub fn slice_from(&self, from: usize) -> AnyStr {
        self.slice(from..self.as_str().len())
    }
}

impl Deref for AnyStr {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for AnyStr {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for AnyStr {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for AnyStr {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for AnyStr {}

impl PartialEq<str> for AnyStr {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for AnyStr {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for AnyStr {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialOrd for AnyStr {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for AnyStr {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for AnyStr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl Debug for AnyStr {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Debug::fmt(self.as_str(), f)
    }
}

impl Display for AnyStr {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&'static str> for AnyStr {
    fn from(s: &'static str) -> Self {
        AnyStr::Borrowed(s)
    }
}

impl From<String> for AnyStr {
    fn from(s: String) -> Self {
        AnyStr::Owned(ArcStr::from(s))
    }
}

impl From<ArcStr> for AnyStr {
    fn from(s: ArcStr) -> Self {
        AnyStr::Owned(s)
    }
}

impl From<Box<str>> for AnyStr {
    fn from(s: Box<str>) -> Self {
        AnyStr::Owned(ArcStr::from(s))
    }
}

impl From<AnyStr> for String {
    fn from(s: AnyStr) -> String {
        s.as_str().to_string()
    }
}

impl Default for AnyStr {
    fn default() -> Self {
        AnyStr::Borrowed("")
    }
}
