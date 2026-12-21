//! Relocated from `crush-lang/src/completion/mod.rs`'s own `#[cfg(test)] mod
//! tests` -- see `validate_tests.rs`'s own module doc comment for why: these two
//! specific tests are deliberately end-to-end regressions against the *real*
//! builtins tree (`crate::builtins::declare`), set up exactly the way a real
//! interactive session is, which is `crush`'s own builtins. Pure relocation:
//! both tests, and the handful of private helpers only they used, are unchanged
//! from their original source. (Every other test in that module's test suite
//! either didn't need the real builtins tree at all, or -- in one case,
//! `test_that_a_non_list_variable_completes_as_an_unnamed_vec_argument` -- was
//! converted in place to use a small, locally declared fake command shaped like
//! the real one instead, and so stayed in `crush-lang`.)
use crate::lang::completion::complete;
use crate::lang::parser::Parser;
use crate::lang::state::global_state::{GlobalState, RunMode};
use crate::lang::state::scope::Scope;
use crate::util::directory_lister::directory_lister;
use crate::util::directory_lister::tests::FakeDirectoryLister;
use parking_lot::Mutex;

fn parser() -> Parser {
    Parser::new()
}

/// A minimal `GlobalState` for tests that need to `declare` the real builtins
/// tree -- `builtins::declare` now also discovers importable modules, which
/// needs one to warn through on a name collision.
fn test_global_state() -> GlobalState {
    let (printer, _handle) = crate::lang::printer::noop();
    GlobalState::new(printer, RunMode::NonInteractive, Scope::create_root()).unwrap()
}

fn empty_lister() -> FakeDirectoryLister {
    let mut res = FakeDirectoryLister::new("/home/rabbit");
    res.add("/home/rabbit", &vec![]);
    res
}

// Serializes the one test below that overrides the real process-wide `$PATH` --
// `cargo test`'s default multi-threaded runner would otherwise let it race against
// any other test that reads `$PATH`.
static PATH_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Points `$PATH` at `dir` for as long as the guard is alive, restoring whatever
/// `$PATH` held before on drop (even if the test body panics).
struct PathGuard {
    original: Option<String>,
}

impl PathGuard {
    fn set(dir: &std::path::Path) -> PathGuard {
        let original = std::env::var("PATH").ok();
        unsafe {
            std::env::set_var("PATH", dir);
        }
        PathGuard { original }
    }
}

impl Drop for PathGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.original {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
    }
}

