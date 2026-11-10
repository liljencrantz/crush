/**
    A string that's usually a `&'static str` literal (zero allocation, e.g. help text and
    other metadata fixed at compile time) but can also be an owned `String` (for text that's
    genuinely built at runtime, e.g. formatted error messages or deserialized data).

    Defined in the standalone `types` crate (see that crate's docs) so the
    `#[signature(...)]` macro can also use it; re-exported here under its traditional path
    so every existing `crate::lang::any_str::AnyStr` import keeps working.
*/
pub use types::AnyStr;
