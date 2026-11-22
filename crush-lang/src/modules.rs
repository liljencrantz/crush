/**
Importable modules written in Crush itself.

A module directory tree, found under either module root below, is walked recursively.
Each directory level becomes a lazily-loaded namespace (exactly like any other builtin
namespace -- `help`/tab completion see the name immediately, but nothing in it is
actually read until something inside it is touched); each `*.crush` file anywhere in
the tree becomes exactly one command, named after the file, exported into whichever
namespace its containing directory maps to. `modules/greeter/hello.crush` becomes
`$global.greeter.hello`; a file sitting directly at a module root with no subdirectory
becomes a top-level command under `$global` the same way (e.g. `modules/fnorp.crush`
becomes `$global.fnorp`), except -- having no enclosing namespace of its own to defer
through -- it's compiled eagerly, at startup, rather than lazily.

A command file's own top level must be exactly one closure definition, written bare,
with no arguments (`{|| ...}`, `{|$x: $integer| ...}`, ...) -- see
`crate::lang::validate::module_root`'s own doc comment for why, and for what's
rejected. The file is never *run* the normal way (that would just call the closure
with zero arguments); its loader parses the file, confirms that shape, and extracts
the closure definition as a value directly -- the same thing `$x := {...}` already
does for a closure literal anywhere else in ordinary code.

Two directories are searched -- the second one's entries win on a name collision, the
same precedence `$crush/config.crush`'s own two files already use (see
`interactive::load_init`):

1. `sys_conf_dir().join("crush/modules")` -- `/etc/crush/modules`, for modules
   installed system-wide.
2. `config_dir()?.join("modules")` -- `$XDG_CONFIG_HOME/crush/modules`, or
   `~/.config/crush/modules` if that variable isn't set, for the current user's own.

Collision handling, at every level of the tree (not just the top): a command whose
full path collides with an existing builtin never shadows it -- the builtin always
wins, and the module command is simply never reachable under that name -- but is
still worth a warning, since it's likely a mistake. A path that's a command (a
`.crush` file) under one root and a namespace (a directory) under the other -- or,
within the same root, a file and a directory of the same name side by side -- is
ambiguous and is rejected entirely (neither is loaded), also with a warning.
*/
use crate::lang::any_str::AnyStr;
use crate::lang::ast::lexer::LanguageMode;
use crate::lang::ast::source::{Source, SourceType};
use crate::lang::command::native_exec::{has_setuid_bit, is_root_owned_and_not_group_world_writable};
use crate::lang::command::{Command, CrushCommand};
use crate::lang::errors::{CrushResult, error};
use crate::lang::interactive::{config_dir, sys_conf_dir};
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::scope::{Scope, ScopeLoader};
use crate::lang::value::{Value, ValueDefinition};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// One entry of the merged module tree, keyed by name in whichever `HashMap` holds it.
#[derive(Clone)]
enum ModuleEntry {
    /// A `.crush` file, not yet read.
    Command(PathBuf),
    /// A directory, with its own further entries.
    Namespace(HashMap<String, ModuleEntry>),
    /// A same-stem `.exec`/`.signature` pair, discovered side by side in one directory
    /// listing -- an external executable, not yet read/parsed (see
    /// `load_native_command_file`). Both halves are required for this variant to exist
    /// at all: `discover` never inserts one with either path missing, since an unpaired
    /// `.exec` or `.signature` is a load failure for that stem, not a partial entry.
    Native { exec: PathBuf, signature: PathBuf },
}

/// Inserts `new_entry` under `name` into `into`, resolving a collision the same way
/// regardless of whether both entries came from the very same directory listing (a
/// file and a directory of the same name, side by side) or from merging a later
/// module root's own discovered tree into an earlier one's (see `declare`'s own
/// two-root precedence): a later/same-directory command overrides an earlier command
/// of the same name; two namespaces of the same name are merged together, recursively,
/// rather than one replacing the other outright, so entries from both that don't
/// themselves collide are kept together; a command and a namespace at the same name
/// are ambiguous, and neither is kept, with a warning.
fn insert_entry(
    into: &mut HashMap<String, ModuleEntry>,
    name: String,
    new_entry: ModuleEntry,
    global_state: &GlobalState,
) {
    match into.entry(name.clone()) {
        Entry::Vacant(v) => {
            v.insert(new_entry);
        }
        Entry::Occupied(mut o) => match (o.get_mut(), new_entry) {
            (ModuleEntry::Namespace(existing_children), ModuleEntry::Namespace(new_children)) => {
                for (k, v) in new_children {
                    insert_entry(existing_children, k, v, global_state);
                }
            }
            (ModuleEntry::Command(existing_path), ModuleEntry::Command(new_path)) => {
                *existing_path = new_path;
            }
            (
                ModuleEntry::Native { exec: existing_exec, signature: existing_signature },
                ModuleEntry::Native { exec: new_exec, signature: new_signature },
            ) => {
                *existing_exec = new_exec;
                *existing_signature = new_signature;
            }
            _ => {
                // Any cross-kind pairing (command vs. namespace, native vs. namespace,
                // native vs. command) is equally ambiguous -- only two entries of the
                // very same kind at the same path ever merge/override cleanly above.
                global_state.warn(
                    &error::<()>(format!(
                        "Module path `{}` resolves to more than one kind of module entry (a \
                         command, a native command, or a namespace) -- neither will be loaded.",
                        name
                    ))
                    .err()
                    .unwrap(),
                );
                o.remove();
            }
        },
    }
}

