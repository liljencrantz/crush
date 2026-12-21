//! `$systemd.journal`: reads the systemd journal, as a native command.
//!
//! Formerly a builtin (`src/builtins/systemd.rs`); moved out so crush itself no longer
//! links libsystemd. Built on crush-lang's full value system rather than the restricted
//! one the setuid-capable native commands use (see `crush-restricted-lang`'s top doc
//! comment), because every journal entry is reported as a struct of its fields, and
//! because this command is never installed setuid, which is what the restricted set's
//! narrower attack surface exists for.
//!
//! The flow is the usual native-command one: negotiate the protocol version, read the
//! request (crush has already bound the arguments against `journal.signature`), then
//! write either an error response or an `ok` response followed by the row stream. The
//! journal is opened, positioned and filtered on the thread that then reads it (the
//! handle isn't guaranteed to be `Send`), which reports back whether that setup worked
//! before anything is written -- so a bad filter or an unreadable journal is still a
//! clean, structured error, the same as it was for the builtin.
//!
//! A failure while reading entries, after the stream has started, can't be sent as a
//! structured error: crush-lang's stream writer only ever writes rows. It's printed to
//! stderr and the process exits nonzero instead, which crush reports as the command
//! having failed.
//!
//! `terminate` and Ctrl-Z reach this process as `SIGKILL`/`SIGSTOP` from crush, so
//! `follow=$true` can simply block waiting for the next entry.
//!
//! Linux only: there's no systemd journal anywhere else, so this crate refuses to
//! build elsewhere, and scripts/install.sh skips it there (`os = "linux"`).

#[cfg(not(target_os = "linux"))]
compile_error!("native-journal reads the systemd journal, so it only builds on Linux");

use crush_lang::data::table::ColumnType;
use crush_lang::errors::{CrushResult, command_error};
use crush_lang::pipe::{TableInputStream, streams};
use crush_lang::serialization::{
    PUP_SUPPORTED_LIVE_VERSIONS, negotiate_as_responder, read_native_request,
    serialize_native_response_value, write_native_response,
};
use crush_lang::signature::text::Text;
use crush_lang::state::scope::Scope;
use crush_lang::value::{Value, ValueType};
use std::io::Write;
use std::sync::Arc;
use std::sync::mpsc::sync_channel;
use std::thread::JoinHandle;

/// Mirrors `journal.signature`'s own `output` block.
fn column_types() -> Vec<ColumnType> {
    vec![
        ColumnType::new("time", ValueType::Time, "when the journal entry was recorded."),
        // An entry's fields differ from entry to entry, so none are declared.
        ColumnType::new("data", ValueType::empty_struct(), "the journal entry's fields."),
    ]
}

/// The bound arguments, as declared in `journal.signature`.
struct Config {
    follow: bool,
    skip_system_files: bool,
    skip_user_files: bool,
    runtime_only: bool,
    local_only: bool,
    seek: Option<chrono::DateTime<chrono::Local>>,
    filters: Vec<(String, String)>,
}

/// One journal filter, a named argument: its name and its value. The value is any
/// textual value (`one_of $string $file $binary`), e.g. `_EXE=/usr/bin/sshd`, converted
/// to a string the way crush's own `Text::as_string` does it: losslessly, so a value
/// that isn't valid UTF-8 matches the journal's raw bytes. An error names the filter.
fn filter(key: Value, value: Value) -> CrushResult<(String, String)> {
    let Value::String(key) = key else {
        return command_error(format!(
            "Journal filter names must be strings, got {}",
            key.value_type().brief()
        ));
    };
    let text = Text::try_from(value)
        .and_then(|t| t.as_string())
        .or_else(|e| command_error(format!("Journal filter `{}`: {}", key, e.message())))?;
    Ok((key.to_string(), text))
}

fn config(arguments: Value) -> CrushResult<Config> {
    let Value::Struct(args) = arguments else {
        return command_error("Expected the bound arguments as a struct");
    };
    let flag = |name: &str| match args.get(name) {
        Some(Value::Bool(b)) => Ok(b),
        _ => command_error(format!("Expected a boolean `{}` argument", name)),
    };
    let seek = match args.get("seek") {
        Some(Value::Time(t)) => Some(t),
        Some(Value::Empty) | None => None,
        Some(v) => return command_error(format!("Don't know how to seek to {}", v.value_type())),
    };
    let filters = match args.get("filters") {
        Some(Value::Dict(d)) => d
            .elements()
            .into_iter()
            .map(|(k, v)| filter(k, v))
            .collect::<CrushResult<Vec<_>>>()?,
        None => Vec::new(),
        Some(v) => return command_error(format!("Expected the filters as a dict, got {}", v.value_type())),
    };
    Ok(Config {
        follow: flag("follow")?,
        skip_system_files: flag("skip_system_files")?,
        skip_user_files: flag("skip_user_files")?,
        runtime_only: flag("runtime_only")?,
        local_only: flag("local_only")?,
        seek,
        filters,
    })
}

