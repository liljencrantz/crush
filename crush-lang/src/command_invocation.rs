use crate::data::r#struct::Struct;
use std::sync::Arc;
use crate::lang::any_sequence::AnySequence;
use crate::lang::any_str::AnyStr;
use crate::lang::ast::source::Source;
use crate::lang::command::Command;
/// A single command from a larger Job.
///
/// This code is a bit messy, because it is not until we get to this point in the execution of
/// a command that we will figure out if we're running a crush builtin or an external command.
///
/// If the command we are executing is in fact a struct, we call the `__eval__` method on the
/// struct.
///
/// This code path also tries to avoid forking of threads for commands that are known to never
/// block, which again complicates the code a bit.
use crate::lang::errors::{argument_error, command_error, error, CrushResult};
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::contexts::{EvalContext, JobContext};
use crate::lang::state::handles::CommandHandle;
use crate::lang::state::scope::Scope;
use crate::lang::value::value_type::ValueTypeExt;
use crate::lang::value::{ValueDefinition, ValueType};
use crate::lang::{argument::ArgumentDefinition, argument::ArgumentEvaluator, value::Value};
use crate::util::directory_lister::{DirectoryLister, directory_lister};
use crate::util::env;
use crate::util::repr::Repr;
use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::path::{Path, PathBuf};
use crate::lang::threads::ThreadHandle;

#[derive(Clone)]
pub struct CommandInvocation {
    source: Source,
    command: ValueDefinition,
    arguments: Vec<ArgumentDefinition>,
    /// Whether invoking this command might block the thread -- decided once, here, at
    /// construction time (from the `Scope` the invocation was written against), never
    /// re-checked at eval time. See `compute_can_block` for exactly what's resolved and
    /// why.
    can_block: bool,
    /// The whole invocation as written (`$list.collect value`), when it came from
    /// source text: `source` is only the command's own name. See
    /// `CommandContext::invocation`.
    invocation: Option<Source>,
}

fn arg_can_block(local_arguments: &[ArgumentDefinition]) -> bool {
    local_arguments.iter().any(|arg| arg.value.can_block())
}

/// Resolves `def` to a concrete, already-known `Value`, but only through paths that
/// are provably stable once and for all: a value that's already fully known (e.g. a
/// command literal), or a chain of `.member` accesses through *read-only* namespaces
/// (`$fs.create_directories`, `$http.get`, ...) all the way down. Namespaces are
/// declared once and never reassigned (`Scope::is_read_only()` only ever becomes true
/// once a namespace has finished loading -- see `Scope::lock_for`), so resolving
/// through one here, at construction time, gives the exact same answer eval time
/// would have.
///
/// Deliberately does **not** resolve a bare identifier that names an ordinary
/// variable (a local, a parameter, or even a plain global function/command like
/// `ls`) -- only a `GetAttr` whose parent resolves to a read-only namespace ever
/// succeeds. Those live in an *ordinary*, writable scope (the same one `:=`
/// declarations land in), so nothing stops them changing between this call and
/// whenever the invocation actually runs -- most importantly, a closure's body is
/// compiled exactly once, before any call ever binds its parameters/locals, so this
/// function is never even called again to notice such a change. Treating any of them
/// as resolved here would be unsound, not just imprecise. See `CommandInvocation::new`.
pub(crate) fn resolve_through_namespace(def: &ValueDefinition, env: &Scope) -> Option<Value> {
    match def {
        ValueDefinition::Value(v, _) => Some(v.clone()),
        // Already permanently resolved through a read-only frame by the static
        // validation pass -- exactly as stable as a literal.
        ValueDefinition::Bound { value, .. } => Some(value.clone()),
        ValueDefinition::GetAttr(parent, entry) => match resolve_through_namespace(parent, env)? {
            Value::Scope(s) => {
                let result = s.get(&entry.text()).ok().flatten();
                // A namespace whose loader fails (a module file that doesn't load) is
                // simply not resolvable here -- the real lookup at runtime reports the
                // load error properly.
                if matches!(s.is_read_only(), Ok(true)) { result } else { None }
            }
            _ => None,
        },
        ValueDefinition::Identifier(name, _) => match env.get(&name.text()).ok().flatten()? {
            // Only a namespace is trusted here -- and only as something to keep
            // navigating via a further `GetAttr` above, not as a resolved command in
            // its own right (a bare identifier resolving straight to a `Command`,
            // e.g. plain `ls`, is exactly the non-namespace case this must not bake
            // in).
            v @ Value::Scope(_) => Some(v),
            _ => None,
        },
        _ => None,
    }
}

/// Decides, once, whether invoking `command` with `arguments` might block the thread.
/// First checks whether `command`'s own AST shape already forces it (a substitution,
/// a `.member` access on one, ...); if not, tries to resolve `command` itself to a
/// concrete `Command` (see `resolve_through_namespace`) and asks its real
/// `might_block()` -- falling back to the conservative `true` whenever that
/// resolution doesn't succeed, since nothing then rules out it blocking.
fn compute_can_block(command: &ValueDefinition, arguments: &[ArgumentDefinition], env: &Scope) -> bool {
    if command.can_block() {
        return true;
    }
    match resolve_through_namespace(command, env) {
        Some(Value::Command(resolved)) => {
            resolved.might_block(arguments) || arg_can_block(arguments)
        }
        _ => true,
    }
}