/// Recursively scans `dir` into a fresh tree of `ModuleEntry`s -- just names and
/// paths, nothing read yet. A file and a directory of the same name found side by
/// side in the same listing go through `insert_entry` exactly like any other
/// collision, rather than one silently overwriting the other depending on whatever
/// order the OS happens to list them in.
///
/// A `.exec` and a same-stem `.signature` file, found anywhere in this one listing,
/// are paired up into a single `ModuleEntry::Native` -- gathered in `native_scratch`
/// as the listing is scanned (since the two halves can arrive in either order, or on
/// different `fs::read_dir` entries entirely) and resolved only once the whole
/// directory has been seen. An unpaired `.exec` or `.signature` (the other half never
/// showing up in this same directory) is a load failure for that stem -- reported via
/// `warn_load_failure`, exactly like a `.crush` file that fails to parse -- not
/// inserted into the tree at all, so it can never collide with anything.
fn discover(dir: &Path, global_state: &GlobalState) -> HashMap<String, ModuleEntry> {
    let mut result = HashMap::new();
    let mut native_scratch: HashMap<String, (Option<PathBuf>, Option<PathBuf>)> = HashMap::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return result;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            insert_entry(
                &mut result,
                name.to_string(),
                ModuleEntry::Namespace(discover(&path, global_state)),
                global_state,
            );
        } else if path.extension().is_some_and(|e| e == "crush") {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            insert_entry(&mut result, stem.to_string(), ModuleEntry::Command(path), global_state);
        } else if path.extension().is_some_and(|e| e == "exec") {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(str::to_string) else {
                continue;
            };
            native_scratch.entry(stem).or_default().0 = Some(path);
        } else if path.extension().is_some_and(|e| e == "signature") {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(str::to_string) else {
                continue;
            };
            native_scratch.entry(stem).or_default().1 = Some(path);
        }
    }
    for (stem, halves) in native_scratch {
        match halves {
            (Some(exec), Some(signature)) => {
                insert_entry(&mut result, stem, ModuleEntry::Native { exec, signature }, global_state);
            }
            (Some(exec), None) => {
                warn_load_failure(
                    global_state,
                    &stem,
                    &exec,
                    &error::<()>(format!(
                        "native command `{}` has a `.exec` file but no matching `.signature` file",
                        stem
                    ))
                    .err()
                    .unwrap(),
                );
            }
            (None, Some(signature)) => {
                warn_load_failure(
                    global_state,
                    &stem,
                    &signature,
                    &error::<()>(format!(
                        "native command `{}` has a `.signature` file but no matching `.exec` file",
                        stem
                    ))
                    .err()
                    .unwrap(),
                );
            }
            (None, None) => unreachable!("a stem is never inserted into native_scratch without setting at least one half"),
        }
    }
    result
}

/// Merges `new_tree` into `into`, in place -- see `insert_entry`'s own doc comment for
/// exactly how each collision is resolved. `new_tree`'s own entries are the "later"
/// side of every collision this produces.
fn merge(into: &mut HashMap<String, ModuleEntry>, new_tree: HashMap<String, ModuleEntry>, global_state: &GlobalState) {
    for (name, new_entry) in new_tree {
        insert_entry(into, name, new_entry, global_state);
    }
}

