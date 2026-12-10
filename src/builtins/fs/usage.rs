use crate::lang::ast::source::Source;
use crate::lang::command::OutputType::Known;
use crate::lang::data::table::ColumnFormat;
use crate::lang::data::table::ColumnType;
use crate::lang::data::table::Row;
use crate::lang::errors::{CrushResult, CrushResultExtra, data_error};
use crate::lang::pipe::TableOutputStream;
use crate::lang::signature::files::Files;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::global_state::GlobalState;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use crate::util::directory_lister::{DirectoryLister, directory_lister};
use signature::signature;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

static OUTPUT_TYPE: [ColumnType; 3] = [
    ColumnType::new_with_format("size", ColumnFormat::ByteUnit, ValueType::Integer, "the recursive size of the file or directory, in bytes."),
    ColumnType::new("blocks", ValueType::Integer, "the recursive number of blocks allocated to the file or directory."),
    ColumnType::new("file", ValueType::File, "the file or directory this row describes."),
];

#[signature(
    fs.usage,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::table_input_stream(& OUTPUT_TYPE)),
    short = "Calculate the recursive directory space usage.",
)]
pub struct Usage {
    #[unnamed()]
    #[description("the files to calculate the recursive size of.")]
    directory: Vec<Files>,

    #[description("do not show directory sizes for subdirectories.")]
    #[default(false)]
    silent: bool,

    #[description("write sizes for all files, not just directories.")]
    #[default(false)]
    all: bool,
}

/// data_error(...) builds a bare CrushError with no command/source attached -- those
/// normally get filled in by the dispatch chain that evaluates a user's script
/// (Closure::eval()'s with_command()/with_source_fallback() calls), which this
/// internal per-directory error never goes through, since it's reported directly
/// instead of propagated. Attach them explicitly so a warning built from this is
/// actually useful: the reporting command's name and the $fs.usage invocation's own
/// location. Mirrors `fs::files`'s own `warn_data_error`.
fn warn_data_error(global_state: &GlobalState, source: &Source, message: String) {
    global_state.warn(
        &data_error::<()>(message)
            .with_command("usage")
            .with_source_fallback(source)
            .err()
            .unwrap(),
    );
}

fn size(
    path: &Path,
    silent: bool,
    all: bool,
    is_directory: bool,
    output: &TableOutputStream,
    lister: &impl DirectoryLister,
    global_state: &GlobalState,
    source: &Source,
) -> CrushResult<(u64, u64)> {
    let mut sz = path.metadata().map(|m| m.size()).unwrap_or(0);
    let mut bl = path.metadata().map(|m| m.blocks()).unwrap_or(0);
    Ok(if is_directory {
        let children = match lister.list(path) {
            Ok(children) => children,
            Err(err) => {
                warn_data_error(
                    global_state,
                    source,
                    format!(
                        "Failed to list contents of directory {}. Reason: {}",
                        path.to_str().unwrap_or("<Illegal file name>"),
                        err.to_string()
                    ),
                );
                return Ok((sz, bl));
            }
        };
        for child in children {
            // `output` is already interruptible (`CommandContext::initialize_output`
            // wires its controller up), and `send` already checks it on every call --
            // but a child that isn't itself reported (a plain file, when `!all`) never
            // reaches a `send` at all, so this walk needs its own check between
            // children to actually notice `terminate`/`pause` on a tree with few or no
            // directories, same use case `TableOutputStream::poll_control`'s own doc
            // comment describes ("a command that waits for a long time between rows").
            output.poll_control()?;
            let (child_sz, child_bl) = size(
                &child.full_path,
                silent,
                all,
                child.is_directory,
                output,
                lister,
                global_state,
                source,
            )?;
            if (!silent && child.is_directory) || all {
                output.send(Row::new(vec![
                    Value::from(child_sz),
                    Value::from(child_bl),
                    Value::from(child.full_path),
                ]))?;
            }
            sz += child_sz;
            bl += child_bl;
        }
        (sz, bl)
    } else {
        (sz, bl)
    })
}

