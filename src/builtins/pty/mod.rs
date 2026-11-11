use crate::CrushResult;
use crate::builtins::pty::control::control_value;
use crate::builtins::pty::create::Create;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::value::Value;

mod control;
mod create;
mod methods;
mod session;

static PTY_ENTRIES: phf::Map<&'static str, Entry> = phf::phf_map! {
    "create" => Entry::Value(|| Ok(Value::Command(Create::create_command()))),
    "control" => Entry::Value(|| Ok(control_value().clone())),
};

pub fn declare(root: &Scope) -> CrushResult<()> {
    root.create_lazy_namespace(
        "pty",
        "Pseudo-terminal sessions, for driving and inspecting a real interactive session from a script.",
        Some(
            "`$pty.create` spawns a command attached to a fresh virtual terminal and returns a \
             struct for controlling it: `write` sends input as if typed at the keyboard, \
             `wait_for` blocks until the rendered screen matches a pattern, `screen` reads the \
             current rendered screen as plain text, and `pid`/`is_alive`/`terminate` manage the \
             underlying process. Used by Crush's own test suite to drive and assert on \
             interactive behavior (tab completion, job control, signal handling) end to end, \
             but useful for scripting any terminal program that expects a human at the keyboard."
                .into(),
        ),
        &PTY_ENTRIES,
    )?;
    Ok(())
}

/// Called exactly once, unconditionally, near the end of `main.rs`'s `run()` -- see
/// src/builtins/pty/session.rs's `PtySession::close_all` doc comment for why.
pub fn close_all_sessions() {
    session::PtySession::close_all();
}