/// Parses `path`'s own content and, if its top level is exactly one bare closure
/// definition (see `crate::lang::validate::module_root`), builds and returns the
/// command it defines -- compiled against `parent_scope`, the same way any other
/// closure literal is. Never actually *runs* the file: the closure definition is
/// extracted as a value directly, the same thing `$x := {...}` already does for a
/// closure literal written anywhere else in ordinary code, so loading a command file
/// never has the side effect of calling it with zero arguments.
fn load_command_file(path: &Path, parent_scope: &Scope, global_state: &GlobalState) -> CrushResult<Command> {
    let text = fs::read_to_string(path)?;
    if text.trim().is_empty() {
        return error(format!(
            "Module command file `{}` is empty; it must contain exactly one closure definition",
            path.display()
        ));
    }
    let source = Source::new(SourceType::File(Arc::from(path)), Arc::from(text));
    let jobs = global_state
        .parser()
        .parse(&source, parent_scope, LanguageMode::Command)?;
    let jobs = crate::lang::validate::validate(jobs, parent_scope, true)?;
    // Guaranteed by `validate`'s own `check_module_root` (run above, since
    // `is_module_root` is true): exactly one job, one command invocation, zero
    // arguments, whose own `command()` is a `ClosureDefinition` with a signature.
    match jobs[0].commands()[0].command() {
        ValueDefinition::ClosureDefinition {
            name,
            signature: Some(signature),
            jobs: body_jobs,
            source,
        } => <dyn CrushCommand>::closure_command(
            name.clone(),
            signature.clone(),
            body_jobs.clone(),
            parent_scope,
            global_state,
            source.clone(),
        ),
        _ => unreachable!("validated by check_module_root"),
    }
}

/// Parses `signature`'s own content (Task 4's `parse_signature`) and, if that
/// succeeds, builds the `NativeCommand` (Task 8's `<dyn CrushCommand>::native_command`)
/// it describes, with `exec`'s own path as its `exec_path`. `name` is the stem the pair
/// was discovered under, used only for this function's own error messages (the actual
/// command name comes from wherever this gets declared, same as `load_command_file`).
///
/// Before trusting `signature` at all, checks whether `exec`'s own file mode has the
/// setuid bit set (a plain `std::fs::metadata` call -- *not* the TOCTOU-safe open-fd
/// dance `verify_exec_file` performs at real invocation time, which is deliberately not
/// needed here: see this module's own doc comment for why a discovery-time, do-it-once
/// check is the right level of paranoia for this specific risk). If it does, `signature`
/// itself is required to be root-owned and not group/world-writable too
/// (`is_root_owned_and_not_group_world_writable`, Task 9's helper) -- refusing to load
/// the whole command, as a load failure, if it isn't. A `.signature` an unprivileged
/// user could edit would otherwise let that user silently rewrite crush's own
/// client-side understanding of a setuid binary's argument list/types/defaults, even
/// though the setuid binary itself stays independently safe either way (Task 6's own
/// restricted-deserialization check, unrelated to this).
fn load_native_command_file(name: &str, exec: &Path, signature: &Path) -> CrushResult<Command> {
    let json_text = fs::read_to_string(signature)?;
    let parsed_signature = crate::lang::command::parse_signature(&json_text)?;

    let exec_meta = fs::metadata(exec)?;
    if has_setuid_bit(exec_meta.mode()) {
        let signature_meta = fs::metadata(signature)?;
        if !is_root_owned_and_not_group_world_writable(&signature_meta) {
            return error(format!(
                "Native command `{}`'s `.signature` file (`{}`) must be root-owned and not \
                 group/world-writable, since its `.exec` file (`{}`) has the setuid bit set \
                 -- refusing to trust it.",
                name,
                signature.display(),
                exec.display()
            ));
        }
    }

    Ok(<dyn CrushCommand>::native_command(
        AnyStr::from(name.to_string()),
        parsed_signature,
        exec.to_path_buf(),
    ))
}

