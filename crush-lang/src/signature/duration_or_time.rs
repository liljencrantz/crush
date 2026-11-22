use chrono::{DateTime, Duration, Local};

/**
A type representing a `Duration` or a `Time`. It is used in the signature of builtin
commands whose argument can be either -- e.g. `duration + (delta | time)`, where adding
a `Duration` stays a `Duration` but adding a `Time` produces a `Time`.
*/
pub enum DurationOrTime {
    Duration(Duration),
    Time(DateTime<Local>),
}