fn usage(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Usage = Usage::parse(context.remove_arguments(), &context.global_state.printer())?;
    let output = context.initialize_output(&OUTPUT_TYPE)?;

    let dirs = super::resolve_files_or_cwd(&context, cfg.directory)?;
    for file in dirs {
        let (sz, bl) = size(
            &file,
            cfg.silent,
            cfg.all,
            file.is_dir(),
            &output,
            &directory_lister(),
            &context.global_state,
            &context.source,
        )?;

        output.send(Row::new(vec![
            Value::Integer(sz as i128),
            Value::Integer(bl as i128),
            Value::from(file),
        ]))?
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::pipe::streams;
    use crate::util::directory_lister::Directory;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// A lister whose one directory yields `count` plain-file entries, each with a
    /// tiny real sleep before being produced. Simulates "many files, slow enough to
    /// observe mid-walk" without touching a real filesystem (keeping this test fast
    /// and deterministic) or adding a delay to the shared `FakeDirectoryLister` in
    /// directory_lister.rs, which other tests also use.
    struct SlowFakeLister {
        count: usize,
        visited: Arc<AtomicUsize>,
    }

    struct SlowFakeIter {
        remaining: usize,
        visited: Arc<AtomicUsize>,
    }

    impl Iterator for SlowFakeIter {
        type Item = Directory;

        fn next(&mut self) -> Option<Directory> {
            if self.remaining == 0 {
                return None;
            }
            self.remaining -= 1;
            self.visited.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_micros(200));
            Some(Directory {
                name: PathBuf::from(format!("f{}", self.remaining)),
                full_path: PathBuf::from(format!("/fake/f{}", self.remaining)),
                is_directory: false,
            })
        }
    }

    impl DirectoryLister for SlowFakeLister {
        type DirectoryIter = SlowFakeIter;

        fn list(&self, _path: impl Into<PathBuf>) -> CrushResult<Self::DirectoryIter> {
            Ok(SlowFakeIter {
                remaining: self.count,
                visited: self.visited.clone(),
            })
        }
    }

    #[test]
    fn size_is_interrupted_by_terminate() {
        let (output, _input) = streams(OUTPUT_TYPE.to_vec()).unwrap();
        let (output, controller) = output.interruptible();

        let visited = Arc::new(AtomicUsize::new(0));
        let lister = SlowFakeLister {
            count: 100_000,
            visited: visited.clone(),
        };

        let (printer, _handle) = crate::lang::printer::noop();
        let global_state = GlobalState::new(
            printer,
            crate::lang::state::global_state::RunMode::NonInteractive,
            crate::lang::state::scope::Scope::create_root(),
        )
        .unwrap();
        let source = crate::lang::ast::source::Source::new(
            crate::lang::ast::source::SourceType::Input,
            "$fs.usage",
        );

        let (done_tx, done_rx) = crossbeam::channel::bounded(1);
        std::thread::spawn(move || {
            let result = size(
                Path::new("/fake"),
                false,
                false,
                true,
                &output,
                &lister,
                &global_state,
                &source,
            );
            let _ = done_tx.send(result.is_err());
        });

        // Give the spawned thread a moment to actually get into the loop.
        std::thread::sleep(Duration::from_millis(50));
        controller
            .terminate()
            .expect("controller's receiver was already dropped");

        match done_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(was_err) => assert!(
                was_err,
                "size() interrupted by terminate should return an error, not Ok"
            ),
            Err(_) => panic!("size() did not respect terminate within 5s -- it's still running"),
        }

        // The whole 100,000-entry walk, uninterrupted, would take ~20s (100,000 *
        // 200us) -- confirm it actually stopped early, not that it happened to
        // finish fast despite the delay.
        let visited_after = visited.load(Ordering::SeqCst);
        assert!(
            visited_after < 100_000,
            "expected size() to stop before visiting every entry, visited {} of 100000",
            visited_after
        );
    }

    /// A lister that fails outright (as `fs::read_dir` does on a permission-denied
    /// directory) for one specific path, and otherwise behaves like an empty
    /// directory.
    struct ErroringLister {
        fails_on: PathBuf,
    }

    impl DirectoryLister for ErroringLister {
        type DirectoryIter = std::vec::IntoIter<Directory>;

        fn list(&self, path: impl Into<PathBuf>) -> CrushResult<Self::DirectoryIter> {
            let path = path.into();
            if path == self.fails_on {
                return crate::lang::errors::error("Permission denied (os error 13)");
            }
            Ok(Vec::new().into_iter())
        }
    }

    /// Regression test: a permission error partway through a recursive walk (e.g. a
    /// subdirectory the caller can't read) must be reported as a warning and the walk
    /// must continue over the rest of the tree, not abort the whole `fs.usage` call.
    #[test]
    fn size_warns_and_continues_past_a_permission_error() {
        let (output, _input) = streams(OUTPUT_TYPE.to_vec()).unwrap();
        let lister = ErroringLister {
            fails_on: PathBuf::from("/fake/denied"),
        };

        let (printer, _handle) = crate::lang::printer::noop();
        let global_state = GlobalState::new(
            printer,
            crate::lang::state::global_state::RunMode::NonInteractive,
            crate::lang::state::scope::Scope::create_root(),
        )
        .unwrap();
        let source = crate::lang::ast::source::Source::new(
            crate::lang::ast::source::SourceType::Input,
            "$fs.usage",
        );

        let result = size(
            Path::new("/fake/denied"),
            false,
            false,
            true,
            &output,
            &lister,
            &global_state,
            &source,
        );

        assert!(
            result.is_ok(),
            "a permission error on one directory should not abort the whole walk, got: {:?}",
            result.err()
        );
        let warnings = global_state.warnings();
        assert_eq!(warnings.len(), 1, "expected exactly one warning to be recorded");
        assert!(
            warnings[0].message().contains("Permission denied"),
            "expected the warning to mention the underlying error, got: {}",
            warnings[0].message()
        );
    }
}
