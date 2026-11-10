/**
    A sequence of values that's usually a `&'static [T]` slice literal (zero allocation,
    e.g. a fixed set of alternatives known at compile time) but can also be an owned `Vec<T>`
    (for a sequence genuinely built at runtime).

    Defined in the standalone `types` crate (see that crate's docs) so the
    `#[signature(...)]` macro can also use it; re-exported here under its traditional path
    so every existing `crate::lang::any_sequence::AnySequence` import keeps working.
*/
pub use types::AnySequence;
