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
`crush-interactive`'s own `load_init`):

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

A collision with an existing *builtin* is only possible where a builtin could
actually be reachable in the first place: directly under `root` (a module's own
top-level command or namespace entry). "Reachable" accounts for `root.r#use(...)`
too, not just `root`'s own direct `mapping` -- several builtin namespaces (`fs`,
`var`, ...) bring their own members into `root` that way, so e.g. a module command
named `files` collides with the real `$fs.files`, reachable from `root` via `fs`'s
own `use`, even though `root` never declares `files` directly (see
`Scope::get_locally_visible`). When a module-discovered *namespace* collides with
an existing namespace this way (e.g. a builtin `host` with its own `threads`/
`signal`/...), the two are merged per child name rather than the whole discovered
subtree being dropped: each discovered child that doesn't collide with anything
already reachable in the existing namespace is still added, while only the
specific names that do collide are dropped (with a warning each) -- see
`register_root_entry`/`merge_into_existing_namespace`.
*/
use crate::lang::any_str::AnyStr;
use crate::lang::ast::lexer::LanguageMode;
use crate::lang::ast::source::{Source, SourceType};
use crate::lang::command::native_exec::{has_setuid_bit, is_root_owned_and_not_group_world_writable};
use crate::lang::command::{Command, CrushCommand, NativeCommand};
use crate::lang::helper::{HelperSpec, check_helper_file};
use crate::lang::errors::{CrushResult, error};
use crate::util::config_dirs::{config_dir, sys_conf_dir};
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::scope::{Scope, ScopeLoader};
use crate::lang::value::{Value, ValueDefinition};
use crate::util::identity_arc::Identity;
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
///
/// `sibling_names` is every other name module discovery already knows exists at this
/// same directory level, *for calls where a bareword reference to one of those names
/// is actually known to resolve at runtime* (see `register_children`'s own
/// `allow_sibling_bareword` for a nested/merged namespace, and `register_root_entry`'s
/// own `sibling_names` doc comment for the top-level case) -- empty otherwise, which
/// simply falls back to the original, correct "unknown command" rejection. When
/// non-empty, passed straight through to `validate()`'s `known_module_siblings` -- see
/// `ValidationContext::known_module_siblings`'s own doc comment for exactly why this
/// file's own static validation needs it: a bareword reference to one of those names
/// resolves against `parent_scope` as "not found yet" every time this file is compiled
/// as part of the same namespace load, even once the sibling's own file has already
/// been compiled and declared earlier in this same pass, purely because nothing this
/// load declares is actually committed into the real scope until the whole load
/// succeeds (`Scope::lock_for`).
fn load_command_file(
    path: &Path,
    parent_scope: &Scope,
    global_state: &GlobalState,
    sibling_names: &[String],
) -> CrushResult<Command> {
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
    let jobs = crate::lang::validate::validate(jobs, parent_scope, true, sibling_names)?;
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
/// was discovered under, used both for this function's own error messages and, together
/// with `path` (the dotted namespace path this command will actually be reachable
/// under, e.g. `["io"]` for `$io.ping` -- known by the caller, since it's exactly the
/// directory structure discovery already walked to find this pair), to build the
/// command's own displayed signature (`$io.ping ...`, not just `ping ...`) the same way
/// a builtin's `#[signature(module.command_name, ...)]` already bakes its own path in
/// at compile time -- see `NativeCommand::native_command`'s own doc comment.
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
fn load_native_command_file(
    path: &[String],
    name: &str,
    exec: &Path,
    signature: &Path,
    global_state: &GlobalState,
) -> CrushResult<Command> {
    Ok(Arc::from(load_native_command(path, name, exec, signature, global_state)?))
}

/// The real work of `load_native_command_file`, returning the concrete `NativeCommand`.
/// A helper named by the signature that is missing or refused only produces a warning;
/// the command itself still loads, without a helper.
fn load_native_command(
    path: &[String],
    name: &str,
    exec: &Path,
    signature: &Path,
    global_state: &GlobalState,
) -> CrushResult<NativeCommand> {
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

    let helper = match &parsed_signature.helper {
        None => None,
        Some(helper_name) => {
            let helper_path = signature.parent().unwrap_or_else(|| Path::new(".")).join(helper_name);
            match check_helper_file(&helper_path, has_setuid_bit(exec_meta.mode())) {
                Ok(canonical) => Some(HelperSpec {
                    path: canonical,
                    dynamic_output: parsed_signature.dynamic_output,
                    custom_completion: parsed_signature.custom_completion,
                }),
                Err(err) => {
                    let report = error::<()>(format!(
                        "Native command `{}` names helper `{}`, which will not be used: {}",
                        name,
                        helper_path.display(),
                        err.message()
                    ))
                    .err()
                    .unwrap();
                    global_state.warn_always(&report);
                    None
                }
            }
        }
    };

    Ok(NativeCommand::native_command(
        AnyStr::from(name.to_string()),
        parsed_signature,
        exec.to_path_buf(),
        path.to_vec(),
        helper,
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
///
/// `allow_sibling_bareword` is whether a bareword sibling reference at *this* level
/// can actually resolve at runtime once the whole level finishes loading -- see
/// `load_command_file`'s own doc comment on `sibling_names`/`known_module_siblings` for
/// the mechanism, and `register_root_entry`/`merge_into_existing_namespace` for exactly
/// when this is `true`. It's `true` only for the direct children of a module namespace
/// merged into an existing namespace that is itself reachable from `root` via `uses`
/// (e.g. a module command merged into the real, root-`use`d `control` -- see
/// `merge_into_existing_namespace`'s own `broader` computation, which this reuses) --
/// the compile scope's own parent chain for *every other* namespace (an ordinary, fresh
/// module namespace not merged into anything, or any namespace nested one level deeper
/// than the merge point itself) never actually includes the namespace being loaded, so
/// a bareword reference to a sibling declared only in that same, not-actually-reachable
/// namespace is guaranteed to fail at runtime -- always `false` for those, so the
/// original, clear "unknown command" load-time rejection applies instead. Always `false`
/// for the recursive call into a nested `ModuleEntry::Namespace` below, regardless of
/// this level's own value: a grandchild namespace is never itself attached via `use`
/// the way this function's own direct subtree is, so the same reachability argument
/// never holds one level deeper, even when it holds here.
fn register_children(
    loader: &mut ScopeLoader,
    children: HashMap<String, ModuleEntry>,
    global_state: &GlobalState,
    allow_sibling_bareword: bool,
    path: &[String],
) {
    let compile_scope = loader.create_temporary_namespace();
    // Every name module discovery already knows will end up at this same directory
    // level -- commands, native commands, and nested namespaces alike -- known
    // up front, before any of them actually load (see `discover`'s own doc comment).
    // Passed to each sibling command's own `load_command_file` call below so a
    // bareword reference to one of these names isn't wrongly treated as a hard
    // "unknown command" validation error purely because this whole level is still
    // loading (see `load_command_file`'s own doc comment on `sibling_names`) --
    // only when `allow_sibling_bareword` says that reference can actually resolve at
    // runtime; left empty otherwise, which simply falls back to the original, correct
    // rejection.
    let sibling_names: Vec<String> = if allow_sibling_bareword {
        children.keys().cloned().collect()
    } else {
        Vec::new()
    };
    for (name, entry) in children {
        match entry {
            ModuleEntry::Command(path) => match load_command_file(&path, &compile_scope, global_state, &sibling_names) {
                Ok(command) => {
                    if loader.declare(name.clone(), Value::Command(command)).is_err() {
                        warn_shadowed(global_state, &name, &path);
                    }
                }
                Err(err) => warn_load_failure(global_state, &name, &path, &err),
            },
            ModuleEntry::Native { exec, signature } => {
                match load_native_command_file(path, &name, &exec, &signature, global_state) {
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
                let mut nested_path = path.to_vec();
                nested_path.push(name.clone());
                let result = loader.create_namespace(
                    name.clone(),
                    format!("The {} module namespace.", name),
                    None,
                    Box::new(move |nested_loader: &mut ScopeLoader| {
                        // Always `false`: see `register_children`'s own doc comment on
                        // `allow_sibling_bareword` for why a nested namespace never
                        // inherits this level's own value.
                        register_children(nested_loader, grandchildren.clone(), &my_global_state, false, &nested_path);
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

    // Every top-level name module discovery already knows exists, computed once, up
    // front, before any of them are actually compiled -- see `register_root_entry`'s
    // own doc comment on `sibling_names` for why this needs to be the *complete* set
    // known ahead of time, rather than whatever's already been registered into `root`
    // so far by the time any one file's own turn comes up.
    let sibling_names: Vec<String> = tree.keys().cloned().collect();
    for (name, entry) in tree {
        register_root_entry(root, name, entry, global_state, &sibling_names);
    }
    Ok(())
}

/// Whether `name` is already reachable from `scope` -- directly in its own
/// mapping, or via a `use`d scope -- per `Scope::get_locally_visible`. A lookup
/// error (e.g. some unrelated `use`d namespace's own loader failing) is treated
/// the same as "not reachable": the safe fallback for that case is simply to
/// attempt the normal, uncontested registration, which fails (and is reported)
/// on its own merits if `name` genuinely turns out to collide after all.
fn is_already_reachable(scope: &Scope, name: &str) -> bool {
    matches!(scope.get_locally_visible(name), Ok(Some(_)))
}

/// Registers one `(name, entry)` pair of the merged, top-level module tree
/// directly into `root` -- see `declare`'s own doc comment for the two discovery
/// roots this tree was already merged from, and `insert_entry` for how *that*
/// merge resolves a module-vs-module collision (unrelated to this function,
/// which only ever resolves a module-vs-*builtin* collision).
///
/// A `Command`/`Native` entry is dropped, with a warning, if `name` is already
/// reachable from `root` (see `is_already_reachable`) -- the existing name always
/// wins; this module's own command is simply never reachable under that name.
///
/// A `Namespace` entry is created fresh, exactly as before, if nothing by that
/// name is reachable yet. If something *is* already reachable and it's itself a
/// namespace, the discovered subtree is merged into it per child name instead of
/// being dropped wholesale -- see `merge_into_existing_namespace`. If it's
/// reachable but isn't a namespace, there's nothing to merge into, so the whole
/// subtree is dropped, with a warning, same as any other ambiguous collision.
///
/// `sibling_names` is every top-level name module discovery already knows exists,
/// computed once by `declare` *before* any top-level file is compiled -- passed
/// straight through to a `ModuleEntry::Command`'s own `load_command_file` call below
/// (unused by the `Native`/`Namespace` arms). This must be the complete, up-front set,
/// not just whatever's already been registered into `root` by the time this particular
/// entry's own turn comes up: `declare`'s own loop iterates a `HashMap`, so top-level
/// files are compiled in an unpredictable order (`HashMap` iteration order, not a
/// stable, dependency-respecting one the old "compiled eagerly, one at a time" doc
/// comment on this parameter assumed) -- a top-level file's own bareword reference to
/// a sibling top-level file would otherwise intermittently fail or succeed depending on
/// which happened to be visited first. Suppressing the "unknown command" validation
/// error for any name in this complete set is always safe here, unlike the equivalent
/// suppression for a nested/merged namespace's own siblings (see `register_children`'s
/// own `allow_sibling_bareword`): every top-level entry that loads successfully ends up
/// declared *directly* in `root`'s own mapping, with no `uses` indirection needed, and
/// `declare` only ever returns once every single one has had its turn -- so a bareword
/// reference between two top-level files that both load successfully is guaranteed to
/// resolve once the process is actually running real code, regardless of which order
/// they were compiled in.
fn register_root_entry(root: &Scope, name: String, entry: ModuleEntry, global_state: &GlobalState, sibling_names: &[String]) {
    match entry {
        // A file sitting directly at a module root has no enclosing namespace of
        // its own to defer loading through, unlike everything nested under a
        // subdirectory -- so, unlike those, it's compiled eagerly, right here.
        ModuleEntry::Command(path) => {
            if is_already_reachable(root, &name) {
                warn_shadowed(global_state, &name, &path);
                return;
            }
            match load_command_file(&path, root, global_state, sibling_names) {
                Ok(command) => {
                    if root.declare(name.clone(), Value::Command(command)).is_err() {
                        warn_shadowed(global_state, &name, &path);
                    }
                }
                Err(err) => warn_load_failure(global_state, &name, &path, &err),
            }
        }
        // Same reasoning as the `Command` arm just above: no enclosing namespace to
        // defer loading through, so it's parsed/built eagerly, right here.
        ModuleEntry::Native { exec, signature } => {
            if is_already_reachable(root, &name) {
                warn_shadowed(global_state, &name, &exec);
                return;
            }
            match load_native_command_file(&[], &name, &exec, &signature, global_state) {
                Ok(command) => {
                    if root.declare(name.clone(), Value::Command(command)).is_err() {
                        warn_shadowed(global_state, &name, &exec);
                    }
                }
                Err(err) => warn_load_failure(global_state, &name, &exec, &err),
            }
        }
        ModuleEntry::Namespace(children) => match root.get_locally_visible(&name).unwrap_or(None) {
            Some(Value::Scope(existing)) => {
                // Fix for a reopened version of the exact bug this whole merge
                // mechanism exists to prevent: if `existing` is itself one of
                // `root`'s own `use`d namespaces (`control`/`cond`/`comp`/
                // `constants`/`fs`/`io`/`stream`/`types` -- see each of their
                // own `declare()`'s `root.r#use(&e)` call in `src/builtins/`),
                // then anything merged into it also becomes reachable as a
                // *bare* name at `root` (since `root.get` consults its own
                // `uses` too) -- so a child that doesn't collide with anything
                // already in `existing` itself can still silently shadow an
                // unrelated real builtin reachable from `root` (e.g. a module
                // `control/files.crush` shadowing the real `$fs.files`, or
                // `fs/echo.crush` shadowing the real `echo`). Passing `root`
                // down as the extra scope to check against -- only when
                // `existing` is actually promoted this way -- catches that;
                // see `merge_into_existing_namespace`'s own doc comment.
                let broader = root
                    .get_use()
                    .iter()
                    .any(|used| used.id() == existing.id())
                    .then(|| root);
                merge_into_existing_namespace(&existing, children, global_state, broader, &[name.clone()]);
            }
            Some(_) => {
                warn_shadowed_namespace(global_state, &name);
            }
            None => {
                let my_name = name.clone();
                let my_global_state = global_state.clone();
                let my_path = vec![name.clone()];
                let result = root.create_namespace(
                    name.clone(),
                    format!("The {} module namespace.", name),
                    None,
                    Box::new(move |loader: &mut ScopeLoader| {
                        // A fresh, non-root-used module namespace -- its own compile
                        // scope's parent chain never actually includes the namespace
                        // being created (see `register_children`'s own doc comment on
                        // `allow_sibling_bareword`), so a bareword sibling reference
                        // here is guaranteed to fail at runtime: always `false`.
                        register_children(loader, children.clone(), &my_global_state, false, &my_path);
                        Ok(())
                    }),
                );
                if result.is_err() {
                    warn_shadowed_namespace(global_state, &my_name);
                }
            }
        },
    }
}

/// Merges a module-discovered namespace's own `children` into `existing` -- a
/// namespace that's already reachable under the same name as the discovered
/// subtree, wherever it was about to be declared -- per child name, rather than
/// dropping the whole discovered subtree the way a plain `create_namespace`
/// collision would.
///
/// `existing` itself is never mutated directly -- it may already be fully loaded
/// and read-only (any builtin namespace, once touched), or a `Loader::Table`
/// namespace that only ever grows from its own static table, so nothing can be
/// `declare`d into it after the fact. Instead, every child that doesn't collide
/// with anything already reachable in `existing` is gathered into one fresh,
/// detached namespace scope (recursing `register_children`, the same mechanism
/// any other module namespace uses to build its own contents), and that detached
/// scope is attached to `existing` via `Scope::r#use` -- the exact mechanism
/// several builtin namespaces already rely on to make their own nested members
/// directly visible one level up (see e.g. `root.r#use(&e)` in
/// `src/builtins/fs/mod.rs`): `existing`'s own, directly-declared members always
/// win on lookup (`Scope::get` checks its own mapping before ever consulting
/// `uses`), so nothing further is needed to make the colliding names keep
/// resolving to `existing`'s own version.
///
/// A child that collides with something in `existing`, where both sides are
/// namespaces, is merged one level deeper by recursing this same function -- so a
/// collision nested arbitrarily deep still only drops the specific leaf names
/// that actually collide, not an entire ancestor subtree. Any other kind of
/// collision (a command/native colliding with anything, or a namespace colliding
/// with a non-namespace value) drops just that one child, with a warning, same
/// as any other ambiguous collision this module reports.
///
/// `broader`, when given, is a scope from which `existing`'s own members are
/// *also* reachable as bare names (see `register_root_entry`'s own doc comment
/// for exactly when that's `root`) -- every non-colliding child is additionally
/// checked against it, so a name that would only become reachable at that
/// broader scope (through `existing` itself being promoted there) is caught
/// too, not just a collision within `existing` directly. Not propagated into the
/// one-level-deeper recursive call just below: a child nested *inside* a nested
/// namespace only gets the same promotion if `existing` *also* flattens that
/// nested namespace's own members up via its own `uses` -- a separate, much
/// rarer case than the one this guards against, and out of scope here.
fn merge_into_existing_namespace(
    existing: &Scope,
    children: HashMap<String, ModuleEntry>,
    global_state: &GlobalState,
    broader: Option<&Scope>,
    path: &[String],
) {
    // `existing` may itself be a lazily-loaded namespace whose loader fails at
    // runtime (e.g. one that talks to an external resource that's currently
    // unavailable) -- force that load (retried on a later touch if it fails,
    // same as any other lazy namespace, see `Scope::lock_for`) and bail out
    // with a warning rather than attempting any merge at all if it does, since
    // `existing.r#use(&subtree)` below calls `.lock().unwrap()`, which would
    // otherwise re-run that same failing loader and panic the whole process.
    if let Err(err) = existing.is_read_only() {
        warn_namespace_unavailable_for_merge(global_state, existing, &err);
        return;
    }

    let mut to_attach = HashMap::new();
    for (child_name, child_entry) in children {
        match (existing.get_locally_visible(&child_name).unwrap_or(None), child_entry) {
            (None, child_entry) => {
                let shadows_broader = broader
                    .map(|b| matches!(b.get_locally_visible(&child_name), Ok(Some(_))))
                    .unwrap_or(false);
                if shadows_broader {
                    match &child_entry {
                        ModuleEntry::Command(path) => warn_shadowed(global_state, &child_name, path),
                        ModuleEntry::Native { exec, .. } => warn_shadowed(global_state, &child_name, exec),
                        ModuleEntry::Namespace(_) => warn_shadowed_namespace(global_state, &child_name),
                    }
                } else {
                    to_attach.insert(child_name, child_entry);
                }
            }
            (Some(Value::Scope(existing_grandchild)), ModuleEntry::Namespace(grandchildren)) => {
                let mut grandchild_path = path.to_vec();
                grandchild_path.push(child_name.clone());
                merge_into_existing_namespace(&existing_grandchild, grandchildren, global_state, None, &grandchild_path);
            }
            (Some(_), ModuleEntry::Command(path)) => warn_shadowed(global_state, &child_name, &path),
            (Some(_), ModuleEntry::Native { exec, .. }) => warn_shadowed(global_state, &child_name, &exec),
            (Some(_), ModuleEntry::Namespace(_)) => warn_shadowed_namespace(global_state, &child_name),
        }
    }
    if !to_attach.is_empty() {
        let my_global_state = global_state.clone();
        // Whether a bareword sibling reference among `to_attach`'s own commands can
        // actually resolve at runtime once this subtree finishes loading -- see
        // `register_children`'s own doc comment on `allow_sibling_bareword` for the
        // full reasoning. `broader.is_some()` is exactly "`existing` is one of
        // `root`'s own `use`d namespaces" (see `register_root_entry`'s own `broader`
        // computation, the only caller that ever passes `Some`): when that holds,
        // `subtree_owner` below resolves to `root` itself, and `root`'s own `uses`
        // chain (`root` -> `existing` -> this subtree, the last link added by
        // `existing.r#use(&subtree)` just below) genuinely reaches this subtree once
        // loading completes -- so a bareword sibling reference here really does
        // resolve, same as the real `control`/`greet.crush` case. `broader` is always
        // `None` for the one-level-deeper recursive merge call above (a grandchild
        // colliding with an existing grandchild namespace), which is correct too: that
        // subtree's own `calling_scope` is `existing_grandchild`'s, not `root`'s, and
        // nothing walks back from there to `root`, so a sibling reference one level
        // deeper than the merge point is never actually reachable either.
        let allow_sibling_bareword = broader.is_some();
        // Built from `existing`'s own *calling* scope, under `existing`'s own
        // name, rather than from `existing` itself under a synthetic one:
        //
        // - Deadlock: `register_children` (run the first time anything in the
        //   returned subtree is looked up -- see `Scope::lock_for`) compiles
        //   each merged command's body against a scope descended from this
        //   subtree's own calling scope (`ScopeLoader::create_temporary_
        //   namespace`'s `parent`/`calling_scope`, both set from it). If that
        //   were `existing` itself, and `existing.uses` already includes this
        //   very subtree (added by `existing.r#use(&subtree)` below) by the
        //   time the subtree's own loader first runs, then resolving *any*
        //   bareword reference in that body (e.g. `echo` in `{|| echo "hi"}`,
        //   via `validate`'s own early-binding lookup) walks back through
        //   `existing.uses` into this same subtree, re-locking its own
        //   already-locked mutex -- deadlocking forever. `existing`'s own
        //   calling scope (almost always `root`, or whatever namespace
        //   `existing` itself is nested under) is exactly the scope chain
        //   `existing`'s own, ordinary sibling commands already compile
        //   against, so real builtins resolve correctly *and* this can never
        //   loop back through `existing`/the subtree.
        // - Path leak: with `existing`'s own name and calling scope, this
        //   subtree's `Scope::full_path()` computes to the exact same, real,
        //   resolvable path as `existing`'s own -- not a synthetic
        //   "...existing.merged module entries" that neither `help`'s
        //   `signature()` nor the pup scope-by-path serializer
        //   (`scope_serializer.rs`, used by `sudo`/`$remote.exec`) can look
        //   back up. Resolving that path again just finds `existing` itself,
        //   which carries this subtree in its own `uses` either way, so
        //   nothing reachable through it is lost.
        let (subtree_owner, subtree_name) = match existing.get_calling_scope() {
            Ok(calling_scope) => (
                calling_scope,
                existing.name().unwrap_or(AnyStr::Borrowed("merged module entries")),
            ),
            Err(_) => (existing.clone(), AnyStr::Borrowed("merged module entries")),
        };
        let my_path = path.to_vec();
        let subtree = subtree_owner.create_detached_namespace(
            subtree_name,
            "Module entries merged into an existing namespace.",
            None,
            Box::new(move |loader: &mut ScopeLoader| {
                // `my_path` (not a fresh/extended path): this subtree's own
                // `Scope::full_path()` computes to the exact same path as
                // `existing`'s own (see this function's own doc comment just
                // above on why `subtree_owner`/`subtree_name` are built the
                // way they are) -- so a native command declared here gets
                // the same `$<path>.<name>` signature prefix a command
                // declared directly in `existing` would.
                register_children(loader, to_attach.clone(), &my_global_state, allow_sibling_bareword, &my_path);
                Ok(())
            }),
        );
        existing.r#use(&subtree);
    }
}

/// Reports that a namespace a module-discovered subtree was about to be merged
/// into could not itself be loaded, so nothing was merged -- see
/// `merge_into_existing_namespace`'s own guard for why this must be a plain
/// warning, never a panic.
fn warn_namespace_unavailable_for_merge(
    global_state: &GlobalState,
    existing: &Scope,
    err: &crate::lang::errors::CrushError,
) {
    let name = existing
        .name()
        .map(|n| n.to_string())
        .unwrap_or_else(|| "<anonymous>".to_string());
    let mut report = error::<()>(format!(
        "Module entries destined for namespace `{}` were not merged in, because that \
         namespace itself failed to load: {}",
        name,
        err.message()
    ))
    .err()
    .unwrap();
    if let Some(source) = err.source() {
        report = report.with_source(source);
    }
    global_state.warn_always(&report);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::state::global_state::RunMode;

    fn test_global_state() -> GlobalState {
        let (printer, _handle) = crate::lang::printer::noop();
        GlobalState::new(printer, RunMode::NonInteractive, crate::lang::state::scope::Scope::create_root()).unwrap()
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

    /// A module-discovered *namespace* colliding with an existing namespace (the
    /// shape of the real `$host`/`procs` bug -- see this module's own doc comment,
    /// "Collision handling") merges per child name instead of being dropped
    /// wholesale: a child whose name collides with something already in the
    /// existing namespace is dropped, with a warning, but every other, non-
    /// colliding child is still added and becomes reachable -- all without ever
    /// mutating the existing namespace's own scope object (confirmed here via its
    /// `Identity`, not just by name: `root`'s own `fakehost` mapping entry must
    /// still point at the exact same `Scope` it did before the merge, since a
    /// builtin namespace, once loaded, can't be `declare`d into again).
    #[test]
    fn a_discovered_namespace_colliding_with_an_existing_namespace_merges_per_child_name() {
        let global_state = test_global_state();
        let dir = scratch_dir("namespace_merge");
        let colliding_path = dir.join("beta.crush");
        let new_path = dir.join("gamma.crush");
        fs::write(&colliding_path, b"{|| \"module beta\"}\n").unwrap();
        fs::write(&new_path, b"{|| \"module gamma\"}\n").unwrap();

        let root = Scope::create_root();
        // Stands in for a real builtin namespace (e.g. `host`, with its own
        // `threads`/`signal`/...): declared directly into `root`, with its own
        // `alpha`/`beta` members, exactly the way `host::declare` -> `root
        // .create_lazy_namespace("host", ..., &HOST_COMMANDS)` works for the real
        // bug this mirrors.
        let existing = root
            .create_namespace(
                "fakehost",
                "A fake builtin namespace, for testing the namespace-merge path.",
                None,
                Box::new(|loader: &mut ScopeLoader| {
                    loader.declare("alpha", Value::from(1))?;
                    loader.declare("beta", Value::from(2))?;
                    Ok(())
                }),
            )
            .unwrap();

        let discovered = ModuleEntry::Namespace(
            vec![
                ("beta".to_string(), ModuleEntry::Command(colliding_path)),
                ("gamma".to_string(), ModuleEntry::Command(new_path)),
            ]
            .into_iter()
            .collect(),
        );
        register_root_entry(&root, "fakehost".to_string(), discovered, &global_state, &[]);

        // `root`'s own `fakehost` entry is still the exact same `Scope` -- never
        // replaced, never re-`declare`d.
        match root.get("fakehost").unwrap() {
            Some(Value::Scope(s)) => assert_eq!(s.id(), existing.id()),
            other => panic!("expected `fakehost` to still be a Scope, got {:?}", other.map(|_| "<value>")),
        }

        // The existing namespace's own, pre-existing members are both untouched.
        assert!(matches!(existing.get("alpha").unwrap(), Some(Value::Integer(1))));
        assert!(matches!(existing.get("beta").unwrap(), Some(Value::Integer(2))));

        // The new, non-colliding module command is now reachable alongside them.
        assert!(matches!(existing.get("gamma").unwrap(), Some(Value::Command(_))));

        // Exactly one warning, naming the one name that actually collided.
        let warnings = global_state.warnings();
        assert_eq!(warnings.len(), 1, "expected exactly one warning, got {:?}", warnings.iter().map(|w| w.message()).collect::<Vec<_>>());
        assert!(warnings[0].message().contains("beta"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// Regression test for a reviewer-found deadlock: the existing test just above
    /// only ever merges command bodies that are plain literals (`{|| "module beta"}`),
    /// which is exactly why it never caught this. A merged command whose body does a
    /// *real name lookup* (`echo "hi"`, the reviewer's own repro) used to hang the
    /// whole process forever instead: `register_children` -- run the first time
    /// anything in the detached subtree built to hold the merged entries is looked up,
    /// from inside that subtree's own lazy loader, see `Scope::lock_for` -- compiles
    /// each merged command's body via `crate::validate::validate`'s early-binding pass,
    /// which resolves any bareword reference (here, `echo`) via `Scope::
    /// get_with_read_only_origin`. With the pre-fix code, that lookup walked
    /// `existing`'s own `uses` -- which by then already included this very subtree,
    /// added by `existing.r#use(&subtree)` just before the subtree was ever touched --
    /// straight back into the subtree's own, already-locked mutex, deadlocking forever
    /// on the same thread. Bounded wait, not a direct call: a real hang here must fail
    /// this test with a clear message, not hang the whole test binary (mirrors
    /// `job_control::tests::broadcast_control_exits_once_shutdown_fires_even_if_control_never_disconnects`).
    #[test]
    fn a_merged_command_whose_body_looks_up_a_name_resolves_it_correctly_and_does_not_hang() {
        use crate::lang::any_sequence::AnySequence;
        use crate::lang::command::OutputType;
        use crate::lang::state::contexts::CommandContext;
        use crate::lang::state::handles::JobType;
        use crate::lang::value::ValueType;

        fn stub_echo(context: CommandContext) -> CrushResult<()> {
            context.output.send(Value::from("echo ran"))
        }

        let global_state = test_global_state();
        let dir = scratch_dir("namespace_merge_lookup");
        let new_path = dir.join("gamma.crush");
        fs::write(&new_path, b"{|| echo \"hi\"}\n").unwrap();

        let root = Scope::create_root();
        // Stands in for a real builtin command reachable from wherever a merged
        // command's body actually gets compiled against -- `root` itself, once the
        // fix is in place and the deadlock is gone (see `merge_into_existing_namespace`'s
        // own doc comment for exactly why that's `root` and not `existing`/the subtree).
        root.declare(
            "echo",
            Value::Command(<dyn CrushCommand>::command(
                stub_echo,
                false,
                true,
                AnySequence::Borrowed(&[AnyStr::Borrowed("echo")]),
                "echo",
                "test echo stub",
                None::<&str>,
                OutputType::Known(ValueType::String),
                AnySequence::Borrowed(&[]),
                None,
                None,
            )),
        )
        .unwrap();

        // Stands in for a real builtin namespace (e.g. `host`), exactly like the test
        // above.
        root.create_namespace(
            "fakehost",
            "A fake builtin namespace, for testing the namespace-merge path.",
            None,
            Box::new(|loader: &mut ScopeLoader| loader.declare("alpha", Value::from(1))),
        )
        .unwrap();

        let discovered = ModuleEntry::Namespace(
            vec![("gamma".to_string(), ModuleEntry::Command(new_path))]
                .into_iter()
                .collect(),
        );
        register_root_entry(&root, "fakehost".to_string(), discovered, &global_state, &[]);

        let (done_tx, done_rx) = crossbeam::channel::bounded(1);
        std::thread::spawn(move || {
            let result = (|| -> CrushResult<Value> {
                let (output_sender, output_receiver) = crate::lang::pipe::pipe();
                // This is the moment the detached subtree holding `gamma` actually
                // gets loaded for the first time -- see `Scope::lock_for` -- which is
                // where the pre-fix code deadlocked.
                crate::lang::execute::string(
                    &root,
                    "$fakehost.gamma",
                    LanguageMode::Command,
                    &output_sender,
                    &global_state,
                    JobType::Background,
                    false,
                )?;
                output_receiver.recv()
            })();
            let _ = done_tx.send(result);
        });

        match done_rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Ok(Value::String(s))) => assert_eq!(s.to_string(), "echo ran"),
            Ok(Ok(other)) => panic!(
                "expected the stub `echo` command's own output, got a value of type {:?}",
                other.value_type()
            ),
            Ok(Err(e)) => panic!("merged command invocation failed: {}", e.message()),
            Err(_) => panic!(
                "merged command whose body looks up a name hung -- the detached-subtree \
                 deadlock (resolving a bareword reference during validate() re-entering \
                 the still-loading subtree's own mutex via `existing.uses`) regressed"
            ),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// The deeper bug a later review found underneath the fix above: `Scope::lock_for`
    /// used to hold a namespace's own mutex for the *entire* duration its loader ran.
    /// Resolving a bareword at `root` walks `root`'s own `uses` list (`comp`/`cond`/
    /// .../`control`/`fs`/`io`/..., in `root.r#use` call order) -- so if a module
    /// command merged into one of those `use`d namespaces (see
    /// `merge_into_existing_namespace`) is reached *before* the namespace that
    /// actually holds the bareword being looked up, resolving that merged command's
    /// own body (which, to compile at all, also needs to resolve some bareword, via
    /// `validate`'s early-binding pass) walks back through the exact same chain, on
    /// the exact same thread, re-entering the still-loading merged subtree's own
    /// `lock_for` call -- deadlocking forever with the pre-fix code, on *any* plain,
    /// unrelated bareword lookup, not just one touching the merged command itself.
    /// Confirmed directly: reverting the `Scope::lock_for` fix (restoring the old
    /// "hold the lock for the whole loader call" behavior) hangs this exact test,
    /// caught by the bounded `recv_timeout` below rather than left to hang the test
    /// binary itself.
    ///
    /// Uses two synthetic stand-ins (`fakecontrol`/`fakeio`) for a real root-`use`d
    /// builtin namespace and the namespace that actually holds the looked-up
    /// bareword (like `control`/`io`), rather than the real ones, so the test doesn't
    /// depend on which exact bareword happens to live in which real namespace today.
    #[test]
    fn a_plain_bareword_lookup_does_not_hang_while_an_earlier_used_namespaces_merged_subtree_loads()
    {
        use crate::lang::any_sequence::AnySequence;
        use crate::lang::command::OutputType;
        use crate::lang::state::contexts::CommandContext;
        use crate::lang::value::ValueType;

        fn stub_echo(context: CommandContext) -> CrushResult<()> {
            context.output.send(Value::from("echo ran"))
        }

        let global_state = test_global_state();
        let dir = scratch_dir("plain_lookup_through_merged_subtree");
        let greet_path = dir.join("greet.crush");
        // The merged command's own body does a real bareword lookup (`echo`), not a
        // literal -- compiling it (as part of loading the detached subtree it ends
        // up in) must itself resolve `echo`, the same way the top-level lookup below
        // does.
        fs::write(&greet_path, b"{|| echo \"hi\"}\n").unwrap();

        let root = Scope::create_root();

        // Stand-in for a real builtin namespace that `root` itself `use`s (like
        // `control`), reached by root's own bareword resolution *before* the
        // namespace that actually holds `echo`.
        let fakecontrol = root
            .create_namespace(
                "fakecontrol",
                "A fake root-used namespace, for testing the merge/lookup path.",
                None,
                Box::new(|loader: &mut ScopeLoader| loader.declare("dummy", Value::from(1))),
            )
            .unwrap();
        root.r#use(&fakecontrol);

        // Stand-in for the real namespace that actually holds `echo` (like `io`),
        // `use`d *after* `fakecontrol` -- root's own `uses` walk must pass through
        // `fakecontrol` (and its merged subtree) first.
        let fakeio = root
            .create_namespace(
                "fakeio",
                "A fake root-used namespace that actually holds `echo`.",
                None,
                Box::new(move |loader: &mut ScopeLoader| {
                    loader.declare(
                        "echo",
                        Value::Command(<dyn CrushCommand>::command(
                            stub_echo,
                            false,
                            true,
                            AnySequence::Borrowed(&[AnyStr::Borrowed("echo")]),
                            "echo",
                            "test echo stub",
                            None::<&str>,
                            OutputType::Known(ValueType::String),
                            AnySequence::Borrowed(&[]),
                            None,
                            None,
                        )),
                    )
                }),
            )
            .unwrap();
        root.r#use(&fakeio);

        // Merge `greet` into `fakecontrol`, exactly like a real module command
        // merged into a real root-`use`d builtin namespace (`register_root_entry`'s
        // merge branch) -- this is also what forces `fakecontrol` itself to fully
        // load right now (`merge_into_existing_namespace`'s own `is_read_only()`
        // check), *before* anything ever looks up a bareword at `root`.
        let discovered = ModuleEntry::Namespace(
            vec![("greet".to_string(), ModuleEntry::Command(greet_path))]
                .into_iter()
                .collect(),
        );
        register_root_entry(&root, "fakecontrol".to_string(), discovered, &global_state, &[]);

        let (done_tx, done_rx) = crossbeam::channel::bounded(1);
        std::thread::spawn(move || {
            // A plain, unrelated bareword lookup -- not touching `fakecontrol`/
            // `greet` at all as far as the caller is concerned. Resolving it is
            // exactly what used to hang the instant this module existed: walking
            // `root`'s own `uses` reaches `fakecontrol` first, which (not having
            // `echo` itself) falls through to its own merged subtree -- forcing
            // that subtree's first ever load, which in turn needs to resolve this
            // exact same bareword again to compile `greet`'s body, re-entering the
            // still-loading subtree on the same thread.
            let result = root.get("echo");
            let _ = done_tx.send(result);
        });

        match done_rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Ok(Some(Value::Command(_)))) => {}
            Ok(Ok(other)) => panic!(
                "expected the real `echo` builtin to resolve, got {:?}",
                other.map(|v| v.value_type())
            ),
            Ok(Err(e)) => panic!("plain bareword lookup failed: {}", e.message()),
            Err(_) => panic!(
                "a plain, unrelated bareword lookup hung while an earlier-used namespace's \
                 merged subtree was loading -- `Scope::lock_for`'s reentrant-locking fix \
                 regressed"
            ),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// A sibling reference *within* a namespace merged into an existing builtin
    /// (e.g. `host/a.crush` referring to `$host.b`, with `b` also discovered in the
    /// very same merge) used to hang the same way as the plain-bareword-lookup case
    /// above, but even more directly: compiling `a`'s own body needs to resolve `b`,
    /// which is declared in the very same detached subtree `a` itself is being
    /// loaded from -- re-entering that subtree's own still-held lock on the same
    /// thread. Confirmed directly: reverting the `Scope::lock_for` fix hangs this
    /// exact test.
    #[test]
    fn a_sibling_reference_within_a_merged_namespace_resolves_correctly_and_does_not_hang() {
        let global_state = test_global_state();
        let dir = scratch_dir("merged_sibling_reference");
        let a_path = dir.join("a.crush");
        let b_path = dir.join("b.crush");
        fs::write(&a_path, b"{|| $fakehost2.b}\n").unwrap();
        fs::write(&b_path, b"{|| \"sibling value\"}\n").unwrap();

        let root = Scope::create_root();
        root.create_namespace(
            "fakehost2",
            "A fake builtin namespace, for testing a merged sibling reference.",
            None,
            Box::new(|loader: &mut ScopeLoader| loader.declare("existing_member", Value::from(1))),
        )
        .unwrap();

        let discovered = ModuleEntry::Namespace(
            vec![
                ("a".to_string(), ModuleEntry::Command(a_path)),
                ("b".to_string(), ModuleEntry::Command(b_path)),
            ]
            .into_iter()
            .collect(),
        );
        register_root_entry(&root, "fakehost2".to_string(), discovered, &global_state, &[]);

        let (done_tx, done_rx) = crossbeam::channel::bounded(1);
        std::thread::spawn(move || {
            let result = (|| -> CrushResult<Value> {
                let (output_sender, output_receiver) = crate::lang::pipe::pipe();
                crate::lang::execute::string(
                    &root,
                    "$fakehost2.a",
                    LanguageMode::Command,
                    &output_sender,
                    &global_state,
                    crate::lang::state::handles::JobType::Background,
                    false,
                )?;
                output_receiver.recv()
            })();
            let _ = done_tx.send(result);
        });

        match done_rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Ok(Value::String(s))) => assert_eq!(s.to_string(), "sibling value"),
            Ok(Ok(other)) => panic!(
                "expected the sibling command's own return value, got a value of type {:?}",
                other.value_type()
            ),
            Ok(Err(e)) => panic!("sibling reference invocation failed: {}", e.message()),
            Err(_) => panic!(
                "a sibling reference within a merged namespace hung -- the subtree's own \
                 `lock_for` reentrant fix regressed"
            ),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// The pre-existing version of the same bug, confirmed by the review to already
    /// exist on completely unmodified, pre-merge-work code: an ordinary, *non-merged*
    /// module namespace whose own command refers to a sibling in the same namespace
    /// while that namespace is still loading. This exercises `register_root_entry`'s
    /// own plain `root.create_namespace` path (nothing by this name already
    /// reachable at all), never touching `merge_into_existing_namespace`. Confirmed
    /// directly: reverting the `Scope::lock_for` fix hangs this exact test.
    #[test]
    fn a_sibling_reference_within_an_ordinary_non_merged_namespace_resolves_correctly_and_does_not_hang()
     {
        let global_state = test_global_state();
        let dir = scratch_dir("ordinary_sibling_reference");
        let a_path = dir.join("a.crush");
        let b_path = dir.join("b.crush");
        fs::write(&a_path, b"{|| $mymod.b}\n").unwrap();
        fs::write(&b_path, b"{|| \"sibling value\"}\n").unwrap();

        let root = Scope::create_root();

        // Brand new namespace name, colliding with nothing -- `register_root_entry`'s
        // own `None` branch (plain `root.create_namespace`), never touching
        // `merge_into_existing_namespace` at all.
        let discovered = ModuleEntry::Namespace(
            vec![
                ("a".to_string(), ModuleEntry::Command(a_path)),
                ("b".to_string(), ModuleEntry::Command(b_path)),
            ]
            .into_iter()
            .collect(),
        );
        register_root_entry(&root, "mymod".to_string(), discovered, &global_state, &[]);

        let (done_tx, done_rx) = crossbeam::channel::bounded(1);
        std::thread::spawn(move || {
            let result = (|| -> CrushResult<Value> {
                let (output_sender, output_receiver) = crate::lang::pipe::pipe();
                crate::lang::execute::string(
                    &root,
                    "$mymod.a",
                    LanguageMode::Command,
                    &output_sender,
                    &global_state,
                    crate::lang::state::handles::JobType::Background,
                    false,
                )?;
                output_receiver.recv()
            })();
            let _ = done_tx.send(result);
        });

        match done_rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Ok(Value::String(s))) => assert_eq!(s.to_string(), "sibling value"),
            Ok(Ok(other)) => panic!(
                "expected the sibling command's own return value, got a value of type {:?}",
                other.value_type()
            ),
            Ok(Err(e)) => panic!("sibling reference invocation failed: {}", e.message()),
            Err(_) => panic!(
                "a sibling reference within an ordinary, non-merged namespace hung -- this is \
                 the pre-existing bug `Scope::lock_for`'s reentrant-locking fix must also \
                 resolve"
            ),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// The regression this whole task exists to fix, narrowed back down to its exact
    /// shape: unlike the test just above (`$mymod.b`, a `GetAttr` access, resolved by
    /// a completely different mechanism -- `resolve_through_namespace`/
    /// `scope_tree_still_loading`), a plain *bareword* reference (`helper`, no `$`
    /// sigil, no explicit namespace) to a sibling declared only inside this same,
    /// fresh, non-root-used `mymod3` namespace can never resolve at runtime: this
    /// namespace's own compile scope (`register_children`'s `compile_scope`) has
    /// `mymod3`'s own `calling_scope` (`root`, set by `register_root_entry`'s plain
    /// `root.create_namespace` call) as its parent, and `root` never `use`s `mymod3`
    /// itself, so `root.get("helper")` never finds it, before or after this namespace
    /// finishes loading. The prior fix's `known_module_siblings` suppression (meant
    /// only for a namespace merged into a root-`use`d builtin, see the test below)
    /// wrongly also suppressed this genuinely-unresolvable case -- this must instead
    /// be rejected at load time, with the original, clear warning, exactly as it was
    /// before that fix ever existed: `a` stays permanently unavailable, with one
    /// warning logged naming it, while its unrelated sibling `helper` (which makes no
    /// bareword reference of its own) still loads and resolves normally.
    #[test]
    fn a_bareword_sibling_reference_within_a_fresh_non_root_used_namespace_is_rejected_with_a_warning()
     {
        let global_state = test_global_state();
        let dir = scratch_dir("fresh_namespace_bareword_sibling");
        let a_path = dir.join("a.crush");
        let helper_path = dir.join("helper.crush");
        fs::write(&a_path, b"{|| helper}\n").unwrap();
        fs::write(&helper_path, b"{|| \"sibling value\"}\n").unwrap();

        let root = Scope::create_root();

        // Brand new namespace name, colliding with nothing, and never `use`d by
        // `root` -- `register_root_entry`'s own plain `root.create_namespace` path,
        // the overwhelmingly common shape of an ordinary module namespace.
        let discovered = ModuleEntry::Namespace(
            vec![
                ("a".to_string(), ModuleEntry::Command(a_path)),
                ("helper".to_string(), ModuleEntry::Command(helper_path)),
            ]
            .into_iter()
            .collect(),
        );
        register_root_entry(&root, "mymod3".to_string(), discovered, &global_state, &[]);

        let mymod3 = match root.get("mymod3").unwrap() {
            Some(Value::Scope(s)) => s,
            other => panic!("expected `mymod3` to be a Scope, got {:?}", other.map(|v| v.value_type())),
        };

        // `a` was rejected at load time -- never declared at all -- while its
        // sibling, which makes no bareword reference of its own, is unaffected.
        assert!(matches!(mymod3.get_local("a"), Ok(None)), "`a` should never have been declared");
        match mymod3.get_local("helper") {
            Ok(Some(Value::Command(_))) => {}
            other => panic!("expected `helper` to still load normally, got {:?}", other.map(|_| "<value>")),
        }

        let warnings = global_state.warnings();
        assert_eq!(
            warnings.len(),
            1,
            "expected exactly one warning (for `a`), got {:?}",
            warnings.iter().map(|w| w.message()).collect::<Vec<_>>()
        );
        assert!(warnings[0].message().contains('a'));
        assert!(
            warnings[0].message().contains("helper"),
            "expected the warning to mention the unresolved `helper` reference, got: {}",
            warnings[0].message()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// The companion, confirmed-correct case the fix above must not regress: a plain
    /// bareword reference to a sibling merged into an existing namespace that *is*
    /// one of `root`'s own `use`d namespaces (standing in for a real builtin like
    /// `control` -- see `tests/module_sibling_bareword_reference.crush` for the
    /// end-to-end version of this exact scenario against the real `control`
    /// namespace) genuinely does resolve at runtime: `root`'s own `uses` chain
    /// reaches `fakerootused`, which -- once `greet`/`helper` are merged in -- itself
    /// `use`s the detached subtree holding them, so `root.get("helper")` really does
    /// find it once loading completes, even though resolving it *during* that same
    /// load (while compiling `greet`'s own body) transiently reports "not found yet"
    /// (`Scope::lock_for`'s reentrant branch). Must load successfully, stay callable,
    /// and log no warning for either name.
    #[test]
    fn a_bareword_sibling_reference_merged_into_a_root_used_namespace_resolves_correctly_and_does_not_hang()
     {
        let global_state = test_global_state();
        let dir = scratch_dir("root_used_namespace_bareword_sibling");
        let greet_path = dir.join("greet.crush");
        let helper_path = dir.join("helper.crush");
        fs::write(&greet_path, b"{|| helper}\n").unwrap();
        fs::write(&helper_path, b"{|| \"sibling value\"}\n").unwrap();

        let root = Scope::create_root();

        // Stands in for a real, root-`use`d builtin namespace (`control`, `fs`, ...):
        // declared into `root` *and* `use`d from it, unlike the plain `fakehost`-style
        // stand-ins the other tests in this file use.
        let fakerootused = root
            .create_namespace(
                "fakerootused",
                "A fake root-used builtin namespace, for testing the bareword-sibling merge path.",
                None,
                Box::new(|loader: &mut ScopeLoader| loader.declare("own_member", Value::from(1))),
            )
            .unwrap();
        root.r#use(&fakerootused);

        let discovered = ModuleEntry::Namespace(
            vec![
                ("greet".to_string(), ModuleEntry::Command(greet_path)),
                ("helper".to_string(), ModuleEntry::Command(helper_path)),
            ]
            .into_iter()
            .collect(),
        );
        register_root_entry(&root, "fakerootused".to_string(), discovered, &global_state, &[]);

        let (done_tx, done_rx) = crossbeam::channel::bounded(1);
        let thread_global_state = global_state.clone();
        std::thread::spawn(move || {
            let result = (|| -> CrushResult<Value> {
                let (output_sender, output_receiver) = crate::lang::pipe::pipe();
                crate::lang::execute::string(
                    &root,
                    "$fakerootused.greet",
                    LanguageMode::Command,
                    &output_sender,
                    &thread_global_state,
                    crate::lang::state::handles::JobType::Background,
                    false,
                )?;
                output_receiver.recv()
            })();
            let _ = done_tx.send(result);
        });

        match done_rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Ok(Value::String(s))) => assert_eq!(s.to_string(), "sibling value"),
            Ok(Ok(other)) => panic!(
                "expected the sibling command's own return value, got a value of type {:?}",
                other.value_type()
            ),
            Ok(Err(e)) => panic!("bareword sibling reference invocation failed: {}", e.message()),
            Err(_) => panic!(
                "a bareword sibling reference merged into a root-used namespace hung or timed \
                 out -- the allow_sibling_bareword plumbing regressed"
            ),
        }

        let warnings = global_state.warnings();
        assert!(
            warnings.is_empty(),
            "expected no warnings, got {:?}",
            warnings.iter().map(|w| w.message()).collect::<Vec<_>>()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Fix for a reopened version of the exact bug this whole merge mechanism exists
    /// to prevent (see this module's own doc comment, "Collision handling"): a child
    /// that doesn't collide with anything in `existing` itself can still become
    /// reachable as a *bare* name at a broader scope `existing` is itself `use`d from
    /// (root's own `control`/`fs`/`io`/`stream`/`types`/`comp`/`cond`/`constants`, in
    /// real builds) -- silently shadowing an unrelated builtin reachable from that
    /// broader scope, with zero warning, unless the collision check also accounts for
    /// it (`register_root_entry`'s own `broader` computation, threaded into
    /// `merge_into_existing_namespace`).
    #[test]
    fn a_discovered_namespace_colliding_with_a_root_used_namespace_does_not_shadow_a_different_root_builtin()
     {
        let global_state = test_global_state();
        let dir = scratch_dir("namespace_merge_broader_shadow");
        let shadowing_path = dir.join("shadow.crush");
        fs::write(&shadowing_path, b"{|| \"shadow attempt\"}\n").unwrap();

        let root = Scope::create_root();

        // Stands in for a real builtin namespace that `root` itself `use`s (e.g.
        // `control`/`fs`/... -- see each one's own `declare()`'s `root.r#use(&e)`) --
        // so anything declared into it becomes reachable as a bare name at `root` too.
        let promoted = root
            .create_namespace(
                "fakepromoted",
                "A fake root-used builtin namespace.",
                None,
                Box::new(|loader: &mut ScopeLoader| loader.declare("own_member", Value::from(1))),
            )
            .unwrap();
        root.r#use(&promoted);

        // Stands in for a *different* real builtin, reachable from `root` the exact
        // same way (e.g. the real `$fs.files`/`echo`, reachable via `fs`/`io`'s own
        // `use`).
        let other = root
            .create_namespace(
                "fakeother",
                "A different fake root-used builtin namespace.",
                None,
                Box::new(|loader: &mut ScopeLoader| loader.declare("shadow", Value::from(2))),
            )
            .unwrap();
        root.r#use(&other);

        // Sanity check: the bare name is reachable from `root` before the merge,
        // through `other`'s own `use` -- this is exactly what a module-discovered
        // `shadow` merged into `fakepromoted` must not be allowed to shadow.
        assert!(matches!(root.get("shadow").unwrap(), Some(Value::Integer(2))));

        let discovered = ModuleEntry::Namespace(
            vec![("shadow".to_string(), ModuleEntry::Command(shadowing_path))]
                .into_iter()
                .collect(),
        );
        register_root_entry(&root, "fakepromoted".to_string(), discovered, &global_state, &[]);

        // `shadow` doesn't collide with anything in `fakepromoted` itself, but it does
        // collide with the real, bare-reachable `shadow` from `fakeother` -- it must
        // still be dropped, with a warning, not merged in; `fakepromoted` gets no new
        // `uses` entry at all, since nothing else was left to attach.
        assert!(matches!(promoted.get_local("shadow"), Ok(None)));
        assert!(promoted.get_use().is_empty());
        assert!(matches!(root.get("shadow").unwrap(), Some(Value::Integer(2))));

        let warnings = global_state.warnings();
        assert_eq!(warnings.len(), 1, "expected exactly one warning, got {:?}", warnings.iter().map(|w| w.message()).collect::<Vec<_>>());
        assert!(warnings[0].message().contains("shadow"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// `merge_into_existing_namespace`'s own guard against the panic a failing
    /// `existing.r#use(&subtree)` would otherwise cause (see its own doc comment): if
    /// `existing` itself is a lazily-loaded namespace whose loader fails at runtime
    /// (e.g. one that talks to an external resource that's currently unavailable),
    /// the merge must be skipped with a warning, not attempted -- `Scope::r#use`
    /// calls `.lock().unwrap()`, which would otherwise re-run that same failing loader
    /// and panic the whole process.
    #[test]
    fn merging_into_a_namespace_whose_loader_fails_warns_instead_of_panicking() {
        let global_state = test_global_state();
        let dir = scratch_dir("namespace_merge_failing_loader");
        let new_path = dir.join("gamma.crush");
        fs::write(&new_path, b"{|| \"module gamma\"}\n").unwrap();

        let root = Scope::create_root();
        let existing = root
            .create_namespace(
                "fakefailing",
                "A fake builtin namespace whose own loader always fails.",
                None,
                Box::new(|_loader: &mut ScopeLoader| error("this namespace's loader always fails")),
            )
            .unwrap();

        let discovered = ModuleEntry::Namespace(
            vec![("gamma".to_string(), ModuleEntry::Command(new_path))]
                .into_iter()
                .collect(),
        );
        // Must not panic.
        register_root_entry(&root, "fakefailing".to_string(), discovered, &global_state, &[]);

        // Nothing was merged in -- `existing` still has no `uses` of its own.
        assert!(existing.get_use().is_empty());

        let warnings = global_state.warnings();
        assert_eq!(warnings.len(), 1, "expected exactly one warning, got {:?}", warnings.iter().map(|w| w.message()).collect::<Vec<_>>());
        assert!(warnings[0].message().contains("fakefailing"));

        let _ = fs::remove_dir_all(&dir);
    }

    /// `merge_into_existing_namespace`'s fix for the path/identity leak a merged
    /// nested namespace otherwise had: the detached subtree built to hold the merged
    /// entries must get a real, resolvable `full_path()` -- the exact same one
    /// `existing`'s own already has -- rather than a synthetic
    /// "...existing.merged module entries" that nothing can look back up (see
    /// `help`'s own `Help::signature()` for a namespace, and the pup scope-by-path
    /// serializer in `serialization/scope_serializer.rs`, used by `sudo`/
    /// `$remote.exec`).
    #[test]
    fn a_merged_subtrees_full_path_matches_the_existing_namespaces_own() {
        let global_state = test_global_state();
        let dir = scratch_dir("namespace_merge_full_path");
        let new_path = dir.join("gamma.crush");
        fs::write(&new_path, b"{|| \"module gamma\"}\n").unwrap();

        let root = Scope::create_root();
        let existing = root
            .create_namespace(
                "fakehost",
                "A fake builtin namespace, for testing the namespace-merge path.",
                None,
                Box::new(|loader: &mut ScopeLoader| loader.declare("alpha", Value::from(1))),
            )
            .unwrap();

        let discovered = ModuleEntry::Namespace(
            vec![("gamma".to_string(), ModuleEntry::Command(new_path))]
                .into_iter()
                .collect(),
        );
        register_root_entry(&root, "fakehost".to_string(), discovered, &global_state, &[]);

        let uses = existing.get_use();
        assert_eq!(uses.len(), 1, "expected exactly one detached subtree attached via `use`");
        let subtree = &uses[0];

        assert_eq!(subtree.full_path().unwrap(), existing.full_path().unwrap());

        let _ = fs::remove_dir_all(&dir);
    }

    /// The pre-existing, nondeterministic version of the sibling-bareword bug at the
    /// TOP level (confirmed by the review to already exist on unmodified code, and
    /// reproduced failing in 2 of 6 runs there): `declare`'s own loop iterates a
    /// `HashMap`, so two top-level module files -- unlike anything nested under a
    /// subdirectory -- are compiled in whatever order `HashMap` iteration happens to
    /// visit them in, not necessarily the order a bareword reference between them
    /// would need. `register_root_entry`'s own doc comment on `sibling_names`
    /// explains why passing the *complete*, up-front set of top-level names (computed
    /// once by `declare`, before either file is compiled -- simulated directly here,
    /// rather than via a real `declare` call, to pin down the exact order
    /// deterministically instead of depending on real `HashMap` iteration) fixes this:
    /// both orders must succeed, with no warning logged for either name, since a
    /// top-level command that loads successfully always ends up declared directly in
    /// `root`, independent of compile order.
    #[test]
    fn a_bareword_sibling_reference_between_two_top_level_commands_resolves_regardless_of_registration_order()
     {
        fn run_one_order(dir_name: &str, first: &str, second: &str) {
            let global_state = test_global_state();
            let dir = scratch_dir(dir_name);
            let a_path = dir.join("toplevel_a.crush");
            let b_path = dir.join("toplevel_b.crush");
            fs::write(&a_path, b"{|| toplevel_b}\n").unwrap();
            fs::write(&b_path, b"{|| \"sibling value\"}\n").unwrap();

            let root = Scope::create_root();
            // The complete set of top-level names, exactly as `declare` now computes
            // it up front -- identical regardless of which order the two entries
            // below are actually registered in.
            let sibling_names = vec!["toplevel_a".to_string(), "toplevel_b".to_string()];

            let entries: HashMap<&str, ModuleEntry> = vec![
                ("toplevel_a", ModuleEntry::Command(a_path)),
                ("toplevel_b", ModuleEntry::Command(b_path)),
            ]
            .into_iter()
            .collect();

            for key in [first, second] {
                register_root_entry(&root, key.to_string(), entries[key].clone(), &global_state, &sibling_names);
            }

            // No enclosing lazy namespace is involved for a top-level command (it was
            // compiled/declared eagerly, right above), so this can never re-enter a
            // still-loading `Scope::lock_for` call -- unlike every other test in this
            // file that actually invokes a loaded command, a plain synchronous call,
            // with no background thread/timeout, can't deadlock here.
            let (output_sender, output_receiver) = crate::lang::pipe::pipe();
            crate::lang::execute::string(
                &root,
                "toplevel_a",
                LanguageMode::Command,
                &output_sender,
                &global_state,
                crate::lang::state::handles::JobType::Background,
                false,
            )
            .unwrap_or_else(|e| {
                panic!(
                    "registration order [{}, {}]: invoking toplevel_a failed: {}",
                    first,
                    second,
                    e.message()
                )
            });
            match output_receiver.recv() {
                Ok(Value::String(s)) => assert_eq!(
                    s.to_string(),
                    "sibling value",
                    "registration order [{}, {}]: toplevel_a should resolve its bareword \
                     sibling reference to toplevel_b correctly",
                    first,
                    second
                ),
                other => panic!(
                    "registration order [{}, {}]: unexpected result {:?}",
                    first,
                    second,
                    other.map(|_| "<value>")
                ),
            }

            let warnings = global_state.warnings();
            assert!(
                warnings.is_empty(),
                "registration order [{}, {}]: expected no warnings, got {:?}",
                first,
                second,
                warnings.iter().map(|w| w.message()).collect::<Vec<_>>()
            );

            let _ = fs::remove_dir_all(&dir);
        }

        // The "lucky" order: the sibling being referenced is already registered by
        // the time the file referencing it is compiled.
        run_one_order("toplevel_sibling_order_b_first", "toplevel_b", "toplevel_a");
        // The "unlucky" order -- the one the pre-fix code got wrong: the referencing
        // file is compiled *before* its sibling has been registered into `root` at
        // all, purely because of iteration order.
        run_one_order("toplevel_sibling_order_a_first", "toplevel_a", "toplevel_b");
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

        let result = load_native_command_file(&[], "ping", &exec_path, &signature_path, &test_global_state());
        assert!(result.is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    fn helper_fixture(test_name: &str, helper_mode: Option<u32>) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let dir = scratch_dir(test_name);
        let exec = dir.join("x.exec");
        fs::write(&exec, b"#!/bin/sh\n").unwrap();
        set_mode(&exec, 0o755);
        let sig = dir.join("x.signature");
        fs::write(
            &sig,
            br#"{"short_help": "t", "parameters": [], "helper": "x.helper", "dynamic_output": true, "custom_completion": false}"#,
        )
        .unwrap();
        let helper = dir.join("x.helper");
        if let Some(mode) = helper_mode {
            fs::write(&helper, b"#!/bin/sh\n").unwrap();
            set_mode(&helper, mode);
        }
        (dir, exec, sig, helper)
    }

    #[test]
    fn a_native_command_with_a_helper_records_it() {
        let (dir, exec, sig, helper) = helper_fixture("helper_ok", Some(0o755));
        let gs = test_global_state();
        let cmd = load_native_command(&[], "x", &exec, &sig, &gs).unwrap();
        let spec = cmd.helper().expect("helper recorded");
        assert_eq!(spec.path, fs::canonicalize(&helper).unwrap());
        assert!(spec.dynamic_output);
        assert!(!spec.custom_completion);
        assert!(gs.warnings().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_helper_loads_the_command_without_it() {
        let (dir, exec, sig, _helper) = helper_fixture("helper_missing", None);
        let gs = test_global_state();
        let cmd = load_native_command(&[], "x", &exec, &sig, &gs).unwrap();
        assert!(cmd.helper().is_none());
        let warnings = gs.warnings();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].message().contains("x.helper"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_setuid_helper_is_refused() {
        let (dir, exec, sig, _helper) = helper_fixture("helper_setuid", Some(0o4755));
        let gs = test_global_state();
        let cmd = load_native_command(&[], "x", &exec, &sig, &gs).unwrap();
        assert!(cmd.helper().is_none());
        assert_eq!(gs.warnings().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_world_writable_helper_is_refused() {
        let (dir, exec, sig, _helper) = helper_fixture("helper_ww", Some(0o777));
        let gs = test_global_state();
        let cmd = load_native_command(&[], "x", &exec, &sig, &gs).unwrap();
        assert!(cmd.helper().is_none());
        assert_eq!(gs.warnings().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_setuid_exec_requires_a_root_owned_helper() {
        if nix::unistd::geteuid().is_root() {
            return;
        }
        let (dir, _exec, _sig, helper) = helper_fixture("helper_not_root", Some(0o755));
        assert!(check_helper_file(&helper, true).is_err());
        assert!(check_helper_file(&helper, false).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }
}
