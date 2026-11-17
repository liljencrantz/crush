/**
Importable modules written in Crush itself.

A `*.crush` file found in either module directory becomes a lazily-loaded namespace
directly under `global`, named after the file (e.g. `fnorp.crush` becomes
`$global.fnorp`), exactly like any other builtin namespace -- `help`/tab completion
see the name immediately, but the file itself is only read and run the first time
that specific namespace is actually touched.

Two directories are searched, in this order -- the second one's files win on a name
collision, the same precedence `$crush/config.crush`'s own two files already use
(see `interactive::load_init`):

1. `sys_conf_dir().join("crush/modules")` -- `/etc/crush/modules`, for modules
   installed system-wide.
2. `config_dir()?.join("modules")` -- `$XDG_CONFIG_HOME/crush/modules`, or
   `~/.config/crush/modules` if that variable isn't set, for the current user's own.

A module name that collides with an existing builtin never shadows it -- the builtin
always wins, and the module is simply never reachable under that name -- but is
still worth a warning, since it's likely a mistake.
*/
use crate::lang::errors::{CrushResult, error};
use crate::lang::execute;
use crate::lang::interactive::{config_dir, sys_conf_dir};
use crate::lang::pipe::black_hole;
use crate::lang::state::global_state::GlobalState;
use crate::lang::state::scope::{Scope, ScopeLoader};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

/// Lists `dir`'s `*.crush` files into `modules` (name -> path), without reading any
/// of their contents -- just enough to learn each module's name and where its file
/// lives. A missing or unreadable directory is silently treated as having no
/// modules, exactly like `load_init` already does for a missing config file.
fn discover(dir: PathBuf, modules: &mut HashMap<String, PathBuf>) {
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "crush") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                modules.insert(stem.to_string(), path);
            }
        }
    }
}

/// Registers every discovered module as a lazily-loaded namespace directly under
/// `root`. Must run before `root.read_only()` -- `create_namespace` declares
/// directly into `root`, exactly like every other builtin namespace's own
/// `declare()`.
pub fn declare(root: &Scope, global_state: &GlobalState) -> CrushResult<()> {
    let mut modules = HashMap::new();
    discover(sys_conf_dir().join("crush").join("modules"), &mut modules);
    discover(config_dir()?.join("modules"), &mut modules);

    for (name, path) in modules {
        let my_global_state = global_state.clone();
        let my_path = path.clone();
        let my_name = name.clone();
        let result = root.create_namespace(
            name.clone(),
            format!("The {} module.", name),
            None,
            Box::new(move |loader: &mut ScopeLoader| {
                // A *separate* scope, not `loader`'s own -- `Scope::lock_for` holds
                // that one locked for this entire closure call, so running the
                // module file's `:=` statements directly against it (which would
                // try to re-lock the same mutex this thread already holds) would
                // deadlock. `loader.declare` below -- the staging area `lock_for`
                // copies into the real scope only once this closure returns -- is
                // what actually makes the module's declarations land in the right
                // place.
                let tmp = loader.create_temporary_namespace();
                // A module file that fails -- rejected by the static validation pass
                // (e.g. a stray command at its top level), or erroring while it runs --
                // is reported once and then simply has no members: the loader still
                // succeeds, so the namespace counts as loaded (and read-only) from here
                // on, and touching it again never re-runs the file or repeats the
                // error. Nothing it may have declared before failing is kept, so a
                // half-run module never exports a half-built set of names.
                if let Err(err) = execute::file(&tmp, &my_path, &black_hole(), &my_global_state, true) {
                    let mut report = error::<()>(format!(
                        "Module `{}` ({}) failed to load and has no members: {}",
                        my_name,
                        my_path.display(),
                        err.message()
                    ))
                    .err()
                    .unwrap();
                    if let Some(source) = err.source() {
                        report = report.with_source(source);
                    }
                    my_global_state.warn_always(&report);
                    return Ok(());
                }
                for (k, v) in tmp.export()?.mapping {
                    loader.declare(k, v)?;
                }
                Ok(())
            }),
        );
        if result.is_err() {
            // Already declared -- an existing builtin of the same name. The builtin
            // wins; this module is simply never reachable under that name.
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
    }
    Ok(())
}
