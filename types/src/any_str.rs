use crate::location::Location;
use std::borrow::Borrow;
use std::cmp::Ordering;
use std::fmt::{Debug, Display, Formatter};
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::sync::Arc;

/// A string that's cheap to construct in the common cases and cheap to `Clone` always.
///
/// Three variants:
/// - `Borrowed(&'static str)`: a literal known at compile time (help text, column names,
///   command names, ...) -- zero allocation to construct, and `Clone` is just a pointer
///   copy.
/// - `Owned(Arc<str>)`: text genuinely built at runtime (a formatted error message,
///   deserialized data, ...). One allocation to construct (same as building a `String`
///   would cost), but `Clone` afterwards is just an atomic refcount bump, not a fresh
///   heap copy -- unlike a plain `String`, which an owned `AnyStr` used to be before this
///   enum replaced the `Cow<'static, str>` type alias it started as.
/// - `Slice(Arc<str>, Location)`: a substring of a larger, already-`Arc`'d string --
///   zero allocation and zero copying to construct (just an `Arc` clone plus two
///   `usize`s), unlike slicing a `String`/`&str` the normal way, which has to copy the
///   substring's bytes into a new owned buffer. This is what lets `Source::text()` hand
///   out the exact span of source text a node came from without copying it every time.
///
/// All three compare, hash, and order by their actual string content (via `Deref`), not
/// by which variant they are -- so a `Borrowed("foo")` and a `Slice` that happens to also
/// spell "foo" are equal, hash the same, and can stand in for each other as map keys.
#[derive(Clone)]
pub enum AnyStr {
    Borrowed(&'static str),
    Owned(Arc<str>),
    Slice(Arc<str>, Location),
}

impl AnyStr {
    pub fn as_str(&self) -> &str {
        match self {
            AnyStr::Borrowed(s) => s,
            AnyStr::Owned(s) => s,
            AnyStr::Slice(s, location) => &s[location.start..location.end],
        }
    }

    /// Builds an `AnyStr` referencing `string[location.start..location.end]` without
    /// copying -- the zero-copy substring case `Cow<'static, str>` had no way to express.
    pub fn slice(string: Arc<str>, location: Location) -> AnyStr {
        AnyStr::Slice(string, location)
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
        AnyStr::Owned(Arc::from(s))
    }
}

impl From<Arc<str>> for AnyStr {
    fn from(s: Arc<str>) -> Self {
        AnyStr::Owned(s)
    }
}

impl From<Box<str>> for AnyStr {
    fn from(s: Box<str>) -> Self {
        AnyStr::Owned(Arc::from(s))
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
