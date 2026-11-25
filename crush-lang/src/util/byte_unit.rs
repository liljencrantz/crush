use crate::lang::errors::{CrushError, byte_unit_error};
use crate::util::byte_unit::ByteUnit::{Binary, Decimal, Raw};
use crate::util::integer_formater::format_integer;
use num_format::Grouping;
use std::fmt::{Display, Formatter};

#[derive(Copy, Clone)]
pub enum ByteUnit {
    Binary,
    Decimal,
    Raw,
}

impl TryFrom<&str> for ByteUnit {
    type Error = CrushError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "binary" => Ok(Binary),
            "decimal" => Ok(Decimal),
            "raw" => Ok(Raw),
            _ => byte_unit_error(s),
        }
    }
}

impl Display for ByteUnit {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Binary => f.write_str("binary"),
            Decimal => f.write_str("decimal"),
            Raw => f.write_str("raw"),
        }
    }
}

impl ByteUnit {
    pub fn units() -> &'static [ByteUnit] {
        &[Binary, Decimal, Raw]
    }

    pub fn format(&self, size: i128, grouping: Grouping) -> String {
        match self {
            Decimal => format_size(size, 1, 1000, &["B", "kB", "MB", "GB", "TB", "PB"]),
            Binary => format_size(size, 1, 1024, &["B", "kiB", "MiB", "GiB", "TiB", "PiB"]),
            Raw => format_integer(size, grouping),
        }
    }
}

fn format_size(numerator: i128, denominator: i128, multiplier: i128, prefixes: &[&str]) -> String {
    if numerator / denominator > multiplier && prefixes.len() > 1 {
        format_size(
            numerator,
            denominator * multiplier,
            multiplier,
            &prefixes[1..],
        )
    } else {
        if denominator == 1 {
            format!("{} {}", numerator, prefixes[0])
        } else {
            let sz = (numerator as f64) / (denominator as f64);
            // saturating: at the largest prefix, `sz` is unbounded and may have more
            // than 4 integer digits, which used to underflow (and panic).
            let dec = 4usize.saturating_sub((sz as usize).to_string().len());
            format!("{:.*} {}", dec, sz, prefixes[0])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Above 9999 of the largest prefix, the formatted integer part has more than 4
    /// digits; computing the decimal count used to underflow a usize and panic.
    #[test]
    fn huge_sizes_format_without_panicking() {
        let pib: i128 = 1024i128.pow(5);
        assert_eq!(ByteUnit::Binary.format(100_000 * pib, Grouping::Posix), "100000 PiB");
        assert_eq!(ByteUnit::Decimal.format(i128::MAX, Grouping::Posix).ends_with(" PB"), true);
        assert_eq!(ByteUnit::Binary.format(1536, Grouping::Posix), "1.500 kiB");
    }
}