impl CommandInvocation {
    pub fn new(
        command: ValueDefinition,
        source: Source,
        arguments: Vec<ArgumentDefinition>,
        env: &Scope,
    ) -> CommandInvocation {
        let can_block = compute_can_block(&command, &arguments, env);
        CommandInvocation {
            source,
            command,
            arguments,
            can_block,
            invocation: None,
        }
    }

    /// See the `invocation` field.
    pub fn invocation(&self) -> Option<&Source> {
        self.invocation.as_ref()
    }

    /// See the `invocation` field.
    pub fn with_invocation(self, invocation: Source) -> CommandInvocation {
        CommandInvocation {
            invocation: Some(invocation),
            ..self
        }
    }

    pub fn source(&self) -> &Source {
        &self.source
    }

    /** Extracts the help message from a closure definition */
    pub fn extract_help_message(&self) -> Option<String> {
        if self.arguments.len() != 0 {
            return None;
        }

        match &self.command {
            ValueDefinition::Value(Value::String(s), _) => Some(s.to_string()),
            _ => None,
        }
    }

    pub fn arguments(&self) -> &[ArgumentDefinition] {
        &self.arguments
    }

    pub fn command(&self) -> &ValueDefinition {
        &self.command
    }

    /**
    Evaluates all the arguments into values, and puts them into a CommandContext,
    ready to be executed by the main command.
     */
    fn command_context(
        source: &Source,
        local_arguments: &[ArgumentDefinition],
        mut this: Option<Value>,
        job_context: JobContext,
        handle: CommandHandle,
    ) -> CrushResult<CommandContext> {
        let (arguments, arg_this) = local_arguments.eval(&mut EvalContext::from(&job_context))?;

        if arg_this.is_some() {
            this = arg_this;
        }

        job_context.command_context_with_handle(source, arguments, this, handle)
    }

    pub fn can_block(&self) -> bool {
        self.can_block
    }

    pub fn eval(&self, context: JobContext) -> CrushResult<Option<ThreadHandle>> {
        // Captured once, here, while `self` (the whole invocation -- command position
        // plus every argument, exactly as written) is still available: by the time
        // dispatch reaches `eval_command` below, only the already-*resolved* `Command`
        // value is left, which has no way back to the original invocation at all. A
        // cheap `Source` clone (an `ArcStr` refcount bump in the common case, see
        // `Source`'s own fields), not `self.to_string()` -- rendering `self`'s `Display`
        // (command plus every argument) would allocate a fresh `String` on *every*
        // command dispatch, just for `JobHandle::set_command_info` (see `commands`, the
        // builtin this exists for) to maybe never have it read. Threaded down as plain
        // data instead, to record once the command's own `CommandId` is minted.
        let definition = self.source.clone();
        // Minted exactly once, here, and threaded down through every dispatch layer
        // below (eval_command_definition -> eval_command -> CommandInvocation::command_context)
        // instead of each layer minting its own via `next_command_handle()` -- so the
        // outer wrapper thread spawned just below and whatever thread ultimately does
        // the real, possibly-blocking dispatch always register their job-control
        // controllers under the exact same id. Previously this used a separate,
        // merely-*predictive* `current_command_handle()` peek here that only matched
        // the real mint inside `JobContext::command_context` because nothing else
        // happened to call `next_command_handle()` on this job in between -- a race
        // that broke the moment a change (see git history) made that "nothing else"
        // untrue.
        let handle = context.handle.next_command_handle();
        let context = match &self.invocation {
            Some(invocation) => context.with_invocation(invocation.clone()),
            None => context,
        };
        // Deliberately the cheap, purely structural check (`self.command`'s own AST
        // shape), not the fuller, namespace-resolved `self.can_block` -- this decides
        // only whether *resolving* `self.command` itself needs its own thread (e.g.
        // because it's a substitution); `eval_command` below makes its own, separate
        // decision once the real command is known, using that command's own real
        // `might_block()`. Using `self.can_block` here instead would double up the
        // thread spawn for every ordinary command whose identity *does* resolve
        // statically (e.g. `$fs.watch`, `can_block=true`): one thread from this check,
        // then a second, nested one from `eval_command`'s own check on the very same
        // resolved command.
        if !self.command.can_block() {
            eval_command_definition(&self.command, &self.arguments, context, &self.source, definition, handle)
        } else {
            let local_command = self.command.clone();
            let local_arguments = self.arguments.clone();
            let local_context = context.clone();
            let local_source = self.source.clone();
            let local_handle = handle.clone();
            Ok(Some(context.global_state.threads().spawn(
                &local_command.to_string(),
                &handle,
                move || match eval_command_definition(
                    &local_command,
                    &local_arguments,
                    local_context.clone(),
                    &local_source,
                    definition,
                    local_handle,
                ) {
                    Ok(Some(handle)) => local_context.global_state.threads().join_one(handle.id()),
                    Ok(None) => Ok(()),
                    Err(e) => Err(e),
                },
            )?))
        }
    }
}

