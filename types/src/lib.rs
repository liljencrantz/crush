//! The self-contained core of Crush's type system -- `ValueType`, `ColumnType`, and the
//! `AnyStr`/`AnySequence` string/slice helpers they're built from.
//!
//! This is a separate crate (rather than living in the main `crush` binary crate's `lang`
//! module, where these types used to be defined) so that the `#[signature(...)]` proc macro
//! (in the `signature` crate) can depend on it: constructing a real `ValueType` value and
//! calling its real `Display` impl *during the macro's own compilation*, rather than only
//! being able to emit code that does so later, at the `crush` crate's runtime. That's what
//! lets a command's whole help text be assembled once, at compile time, instead of every
//! time `create_command()` runs.
//!
//! Only the genuinely self-contained parts of `ValueType`/`ColumnType` live here -- anything
//! that needs heavier `crush`-only machinery (`Command`, `Value`, `CrushResult`, the builtin
//! type registry, ...) stays back in `crush`, as extension traits (`ValueTypeExt`,
//! `ColumnTypeExt`) implemented for these same types.

pub mod any_sequence;
pub mod any_str;
pub mod column_type;
pub mod location;
pub mod struct_type;
pub mod value_type;

pub use any_sequence::AnySequence;
pub use any_str::AnyStr;
pub use column_type::{ColumnFormat, ColumnType};
pub use location::Location;
pub use struct_type::StructType;
pub use value_type::ValueType;
