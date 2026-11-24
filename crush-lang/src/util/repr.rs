use std::fmt::Formatter;

/// A trait for types that can be represented as a string.
/// Different from Display only in intent: Display is meant to be a descriptive
/// representation of some value, whereas Repr is meant to be a representation
/// that can be interpreted into the value again by a computer program.
pub trait Repr {
    fn repr(&self, f: &mut Formatter<'_>) -> std::fmt::Result;
}

/// `.repr_to_string()` -- `Repr`'s own `.repr(f)` only writes into an existing
/// `Formatter`, which is fine inside another `Display`/`Repr` impl but not
/// when a caller (e.g. a parameter's own default value, rendered into a help
/// bullet) just wants an owned `String`. This is exactly the gap that let a
/// `Parameter`'s own `Display` impl use `Value`'s *`Display`* for its default
/// instead of its `Repr` -- `format!("{}", value)` is always available and
/// type-checks regardless of which one actually produces a real literal, so
/// the mismatch compiles silently. Found directly: a `duration`-typed
/// parameter's default rendered as `1` (its human-readable, clock-style
/// `Display`, via `duration_format`) instead of `1s` (its real literal,
/// `Repr`, via `repr_duration`) -- indistinguishable from a correct `integer`
/// default, since those two formatters only disagree for the types where a
/// literal has its own, different suffix/quoting syntax.
pub trait ReprExt: Repr {
    fn repr_to_string(&self) -> String {
        struct Wrapper<'a, T: Repr + ?Sized>(&'a T);
        impl<T: Repr + ?Sized> std::fmt::Display for Wrapper<'_, T> {
            fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
                self.0.repr(f)
            }
        }
        Wrapper(self).to_string()
    }
}

impl<T: Repr> ReprExt for T {}