pub fn eval_command_definition(
    command: &ValueDefinition,
    arguments: &[ArgumentDefinition],
    context: JobContext,
    source: &Source,
    definition: Source,
    handle: CommandHandle,
) -> CrushResult<Option<ThreadHandle>> {
    // A path-like bareword written as the command (`./foo`, `/usr/bin/env`, `~/bin`)
    // runs the file it names, or `cd`s into it if it's a directory and there are no
    // arguments. Only a literal written that way does (see `ValueDefinition::Path`): a
    // string that merely results from evaluating some other expression (a variable, a
    // struct field, a substitution) is just a value, or any field holding a string would
    // get silently run as a subprocess the moment it's read.
    //
    // A name without a `/` (`foo.sh`, `python3.11`) is a command name like any other,
    // looked up on `$PATH` only, never in the current directory: a file there runs only
    // written with a `/` (`./foo.sh`), or if `.` is on `$PATH`. Unlike a POSIX shell,
    // an empty `$PATH` entry (`a::b`, or a leading/trailing `:`) is ignored rather than
    // meaning the current directory, so the current directory is only ever searched
    // when `.` is listed explicitly. Likewise only a literal with a `/` `cd`s (`sub/`, `./sub`, `~`, which is
    // expanded to a full path), besides `.` and `..` themselves.
    if let ValueDefinition::Path(Value::String(name), path_source) = command {
        if is_bare_command_name(name) {
            return match resolve_external_command(name)? {
                Some(path) => external_command(path, path_source, arguments.to_vec(), context),
                None => error(unknown_command_message(name, &context.scope)),
            };
        }
        let path = pua_escape::to_path_buf(name);
        return if path.is_dir() && arguments.is_empty() {
            change_directory(path, path_source, arguments.to_vec(), context)
        } else {
            external_command(path, path_source, arguments.to_vec(), context)
        };
    }
    match command.eval(&mut EvalContext::from(&context)) {
        Ok((this, value)) => {
            match value {
                Value::Command(command) => {
                    eval_command(command, this, arguments, context, source, definition, handle)
                }
                Value::Type(t) => eval_type(t, arguments, context, source, definition, handle),
                Value::Struct(s) => eval_struct(s, arguments, context, source, definition, handle),
                v => {
                    if arguments.len() == 0 {
                        context.output.send(v)?;
                        Ok(None)
                    } else {
                        argument_error("Not a command", command.source())
                    }
                },
            }
        }
        Err(err) => {
            // Only a *bare* command name (`pwd`, promoted to a command lookup by
            // command-position syntax -- see `Node::compile`'s `Node::String` branch)
            // falls back to an external process when scope lookup fails, matching a
            // plain shell's own willingness to run anything found on `$PATH`. An
            // explicit `$` sigil (`$pwd`) is a deliberate, unambiguous request for a
            // real binding -- falling back silently to some same-named external
            // program would be surprising and could even be a security concern (e.g.
            // a typo'd or shadowed builtin silently running an attacker-controlled
            // binary off `$PATH` instead of erroring).
            if let ValueDefinition::Identifier(str, false) = command {
                try_external_command(str, arguments.to_vec(), context)
            } else {
                Err(err)
            }
        }
    }
}

fn eval_type(
    value_type: Arc<ValueType>,
    local_arguments: &[ArgumentDefinition],
    context: JobContext,
    source: &Source,
    definition: Source,
    handle: CommandHandle,
) -> CrushResult<Option<ThreadHandle>> {
    match value_type.fields().get("__call__") {
        None => {
            if local_arguments.len() == 0 {
                context.output.send(Value::Type(value_type))?;
                Ok(None)
            } else {
                command_error(format!(
                    "The {} type can't be subtyped.",
                    value_type
                ))
            }
        }
        Some(call) => eval_command(
            call.clone(),
            Some(Value::Type(value_type)),
            local_arguments,
            context,
            source,
            definition,
            handle,
        ),
    }
}

fn eval_struct(
    struct_value: Struct,
    local_arguments: &[ArgumentDefinition],
    context: JobContext,
    source: &Source,
    definition: Source,
    handle: CommandHandle,
) -> CrushResult<Option<ThreadHandle>> {
    match struct_value.get("__call__") {
        Some(Value::Command(call)) => eval_command(
            call,
            Some(Value::Struct(struct_value)),
            local_arguments,
            context,
            source,
            definition,
            handle,
        ),

        Some(v) => error(
            format!(
                "Member `__call__` must be a command for struct to be callable, was of type {}",
                v.value_type().brief().to_string()
            )
            .as_str(),
        ),

        // A struct with no `__call__`, given no arguments, is just a value -- exactly
        // like every other type in that case (see `eval_command_definition`'s final
        // catch-all arm). Only a struct *given arguments* without a `__call__` is an
        // actual "not a command" mistake.
        None if local_arguments.is_empty() => {
            context.output.send(Value::Struct(struct_value))?;
            Ok(None)
        }

        None => error(
            format!(
                "Struct must have a member `__call__` to be used as a command {}",
                struct_value.to_string()
            )
            .as_str(),
        ),
    }
}

