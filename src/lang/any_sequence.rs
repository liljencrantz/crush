/**
    A sequence of values that's usually a `&'static [T]` slice literal (zero allocation,
    e.g. a fixed set of alternatives known at compile time) but can also be an owned `Vec<T>`
    (for a sequence genuinely built at runtime).

    This is exactly `std::borrow::Cow`'s own use case, so `AnySequence` is just a named alias
    for it rather than a hand-rolled enum -- which means `Deref<Target = [T]>` (so every slice
    method, like `.iter()` or `.len()`, just works), `PartialEq`/`Eq`/`Hash`/`Ord`, `Clone`,
    and `From<&'static [T]>`/`From<Vec<T>>` (so `.into()` picks the right variant
    automatically) all come from `std` for free, exactly as `AnyStr` does for strings.
    Construct one explicitly with `Cow::Borrowed(slice)` or `Cow::Owned(vec)` when `.into()`
    can't infer the target type, e.g. in a struct literal field.
*/
pub type AnySequence<T> = std::borrow::Cow<'static, [T]>;
