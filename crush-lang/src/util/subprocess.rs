//! Helpers for running a short-lived external helper process (fish for
//! completion, `whatis` for command descriptions, ...) that's useful if it
//! answers quickly but must never be allowed to stall crush itself.

use crossbeam::channel::bounded;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::Duration;

/// Runs `command`, capturing its stdout as a `String`, bounded by `timeout`.
/// `None` on any failure -- spawn error, timeout, non-UTF-8 output -- which
/// every caller treats as "no answer available" rather than an error to
/// propagate: this is always a best-effort enhancement over some fallback
/// crush already has, never something else depends on succeeding.
///
/// Stdin/stdout/stderr are fixed (null/piped/null) rather than left to the
/// caller, since every current use is a read-only query with nothing to send
/// and no interest in the child's own diagnostics.
pub fn run_with_timeout(mut command: Command, timeout: Duration) -> Option<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = bounded(1);
    std::thread::Builder::new()
        .name("subprocess-reader".to_string())
        .spawn(move || {
            let mut buf = String::new();
            let _ = stdout.read_to_string(&mut buf);
            let _ = tx.send(buf);
        })
        .ok()?;
    match rx.recv_timeout(timeout) {
        Ok(output) => {
            let _ = child.wait();
            Some(output)
        }
        Err(_) => {
            // Timed out. Killing the child closes its stdout, which unblocks
            // the reader thread's own `read_to_string` on EOF -- it finishes
            // and exits on its own shortly after, its now-irrelevant output
            // silently dropped since nothing is receiving on `rx` anymore.
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}