fn eval_command(
    command: Command,
    this: Option<Value>,
    local_arguments: &[ArgumentDefinition],
    context: JobContext,
    source: &Source,
    definition: Source,
    handle: CommandHandle,
) -> CrushResult<Option<ThreadHandle>> {
    if !command.might_block(local_arguments) && !arg_can_block(local_arguments) {
        let new_context = CommandInvocation::command_context(
            source,
            local_arguments,
            this,
            context.clone(),
            handle,
        )?;
        // Recorded even for a command that never gets its own thread: `commands`
        // joins this against `ThreadStore::current_threads()` (see that builtin's own
        // doc comment), so a short-lived, non-blocking command simply never shows up
        // there before it finishes -- same as a job finishing before a `jobs` listing
        // ever sees it.
        new_context
            .command_handle()
            .job_handle
            .set_command_info(new_context.command_handle().id, definition, command.kind());
        command.eval(new_context)?;
        Ok(None)
    } else {
        let name = command.name().to_string();
        let local_source = source.clone();
        let local_context = context.clone();
        let mut command_context = CommandInvocation::command_context(
            &local_source,
            local_arguments,
            this,
            local_context,
            handle,
        )?;
        // A command marked `needs_scope = false` has a static, source-level guarantee
        // that it never reads `CommandContext::scope` -- so the spawned thread below
        // doesn't need to hold a clone of the *real* calling scope at all, and gets a
        // fresh, disconnected one instead. This specifically breaks a real reference
        // cycle: without it, a command spawned onto its own thread (e.g. `seq`, which
        // never touches `context.scope`) holds that scope alive for its whole
        // execution via nothing more than this incidental field -- and if the result
        // this thread is trying to send ends up stored back into that same scope
        // (`$r := $(seq)`, in a block or closure whose own local scope this is), the
        // scope's own entry for `$r` and this thread's own existence become mutually
        // dependent, and neither side ever resolves. See
        // tests/local_unbounded_stream_in_nested_block_releases_producer.crush. This
        // is a real, permanent guarantee about the command's own source, not a
        // runtime guess about whether anything still wants its output -- commands that
        // might need scope at runtime keep the conservative default (`needs_scope`
        // defaults to `true` in `#[signature(...)]`) and are completely unaffected.
        if !command.needs_scope() {
            command_context.scope = Scope::create_root();
        }
        command_context.command_handle().job_handle.set_command_info(
            command_context.command_handle().id,
            definition,
            command.kind(),
        );
        Ok(Some(context.global_state.threads().spawn(
            &name,
            &command_context.command_handle().clone(),
            move || command.eval(command_context),
        )?))
    }
}

/// Looks `name` up in the same name -> full-path cache `suggest_similar_commands`
/// and `$crush.cmdcache.list` use (see `with_external_command_cache` below), instead
/// of re-walking every `$PATH` directory and `stat()`ing a candidate in each, every
/// single time any external command is invoked -- same "the real work only happens
/// once, until something actually changes" reasoning `external_command_names`'s own
/// cache was already added for, just also applied to resolving a name to run, not
/// only to suggesting one. Also makes this consistent with `is_runnable_as_command`,
/// used elsewhere for the same purpose: a plain, non-executable file matching a bare
/// `name` no longer resolves at all (previously it did, then failed at the OS level
/// when actually run).
///
/// `name` containing a `/` (an absolute path, or a relative one like `./configure`)
/// is checked directly instead, never through the cache -- the cache is keyed by
/// bare filename, as scanned off `$PATH`'s own directories, so a full path given
/// directly (e.g. `cmd $crush_bin ...` in several tests, where `$crush_bin` is a
/// plain string holding one) would otherwise never match a cache entry at all.
/// `$PATH` itself is deliberately never consulted here: a bare name must only ever
/// resolve against it, never against the current directory, the same security
/// reasoning a real shell already applies by not putting `.` on `$PATH`.
pub fn resolve_external_command(name: &str) -> CrushResult<Option<PathBuf>> {
    if name.contains('/') {
        let path = pua_escape::to_path_buf(name);
        return Ok(if path.exists() { Some(path) } else { None });
    }
    let cached = with_external_command_cache(|path_value, by_name| {
        by_name
            .get(name)
            .map(|&dir_index| (dir_index as usize, dir_for_index(path_value, dir_index).join(pua_escape::to_os_str(name))))
    });
    // A relative `$PATH` entry (`.`, `bin`) means a different directory after every
    // `cd`, so it isn't cached (see `scan_external_commands`): one before the cached
    // match is checked here, as it is now. An empty entry is ignored, unlike in a POSIX
    // shell, where it means the current directory.
    let path_value = env::get("PATH").unwrap_or_default();
    for (index, dir) in path_value.split(':').enumerate() {
        if cached.as_ref().is_some_and(|(cached_index, _)| index >= *cached_index) {
            break;
        }
        if dir.is_empty() || Path::new(dir).is_absolute() {
            continue;
        }
        let candidate = pua_escape::to_path_buf(dir).join(pua_escape::to_os_str(name));
        if candidate.is_file() && is_runnable_as_command(&candidate) {
            // `./foo.sh`, not `foo.sh`: the path to run must have a `/`, or it would be
            // looked up on `$PATH` all over again.
            return Ok(Some(if candidate.is_relative() && !candidate.starts_with(".") {
                Path::new(".").join(candidate)
            } else {
                candidate
            }));
        }
    }
    Ok(cached.map(|(_, path)| path))
}