/// Registers `children` -- one level of the merged module tree -- into `loader`'s own
/// namespace. A `ModuleEntry::Command` is compiled lazily, the first time it's
/// actually looked up (the same moment the namespace it lives in is first touched,
/// since that's the granularity `ScopeLoader` itself offers -- looking up any one
/// sibling command loads every command at this same directory level, not just that
/// one). A `ModuleEntry::Namespace` becomes a further nested, independently lazy
/// namespace, recursing into this same function. Every sibling command file at this
/// level is compiled against one shared, throwaway scope (`create_temporary_namespace`
/// -- the same mechanism, and the same reasoning, the original per-file loader this
/// replaces already used): a command file's own top level can't declare anything into
/// it (the new validation rule leaves nothing there to declare), so there's nothing
/// for siblings to leak to each other, and nothing lost by sharing it.
fn register_children(loader: &mut ScopeLoader, children: HashMap<String, ModuleEntry>, global_state: &GlobalState) {
    let compile_scope = loader.create_temporary_namespace();
    for (name, entry) in children {
        match entry {
            ModuleEntry::Command(path) => match load_command_file(&path, &compile_scope, global_state) {
                Ok(command) => {
                    if loader.declare(name.clone(), Value::Command(command)).is_err() {
                        warn_shadowed(global_state, &name, &path);
                    }
                }
                Err(err) => warn_load_failure(global_state, &name, &path, &err),
            },
            ModuleEntry::Native { exec, signature } => {
                match load_native_command_file(&name, &exec, &signature) {
                    Ok(command) => {
                        if loader.declare(name.clone(), Value::Command(command)).is_err() {
                            warn_shadowed(global_state, &name, &exec);
                        }
                    }
                    Err(err) => warn_load_failure(global_state, &name, &exec, &err),
                }
            }
            ModuleEntry::Namespace(grandchildren) => {
                let my_name = name.clone();
                let my_global_state = global_state.clone();
                let result = loader.create_namespace(
                    name.clone(),
                    format!("The {} module namespace.", name),
                    None,
                    Box::new(move |nested_loader: &mut ScopeLoader| {
                        register_children(nested_loader, grandchildren.clone(), &my_global_state);
                        Ok(())
                    }),
                );
                if result.is_err() {
                    warn_shadowed_namespace(global_state, &my_name);
                }
            }
        }
    }
}

fn warn_shadowed(global_state: &GlobalState, name: &str, path: &Path) {
    global_state.warn(
        &error::<()>(format!(
            "Module `{}` ({}) is shadowed by an existing builtin of the same name and will not be loaded.",
            name,
            path.display()
        ))
        .err()
        .unwrap(),
    );
}

fn warn_shadowed_namespace(global_state: &GlobalState, name: &str) {
    global_state.warn(
        &error::<()>(format!(
            "Module namespace `{}` is shadowed by an existing builtin of the same name and will not be loaded.",
            name
        ))
        .err()
        .unwrap(),
    );
}

/// A command file that fails to load -- rejected by the static validation pass (not
/// exactly one bare closure definition), or erroring while being parsed/compiled -- is
/// reported once, as a warning, and is then simply unavailable under its own name:
/// touching it again never re-attempts the load or repeats the error. Nothing it may
/// have declared is kept, since loading a command file was never able to declare
/// anything in the first place.
fn warn_load_failure(global_state: &GlobalState, name: &str, path: &Path, err: &crate::lang::errors::CrushError) {
    let mut report = error::<()>(format!(
        "Module `{}` ({}) failed to load and will not be available: {}",
        name,
        path.display(),
        err.message()
    ))
    .err()
    .unwrap();
    if let Some(source) = err.source() {
        report = report.with_source(source);
    }
    global_state.warn_always(&report);
}

