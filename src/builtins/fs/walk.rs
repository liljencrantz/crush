use crate::lang::errors::CrushResult;
use crate::util::directory_lister::DirectoryLister;
use std::path::{Path, PathBuf};

/// Calls `apply` on `path`, and -- if `recursive` is true and `path` is a directory -- on
/// everything beneath it as well, recursively. `is_directory` tells the walk whether
/// `path` itself is a directory to descend into; a found child's own directory-ness
/// (used for the same decision, one level down) always comes from the listing itself
/// (`Directory::is_directory`), which -- same as `remove_recursive` in
/// `src/builtins/types/file.rs` -- never follows a symlink: a symlinked directory is
/// never descended into, regardless of what the caller's own `follow_symlinks` option
/// does for the operation `apply` itself performs on a given path. This sidesteps
/// symlink-cycle detection entirely, rather than needing it.
///
/// Generic over `DirectoryLister` (see that trait's own doc comment) so this can be
/// exercised by a deterministic unit test, with no real filesystem involved -- see the
/// `tests` module at the bottom of this file.
pub fn walk<F: FnMut(&Path) -> CrushResult<()>>(
    path: &Path,
    is_directory: bool,
    recursive: bool,
    lister: &impl DirectoryLister,
    apply: &mut F,
) -> CrushResult<()> {
    apply(path)?;
    if !recursive || !is_directory {
        return Ok(());
    }
    for entry in lister.list(path.to_path_buf())? {
        walk(&entry.full_path, entry.is_directory, recursive, lister, apply)?;
    }
    Ok(())
}

/// Runs `walk` over every one of `paths` in turn, applying `apply` to each -- shared
/// by `chmod`/`chown`/`touch`, whose own top-level commands otherwise all built this
/// same loop by hand: for each path, decide whether it's itself a directory
/// (symlink-aware per `follow_symlinks`, same as `apply`'s own target resolution is
/// meant to be), then `walk` it.
pub fn walk_each<F: FnMut(&Path) -> CrushResult<()>>(
    paths: Vec<PathBuf>,
    recursive: bool,
    follow_symlinks: bool,
    lister: &impl DirectoryLister,
    apply: &mut F,
) -> CrushResult<()> {
    for path in paths {
        let is_directory = if follow_symlinks {
            path.is_dir()
        } else {
            std::fs::symlink_metadata(&path)
                .map(|m| m.is_dir())
                .unwrap_or(false)
        };
        walk(&path, is_directory, recursive, lister, apply)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::directory_lister::tests::FakeDirectoryLister;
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

    #[test]
    fn non_recursive_walk_only_visits_the_given_path() {
        let lister = fake_tree();
        let mut visited = Vec::new();
        walk(
            Path::new("/root"),
            true,
            false,
            &lister,
            &mut |p| {
                visited.push(p.to_path_buf());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(visited, vec![PathBuf::from("/root")]);
    }

    #[test]
    fn recursive_walk_visits_every_entry() {
        let lister = fake_tree();
        let mut visited = Vec::new();
        walk(
            Path::new("/root"),
            true,
            true,
            &lister,
            &mut |p| {
                visited.push(p.to_path_buf());
                Ok(())
            },
        )
        .unwrap();
        visited.sort();
        let mut expected = vec![
            PathBuf::from("/root"),
            PathBuf::from("/root/a"),
            PathBuf::from("/root/sub"),
            PathBuf::from("/root/sub/b"),
        ];
        expected.sort();
        assert_eq!(visited, expected);
    }

    #[test]
    fn recursive_walk_on_a_plain_file_only_visits_that_file() {
        let lister = fake_tree();
        let mut visited = Vec::new();
        walk(
            Path::new("/root/a"),
            false,
            true,
            &lister,
            &mut |p| {
                visited.push(p.to_path_buf());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(visited, vec![PathBuf::from("/root/a")]);
    }

    #[test]
    fn a_failing_apply_stops_the_walk_immediately() {
        let lister = fake_tree();
        let mut visited = Vec::new();
        let result = walk(
            Path::new("/root"),
            true,
            true,
            &lister,
            &mut |p| {
                visited.push(p.to_path_buf());
                if p == Path::new("/root") {
                    Ok(())
                } else {
                    crate::lang::errors::command_error("boom")
                }
            },
        );
        assert!(result.is_err());
        // Exactly one child visited (whichever the fake lister returns first) before
        // the error stopped the walk -- not every entry.
        assert!(visited.len() < 4);
    }
}
