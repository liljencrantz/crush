use crate::lang::errors::CrushResult;
use std::fmt::Display;

/// Code for a value: `repr` returns
///
/// > Code that you can paste into the terminal to get the identical value.
///
/// That is the whole contract. A value that has no trivial representation meeting it --
/// a list, a struct, a closure, a stream, ... -- makes `repr` return an error, never
/// approximate text: text that pastes back as something else, or doesn't paste at all,
/// is worse than none, since nothing can tell it apart from a real representation.
///
/// Code that renders values for humans (help, signatures, job listings) calls `repr`
/// first, and falls back to `Display` only when `repr` fails (`ReprExt::repr_or_display`
/// does exactly that). `Display` is for reading; `repr` is for pasting.
///
/// Implementors must not fall back to `Display` inside `repr`: that would make a failure
/// look like a representation, and break the contract for every caller that relies on it.
pub trait Repr {
    fn repr(&self) -> CrushResult<String>;
}

pub trait ReprExt: Repr + Display {
    /// For text meant for humans: the value's `repr` if it has one, so that it reads as
    /// code that can be typed back in (a duration as `1s`, not its `Display`, `1`), and
    /// its `Display` otherwise.
    fn repr_or_display(&self) -> String {
        self.repr().unwrap_or_else(|_| self.to_string())
    }
}

impl<T: Repr + Display + ?Sized> ReprExt for T {}
