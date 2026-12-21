/**
    Crush uses a single thread to perform all output printing. This prevents torn lines and other
    visual problems. Output is sent to the print thread via a Printer.
*/
use crate::lang::errors::{CrushError, CrushErrorType, CrushResult};
use crate::lang::printer::PrinterMessage::*;
use crate::lang::state::scope::Scope;
use crate::lang::state::warning::Warning;
use crate::util::highlight::highlight_colors;
use crate::util::md::render;
use crossbeam::channel::Receiver;
use crossbeam::channel::Sender;
use crossbeam::channel::bounded;
use parking_lot::Mutex;
use std::cmp::max;
use std::io::Write;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::thread;
use std::thread::JoinHandle;
use termion::terminal_size;

const COLOR_RESET: &str = "\x1b[0m";

pub enum PrinterMessage {
    Ping,
    CrushError(CrushError),
    Warning(Warning),
    Error(String),
    Line(String),
    /// Breaks the print thread's own loop immediately, regardless of how many
    /// `Printer` clones (and so senders) are still alive elsewhere -- see
    /// `Printer::shutdown`'s own doc comment for why that distinction matters.
    Shutdown,
}

/**
    The thing you use to send messages to the print thread.

    It is relatively small, and can be cloned when convenient.
*/
#[derive(Clone)]
pub struct Printer {
    sender: Sender<PrinterMessage>,
    pong_receiver: Receiver<()>,
    /// When set (by the interactive session, once its
    /// `Reedline` editor is constructed -- see `interactive::run`), every line this
    /// print thread would otherwise write with a bare `println!`/`eprintln!` is
    /// routed through this sender instead, reaching reedline's own `ExternalPrinter`
    /// -- reedline drains and displays those lines itself, safely interleaved with
    /// its own raw-mode rendering, instead of a background thread writing to the
    /// terminal directly while reedline has no idea that happened. `None` whenever
    /// there's no active interactive editor (file mode, before/after the session,
    /// tests), which keeps today's direct-write behavior unchanged there.
    external_sender: Arc<Mutex<Option<SyncSender<String>>>>,
}

// Too small terminals mean we can't meaningfully print anything, so assume at least this size
const TERMINAL_MIN_WIDTH: usize = 10;
const TERMINAL_MIN_HEIGHT: usize = 5;

// Terminal size to assume if terminal_size() call fails
const TERMINAL_FALLBACK_WIDTH: usize = 80;
const TERMINAL_FALLBACK_HEIGHT: usize = 30;