/// A fresh scratch directory under the OS temp dir, unique per test (by name), so
/// parallel tests never collide on the same path.
fn scratch_dir(test_name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "crush_completion_test_{}_{}",
        test_name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Finds the real `fish` on the test process's own (pre-`PathGuard`) `$PATH`, or
/// `None` if it isn't installed -- this dev machine has it, but CI or another
/// contributor's machine might not, so every test that needs it skips gracefully
/// rather than failing when it's missing.
fn find_real_fish() -> Option<std::path::PathBuf> {
    let path_var = std::env::var("PATH").ok()?;
    for dir in path_var.split(':') {
        let candidate = std::path::Path::new(dir).join("fish");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Finds the real `git` on the test process's own (pre-`PathGuard`) `$PATH`, or
/// `None` if it isn't installed -- mirrors `find_real_fish`'s own reasoning.
fn find_real_git() -> Option<std::path::PathBuf> {
    let path_var = std::env::var("PATH").ok()?;
    for dir in path_var.split(':') {
        let candidate = std::path::Path::new(dir).join("git");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// End-to-end regression test against the real builtins tree, set up exactly the way
/// `main.rs` does for an interactive session (`declare` into a root scope, then hand
/// completion a *child* of it) -- so this fails the same way the reported bug did if
/// the root-scope-vs-child-scope distinction above is ever reintroduced.
#[test]
fn check_builtin_command_completion_from_real_interactive_session_scope() {
    let root = Scope::create_root();
    crate::builtins::declare(&root, &test_global_state()).unwrap();
    let session_scope = root.create_child(&root, crate::lang::state::scope::ScopeType::Namespace);

    let line = "wh";
    let cursor = line.len();
    let completions = complete(line, cursor, &session_scope, &parser(), &empty_lister()).unwrap();
    assert!(
        !completions.is_empty(),
        "expected at least one builtin command completing `wh` (e.g. `which`)"
    );
    assert!(completions.iter().any(|c| c.display() == "which"));
}

/// Regression test for the exact bug report this hook was built to fix: `git
/// com<cursor>` offered nothing at all. Root cause was in `parse.rs`, not here --
/// `command_name` was only ever extracted from a `Node::Identifier`, but a plain
/// bareword command name like `git` lexes as `Node::String(_, Unquoted)`, so
/// `command_name` silently stayed `None` and `complete_via_external_command_hook`
/// returned early before ever consulting fish. `commit` is not a filename
/// anywhere, so this one only passes if fish's own git-specific completion script
/// actually ran.
#[test]
fn fish_completes_git_subcommand_from_plain_bareword_command() {
    let _lock = PATH_TEST_LOCK.lock();
    let Some(real_fish) = find_real_fish() else {
        eprintln!("skipping fish_completes_git_subcommand_from_plain_bareword_command: fish not installed");
        return;
    };
    let Some(real_git) = find_real_git() else {
        eprintln!("skipping fish_completes_git_subcommand_from_plain_bareword_command: git not installed");
        return;
    };
    let dir = scratch_dir("fish_complete_git_subcommand");
    std::os::unix::fs::symlink(&real_fish, dir.join("fish")).unwrap();
    std::os::unix::fs::symlink(&real_git, dir.join("git")).unwrap();
    let _guard = PathGuard::set(&dir);

    let line = "git com";
    let cursor = line.len();
    let s = Scope::create_root();
    crate::builtins::declare(&s, &test_global_state()).unwrap();
    let completions = complete(line, cursor, &s, &parser(), &directory_lister()).unwrap();
    assert!(
        completions.iter().any(|c| c.complete(line) == "git commit "),
        "expected a completion `git commit `, got {:?}",
        completions.iter().map(|c| c.complete(line)).collect::<Vec<_>>()
    );
}

/// Regression test: a symlink to a directory (e.g. macOS's own `/etc` ->
/// `/private/etc`) must complete the same way a real directory does -- with
/// a trailing `/`, not a trailing space. `DirEntry::file_type()`/
/// `DirEntry::metadata()` both reflect the symlink itself (`lstat`), not
/// what it points at, so `directory_lister.rs`'s own `is_directory` used to
/// come back `false` for one. `fs.stat`'s own `destination: Vec<Files>`
/// parameter has no `#[directories_only]`, so this exercises the ordinary,
/// not-dirs-only completion path.
#[test]
fn symlink_to_directory_completes_with_trailing_slash() {
    let dir = scratch_dir("symlink_to_directory_completes_with_trailing_slash");
    std::fs::create_dir(dir.join("real_target")).unwrap();
    std::os::unix::fs::symlink(dir.join("real_target"), dir.join("link_to_dir")).unwrap();

    let line = format!("stat {}/link_to", dir.to_str().unwrap());
    let cursor = line.len();
    let s = Scope::create_root();
    crate::builtins::declare(&s, &test_global_state()).unwrap();
    let completions = complete(&line, cursor, &s, &parser(), &directory_lister()).unwrap();
    let expected = format!("stat {}/link_to_dir/", dir.to_str().unwrap());
    assert!(
        completions.iter().any(|c| c.complete(&line) == expected),
        "expected a completion `{}`, got {:?}",
        expected,
        completions.iter().map(|c| c.complete(&line)).collect::<Vec<_>>()
    );
}

/// Same bug, the other symptom: a `#[directories_only]` parameter (`fs.cd`'s
/// own `destination: Files`) used to drop a directory symlink from its
/// completions entirely, rather than just rendering it without a trailing
/// slash -- `completion/mod.rs`'s own `dirs_only` filter is `!dirs_only ||
/// k.is_directory`, so a symlink's wrongly-`false` `is_directory` excluded
/// it outright.
#[test]
fn symlink_to_directory_is_offered_by_a_directories_only_completion() {
    let dir = scratch_dir("symlink_to_directory_is_offered_by_a_directories_only_completion");
    std::fs::create_dir(dir.join("real_target")).unwrap();
    std::os::unix::fs::symlink(dir.join("real_target"), dir.join("link_to_dir")).unwrap();

    let line = format!("cd {}/link_to", dir.to_str().unwrap());
    let cursor = line.len();
    let s = Scope::create_root();
    crate::builtins::declare(&s, &test_global_state()).unwrap();
    let completions = complete(&line, cursor, &s, &parser(), &directory_lister()).unwrap();
    let expected = format!("cd {}/link_to_dir/", dir.to_str().unwrap());
    assert!(
        completions.iter().any(|c| c.complete(&line) == expected),
        "expected a completion `{}`, got {:?}",
        expected,
        completions.iter().map(|c| c.complete(&line)).collect::<Vec<_>>()
    );
}

/// Path arguments get file completion from their declared signature type (`PathBuf`,
/// `Files`, `#[directories_only]`) or a `#[file_completion]` attribute on a `Text`
/// argument -- never from a value's runtime type, now that a path is a plain string.
/// Checked against the real builtins for the commands users most often type a path for,
/// both bare and inside a double-quoted string.
#[test]
fn path_arguments_of_real_builtins_complete_files() {
    let s = Scope::create_root();
    crate::builtins::declare(&s, &test_global_state()).unwrap();
    let mut lister = FakeDirectoryLister::new("/home/rabbit");
    lister.add("/home/rabbit", &vec!["burrow"]);
    lister.add("/home/rabbit/burrow", &vec!["carrot"]);
    for prefix in [
        "cd ",
        "$fs.files ",
        "$fs.rm ",
        "$fs.stat ",
        "$path.exists ",
        "$path.read ",
        "$path.write ",
        "$path.join ",
        "$path.join a ",
        "$path.name ",
        "$pty.create ",
        "source ",
    ] {
        for (typed, expected) in [("bur", "burrow/"), ("\"bur", "\"burrow/")] {
            let line = format!("{}{}", prefix, typed);
            let completions = complete(&line, line.len(), &s, &parser(), &lister).unwrap();
            let wanted = format!("{}{}", prefix, expected);
            assert!(
                completions.iter().any(|c| c.complete(&line) == wanted),
                "expected `{}` to complete to `{}`, got {:?}",
                line,
                wanted,
                completions.iter().map(|c| c.complete(&line)).collect::<Vec<_>>()
            );
        }
    }
}

/// `cmd` looks a name without a `/` up on `$PATH` only, so completing a file in the
/// current directory as its command writes it `./name`, as for `$pty.create`.
#[test]
fn cmd_completes_a_local_program_with_a_leading_dot_slash() {
    let s = Scope::create_root();
    crate::builtins::declare(&s, &test_global_state()).unwrap();
    let mut lister = FakeDirectoryLister::new("/home/rabbit");
    lister.add("/home/rabbit", &vec!["zzbuild.sh"]);
    for (line, wanted) in [
        ("cmd zzbui", "cmd ./zzbuild.sh "),
        ("cmd \"zzbui", "cmd \"./zzbuild.sh\" "),
        ("$pty.create zzbui", "$pty.create ./zzbuild.sh "),
        ("cmd ls zzbui", "cmd ls zzbuild.sh "),
    ] {
        let completions = complete(line, line.len(), &s, &parser(), &lister).unwrap();
        assert!(
            completions.iter().any(|c| c.complete(line) == wanted),
            "expected `{}` to complete to `{}`, got {:?}",
            line,
            wanted,
            completions.iter().map(|c| c.complete(line)).collect::<Vec<_>>()
        );
    }
}

/// A named argument's value (`method=GE`) is completed as that argument, not as
/// whichever positional argument comes next.
#[test]
fn a_named_argument_value_completes_as_that_argument() {
    let s = Scope::create_root();
    crate::builtins::declare(&s, &test_global_state()).unwrap();
    let lister = FakeDirectoryLister::new("/home/rabbit");
    for line in ["$io.http method=GE", "$io.http \"https://example.com\" method=GE"] {
        let completions = complete(line, line.len(), &s, &parser(), &lister).unwrap();
        let got = completions.iter().map(|c| c.complete(line)).collect::<Vec<_>>();
        assert_eq!(got, vec![format!("{}T ", line)], "{}", line);
    }
}

/// A named argument's value that names a file (`files=da`) completes file names, as the
/// same argument given positionally does.
#[test]
fn a_named_path_argument_value_completes_files() {
    let s = Scope::create_root();
    crate::builtins::declare(&s, &test_global_state()).unwrap();
    let mut lister = FakeDirectoryLister::new("/home/rabbit");
    lister.add("/home/rabbit", &vec!["zzdata.csv"]);
    let line = "$csv.from files=zzda";
    let got = complete(line, line.len(), &s, &parser(), &lister)
        .unwrap()
        .iter()
        .map(|c| c.complete(line))
        .collect::<Vec<_>>();
    assert_eq!(got, vec!["$csv.from files=zzdata.csv "]);
}

/// A decoder's string argument is a path, so it completes file names, given
/// positionally or by name; `http`'s `form` is sent as-is (`#[content]`), so it doesn't.
/// (`$pty`'s session `write`, also `#[content]`, is checked next to its own signature in
/// `builtins/pty/methods.rs`.)
#[test]
fn decoders_complete_files_but_content_arguments_do_not() {
    let s = Scope::create_root();
    crate::builtins::declare(&s, &test_global_state()).unwrap();
    let mut lister = FakeDirectoryLister::new("/home/rabbit");
    lister.add("/home/rabbit", &vec!["zzdata.json"]);
    let completed = |line: &str| {
        complete(line, line.len(), &s, &parser(), &lister)
            .unwrap()
            .iter()
            .map(|c| c.complete(line))
            .collect::<Vec<_>>()
    };
    for line in [
        "$json.from zzda",
        "$lines.from zzda",
        "$json.from \"zzda",
        "$csv.from zzda",
        "$csv.from files=zzda",
        "$csv.from files=\"zzda",
    ] {
        let got = completed(line);
        assert!(got.iter().any(|c| c.contains("zzdata.json")), "`{}` completed to {:?}", line, got);
    }
    for line in [
        "$io.http \"https://example.com\" form=zzda",
        "$io.http \"https://example.com\" form=\"zzda",
    ] {
        let got = completed(line);
        assert!(!got.iter().any(|c| c.contains("zzdata.json")), "`{}` completed to {:?}", line, got);
    }
}