/// The `$PATH` directory `dir_index` (as assigned by `scan_external_commands`, which
/// enumerates the exact same `path_value.split(':')` sequence) refers to. Kept in
/// one place since both `resolve_external_command` and `cached_external_commands`
/// need to turn an index back into a real directory to reconstruct a full path --
/// `by_name`'s own entries only ever store the index (see `ExternalCommandCache`'s
/// own doc comment for why), never a path of their own.
fn dir_for_index(path_value: &str, dir_index: u32) -> PathBuf {
    pua_escape::to_path_buf(path_value.split(':').nth(dir_index as usize).unwrap_or(""))
}

/// Whether a `$PATH` entry is actually something a bare word in command position could
/// run. `resolve_external_command` itself only checks existence (`Path::exists`), so a
/// plain, non-executable regular file matches it too -- but running one fails at the OS
/// level (`EACCES`/"Permission denied"), so it isn't a valid command. A directory is
/// treated as valid here even though it isn't executable, mirroring how an explicit path
/// (e.g. `./some_dir`) is already a legitimate `cd` target elsewhere in the codebase.
/// Shared by `util::highlight` (to flag an unrunnable command red) and
/// `lang::completion` (to only offer real, runnable `$PATH` entries as completions).
pub fn is_runnable_as_command(path: &std::path::Path) -> bool {
    path.is_dir() || nix::unistd::access(path, nix::unistd::AccessFlags::X_OK).is_ok()
}

/// Whether `name`, written as a command, is a bare name to look up on `$PATH` rather
/// than a path: it has no `/`, and isn't `.` or `..`.
fn is_bare_command_name(name: &str) -> bool {
    !name.contains('/') && name != "." && name != ".."
}

/// For a command `name` found nowhere on `$PATH`: if it is a bare name and a file (or,
/// with `directories`, a directory) of that name is in the current directory, how to
/// run that instead, e.g. `./foo.sh`. A name without a `/` is never looked up there,
/// so such a file is most likely what was meant.
pub fn local_command_hint(name: &str, directories: bool) -> Option<String> {
    if !is_bare_command_name(name) {
        return None;
    }
    let path = crate::util::file::cwd().ok()?.join(pua_escape::to_path_buf(name));
    if path.is_file() || (directories && path.is_dir()) {
        Some(format!("./{}", name))
    } else {
        None
    }
}