/**
    Create a print thread and a printer that sends messages to it.
    Create additional printer instances by cloning it. Dropping every `Printer`
    connected to it also makes the thread exit (the loop below reads `None` once
    every sender is gone) -- but `create_pretty_printer`'s own output-formatting
    thread (see pretty.rs) is a plain, detached `std::thread::spawn` with no
    `JoinHandle` ever retained, holding its own `Printer` clone for as long as it
    takes to finish formatting whatever value it was mid-`print_value`-ing when its
    input channel disconnected -- `main.rs` has no way to wait for that specifically,
    only to drop its own sender half and move on. `Printer::shutdown` exists for
    exactly that case: unlike dropping every clone, it breaks the loop immediately
    regardless of how many are still outstanding. To wait until the print thread has
    exited, call join on the JoinHandle -- after calling `shutdown`, not just after
    dropping every `Printer`, since that detached formatting thread might still be
    running.
*/
pub fn init(scope: Option<Scope>) -> (Printer, JoinHandle<()>) {
    let (sender, receiver) = bounded(128);
    let (pong_sender, pong_receiver) = bounded(1);
    let external_sender: Arc<Mutex<Option<SyncSender<String>>>> = Arc::new(Mutex::new(None));
    let thread_external_sender = external_sender.clone();

    (
        Printer {
            sender,
            pong_receiver,
            external_sender,
        },
        thread::Builder::new()
            .name("printer".to_string())
            .spawn(move || {
                // Routes through the interactive
                // session's `ExternalPrinter` sender when one is set (see this
                // struct's own field doc comment), falling back to a direct
                // `println!`/`eprintln!` otherwise -- either because no interactive
                // editor is active right now, or because the send failed (the
                // receiving end was dropped, e.g. mid-teardown).
                let write_line = |is_err: bool, text: &str| {
                    let sent = thread_external_sender
                        .lock()
                        .as_ref()
                        .map(|s| s.send(text.to_string()).is_ok());
                    if sent != Some(true) {
                        // Written as bytes, not with `println!`: a string's raw bytes
                        // (reserved characters, see the `pua-escape` crate) go to the
                        // terminal as the bytes they stand for, the same as `ls`
                        // printing a file name that isn't valid UTF-8.
                        let mut bytes = pua_escape::encode_vec(text);
                        bytes.push(b'\n');
                        if is_err {
                            let _ = std::io::stderr().lock().write_all(&bytes);
                        } else {
                            let _ = std::io::stdout().lock().write_all(&bytes);
                        }
                    }
                };
                while let Ok(message) = receiver.recv() {
                    match message {
                        Ping => {
                            let _ = pong_sender.send(());
                        }
                        Error(err) => write_line(true, &err),
                        CrushError(err) => {
                            let colors = scope
                                .as_ref()
                                .map(|s| highlight_colors(s))
                                .unwrap_or_else(|| HashMap::new());
                            let message = match err.command() {
                                Some(cmd) if !err.message().starts_with('`') => {
                                    format!("`{}`: {}", cmd, err.message())
                                }
                                _ => err.message(),
                            };
                            let rendered =
                                render(&message, 80, colors).unwrap_or_else(|_| err.message());
                            write_line(true, &rendered);
                            if let Some(ctx) = err.source() {
                                match ctx.show() {
                                    Ok(ctx) => write_line(true, &ctx),
                                    Err(_) => {}
                                }
                            }

                            if let Some(trace) = err.trace() {
                                write_line(true, "Stack trace:");
                                write_line(true, &trace);
                            }
                        }
                        Warning(w) => {
                            let colors = scope
                                .as_ref()
                                .map(|s| highlight_colors(s))
                                .unwrap_or_else(|| HashMap::new());
                            let prefix = match w.command() {
                                Some(cmd) => format!("warning ({})", cmd),
                                None => "warning".to_string(),
                            };
                            // No fallback color here on purpose: the default lives
                            // solely in the `$global.crush.highlight` dict's own
                            // "warning" entry (see crush.rs's declare()). If a user
                            // removes that entry (or no scope is available at all,
                            // e.g. printer::init(None) in unit tests), warnings print
                            // in the terminal's own default color, not a hardcoded one.
                            match colors.get("warning") {
                                Some(color) => write_line(
                                    true,
                                    &format!("{}{}{}: {}", color, prefix, COLOR_RESET, w.message()),
                                ),
                                None => write_line(true, &format!("{}: {}", prefix, w.message())),
                            }
                            if let Some(ctx) = w.source() {
                                match ctx.show() {
                                    Ok(ctx) => write_line(true, &ctx),
                                    Err(_) => {}
                                }
                            }
                        }
                        Line(line) => write_line(false, &line),
                        //                        Lines(lines) => for line in lines {println!("{}", line)},
                        Shutdown => break,
                    }
                }
            })
            .unwrap(),
    )
}

