/**
    A string that's usually a `&'static str` literal (zero allocation, e.g. help text and
    other metadata fixed at compile time) but can also be an owned `String` (for text that's
    genuinely built at runtime, e.g. formatted error messages or deserialized data).

    This is exactly `std::borrow::Cow`'s own use case, so `AnyStr` is just a named alias for
    it rather than a hand-rolled enum -- which means `Deref<Target = str>` (so every `str`
    method, like `.len()` or `.starts_with(..)`, just works), `PartialEq`/`Eq`/`Hash`/`Ord`,
    `Clone`, `Display`/`ToString`, and `From<&'static str>`/`From<String>` (so `.into()` picks
    the right variant automatically) all come from `std` for free. Construct one explicitly
    with `Cow::Borrowed(literal)` or `Cow::Owned(string)` when `.into()` can't infer the target
    type, e.g. in a struct literal field.
*/
pub type AnyStr = std::borrow::Cow<'static, str>;