#[cfg(target_os = "linux")]
mod linux {
    use super::Config;
    use crush_lang::data::r#struct::Struct;
    use crush_lang::data::table::Row;
    use crush_lang::errors::{CrushResult, command_error};
    use crush_lang::pipe::TableOutputStream;
    use crush_lang::value::Value;
    use chrono::{DateTime, Local};
    use std::sync::mpsc::SyncSender;
    use systemd::journal::{Journal, JournalSeek, OpenOptions};

    fn usec_since_epoch(tm: DateTime<Local>) -> CrushResult<u64> {
        let epoch = DateTime::from(std::time::UNIX_EPOCH);
        let duration = tm - epoch;
        match duration.num_microseconds().map(u64::try_from) {
            Some(Ok(usec)) => Ok(usec),
            _ => command_error("Time overflow"),
        }
    }

    fn open(cfg: &Config) -> CrushResult<Journal> {
        let mut options = OpenOptions::default();
        match (!cfg.skip_system_files, !cfg.skip_user_files) {
            // Setting neither flag means all journal files.
            (true, true) => {}
            (true, false) => {
                options.system(true);
            }
            (false, true) => {
                options.current_user(true);
            }
            (false, false) => return command_error("No files specified"),
        }
        let mut journal = options
            .runtime_only(cfg.runtime_only)
            .local_only(cfg.local_only)
            .open()?;
        if let Some(tm) = cfg.seek {
            journal.seek(JournalSeek::ClockRealtime { usec: usec_since_epoch(tm)? })?;
        }
        for (key, value) in &cfg.filters {
            // A value's raw bytes (see `\y` in the language reference) match the
            // journal's own bytes, not their reserved characters' UTF-8.
            journal.match_add(key, pua_escape::encode(value).as_ref())?;
        }
        Ok(journal)
    }

    /// Opens the journal, reports through `ready` whether that worked, and then (only
    /// if it did) sends one row per entry until the journal ends -- or, with `follow`,
    /// forever.
    pub fn produce(cfg: Config, output: TableOutputStream, ready: SyncSender<CrushResult<()>>) -> CrushResult<()> {
        let mut journal = match open(&cfg) {
            Ok(journal) => {
                let _ = ready.send(Ok(()));
                journal
            }
            Err(e) => {
                let _ = ready.send(Err(e));
                return Ok(());
            }
        };
        loop {
            let entry = if cfg.follow {
                journal.await_next_entry(None)?
            } else {
                journal.next_entry()?
            };
            let Some(record) = entry else {
                return Ok(());
            };
            let data = Struct::new(
                record.into_iter().map(|(k, v)| (k, Value::from(v))).collect(),
                None,
            );
            output.send(Row::new(vec![
                Value::Time(DateTime::from(journal.timestamp()?)),
                Value::Struct(data),
            ]))?;
        }
    }
}

#[cfg(target_os = "linux")]
use linux::produce;

/// Starts the producer thread and waits for it to say whether the journal could be
/// opened; on success, returns the stream it's sending rows into.
fn start(cfg: Config) -> CrushResult<(TableInputStream, JoinHandle<CrushResult<()>>)> {
    let (output, input) = streams(column_types())?;
    let (ready_sender, ready_receiver) = sync_channel(1);
    let producer = std::thread::spawn(move || produce(cfg, output, ready_sender));
    match ready_receiver.recv() {
        Ok(Ok(())) => Ok((input, producer)),
        Ok(Err(e)) => {
            let _ = producer.join();
            Err(e)
        }
        Err(_) => {
            let _ = producer.join();
            command_error("The journal reader stopped before opening the journal")
        }
    }
}