/// The error message for a command name found neither in scope nor on `$PATH`.
fn unknown_command_message(name: &str, scope: &Scope) -> String {
    if let Some(local) = local_command_hint(name, true) {
        return format!("Unknown command name `{}`, did you mean `{}`?", name, local);
    }
    let suggestions = suggest_similar_commands(name, scope);
    if suggestions.is_empty() {
        format!("Unknown command name `{}`", name)
    } else {
        format!(
            "Unknown command name `{}`. Did you mean {}?",
            name,
            suggestions
                .iter()
                .map(|s| format!("`{}`", s))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

fn try_external_command(
    cmd: &Source,
    arguments: Vec<ArgumentDefinition>,
    context: JobContext,
) -> CrushResult<Option<ThreadHandle>> {
    match resolve_external_command(&cmd.text())? {
        None => error(unknown_command_message(&cmd.text(), &context.scope)),
        Some(path) => {
            external_command(path, cmd, arguments, context)
        }
    }
}

/// The plain Levenshtein edit distance between `a` and `b` -- the number of single-
/// character inserts/deletes/substitutions needed to turn one into the other. Used by
/// `suggest_similar_commands` to rank candidates for an unknown command's "did you
/// mean" suggestions; a typo is typically 1-2 edits away from what was meant,
/// regardless of where in the name it landed, which neither a prefix nor a substring
/// check would reliably catch (e.g. `fsad` vs `fs`/`sad`/`cd`).
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        curr[0] = i;
        for j in 1..=b.len() {
            curr[j] = if a[i - 1] == b[j - 1] {
                prev[j - 1]
            } else {
                1 + prev[j - 1].min(prev[j]).min(curr[j - 1])
            };
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// `by_name`'s real element type (see `ExternalCommandCache`'s own doc comment):
/// every key is a `&str` slice directly into the cache's own arena, not an owned
/// `String`. A `HashMap` of borrowed keys next to the very data they borrow from
/// is the textbook "self-referential struct" -- inexpressible as one plain struct
/// in safe Rust, since there's no lifetime to write for a field that's supposed to
/// borrow from a sibling field of the struct being defined, before that struct
/// exists. `self_cell` (see `NameCell` below) is a small (zero transitive
/// dependencies, no proc-macro), widely-used crate built for exactly this: one
/// unsafe trick, written and audited once inside the crate, instead of us writing
/// and maintaining our own. The alternative this replaced (`ArenaName`, an owned
/// `Arc<[u8]>` + range *handle*, cheap to `Clone` but not free -- an atomic
/// refcount bump per clone) sidestepped the same problem without any unsafe code
/// at all, at that small per-clone cost; this trades that cost away for a genuine
/// zero-cost `&str` key, in exchange for the dependency.
type NameMap<'a> = HashMap<&'a str, u32>;

self_cell::self_cell!(
    /// The owner (`Box<[u8]>`, the arena -- every cached name's bytes, concatenated)
    /// and the dependent (`NameMap`, borrowing `&str` slices of it) as one value,
    /// constructed together via `NameCell::new` and accessed via `borrow_owner`/
    /// `borrow_dependent`. See `NameMap`'s own doc comment for why this needs to be
    /// a dedicated type instead of two plain fields on `ExternalCommandCache`.
    struct NameCell {
        owner: Box<[u8]>,
        #[covariant]
        dependent: NameMap,
    }
);

/// One `scan_external_commands` candidate before the arena it'll live in has been
/// finalized -- see that function's own two-phase approach for why this exists as
/// a separate, transient step rather than inserting into the real map directly.
struct RawCommandEntry {
    start: u32,
    len: u32,
    dir_index: u32,
}

/// Every runnable `$PATH` entry's own name, mapped to the index of the `$PATH`
/// directory it was found in -- not its full resolved path, which `dir_for_index`
/// reconstructs on demand (`path_value.split(':').nth(dir_index)`, joined with the
/// name) instead of this cache storing one. The index alone is enough to find it
/// again, there's no need to *also* keep a second, redundant copy of the directory
/// string per entry, and it's a plain `u32` -- no heap allocation of its own, unlike
/// a `PathBuf` would be. Deduplicated, same "first match on `$PATH` wins" rule a
/// real lookup would use. Backs both `resolve_external_command` (resolving a name
/// to actually run) and `suggest_similar_commands`'s external candidate list (the
/// names alone, via `external_command_names`). Uses the real `directory_lister()`,
/// not an injectable one: unlike completion's own `complete_path_entries`, this only
/// ever runs lazily, the first time either consumer needs it, with nothing to fake
/// in a test. Scans every `$PATH` directory on disk -- real filesystem I/O, one
/// listing plus one `is_runnable_as_command` stat per entry per directory. Only
/// ever called through `with_external_command_cache` below, never directly:
/// re-running this full scan on every single external command invocation (or,
/// before this cache existed at all, on every unknown-command error) was the
/// dominant cost in both cases -- confirmed directly for the latter, a 25-error
/// script (`tests/validate_multi_error_report.crush`) went from ~650ms to a few ms
/// once that stopped re-scanning `$PATH` 25 times over.
///
/// Two phases, not one, because `NameCell::new` needs the arena to already be its
/// final, boxed self before the dependent-building closure can borrow `&str`
/// slices of it: phase one appends every candidate name's bytes to a plain,
/// growable buffer and records where each one landed (`RawCommandEntry`); phase
/// two freezes that buffer into the `Box<[u8]>` `NameCell` will own, then builds
/// the real map against it, inside the closure `self_cell` requires for exactly
/// this. `Vec::into_boxed_slice` (not keeping it as a `Vec<u8>`) drops whatever
/// spare capacity phase one's growth left over -- reallocating down to the exact
/// content size if there's slack, so that overhead never carries into what's
/// actually kept.
fn scan_external_commands(path_value: &str) -> NameCell {
    let mut arena: Vec<u8> = Vec::with_capacity(16 * 1024);
    let mut raw: Vec<RawCommandEntry> = Vec::with_capacity(2048);
    let lister = directory_lister();
    for (dir_index, dir) in path_value.split(':').enumerate() {
        // A relative entry (`.`) names a different directory after every `cd`, so it
        // can't be cached: `resolve_external_command` checks it on every lookup.
        if dir.is_empty() || !Path::new(dir).is_absolute() {
            continue;
        }
        let Ok(entries) = lister.list(pua_escape::to_path_buf(dir)) else {
            continue;
        };
        for entry in entries {
            // A name that isn't valid UTF-8 is cached as its decoded string (see the
            // `pua-escape` crate), so it can still be run by name.
            let name = pua_escape::from_os_str(entry.name.as_os_str());
            if !is_runnable_as_command(&entry.full_path) {
                continue;
            }
            let start = arena.len() as u32;
            arena.extend_from_slice(name.as_bytes());
            raw.push(RawCommandEntry {
                start,
                len: name.len() as u32,
                dir_index: dir_index as u32,
            });
        }
    }

    NameCell::new(arena.into_boxed_slice(), |arena| {
        let mut by_name: NameMap = HashMap::with_capacity(raw.len());
        for entry in &raw {
            let name = std::str::from_utf8(&arena[entry.start as usize..(entry.start + entry.len) as usize])
                .expect("arena only ever holds bytes copied from a valid &str");
            // `entry` (the `Entry` API), not `insert`: the same "first match on
            // `$PATH` wins" rule as before -- `raw` is in scan order, so the first
            // occurrence of a given name is always the one already in the map by
            // the time a later duplicate is considered, and `or_insert` leaves it
            // alone.
            by_name.entry(name).or_insert(entry.dir_index);
        }
        by_name
    })
}

/// Cached rather than rescanned on every lookup, same as a real shell's own command
/// hash table (bash/zsh rebuild theirs on an explicit `hash -r`/`rehash`): without
/// this, running the same external command name twice in a script would mean
/// walking every `$PATH` directory and `stat()`ing a candidate in each, twice: real
/// filesystem I/O this cache turns into a single in-memory lookup on every call
/// after the first.
///
/// Automatically rebuilt (not just lazily filled once) whenever `$PATH`'s own string
/// value has changed since the cache was last built, by comparing against `path`
/// below -- a script that mutates `$crush.env["PATH"]` and immediately expects a
/// freshly-`chmod +x`'d or newly-created executable in the new directory to resolve
/// must not be served a stale cache built from the old one (confirmed directly:
/// `tests/pwd_sigil_command_resolution.crush` and
/// `tests/validate_env_mutation_reaches_closures.crush` both do exactly this). What
/// this does *not* catch -- same tradeoff a real shell's hash table already has, and
/// already documented for the suggestion half of this cache before
/// `resolve_external_command` used it too -- is a new executable appearing in a
/// directory already on an *unchanged* `$PATH` (e.g. a build finishing mid-session);
/// that one needs an explicit `$crush.cmdcache.evict` or a process restart, exactly
/// like `hash -r`/`rehash` would.
struct ExternalCommandCache {
    /// The exact `$PATH` string this was built from, so a later change to it (not
    /// just an explicit `evict`) is also enough to trigger a rebuild. Also the only
    /// place any of this cache's own directory strings live -- `by_name`'s values
    /// are indices into `path.split(':')`, not copies of its entries.
    path: String,
    /// However many entries this holds, the whole cache owns a small, constant
    /// number of allocations: `path` above (one `String`), `NameCell`'s own
    /// dependent map (one allocation for its internal table, sized exactly via
    /// `with_capacity` in `scan_external_commands`, never rehashed), and the one
    /// arena every entry's key borrows a `&str` slice of (one more, owned by the
    /// same `NameCell`). Three allocations, full stop, whether there are 50 cached
    /// commands or 50,000; the alternative this replaced (one `String` key and one
    /// `PathBuf` value for every single entry) was two heap allocations each.
    by_name: NameCell,
}

/// A `Mutex<Option<_>>` rather than a `OnceLock` specifically so it can be evicted
/// (stable `OnceLock` has no public way to clear an already-initialized value without
/// `&mut` access to the `static`, which a shared global can't offer).
static EXTERNAL_COMMAND_CACHE: parking_lot::Mutex<Option<ExternalCommandCache>> =
    parking_lot::Mutex::new(None);

/// Rebuilds the cache first if it's missing or stale (see `ExternalCommandCache`'s own
/// doc comment for what counts as stale), then runs `f` against it while still holding
/// the lock -- `f` gets the cached `$PATH` string alongside `&NameMap` (via
/// `NameCell::borrow_dependent`), not an owned clone of either, so a caller that only
/// needs one entry (`resolve_external_command`) isn't forced to pay for cloning every
/// other one just to look it up; the path string is what turns one entry's own `u32`
/// back into a real directory (see `dir_for_index`).
fn with_external_command_cache<T>(f: impl FnOnce(&str, &NameMap) -> T) -> T {
    let current_path = env::get("PATH").unwrap_or_default();
    let mut cache = EXTERNAL_COMMAND_CACHE.lock();
    let stale = match &*cache {
        None => true,
        Some(c) => c.path != current_path,
    };
    if stale {
        let by_name = scan_external_commands(&current_path);
        *cache = Some(ExternalCommandCache {
            path: current_path,
            by_name,
        });
    }
    let c = cache.as_ref().unwrap();
    f(&c.path, c.by_name.borrow_dependent())
}

fn external_command_names() -> Vec<String> {
    // Allocates a real `String` per name here -- unlike every other reader of this
    // cache, which only ever copies a `&str` (a pointer and a length, nothing
    // heap-allocated) -- but only on the rare, already-failed-command error path
    // this exclusively serves (`suggest_similar_commands`), where returning
    // borrowed `&str`s instead would mean leaking `NameMap`'s own lifetime past
    // this module for a handful of allocations on a path that's not performance-
    // sensitive at all.
    with_external_command_cache(|_path, by_name| by_name.keys().map(|name| name.to_string()).collect())
}

/// The other half of `$crush.cmdcache.list` (see `src/builtins/crush.rs`): every
/// cached `(name, full_path)` pair, reconstructing each one's full path from its
/// own `dir_index` the same way `resolve_external_command` does (see
/// `dir_for_index`) -- (re)scanning from disk first if the cache is currently
/// missing or stale, same cache, same population logic, as
/// `resolve_external_command`/`external_command_names` above, just exposed publicly
/// for that command to read without also triggering a `suggest_similar_commands`
/// call.
pub fn cached_external_commands() -> Vec<(String, PathBuf)> {
    with_external_command_cache(|path_value, by_name| {
        by_name
            .iter()
            .map(|(&name, &dir_index)| {
                (name.to_string(), dir_for_index(path_value, dir_index).join(pua_escape::to_os_str(name)))
            })
            .collect()
    })
}

/// Evicts the cache above, so the next lookup -- either an external command
/// invocation or an unknown-command suggestion -- rescans `$PATH` from scratch even
/// if its own string value hasn't changed since. The other half of
/// `$crush.cmdcache.evict` (see `src/builtins/crush.rs`).
pub fn evict_external_command_names_cache() {
    *EXTERNAL_COMMAND_CACHE.lock() = None;
}

/// Up to 3 command names -- drawn from both everything currently callable by a bare
/// word (every builtin and user-defined function visible from `context.scope`, the
/// same set `help`/tab-completion already see) and every runnable `$PATH` entry (the
/// same set a real external-command lookup checks) -- close enough to `typed` to be
/// worth suggesting as "did you mean" for an otherwise-unknown command. The distance
/// cutoff scales with `typed`'s own length: a one-letter name tolerates no typos at
/// all (anything else is a coincidence, not a typo), while a long name can plausibly
/// have 2-3 characters wrong and still clearly be "that one, misspelled".
///
/// Takes `&Scope` directly rather than a whole `&JobContext` -- only `scope.dump()` is
/// ever used -- so `crate::lang::validate`'s own "Unknown command name" error (which
/// has a `&Scope` in hand but no `JobContext` at all, since nothing has run yet at
/// validation time) can call this too, for the exact same suggestion behavior this
/// function's own real runtime call site below already had.
pub(crate) fn suggest_similar_commands(typed: &str, scope: &Scope) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(dump) = scope.dump() {
        for (name, value_type) in dump.iter() {
            if matches!(value_type, ValueType::Command) {
                candidates.push(name.to_string());
            }
        }
    }
    candidates.extend(external_command_names());

    let max_distance = ((typed.chars().count() / 3) + 1).min(3);
    let mut scored: Vec<(usize, String)> = candidates
        .into_iter()
        .map(|c| (edit_distance(typed, &c), c))
        .filter(|(distance, name)| *distance > 0 && *distance <= max_distance && name != typed)
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    scored.dedup_by(|a, b| a.1 == b.1);
    scored.into_iter().take(3).map(|(_, name)| name).collect()
}

fn external_command(
    path: PathBuf,
    source: &Source,
    mut arguments: Vec<ArgumentDefinition>,
    context: JobContext,
) -> CrushResult<Option<ThreadHandle>> {
    arguments.insert(
        0,
        ArgumentDefinition::unnamed(ValueDefinition::Value(Value::from(path), source.clone())),
    );
    let call = CommandInvocation::new(
        ValueDefinition::Value(
            Value::Command(
                context.scope.global_static_cmd({
                    static PATH: [AnyStr; 3] = [
                        AnyStr::Borrowed("global"),
                        AnyStr::Borrowed("control"),
                        AnyStr::Borrowed("cmd"),
                    ];
                    AnySequence::Borrowed(&PATH)
                })?,
            ),
            source.clone(),
        ),
        source.clone(),
        arguments,
        &context.scope,
    );
    call.eval(context)
}

fn change_directory(
    path: PathBuf,
    source: &Source,
    mut arguments: Vec<ArgumentDefinition>,
    context: JobContext,
) -> CrushResult<Option<ThreadHandle>> {
    arguments.insert(
        0,
        ArgumentDefinition::unnamed(ValueDefinition::Value(Value::from(path), source.clone())),
    );
    let call = CommandInvocation::new(
        ValueDefinition::Value(
            Value::Command(
                context.scope.global_static_cmd({
                    static PATH: [AnyStr; 3] = [
                        AnyStr::Borrowed("global"),
                        AnyStr::Borrowed("fs"),
                        AnyStr::Borrowed("cd"),
                    ];
                    AnySequence::Borrowed(&PATH)
                })?,
            ),
            source.clone(),
        ),
        source.clone(),
        arguments,
        &context.scope,
    );
    call.eval(context)
}

impl Repr for CommandInvocation {
    fn repr(&self) -> CrushResult<String> {
        let mut res = self.command.repr_quoting_strings()?;
        for a in &self.arguments {
            res.push(' ');
            res.push_str(&a.repr()?);
        }
        Ok(res)
    }
}

impl Display for CommandInvocation {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            &self
                .command
                .repr_quoting_strings()
                .unwrap_or_else(|_| self.command.to_string()),
        )?;
        for a in &self.arguments {
            f.write_str(" ")?;
            a.fmt(f)?;
        }
        Ok(())
    }
}
