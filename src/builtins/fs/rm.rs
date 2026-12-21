use crate::lang::command::OutputType::Known;
use crate::lang::data::table::{ColumnType, Row};
use crate::lang::errors::CrushResult;
use crate::lang::pipe::TableOutputStream;
use crate::lang::signature::files::{Files, into_paths, resolve_files};
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use crate::util::directory_lister::{DirectoryLister, directory_lister};
use crate::util::file_remover::{FileRemover, file_remover};
use nix::libc::S_IFDIR;
use nix::sys::stat::lstat;
use signature::signature;
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;

static REMOVE_OUTPUT_TYPE: [ColumnType; 3] = [
    ColumnType::new("file", ValueType::String, "the file this row describes."),
    ColumnType::new("deleted", ValueType::Bool, "true if the file was successfully deleted."),
    ColumnType::new("status", ValueType::String, "\"Deleted\", or the error that prevented deletion."),
];

#[signature(
    fs.rm,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::table_input_stream(& REMOVE_OUTPUT_TYPE)),
    short = "Delete one or more files.",
    long = "Returns a stream of deletion failures (or, with `--verbose`, successes too).",
    example = "rm foo.txt",
    example = "files --recursive | select file | rm --verbose",
)]
pub struct Rm {
    #[unnamed()]
    #[description("the files to delete.")]
    files: Vec<Files>,
    #[description("if a target is a directory, recursively delete files and subdirectories.")]
    #[default(false)]
    recursive: bool,
    #[description("if true, emit status updates for deleted files, not just errors.")]
    #[default(false)]
    verbose: bool,
}

fn remove_outcome_to_row<ErrType: ToString>(path: Arc<Path>, result: Result<(), ErrType>) -> Row {
    match result {
        Ok(_) => Row::new(vec![
            Value::from(path.as_ref()),
            Value::Bool(true),
            crate::value_literal!("Deleted"),
        ]),
        Err(e) => Row::new(vec![
            Value::from(path.as_ref()),
            Value::Bool(false),
            Value::String(arcstr::ArcStr::from(e.to_string())),
        ]),
    }
}

fn handle_remove_result<ErrType: ToString>(
    path: Arc<Path>,
    result: Result<(), ErrType>,
    out: &TableOutputStream,
    verbose: bool,
) -> CrushResult<()> {
    match result {
        Ok(_) => {
            if verbose {
                out.send(remove_outcome_to_row::<String>(path, Ok(())))
            } else {
                Ok(())
            }
        }
        Err(e) => out.send(remove_outcome_to_row(path, Err(e))),
    }
}

fn remove_file_of_unknown_type(
    path: Arc<Path>,
    out: &TableOutputStream,
    verbose: bool,
) -> CrushResult<()> {
    match lstat(path.deref()) {
        Ok(stat) => {
            if stat.st_mode & S_IFDIR != 0 {
                let res = std::fs::remove_dir(path.deref());
                handle_remove_result(path, res, out, verbose)
            } else {
                let res = std::fs::remove_file(path.deref());
                handle_remove_result(path, res, out, verbose)
            }
        }
        Err(e) => handle_remove_result(path, Err(e), out, verbose),
    }
}

// Generic over `DirectoryLister`/`FileRemover` (same fake-for-tests/real-for-the-shell split
// `glob_files` uses, see src/util/directory_lister.rs) so the interruption behavior below can
// be verified by a deterministic unit test, with no real filesystem, timing, or job control
// involved: see the `tests` module at the bottom of this file.
fn remove_recursive(
    root: Arc<Path>,
    out: &TableOutputStream,
    verbose: bool,
    lister: &impl DirectoryLister,
    remover: &impl FileRemover,
) -> CrushResult<()> {
    let mut directories = vec![(root, false)];

    while let Some((next, subdirectories_already_deleted)) = directories.pop() {
        if subdirectories_already_deleted {
            let res = remover.remove_dir(&next);
            handle_remove_result(next, res, out, verbose)?;
        } else {
            directories.push((next.clone(), true));
            match lister.list(next.to_path_buf()) {
                Ok(entries) => {
                    for e in entries {
                        // `output` is already interruptible (`CommandContext::initialize_output`
                        // wires its controller up), and `send` already checks it on every call --
                        // but a file that isn't itself reported (the default, non-`verbose` case)
                        // never reaches a `send` at all, so this walk needs its own check between
                        // entries, same gap `fs:usage` had (see that fix's own commit).
                        out.poll_control()?;
                        if e.is_directory {
                            directories.push((Arc::from(e.full_path.as_path()), false));
                        } else {
                            let path: Arc<Path> = Arc::from(e.full_path.as_path());
                            let res = remover.remove_file(&path);
                            handle_remove_result(path, res, out, verbose)?;
                        }
                    }
                }
                Err(e) => out.send(remove_outcome_to_row(next.clone(), Err(e)))?,
            }
        }
    }
    Ok(())
}