/// `Ok(true)` once the whole stream was written, `Ok(false)` if a structured error
/// response was written instead (nothing more to do but exit nonzero).
fn run() -> CrushResult<bool> {
    let mut stdout = std::io::stdout();
    negotiate_as_responder(&mut std::io::stdin(), &mut stdout, PUP_SUPPORTED_LIVE_VERSIONS)?;
    let env = Scope::create_root();
    let setup = read_native_request(std::io::stdin(), &env)
        .and_then(|(arguments, _input)| config(arguments))
        .and_then(start);
    let (input, producer) = match setup {
        Ok(started) => started,
        Err(e) => {
            write_native_response(Err(e), &mut stdout)?;
            stdout.flush()?;
            return Ok(false);
        }
    };

    let value = Value::TableInputStream(Arc::new(input));
    write_native_response(Ok(value.clone()), &mut stdout)?;
    drop(stdout);
    let written = serialize_native_response_value(value, std::io::stdout())?.join();
    let produced = producer
        .join()
        .unwrap_or_else(|_| command_error("The journal reader panicked"));
    // Whoever reads this stream may stop early (`| head 5`), which ends the write with
    // a broken pipe and the producer's next send with a disconnect: both are a normal
    // end, not a failure.
    match (produced, written) {
        (Err(e), _) if !e.is_send_disconnected() => Err(e),
        (_, Err(e)) if !e.is_broken_pipe() && !e.is_send_disconnected() => Err(e),
        _ => Ok(true),
    }
}

fn main() {
    match run() {
        Ok(true) => {
            let _ = std::io::stdout().flush();
        }
        Ok(false) => std::process::exit(1),
        Err(e) => {
            let _ = std::io::stdout().flush();
            eprintln!("journal: {}", e.message());
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crush_lang::command::parse_signature;
    use crush_lang::data::dict::Dict;
    use crush_lang::data::r#struct::Struct;

    #[test]
    fn filter_values_may_be_any_text_and_errors_name_the_filter() {
        let key = || Value::from("_EXE");
        assert_eq!(filter(key(), Value::from("x")).unwrap().1, "x");
        assert_eq!(
            filter(key(), Value::File(std::sync::Arc::from(std::path::Path::new("/usr/bin/sshd")))).unwrap().1,
            "/usr/bin/sshd"
        );
        assert_eq!(filter(key(), Value::from(b"bin".to_vec())).unwrap().1, "bin");
        // A value that isn't valid UTF-8 keeps its raw byte, so it matches the
        // journal's own bytes.
        assert_eq!(filter(key(), Value::from(vec![0xffu8])).unwrap().1, "\u{10FFFF}");
        let err = filter(key(), Value::Integer(1)).unwrap_err();
        assert!(err.message().starts_with("Journal filter `_EXE`: expected a textual value"), "{}", err.message());
        let err = filter(Value::Integer(1), Value::from("x")).unwrap_err();
        assert!(err.message().starts_with("Journal filter names must be strings"), "{}", err.message());
    }

    /// `column_types` has to stay in step with the signature crush validates against.
    #[test]
    fn column_types_match_the_signature() {
        let sig = parse_signature(include_str!("../journal.signature")).unwrap();
        let expected = ValueType::TableInputStream(column_types().into());
        assert!(
            matches!(&sig.output, crush_lang::command::OutputType::Known(t) if t == &expected),
            "journal.signature's output type should be {}",
            expected
        );
    }

    fn bound_arguments(seek: Value, filters: Vec<(&str, &str)>) -> Value {
        let dict = Dict::new(ValueType::String, ValueType::String).unwrap();
        for (k, v) in filters {
            dict.insert(Value::from(k), Value::from(v)).unwrap();
        }
        Value::Struct(Struct::new(
            vec![
                ("follow", Value::Bool(true)),
                ("skip_system_files", Value::Bool(false)),
                ("skip_user_files", Value::Bool(true)),
                ("runtime_only", Value::Bool(false)),
                ("local_only", Value::Bool(false)),
                ("seek", seek),
                ("filters", Value::Dict(Arc::new(dict))),
            ],
            None,
        ))
    }

    #[test]
    fn config_reads_every_bound_argument() {
        let cfg = config(bound_arguments(Value::Empty, vec![("_PID", "123")])).unwrap();
        assert!(cfg.follow && !cfg.skip_system_files && cfg.skip_user_files);
        assert!(!cfg.runtime_only && !cfg.local_only);
        assert!(cfg.seek.is_none());
        assert_eq!(cfg.filters, vec![("_PID".to_string(), "123".to_string())]);
    }

    #[test]
    fn config_reads_a_seek_time() {
        let now = chrono::Local::now();
        let cfg = config(bound_arguments(Value::Time(now), vec![])).unwrap();
        assert_eq!(cfg.seek, Some(now));
    }

    #[test]
    fn config_rejects_a_seek_that_is_not_a_time() {
        assert!(config(bound_arguments(Value::from(5i128), vec![])).is_err());
    }
}
