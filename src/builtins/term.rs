use crate::lang::errors::CrushResult;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::value::Value;

pub static RED: &'static str = "\x1b[31m";
pub static GREEN: &'static str = "\x1b[32m";
pub static BLUE: &'static str = "\x1b[34m";
pub static YELLOW: &'static str = "\x1b[33m";
pub static CYAN: &'static str = "\x1b[36m";
pub static MAGENTA: &'static str = "\x1b[35m";
pub static BLACK: &'static str = "\x1b[30m";
pub static BOLD: &'static str = "\x1b[1m";

static TERM_ENTRIES: phf::Map<&'static str, Entry> = phf::phf_map! {
    "normal" => Entry::Value(|| Ok(crate::value_literal!("\x1b[0m"))),
    "bold" => Entry::Value(|| Ok(Value::from(BOLD))),
    "underline" => Entry::Value(|| Ok(crate::value_literal!("\x1b[4m"))),
    "black" => Entry::Value(|| Ok(Value::from(BLACK))),
    "red" => Entry::Value(|| Ok(Value::from(RED))),
    "green" => Entry::Value(|| Ok(Value::from(GREEN))),
    "yellow" => Entry::Value(|| Ok(Value::from(YELLOW))),
    "blue" => Entry::Value(|| Ok(Value::from(BLUE))),
    "magenta" => Entry::Value(|| Ok(Value::from(MAGENTA))),
    "cyan" => Entry::Value(|| Ok(Value::from(CYAN))),
    "white" => Entry::Value(|| Ok(crate::value_literal!("\x1b[37m"))),
};

pub fn declare(root: &Scope) -> CrushResult<()> {
    root.create_lazy_namespace(
        "term",
        "Constants useful for manipulating the terminal, such as changing text color and text weight.",
        Some(
            "ANSI escape code constants for styling terminal output -- colors (`$term.red`, \
             `$term.green`, ...), `$term.bold`, `$term.underline`, and `$term.normal` to reset. \
             These are plain string values, not commands -- interpolate them directly into a \
             string, e.g. via `.format`, most often to build a colorful `$crush.prompt`."
                .into(),
        ),
        &TERM_ENTRIES,
    )?;
    Ok(())
}