/**
   Create a Printer instance that doesn't actually print. A print thread actually still exists,
   but it does not print anything.

   It would be more performant to rewrite this to not even spawn a thread and just drop whatever
   you pass in, but Crush currently is not optimized for speed.
*/
pub fn noop() -> (Printer, JoinHandle<()>) {
    let (sender, receiver) = bounded(128);
    let (pong_sender, pong_receiver) = bounded(1);

    (
        Printer {
            sender,
            pong_receiver,
            external_sender: Arc::new(Mutex::new(None)),
        },
        thread::Builder::new()
            .name("$printer.noop".to_string())
            .spawn(move || {
                while let Ok(message) = receiver.recv() {
                    match message {
                        Ping => {
                            let _ = pong_sender.send(());
                        }
                        Shutdown => break,
                        _ => {}
                    }
                }
            })
            .unwrap(),
    )
}

impl Printer {
    /**
        Send one line of preformated output to the printer.
    */
    pub fn line(&self, line: &str) {
        self.handle_error(
            self.sender
                .send(Line(line.to_string()))
                .map_err(|e| e.into()),
        );
    }

    /**
        If the passed in result is an error, print information about it.
    */
    pub fn handle_error<T>(&self, result: CrushResult<T>) {
        if let Err(e) = result {
            self.crush_error(e);
        }
    }

    /**
    Send a ping to the printer and await a reply. Because messages from a given thread are performed
    in order, this ensures that all output passed on to the printer from this thread have been
    printed. Sending a ping before displaying a prompt lower the risk of stray output while showing
    the prompt. Note that messages from other threads aren't necessarily processed in order, so
    this isn't a foolproof method to fully avoid stray output.
    */
    pub fn ping(&self) {
        if let Ok(_) = self.sender.send(PrinterMessage::Ping) {
            let _ = self.pong_receiver.recv();
        }
    }

    /// Called by the interactive session once its
    /// `Reedline` editor (and the `reedline::ExternalPrinter` paired with it) is
    /// constructed, so every `Printer` clone -- including ones already held by
    /// other threads, since this is shared state, not per-clone -- immediately
    /// starts routing its output through reedline instead of writing to the
    /// terminal directly. Called again with `None` once the session's loop ends,
    /// reverting to direct writes.
    pub fn set_external_sender(&self, sender: Option<SyncSender<String>>) {
        *self.external_sender.lock() = sender;
    }

    /**
       Print information about the passed in error.
    */
    pub fn crush_error(&self, err: CrushError) {
        match &err.error_type() {
            CrushErrorType::SendError(_) => {}
            _ => {
                _ = self.sender.send(PrinterMessage::CrushError(err));
            }
        }
    }

    /**
       Print the passed in warning.
    */
    pub fn warning(&self, w: Warning) {
        let _ = self.sender.send(PrinterMessage::Warning(w));
    }

    /// Breaks the print thread's own loop immediately -- see `PrinterMessage::
    /// Shutdown`'s own doc comment for why this exists alongside simply dropping
    /// every `Printer` clone: a detached thread (`ThreadStore::detach`) still running
    /// at process-exit time keeps its own clone -- and so the channel -- alive for as
    /// long as it runs, which this doesn't wait on at all. Called once, at the very
    /// end of the process's own shutdown sequence (see main.rs), right before the one
    /// `print_handle.join()` that waits for the thread this stops.
    pub fn shutdown(&self) {
        let _ = self.sender.send(PrinterMessage::Shutdown);
    }

    /**
       Print the passed in, pre-formated error.
    */
    pub fn error(&self, err: &str) {
        let _ = self
            .sender
            .send(PrinterMessage::Error(format!("Error: {}", err.to_string())));
    }

    /**
     The width (in characters) of the console we're printing to.
    */
    pub fn width(&self) -> usize {
        match terminal_size() {
            Ok(s) => max(TERMINAL_MIN_WIDTH, s.0 as usize),
            Err(_) => TERMINAL_FALLBACK_WIDTH,
        }
    }

    /**
    The height (in characters) of the console we're printing to.
     */
    pub fn height(&self) -> usize {
        match terminal_size() {
            Ok(s) => max(TERMINAL_MIN_HEIGHT, s.1 as usize),
            Err(_) => TERMINAL_FALLBACK_HEIGHT,
        }
    }
}