/// Registers every discovered module command/namespace directly under `root`. Must
/// run before `root.read_only()` -- `create_namespace` declares directly into `root`,
/// exactly like every other builtin namespace's own `declare()`.
pub fn declare(root: &Scope, global_state: &GlobalState) -> CrushResult<()> {
    let mut tree = discover(&sys_conf_dir().join("crush").join("modules"), global_state);
    merge(&mut tree, discover(&config_dir()?.join("modules"), global_state), global_state);

    for (name, entry) in tree {
        match entry {
            // A file sitting directly at a module root has no enclosing namespace of
            // its own to defer loading through, unlike everything nested under a
            // subdirectory -- so, unlike those, it's compiled eagerly, right here.
            ModuleEntry::Command(path) => match load_command_file(&path, root, global_state) {
                Ok(command) => {
                    if root.declare(name.clone(), Value::Command(command)).is_err() {
                        warn_shadowed(global_state, &name, &path);
                    }
                }
                Err(err) => warn_load_failure(global_state, &name, &path, &err),
            },
            // Same reasoning as the `Command` arm just above: no enclosing namespace to
            // defer loading through, so it's parsed/built eagerly, right here.
            ModuleEntry::Native { exec, signature } => {
                match load_native_command_file(&name, &exec, &signature) {
                    Ok(command) => {
                        if root.declare(name.clone(), Value::Command(command)).is_err() {
                            warn_shadowed(global_state, &name, &exec);
                        }
                    }
                    Err(err) => warn_load_failure(global_state, &name, &exec, &err),
                }
            }
            ModuleEntry::Namespace(children) => {
                let my_name = name.clone();
                let my_global_state = global_state.clone();
                let result = root.create_namespace(
                    name.clone(),
                    format!("The {} module namespace.", name),
                    None,
                    Box::new(move |loader: &mut ScopeLoader| {
                        register_children(loader, children.clone(), &my_global_state);
                        Ok(())
                    }),
                );
                if result.is_err() {
                    warn_shadowed_namespace(global_state, &my_name);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::state::global_state::RunMode;

    fn test_global_state() -> GlobalState {
        let (printer, _handle) = crate::lang::printer::noop();
        GlobalState::new(printer, RunMode::NonInteractive).unwrap()
    }

    fn command(path: &str) -> ModuleEntry {
        ModuleEntry::Command(PathBuf::from(path))
    }

    fn namespace(children: Vec<(&str, ModuleEntry)>) -> ModuleEntry {
        ModuleEntry::Namespace(children.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    fn assert_command(tree: &HashMap<String, ModuleEntry>, name: &str, expected_path: &str) {
        match tree.get(name) {
            Some(ModuleEntry::Command(p)) => assert_eq!(p, &PathBuf::from(expected_path)),
            other => panic!("expected `{}` to be a command pointing at `{}`, got {:?}", name, expected_path, other.map(|_| "<entry>")),
        }
    }

    fn native(exec: &str, signature: &str) -> ModuleEntry {
        ModuleEntry::Native { exec: PathBuf::from(exec), signature: PathBuf::from(signature) }
    }

    fn assert_native(tree: &HashMap<String, ModuleEntry>, name: &str, expected_exec: &str, expected_signature: &str) {
        match tree.get(name) {
            Some(ModuleEntry::Native { exec, signature }) => {
                assert_eq!(exec, &PathBuf::from(expected_exec));
                assert_eq!(signature, &PathBuf::from(expected_signature));
            }
            other => panic!(
                "expected `{}` to be a native command pointing at `{}`/`{}`, got {:?}",
                name,
                expected_exec,
                expected_signature,
                other.map(|_| "<entry>")
            ),
        }
    }

    #[test]
    fn merging_two_commands_of_the_same_name_takes_the_later_one() {
        let global_state = test_global_state();
        let mut into = HashMap::new();
        insert_entry(&mut into, "greet".to_string(), command("/sys/greet.crush"), &global_state);
        insert_entry(&mut into, "greet".to_string(), command("/user/greet.crush"), &global_state);
        assert_command(&into, "greet", "/user/greet.crush");
        assert!(global_state.warnings().is_empty());
    }

    #[test]
    fn merging_two_namespaces_of_the_same_name_combines_their_children() {
        let global_state = test_global_state();
        let mut into = HashMap::new();
        insert_entry(
            &mut into,
            "greeter".to_string(),
            namespace(vec![("hello", command("/sys/greeter/hello.crush"))]),
            &global_state,
        );
        insert_entry(
            &mut into,
            "greeter".to_string(),
            namespace(vec![("goodbye", command("/user/greeter/goodbye.crush"))]),
            &global_state,
        );
        match into.get("greeter") {
            Some(ModuleEntry::Namespace(children)) => {
                assert_command(children, "hello", "/sys/greeter/hello.crush");
                assert_command(children, "goodbye", "/user/greeter/goodbye.crush");
            }
            other => panic!("expected `greeter` to be a namespace, got {:?}", other.map(|_| "<entry>")),
        }
        assert!(global_state.warnings().is_empty());
    }

    #[test]
    fn merging_a_namespace_child_with_the_same_name_as_a_sibling_command_overrides_it() {
        // Within one namespace level, a later root's command for the same child name
        // still simply overrides the earlier one -- the ambiguity case is only ever
        // "command vs namespace", never "command vs command" or "namespace vs
        // namespace" at the very same path.
        let global_state = test_global_state();
        let mut into = HashMap::new();
        insert_entry(
            &mut into,
            "greeter".to_string(),
            namespace(vec![("hello", command("/sys/greeter/hello.crush"))]),
            &global_state,
        );
        insert_entry(
            &mut into,
            "greeter".to_string(),
            namespace(vec![("hello", command("/user/greeter/hello.crush"))]),
            &global_state,
        );
        match into.get("greeter") {
            Some(ModuleEntry::Namespace(children)) => {
                assert_command(children, "hello", "/user/greeter/hello.crush");
            }
            other => panic!("expected `greeter` to be a namespace, got {:?}", other.map(|_| "<entry>")),
        }
        assert!(global_state.warnings().is_empty());
    }

    #[test]
    fn a_command_colliding_with_a_namespace_is_dropped_with_a_warning() {
        let global_state = test_global_state();
        let mut into = HashMap::new();
        insert_entry(&mut into, "conflict".to_string(), command("/a/conflict.crush"), &global_state);
        insert_entry(
            &mut into,
            "conflict".to_string(),
            namespace(vec![("x", command("/a/conflict/x.crush"))]),
            &global_state,
        );
        assert!(!into.contains_key("conflict"));
        let warnings = global_state.warnings();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].message().contains("conflict"));
    }

    #[test]
    fn a_namespace_colliding_with_a_command_is_dropped_with_a_warning() {
        // Same case, opposite order -- the namespace arrives first this time.
        let global_state = test_global_state();
        let mut into = HashMap::new();
        insert_entry(
            &mut into,
            "conflict".to_string(),
            namespace(vec![("x", command("/a/conflict/x.crush"))]),
            &global_state,
        );
        insert_entry(&mut into, "conflict".to_string(), command("/a/conflict.crush"), &global_state);
        assert!(!into.contains_key("conflict"));
        assert_eq!(global_state.warnings().len(), 1);
    }

    #[test]
    fn merging_two_native_commands_of_the_same_name_takes_the_later_one() {
        let global_state = test_global_state();
        let mut into = HashMap::new();
        insert_entry(
            &mut into,
            "ping".to_string(),
            native("/sys/net/ping.exec", "/sys/net/ping.signature"),
            &global_state,
        );
        insert_entry(
            &mut into,
            "ping".to_string(),
            native("/user/net/ping.exec", "/user/net/ping.signature"),
            &global_state,
        );
        assert_native(&into, "ping", "/user/net/ping.exec", "/user/net/ping.signature");
        assert!(global_state.warnings().is_empty());
    }

    #[test]
    fn a_native_command_colliding_with_a_namespace_is_dropped_with_a_warning() {
        let global_state = test_global_state();
        let mut into = HashMap::new();
        insert_entry(
            &mut into,
            "conflict".to_string(),
            native("/a/conflict.exec", "/a/conflict.signature"),
            &global_state,
        );
        insert_entry(
            &mut into,
            "conflict".to_string(),
            namespace(vec![("x", command("/a/conflict/x.crush"))]),
            &global_state,
        );
        assert!(!into.contains_key("conflict"));
        let warnings = global_state.warnings();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].message().contains("conflict"));
    }

    #[test]
    fn a_native_command_colliding_with_a_crush_command_is_dropped_with_a_warning() {
        let global_state = test_global_state();
        let mut into = HashMap::new();
        insert_entry(
            &mut into,
            "conflict".to_string(),
            native("/a/conflict.exec", "/a/conflict.signature"),
            &global_state,
        );
        insert_entry(&mut into, "conflict".to_string(), command("/a/conflict.crush"), &global_state);
        assert!(!into.contains_key("conflict"));
        assert_eq!(global_state.warnings().len(), 1);
    }

    /// A fresh scratch directory under the OS temp dir, unique per test (by name) and
    /// per process -- mirrors `native_exec.rs`'s own test helper of the same name.
    fn scratch_dir(test_name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crush_modules_test_{}_{}", test_name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(mode);
        fs::set_permissions(path, perms).unwrap();
    }

    /// The `.signature` trust pre-check: a `.exec` file with the setuid bit set (no real
    /// root needed just to set the *bit* on a file this test process owns) requires its
    /// sibling `.signature` to be root-owned and not group/world-writable
    /// (`is_root_owned_and_not_group_world_writable`) -- a group-writable `.signature`
    /// must make `load_native_command_file` refuse to load the pair at all, rather than
    /// silently trusting a signature an unprivileged user could tamper with for a
    /// setuid-eligible executable.
    #[test]
    fn a_setuid_exec_with_a_tamperable_signature_is_refused() {
        let dir = scratch_dir("tamperable_signature");

        let exec_path = dir.join("ping.exec");
        fs::write(&exec_path, b"#!/bin/sh\n").unwrap();
        set_mode(&exec_path, 0o4755); // setuid bit set

        let signature_path = dir.join("ping.signature");
        fs::write(&signature_path, br#"{"short_help": "t", "parameters": []}"#).unwrap();
        set_mode(&signature_path, 0o664); // group-writable

        let result = load_native_command_file("ping", &exec_path, &signature_path);
        assert!(result.is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