fn rm(mut context: CommandContext) -> CrushResult<()> {
    let output = context.initialize_output(&REMOVE_OUTPUT_TYPE)?;
    let cfg = Rm::parse(context.remove_arguments(), &context.global_state.printer())?;
    let files = resolve_files(&context, cfg.files)?;
    let paths = into_paths(files)?;

    for path in paths {
        let file: Arc<Path> = Arc::from(path.as_path());
        if cfg.recursive {
            remove_recursive(
                file,
                &output,
                cfg.verbose,
                &directory_lister(),
                &file_remover(),
            )?;
        } else {
            remove_file_of_unknown_type(file, &output, cfg.verbose)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::pipe::unlimited_streams;
    use crate::util::directory_lister::tests::FakeDirectoryLister;
    use crate::util::file_remover::tests::FakeFileRemover;
    use std::path::PathBuf;

    // /root
    // |- a       (file)
    // `- sub     (dir)
    //    `- b    (file)
    fn fake_tree() -> FakeDirectoryLister {
        let mut lister = FakeDirectoryLister::new("/");
        lister.add("/root/sub", &vec!["b"]);
        lister.add("/root", &vec!["a"]);
        lister
    }

    // Deliberately synchronous and deterministic, no real filesystem, pty, subprocess, job
    // control, or timing involved: a Terminate message is queued on the output's control
    // channel *before* remove_recursive is ever called, so the very first poll_control() call
    // inside the walk -- which happens before the first entry is even looked at, see that call
    // site's own comment -- is guaranteed to observe it. This is the same race-free pattern
    // crush-lang/src/pipe.rs's own
    // `plain_clone_of_an_interruptible_table_output_stream_does_not_broadcast_control` test
    // uses. (An end-to-end version of this property used to be tested via a real 100,000-file
    // pty session racing `terminate` against the delete finishing -- replaced by this test,
    // since that approach could never fully remove the possibility of flaking under load; see
    // this commit.)
    #[test]
    fn recursive_remove_stops_before_touching_anything_when_already_terminated() {
        let lister = fake_tree();
        let remover = FakeFileRemover::new();
        let (output, controller) = unlimited_streams(vec![]).0.interruptible();
        controller.terminate().unwrap();

        let result = remove_recursive(
            Arc::from(Path::new("/root")),
            &output,
            false,
            &lister,
            &remover,
        );

        assert!(
            result.is_err(),
            "expected a Terminate already queued before the walk starts to abort it"
        );
        assert_eq!(
            remover.removed(),
            Vec::<PathBuf>::new(),
            "expected nothing to have been removed: a Terminate queued before the walk starts \
             must be observed on the very first poll_control() call, before the first entry is \
             even looked at"
        );
    }

    #[test]
    fn recursive_remove_removes_every_entry_when_uninterrupted() {
        let lister = fake_tree();
        let remover = FakeFileRemover::new();
        let (output, _controller) = unlimited_streams(vec![]).0.interruptible();

        let result = remove_recursive(
            Arc::from(Path::new("/root")),
            &output,
            false,
            &lister,
            &remover,
        );

        assert!(result.is_ok(), "expected an uninterrupted walk to succeed: {:?}", result);

        let mut removed = remover.removed();
        removed.sort();
        let mut expected = vec![
            PathBuf::from("/root/a"),
            PathBuf::from("/root/sub/b"),
            PathBuf::from("/root/sub"),
            PathBuf::from("/root"),
        ];
        expected.sort();
        assert_eq!(removed, expected);
    }
}
