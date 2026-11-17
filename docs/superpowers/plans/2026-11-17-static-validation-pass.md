# Static Validation Pass Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a pass that runs on a file/line's compiled `Vec<Job>` before any of it executes, catching command/method resolution errors, argument and pipe type mismatches, and type-changing reassignments statically; make namespace-lookup resolution permanent at compile time; and restrict a module's root level to declarations only.

**Architecture:** One new module (`src/lang/validate/`) walks the already-compiled `Job` tree (not the pre-compile AST), using a single shared lexical/type tracker for three purposes (type-locking, command resolution, namespace-shadow detection), and returns either the tree unchanged (nothing to rewrite) or a rewritten copy (namespace lookups permanently baked in). It hooks into `src/lang/execute.rs`'s `source()` between compiling and running a file/line.

**Tech Stack:** Rust (existing crush codebase), `cargo test`, this project's `.crush`/`.crush.output` golden-test convention plus Rust `#[test]` unit tests for the pass's own internals (mirroring how `src/util/highlight.rs` tests `classify_tokens` directly, since this pass is also pre-execution analysis, not itself a visible runtime feature on its own).

**Spec:** `docs/superpowers/specs/2026-11-16-static-validation-pass-design.md`

## Global Constraints

- The pass hooks into `src/lang/execute.rs`'s `source()`, strictly between `global_state.parser().parse(...)` returning its `Vec<Job>` and the loop that runs each job. No restructuring of the parse/compile pipeline.
- A validation failure prevents **all** execution of the file/line it was found in, including statements before the problem — whole-file, all-or-nothing.
- The pass's own signature is `validate(jobs: Vec<Job>, env: &Scope, is_module_root: bool) -> CrushResult<Vec<Job>>` — it takes ownership and returns the jobs to actually execute (possibly rewritten), not a plain `CrushResult<()>`.
- Collect every error found; never stop at the first. Report them together, with a count, capping the full list at the first 20 for display (`...and N more errors` beyond that) — this exact number is this plan's own choice, made because the spec explicitly left it open.
- Never share implementation with `src/util/highlight.rs` — it exists for a different reason (feedback on a half-typed line) and must stay separate.
- Does not touch `src/lang/execute.rs`'s `pup()` path at all.
- A reference whose static type isn't knowable is always left unchecked, never flagged — reduced coverage is acceptable, a false positive is not, everywhere in this pass.

## Review Focus

- A multi-error file must report every error found, with a correct count, not just the first — exercised in Task 4.
- The `eval`/`source` builtin commands must get the same fail-fast validation as direct file execution, since they share the same `source()` entry point — exercised in Task 4.
- A script with zero validation errors must behave completely unchanged (same output, same exit status) — exercised in Task 4 by running this project's full existing test suite as part of the task's own verification, and pinned with one explicit golden test.
- A value whose static type is genuinely unknowable (e.g. an unannotated closure parameter) must never cause a pipe stage downstream of it to be falsely flagged — exercised in Task 5.
- Interactive-style sequential execution (several statements, not wrapped in one file) must not let a failure on one statement leave the shared `Scope` partially mutated in a way that corrupts the next one — exercised in Task 4.

---

## Task 1: `Scope` primitive for read-only-origin lookup

**Files:**
- Modify: `src/lang/state/scope.rs`

**Interfaces:**
- Produces: `pub(crate) fn get_with_read_only_origin(&self, name: &str) -> CrushResult<Option<(Value, bool)>>` on `Scope` — `Some((value, true))` when `name` resolves and the scope frame the match actually came from is read-only; `Some((value, false))` when it resolves in a writable frame; `None` when it doesn't resolve at all. Used by Task 6's early-binding rewrite.

- [ ] **Step 1: Write the failing test**

In `scope.rs`'s own `#[cfg(test)] mod tests`, add a test building a read-only namespace scope (e.g. via the same construction `resolve_through_namespace`'s existing tests or `create_namespace`/`read_only()` use) with a known value in it, plus a separate writable child scope with its own `:=`-declared value, and a scope reachable only through `uses` (`Scope::r#use`). Assert:
- a name in the read-only namespace returns `Some((value, true))`
- a name only in the writable scope returns `Some((value, false))`
- a name only reachable via `uses` returns the right value, with the read-only-ness of whichever scope actually held it
- an unknown name returns `None`
- for every case, the returned `Value` matches what a plain `self.get(name)` already returns

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --bin crush state::scope::tests -- --nocapture`
Expected: FAIL — `get_with_read_only_origin` not defined.

- [ ] **Step 3: Implement `get_with_read_only_origin`**

Read `Scope::get`'s real body first (`src/lang/state/scope.rs:981-1010` per the spec) — this must walk the exact same order (own mapping, then `uses`, then `parent_scope`, recursively), differing only in also reporting which frame answered. Implement by following that same resolution order and, instead of just returning the value, also checking `is_read_only()` (or the underlying flag it reads) on whichever scope frame the match came from.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test --bin crush state::scope::tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/lang/state/scope.rs
git commit -m "feat: add Scope::get_with_read_only_origin for static validation"
```

---

## Task 2: Shared lexical/type environment tracker

**Files:**
- Create: `src/lang/validate/mod.rs` (just enough to exist as a module and hold the tracker's own tests for now)
- Create: `src/lang/validate/env.rs`
- Modify: `src/lang/mod.rs` — add `pub mod validate;` alongside the other `pub mod` lines.

**Interfaces:**
- Produces (in `env.rs`): a `TypeEnv` type with:
  - `TypeEnv::new() -> TypeEnv`
  - `declare(&mut self, name: impl Into<AnyStr>, ty: Option<ValueType>)` — records a name in the *current* (top) frame; `ty: None` means "known to be locally bound, but no static type can be said" (needed later for `for`'s loop variable).
  - `lookup(&self, name: &str) -> Option<Option<&ValueType>>` — searches frames top-down; `None` = not locally bound at all (falls through to real-`Scope`/namespace resolution elsewhere); `Some(None)` = locally bound, type unknown; `Some(Some(t))` = locally bound with known type `t`.
  - `enter_strict_child(&mut self)` / `enter_strict_child_with(&mut self, extra: impl IntoIterator<Item = (AnyStr, Option<ValueType>)>)` — pushes a fresh, otherwise-empty frame (the `extra` variant additionally seeds it with given bindings — this is how Task 5's `for`/`where` carve-outs inject their dynamic binding). Used for an inline `if`/`while`/`for`/`match`/`try` body or a closure passed directly as an argument.
  - `enter_collected_child(&mut self, declared: impl IntoIterator<Item = (AnyStr, Option<ValueType>)>)` — pushes a fresh frame pre-populated with every name given. Used only for a closure that is itself the value of a `:=`/`=` declaration.
  - `exit_child(&mut self)` — pops the current frame.
- Consumed by: Task 3 (declaration recording), Task 4 (command resolution, type-locking), Task 6 (closure/carve-out recursion), Task 7 (shadow detection).

- [ ] **Step 1: Write the failing tests**

In `src/lang/validate/env.rs`'s own `#[cfg(test)] mod tests`:
```rust
#[test]
fn lookup_finds_a_declared_name_in_the_current_frame() { .. }

#[test]
fn lookup_finds_a_name_declared_in_an_enclosing_frame() { .. }

#[test]
fn lookup_does_not_see_a_name_declared_in_a_sibling_frame_after_it_exits() { .. }
// declare in a strict child, exit_child, then confirm lookup from the parent frame
// no longer sees it (frames don't leak sideways or upward).

#[test]
fn strict_child_does_not_see_a_name_declared_later_at_the_same_level() { .. }
// declare "a" in parent frame, enter_strict_child, confirm lookup("b") is None even
// though "b" gets declared in the PARENT frame *after* this point in the test --
// strict children never get anything beyond what the parent had at entry time.

#[test]
fn collected_child_sees_a_name_declared_later_at_the_enclosing_level() { .. }
// build the "declared" iterator as if a later sibling had already been scanned,
// enter_collected_child with it, confirm lookup finds it -- proving the API shape
// supports order-independence (the actual scanning-ahead is Task 6's job, not this
// task's; this task only proves the frame, once given the full set, honors it).

#[test]
fn unknown_type_declaration_is_locally_bound_but_has_no_static_type() { .. }
// declare(name, None); lookup returns Some(None), not None.
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --bin crush validate::env::tests`
Expected: FAIL — `TypeEnv` not defined.

- [ ] **Step 3: Implement `TypeEnv`**

A `Vec<HashMap<AnyStr, Option<ValueType>>>` (or similar — exact representation is this task's own call) as the stack of frames; `declare` writes to `.last_mut()`; `lookup` walks from `.last()` down to `[0]`; `enter_strict_child`/`enter_strict_child_with`/`enter_collected_child` push a new (possibly pre-populated) `HashMap`; `exit_child` pops.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --bin crush validate::env::tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/lang/mod.rs src/lang/validate/mod.rs src/lang/validate/env.rs
git commit -m "feat: add TypeEnv, the shared lexical/type tracker for static validation"
```

---

## Task 3: Declaration-identity resolution

**Files:**
- Create: `src/lang/validate/declare.rs`
- Modify: `src/lang/command_invocation.rs` — bump `resolve_through_namespace` from private to `pub(crate)`.
- Modify: `src/lang/validate/mod.rs` — add `pub mod declare;` (or `mod declare;` if only used internally — this module's own contents are not part of this pass's public surface).

**Interfaces:**
- Consumes: `resolve_through_namespace(def: &ValueDefinition, env: &Scope) -> Option<Value>` (now `pub(crate)`, `src/lang/command_invocation.rs:68`).
- Produces: an enum (exact name/shape is this task's call, e.g. `DeclarationKind`) with variants covering `var.let`/`var.set` (one or more `(name: AnyStr, value: ValueDefinition)` pairs — **note, confirmed from `var.rs`**: `Let`/`Set`'s own signature is `#[named()] variables: OrderedStringMap<Value>`, so a *directly-written* `$var.let x=2 y=3` declares more than one name in a single call, even though the `:=`/`=` sugar always produces exactly one), `var.let_destructure`/`var.set_destructure` (a `Vec<AnyStr>` of names plus one `ValueDefinition` — **confirmed from `var.rs`**: `names: Vec<String>` is `#[unnamed()]`/positional, the value to destructure is the separately-named `value` argument), and `var.use` (no names to extract; its purpose here is purely "this invocation identity-matches, so it's a legal module-root statement" — module-root is the only place this variant matters).
  - `fn as_declaration(invocation: &CommandInvocation, env: &Scope) -> Option<DeclarationKind>` — the one function everything else in this pass calls to answer "is this a declaration, and if so, which kind." Fast-paths when `invocation.command()` is already `ValueDefinition::Value(Value::Command(cmd), _)` (true for the `:=`/`=` sugar, which `compile_standalone_assignment` pre-bakes) by comparing `Arc::ptr_eq` against cached references to the five real commands; otherwise calls `resolve_through_namespace` and does the same `ptr_eq` comparison (true for a directly-written `$var.let`/`$var.use`/etc. call, or anything else).
- Consumed by: Task 4 (type-locking, command resolution), Task 8 (module-root restriction).

- [ ] **Step 1: Write the failing tests**

In `src/lang/validate/declare.rs`'s own `#[cfg(test)] mod tests`, write a small helper that compiles a source snippet with the real parser/`Scope::create_root()` (mirror the pattern `src/util/highlight.rs`'s own tests already use to get real `Scope`/`Command` values) into a `Vec<Job>`, so each test can grab the single `CommandInvocation` it cares about. Then:
```rust
#[test]
fn sugar_declare_is_recognized() { /* "$x := 5" -> Let with one (x, ...) pair */ }

#[test]
fn sugar_reassign_is_recognized() { /* "$x := 5\n$x = 6" -> second job is Set */ }

#[test]
fn sugar_destructure_declare_is_recognized() { /* "[$a $b] := $($list.of 1 2)" -> LetDestructure([a, b], ...) */ }

#[test]
fn directly_written_let_with_multiple_names_is_recognized() {
    // "$var.let x=1 y=2" -> Let with TWO (name, value) pairs -- the gap found during
    // design review: this never goes through compile_standalone_assignment at all.
}

#[test]
fn directly_written_use_is_recognized() { /* "$var.use $fs" -> Use */ }

#[test]
fn an_ordinary_command_call_is_not_a_declaration() { /* "echo \"hi\"" -> None */ }
```

First, read `Node::compile_standalone_assignment`'s destructuring branch (`src/lang/ast/node.rs`, near the simple-assignment branch cited in the spec) to confirm exactly what `ArgumentDefinition`s it actually produces for `[$a $b] := expr` before writing the `sugar_destructure_declare_is_recognized` assertion — the spec's own citations only pinned down the simple (non-destructuring) case's "one named argument" shape. (Note: the names are space-separated, `[$a $b]`, not comma-separated — `var.rs`'s own doc-comment example uses a comma and a bracket-literal value, neither of which actually parses; see `tests/destructure.crush` for the real, working form.)

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --bin crush validate::declare::tests`
Expected: FAIL — `as_declaration`/`DeclarationKind` not defined.

- [ ] **Step 3: Implement `as_declaration` and `DeclarationKind`**

Obtain the five real commands once (e.g. `env.get(&["var", "let"])` etc., or whatever path lookup the codebase's own convention uses elsewhere for a known builtin by path) and cache the references for the `ptr_eq` comparisons. Match on which one `invocation.command()` resolves to (fast path checked first, `resolve_through_namespace` fallback second), then read `invocation.arguments()` according to each builtin's confirmed shape above to build the matching `DeclarationKind`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --bin crush validate::declare::tests`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/lang/command_invocation.rs src/lang/validate/mod.rs src/lang/validate/declare.rs
git commit -m "feat: recognize var.let/set/let_destructure/set_destructure/use uniformly"
```

---

## Task 4: Hook into `source()`; top-level command resolution and type-locking

**Files:**
- Modify: `src/lang/validate/mod.rs` — the real `validate()` entry point, `ValidationError` type, error collection/formatting.
- Modify: `src/lang/execute.rs` — call `validate()` in `source()`; thread `is_module_root: bool` through `file()`/`string()`/`source()` (every existing caller passes `false`).
- Modify: `src/lang/modules.rs` — the one call site (`modules.rs:77`) passes `is_module_root: true`.
- Test: `tests/validate_unknown_command.crush` (+ no `.crush.output`, per this repo's convention — relying on nonzero exit status alone)
- Test: `tests/validate_type_changing_reassignment.crush`
- Test: `tests/validate_multi_error_report.crush` + `tests/validate_multi_error_report.crush.output`
- Test: `tests/validate_eval_builtin_is_checked.crush`
- Test: `tests/validate_sequential_failure_does_not_corrupt_scope.crush` + `.crush.output`

**Interfaces:**
- Consumes: `TypeEnv` (Task 2), `as_declaration`/`DeclarationKind` (Task 3).
- Produces: `pub fn validate(jobs: Vec<Job>, env: &Scope, is_module_root: bool) -> CrushResult<Vec<Job>>` — the pass's one public entry point, called from `source()`. On success returns `Ok(jobs)` unchanged (this task does no rewriting yet — that's Task 7); on failure, every collected problem formatted together (first 20 in full, then a count of the rest) as a single `CrushError`.

- [ ] **Step 1: Hook a no-op `validate()` into `source()` and verify zero regressions**

Write `validate()` as `pub fn validate(jobs: Vec<Job>, _env: &Scope, _is_module_root: bool) -> CrushResult<Vec<Job>> { Ok(jobs) }` for now. Wire it into `source()` (`src/lang/execute.rs`) right after `parser().parse(...)` returns, before the execution loop — the loop now iterates the jobs `validate()` returned, not the ones `parse()` returned directly. Add `is_module_root: bool` to `file()`/`string()`/`source()`'s own signatures, updating every existing call site (including the one in `modules.rs:77`, which passes `true`; every other caller passes `false`).

Run: `cargo test` (the project's full existing suite)
Expected: PASS, unchanged from before this step — this is the "zero regressions" checkpoint for the Review Focus item on zero-error behavior being unaffected, before any real checking logic exists to possibly regress it.

- [ ] **Step 2: Write the failing tests for real top-level checks**

```
# tests/validate_unknown_command.crush
totally_bogus_command_name_nobody_has 1 2 3
```
No `.crush.output` — an uncaught validation error already exits nonzero on its own, per this repo's testing convention.

```
# tests/validate_type_changing_reassignment.crush
$x := 5
$x = "hello"
```

```
# tests/validate_eval_builtin_is_checked.crush
eval "totally_bogus_command_name_nobody_has 1 2"
```

```
# tests/validate_sequential_failure_does_not_corrupt_scope.crush
$x := 5
try {
    eval "totally_bogus_command_name_nobody_has"
}
echo $x
```
```
# tests/validate_sequential_failure_does_not_corrupt_scope.crush.output
5
```
(Proves a validation failure inside a `try`'d nested `eval` is caught cleanly as an ordinary error, and the outer scope/`$x` are completely unaffected afterward — pins the Review Focus item on sequential execution not corrupting shared scope.)

```
# tests/validate_multi_error_report.crush
$msg := ""
try {
    eval "totally_bogus_command_name_one\ntotally_bogus_command_name_two"
} catch { |$e|
    $msg = $e.message
}
assert ($(like $msg $($glob.new "*totally_bogus_command_name_one*")))
assert ($(like $msg $($glob.new "*totally_bogus_command_name_two*")))
```
No `.crush.output` needed — the two `assert`s are the whole point, per this project's established pattern for a case where the error *message itself* matters (see `CLAUDE.md`'s own guidance on exactly this `try`/`catch` idiom).

- [ ] **Step 3: Run tests to verify they fail**

Run: `cargo build && cargo test --test system -- validate_unknown_command validate_type_changing_reassignment validate_eval_builtin_is_checked validate_sequential_failure_does_not_corrupt_scope validate_multi_error_report`
Expected: all FAIL (every script currently runs to completion instead of being refused).

- [ ] **Step 4: Implement top-level command resolution and type-locking in `validate()`**

Walk `jobs` top-level only for now (no closure recursion — that's Task 6): a fresh `TypeEnv`; for each `Job`, for each `CommandInvocation` in `Job::commands()`, in order:
- Call `as_declaration` (Task 3). If `Let`: for each `(name, value_def)` pair, infer `value_def`'s static type (a literal's embedded `Value::value_type()`; a bareword already resolved via this same `TypeEnv`/`env` fallback below; `None` if not staticlly knowable) and `TypeEnv::declare` it. If `LetDestructure`: its names all share *one* `ValueDefinition` being split apart at runtime — determining each individual name's own type from that would need real value-flow analysis, out of scope per the spec's own non-goals, so every name is simply `TypeEnv::declare`d with `None` (locally bound, type unknown) — this still correctly prevents a later, same-named namespace reference from being wrongly early-bound, which is the part that actually matters; it just isn't type-checked further, consistent with "unknown types are never a false positive" elsewhere in this design. If `Set`: for each `(name, value_def)` pair, `TypeEnv::lookup` the name; if `Some(Some(existing_ty))` and the RHS's own type is knowable and different, collect an error (same message shape as `Scope::set`'s own runtime check, `src/lang/state/scope.rs:922`). If `SetDestructure`: the same reasoning as `LetDestructure` applies — the shared value's type can't be attributed to individual names, so no type-lock check is possible here; still confirm each name is already in the tracker (from an earlier `Let`/`LetDestructure`) rather than silently skipping unresolved names.
- Otherwise, resolve `invocation.command()` by its `ValueDefinition` shape:
  - `Identifier` (a bareword): check `TypeEnv::lookup` first, falling back to `env.get(name)` directly (**not** `resolve_through_namespace` — deliberately more eager, per the spec's own reasoning) when the tracker has nothing, falling back further to `resolve_external_command`/`is_runnable_as_command` (`$PATH`) before concluding it's genuinely unresolved and collecting an error.
  - `GetAttr(parent, name)`: first resolve `parent`'s own static `ValueType` (recursively — a literal's embedded type, a `TypeEnv`-known variable, or a prior `GetAttr`'s own resolved method's return type); if known, look up `name` in that type's own method table via `ValueTypeExt::fields()` (`src/lang/value/value_type.rs:49` — already `pub`, no visibility change needed); if `parent`'s type isn't statically known, leave this reference unchecked, not flagged. This is what resolves `__add__` for `3 + 4s` and every other operator/method call — needed here, not deferred to Task 5, since Task 5's argument checks have nothing to check arguments *against* until a method is actually resolved.
- This resolution is recursive and stateless, not a cache keyed by `CommandInvocation` identity: resolving a `GetAttr(parent, name)`'s own type means first resolving `parent`'s type the same way (if `parent` is itself a `GetAttr`/nested call, that recurses further; if it's a literal or a `TypeEnv`-known variable, that's the base case). No separate store is needed — each `ValueDefinition` already carries enough structure to re-derive its type on demand wherever it's consulted (argument-type checks, pipe-type checks, a further `GetAttr`).
- Collect every error into a `Vec` rather than stopping at the first; return `Ok(jobs)` if empty, else format and return `Err(..)` (first 20 in full, `"...and N more errors"` beyond that).

- [ ] **Step 5: Run tests to verify they pass**

Run: `cargo build && cargo test --test system`
Expected: PASS, including every pre-existing system test (confirms top-level-only checking doesn't yet see into closures and so can't false-positive on anything that relies on them).

- [ ] **Step 6: Commit**

```bash
git add src/lang/validate/mod.rs src/lang/execute.rs src/lang/modules.rs tests/validate_*.crush*
git commit -m "feat: validate top-level command resolution and variable type-locking before execution"
```

---

## Task 5: Argument and pipe validation

**Files:**
- Create: `src/lang/validate/checks.rs`
- Modify: `src/lang/validate/mod.rs` — call into `checks.rs` for each resolved `CommandInvocation`.
- Test: `tests/validate_wrong_argument_type.crush`
- Test: `tests/validate_operator_type_mismatch.crush`
- Test: `tests/validate_pipe_type_mismatch.crush`
- Test: `tests/validate_unknown_typed_pipe_input_not_flagged.crush` + `.crush.output`
- Test: `tests/validate_unknown_named_argument.crush`

**Interfaces:**
- Consumes: resolved commands from Task 4's walk.
- Produces: `fn to_validation_argument(arg: &ArgumentDefinition, type_env: &TypeEnv, env: &Scope) -> ValidationArgument` (the `ArgumentDefinition -> ValidationArgument` conversion the spec calls for); `fn check_arguments(cmd: &Command, args: &[ArgumentDefinition], ..) -> Vec<ValidationError>`; `fn check_pipe(job: &Job, ..) -> Vec<ValidationError>`.

- [ ] **Step 1: Write the failing tests**

```
# tests/validate_wrong_argument_type.crush
sleep ..
```
```
# tests/validate_operator_type_mismatch.crush
echo (3 + 4s)
```
```
# tests/validate_pipe_type_mismatch.crush
3 | sort
```
```
# tests/validate_unknown_named_argument.crush
sleep nonexistent_argument_name=5
```
```
# tests/validate_unknown_typed_pipe_input_not_flagged.crush
$process := {|$data| $data | count}
echo ($process($(files)))
```
```
# tests/validate_unknown_typed_pipe_input_not_flagged.crush.output
28
```
(Replaces an earlier draft's attempt at this case, which piped an *external* command into
`head` — verified live that this already fails at runtime today for an unrelated reason
(an external command's output is a `binary_stream`, which genuinely isn't stream-shaped,
so that combination is a real error, not a false-positive case at all). The real "don't
flag an unknown type" case is a closure parameter with no type annotation — `$data`'s
static type is genuinely unknowable here, so `$data | count` must not be flagged;
`28` is this repo's own file count at the time this was verified, so confirm the real
count in the test environment when adding the golden output rather than assuming `28`.)

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo build && cargo test --test system -- validate_wrong_argument_type validate_operator_type_mismatch validate_pipe_type_mismatch validate_unknown_named_argument validate_unknown_typed_pipe_input_not_flagged`
Expected: the first four FAIL (currently run to completion or fail only at runtime); the unknown-typed-pipe-input one currently PASSES already (nothing new should break it) — confirm it still passes once this task's new checks are live, not before.

- [ ] **Step 3: Implement `to_validation_argument`, `check_arguments`, `check_pipe`**

`to_validation_argument`: match on the argument's `ValueDefinition` — `Value(v, _)` → `ArgumentValue::Value(v.clone())`; a resolved bareword/`GetAttr` with a known `ValueType` (via `TypeEnv`/the type-locking machinery) → `ArgumentValue::Type(t)`; anything not staticlly resolvable → `ArgumentValue::Unknown`.

`check_arguments`: against `cmd.completion_data()`, exactly as the spec's "Argument validation" section describes (unknown named argument; missing required parameter, excluding a spread/variadic-only parameter from "required"; a knowable argument type mismatched against `Parameter.value_type`; too many/too few positional arguments, accounting for spread/variadic).

`check_pipe`: for each `Job`, walk `Job::commands()` in order, computing `PipeInputType::None` for the first stage and the previous stage's resolved output for each later one, calling `dynamic_output()` (via the `to_validation_argument`-converted args) if present, else falling back to `output_type()` — mirroring `src/util/highlight.rs`'s `finalize_command`/`resolve_output` exactly (read that function first).

Wire both into `validate()`'s per-`CommandInvocation`/per-`Job` walk from Task 4.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo build && cargo test --test system`
Expected: PASS, full suite.

- [ ] **Step 5: Commit**

```bash
git add src/lang/validate/mod.rs src/lang/validate/checks.rs tests/validate_*.crush*
git commit -m "feat: validate argument types/names/counts and pipe type compatibility"
```

---

## Task 6: Closure/substitution recursion, two-tier visibility, and the match/for/where carve-outs

**Files:**
- Modify: `src/lang/validate/mod.rs` — the walk now recurses into `ValueDefinition::ClosureDefinition`/`JobListDefinition`/`JobDefinition` wherever they appear as an argument.
- Test: `tests/validate_closure_body_checked_without_calling.crush`
- Test: `tests/validate_match_arms_not_flagged.crush` + `.crush.output`
- Test: `tests/validate_for_loop_variable_not_flagged.crush` + `.crush.output`
- Test: `tests/validate_where_column_bindings_not_flagged.crush` + `.crush.output`
- Test: `tests/validate_sibling_closures_call_each_other.crush` + `.crush.output`
- Test: `tests/validate_inline_body_uses_strict_order.crush`
- Test: `tests/validate_substitution_argument_checked.crush`

**Interfaces:**
- Consumes: `TypeEnv::enter_strict_child`/`enter_strict_child_with`/`enter_collected_child`/`exit_child` (Task 2); `as_declaration` (Task 3).
- Produces: the walk itself is extended, not a new public interface — later tasks (7, 8) call the same `validate()` entry point.

**Required refactor before adding recursion:** Task 4 built the per-`Job`/per-`CommandInvocation` walk (declaration handling, command resolution, and — after Task 5 — argument/pipe checks) as a flat, top-level-only loop over `jobs: &[Job]`. Recursing into a closure/substitution body means walking *another* job list with the same logic, so extract that loop body into one function taking a `&mut TypeEnv` and a job list (its exact signature is this task's own call), called once for the top level and again, recursively, for each closure/substitution body encountered. Do not duplicate the per-`CommandInvocation` logic inline for the recursive case — that would let the two copies drift out of sync as later tasks (7, 8) extend it.

- [ ] **Step 1: Write the failing tests for plain recursion (no carve-outs yet)**

```
# tests/validate_closure_body_checked_without_calling.crush
$f := {|| (3 + 4s)}
echo "the closure above is never called, but should still be rejected at validation time"
```
(Verified live against the current, un-patched binary: today this prints the `echo` line and exits 0 — the closure is never called, so nothing inside it ever runs or errors. That's the "before" behavior Step 2 should observe; after this task, the `echo` must not print at all.)

```
# tests/validate_substitution_argument_checked.crush
echo (3 + 4s)
```
(Already added in Task 5 for a different reason — confirms a *substitution*-as-argument, not just a closure, is walked; if Task 5's version already covers this, skip re-adding it and just note the overlap.)

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo build && cargo test --test system -- validate_closure_body_checked_without_calling`
Expected: FAIL (the closure's body is never looked at yet, so this currently runs without error — nothing calls `$f`, so there's nothing to even fail at runtime).

- [ ] **Step 3: Implement plain closure/substitution recursion**

When an argument's `ValueDefinition` is `ClosureDefinition { jobs, signature, .. }`: recurse into `jobs` as its own job list, using `TypeEnv::enter_strict_child` by default (the "inline" case — see Step 5 below for when this becomes `enter_collected_child` instead) seeded with whatever `signature`'s parameter type annotations resolve to via `resolve_through_namespace` (a type annotation like `$integer` is itself a `ValueDefinition` naming a `Value::Type`). When it's `JobListDefinition(jobs, _)`/`JobDefinition(job)`: recurse the same way, but in the *same* frame as the enclosing context (no `enter_strict_child`/`enter_collected_child` call at all — a substitution introduces no new bindings).

- [ ] **Step 4: Run tests to verify they pass, then write the match carve-out's failing test**

Run: `cargo build && cargo test --test system -- validate_closure_body_checked_without_calling validate_substitution_argument_checked`
Expected: PASS.

```
# tests/validate_match_arms_not_flagged.crush
$x := 2
$result := $(match $x {
    case 1 {"one"}
    case 2 {"two"}
    default {"other"}
})
echo $result
```
```
# tests/validate_match_arms_not_flagged.crush.output
two
```

- [ ] **Step 5: Run it to verify it fails, then implement the `match` carve-out**

Run: `cargo build && cargo test --test system -- validate_match_arms_not_flagged`
Expected: FAIL — `case`/`default` get walked as ordinary command-position barewords by the plain recursion from Step 3, and are reported as unresolved.

Read `src/builtins/control/match.rs` to confirm exactly how it reads each arm's keyword off the raw AST. When recursing into a `ClosureDefinition` that is itself an argument of a `CommandInvocation` whose `as_declaration`/command resolution identifies it as `global.control.match`: skip bareword-as-command resolution for the keyword position specifically (the very first token position of each arm), walking the rest of each arm (its value expression, its body) normally.

Run: `cargo build && cargo test --test system -- validate_match_arms_not_flagged`
Expected: PASS.

- [ ] **Step 6: Write the for/where carve-out tests, verify they fail, implement**

```
# tests/validate_for_loop_variable_not_flagged.crush
$total := 0
for i=$(seq 1 4) {
    $total = ($total + $i)
}
echo $total
```
```
# tests/validate_for_loop_variable_not_flagged.crush.output
6
```
(Verified live against the current binary — `seq`'s upper bound is exclusive, so `seq 1 4` is 1+2+3=6; the named-argument loop variable is written bareword, `i=`, not `$i =`, in command mode — confirmed against `tests/expr_mode_for.crush`'s own comment, which notes the `$i =` form is specifically the *expression*-mode equivalent.)

```
# tests/validate_where_column_bindings_not_flagged.crush
$result := $(files | where {($size > 0)} | count)
echo $result
```
(Verified live — `where`'s column bindings are referenced *with* a `$` sigil, like any
other variable, not bareword like `for`'s loop variable; confirmed against this repo's
own existing `where` usages, e.g. `tests/fg_resumes_paused_job.crush`'s `where {($id ==
$job_id)}`. `size` is confirmed one of `files`'s real columns by running `files` directly.)

Run both, expect FAIL (both `$i` and the column binding are currently walked as ordinary identifiers/unresolved barewords by the plain recursion).

Confirm `for`'s own command path (`global.control.for`, per the spec) and `where`'s (`global.stream.where`, per the spec — confirm against the real declaration, as the spec itself flags as unverified) by reading their source files. Implement both carve-outs: when recursing into `for`'s `body` argument, call `TypeEnv::enter_strict_child_with` seeded with `(loop_variable_name, None)` (the name comes from reading `for`'s own named argument's *name* off `invocation.arguments()`, not its value); when recursing into `where`'s condition closure, if the pipe input's column types are statically known (`PipeInputType::Known` of a `Table`/`TableInputStream`/`TableOutputStream`), seed with `(column_name, Some(column_type))` per column; if the pipe input type isn't statically known, seed with nothing and let every bareword inside stay unchecked (not flagged) per this pass's general unknown-type rule.

Run both tests again, expect PASS.

- [ ] **Step 7: Write the order-independence and strict-order tests, verify, implement**

```
# tests/validate_sibling_closures_call_each_other.crush
$greet := {|$name| $farewell $name}
$farewell := {|$x| "hello, {}!".format $x}
echo ($greet("world"))
```
```
# tests/validate_sibling_closures_call_each_other.crush.output
hello, world!
```
`$greet` (declared first) calls `$farewell` (declared after it, same top-level scope) — proving `$farewell` is visible to `$greet`'s body despite the declaration order. (Verified live: the call must be parenthesized, `$greet("world")`, not `$greet "world"` — bareword-style space-separated arguments are command-mode-only syntax, invalid inside the expression-mode `(...)` this is written in.)

```
# tests/validate_inline_body_uses_strict_order.crush
echo "this line must never print, once this task is done"
if (1 == 1) {
    echo $not_yet_declared
}
$not_yet_declared := 5
```
No `.crush.output` — this must be *rejected before anything runs*, including the leading
`echo`, proving (a) the inline `if` body does **not** get the order-independent
treatment (if it wrongly did, this would resolve fine, since `$not_yet_declared` is
declared somewhere at the same enclosing level — just too late for an inline body that
runs immediately) and (b) the whole-file-all-or-nothing rule (the leading `echo` must not
print either). Verified live against the current, un-patched binary: today this script
already fails, but only at runtime, inside the `if` body — `Unknown variable
not_yet_declared` — *after* the leading `echo` has already printed. That's the "before"
behavior this task changes: once implemented, the `echo` must not print at all.

Run both; expect the first to currently PASS already by coincidence (plain recursion might resolve this correctly or not depending on Step 3's exact frame choice) or FAIL, and the second to currently print its leading `echo` and then fail only at runtime (not rejected up front) before this step's fix.

Implement: when a `ClosureDefinition` is the value of a `CommandInvocation` resolving to `global.var.let`/`global.var.set` (via `as_declaration`), its enclosing level's own declarations must first be collected (one level, not recursing into further such closures at the collection step — a simple scan of the enclosing `Vec<Job>`'s top-level `CommandInvocation`s for `Let`/`LetDestructure` targets and their types) and passed to `TypeEnv::enter_collected_child` before walking its body. Every other `ClosureDefinition` (an inline `if`/`while`/`for`/`match`/`try` body, or a closure passed directly as an argument to anything else) keeps using `enter_strict_child`/`enter_strict_child_with` from Step 3/6 — no change needed there, this step only adds the one new, narrower case.

Run both tests again; expect PASS for the sibling-closures test and a clean rejection (nonzero exit) for the strict-order test.

- [ ] **Step 8: Run the full suite**

Run: `cargo build && cargo test`
Expected: PASS, full suite — confirms the carve-outs and recursion don't regress anything already exercising `match`/`for`/`where`/closures elsewhere in the existing test corpus.

- [ ] **Step 9: Commit**

```bash
git add src/lang/validate/mod.rs tests/validate_*.crush*
git commit -m "feat: validate closure/substitution bodies, with match/for/where carve-outs and two-tier visibility"
```

---

## Task 7: Permanent early-binding rewrite

**Files:**
- Create: `src/lang/validate/rewrite.rs`
- Modify: `src/lang/validate/mod.rs` — `validate()` now actually returns a rewritten `Vec<Job>` when applicable, not always the input unchanged.
- Test: `tests/validate_early_binding_is_permanent.crush` + `.crush.output`
- Test: `tests/validate_namespace_shadow_detected_at_compile.crush` + `.crush.output`
- Test: `tests/validate_mutable_variable_is_not_frozen.crush` + `.crush.output`

**Interfaces:**
- Consumes: `Scope::get_with_read_only_origin` (Task 1); `TypeEnv` lookups (Task 2, for shadow detection).
- Produces: the rewrite is internal to `validate()`'s walk — no new public interface beyond `validate()` itself now genuinely using its `Vec<Job>` return value.

**Required refactor:** the recursive per-job-list function Task 6 extracted was read-only (it only ever collected errors as a side effect). This task needs it to also *produce* a (possibly rewritten) job list — change its return type to carry both the collected errors and the resulting `Vec<Job>` (rewritten in place where a namespace lookup got baked in, otherwise identical to its input), and thread that return value back up through every recursive call site Task 6 built (a closure's rewritten body becomes its `ClosureDefinition`'s new `jobs`, reconstructed via struct-update; a substitution's rewritten body becomes its `JobListDefinition`/`JobDefinition`'s new contents) so the top-level call's returned `Vec<Job>` is what `validate()` ultimately hands back to `source()`.

**Important, found while writing this plan, not assumed going in:** within *one* compiled
unit, shadow detection now uses the exact same order-independent-for-name-bound-closures
rule as sibling-closure visibility (Task 6) — so `$print_files := {|| files}` followed, in
the *same file*, by `$files := "..."`, no longer demonstrates early-binding at all: the
shared tracker already sees `$files` as a local shadow regardless of which is declared
first, so `files` resolves to the local variable either way, both before and after this
task. The spec itself originally used that exact example and has been corrected
accordingly (see its "Permanent early-binding" section). Early-binding's real, remaining
value is specifically when a shadow is introduced by a *separately compiled* unit — a
different interactive line, or a different `eval` call — which this compiled unit's own
tracker has no way to see ahead of time. All three tests below are therefore multi-line,
using this project's existing PTY test harness (`tests/pty_test_helpers.crush` and the
`pty_*.crush` convention — read an existing one first for the exact pattern) to submit
genuinely separate lines to one interactive session, rather than plain single-file
`.crush` scripts.

- [ ] **Step 1: Write the failing tests**

`tests/validate_early_binding_is_permanent.crush` (PTY-driven): submit, as three separate
lines:
1. `$print_files := {|| files}` — validated/compiled with nothing else in scope yet.
2. `$files := "oops, not a namespace member anymore"` — a separate, later-compiled unit.
3. `echo ($print_files() | count)` — confirm calling it still produces a real,
   stream-shaped result from `$fs.files` (pipeable into `count`), never attempting to
   invoke the string from line 2 as a command.

`tests/validate_namespace_shadow_detected_at_compile.crush` (plain, single-file — this one
*is* still a same-file case, confirming ordinary shadowing, not early-binding specifically):
```
$files := {|| "shadowed"}
echo ($files())
```
```
# tests/validate_namespace_shadow_detected_at_compile.crush.output
shadowed
```

`tests/validate_mutable_variable_is_not_frozen.crush` (PTY-driven): submit, as two separate
lines:
1. `$counter := 1`
2. `$later := {|| counter}; $counter = 2; echo ($later())`

Line 2's own validate() pass has no local declaration of `counter` in its own text, so it
can only resolve it through the `env` fallback — if the read-only gate is missing or
wrong, that lookup could get permanently baked in at whatever value `counter` held at
*that* validate() call (1, since line 1 already ran); if it's correct, `counter` stays an
ordinary, dynamically-resolved reference and line 2 prints `2` (the reassignment earlier
in the same line, before the closure is called). Pin the PTY session's observed output
for line 2 to `2`.

- [ ] **Step 2: Run tests to verify current (pre-fix) behavior**

Run: `cargo build && cargo test --test system -- validate_early_binding_is_permanent validate_namespace_shadow_detected_at_compile validate_mutable_variable_is_not_frozen`
Expected: `validate_namespace_shadow_detected_at_compile` and `validate_mutable_variable_is_not_frozen` already PASS (ordinary dynamic resolution happens to already give the right answer for these two cases even without this task's rewrite). `validate_early_binding_is_permanent` is the one this task actually changes — confirm what it currently does before writing the implementation (likely: line 3's `$print_files()` call dynamically re-resolves `files` at call time, finds line 2's `$files` string instead of `$fs.files`, and errors trying to invoke a string as a command instead of piping a real stream into `count`), so the "before" behavior is observed, not assumed.

- [ ] **Step 3: Implement the rewrite**

First, confirm `ValueDefinition::ClosureDefinition`'s fields (`name`, `signature`, `jobs`, `source`) are genuinely public — try the struct-update syntax below in a scratch snippet inside `src/lang/validate/rewrite.rs` and let the compiler confirm; if any field turns out not to be public, that's a one-line visibility fix in `src/lang/value/value_definition.rs`, not a design change.

In the same walk from Tasks 4-6, whenever a bareword/`GetAttr` reference's `TypeEnv` lookup finds nothing locally bound (so it would otherwise fall through to `env`/`resolve_through_namespace`): call `Scope::get_with_read_only_origin` (Task 1); if it reports `(value, true)` (read-only origin), replace that `ValueDefinition::Identifier`/`GetAttr` node with `ValueDefinition::Value(value, source)` in the tree being built, reconstructing the enclosing `CommandInvocation`/`Job`/`ClosureDefinition` via their existing public constructors (`CommandInvocation::new`, `Job::new`, `ClosureDefinition { .., jobs: new_jobs }` struct-update) so the change propagates back up to what `validate()` ultimately returns. If it reports `(value, false)` (writable origin) or `None`, leave the node untouched — it stays an ordinary, dynamically-resolved reference, exactly as it behaves today.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo build && cargo test --test system -- validate_early_binding_is_permanent validate_namespace_shadow_detected_at_compile validate_mutable_variable_is_not_frozen`
Expected: PASS, all three (confirm `validate_early_binding_is_permanent`'s behavior actually changed from Step 2's "before" observation to the fixed, baked-in behavior).

- [ ] **Step 5: Run the full suite**

Run: `cargo build && cargo test`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git add src/lang/validate/mod.rs src/lang/validate/rewrite.rs tests/validate_*.crush*
git commit -m "feat: permanently bake in namespace lookups resolved at validation time"
```

---

## Task 8: Module root-level restriction

**Files:**
- Create: `src/lang/validate/module_root.rs`
- Modify: `src/lang/validate/mod.rs` — when `is_module_root` is true, call this check against the top-level `Vec<Job>` before anything else.
- Test: `tests/validate_module_root_requires_declarations.crush` (or a Rust unit test if no test infrastructure for loading a module from a controlled directory already exists — see Step 1)

**Interfaces:**
- Consumes: `as_declaration`/`DeclarationKind` (Task 3).
- Produces: `fn check_module_root(jobs: &[Job]) -> Vec<ValidationError>` — called by `validate()` only when `is_module_root` is true.

- [ ] **Step 1: Determine the test mechanism**

Search `tests/` and `src/lang/modules.rs`'s own existing tests (if any) for how module loading is already tested, or whether it's tested at all today. If there's an existing pattern for pointing the module loader at a controlled temp directory (e.g. an env var override, mirroring the `PathGuard`-style `$PATH` override already used in `src/util/highlight.rs`'s own tests), use it for an end-to-end `.crush`-style test. If there is no such existing mechanism and building one is more than this task should take on, write Rust `#[test]`s in `module_root.rs` that call `check_module_root`/`validate(..., is_module_root: true)` directly against a `Vec<Job>` compiled from a source snippet (the same helper pattern as Task 3's tests) — this proves the *rule's* correctness without needing the real module-loading filesystem machinery, and is an acceptable substitute if the end-to-end path isn't already easy to reach.

- [ ] **Step 2: Write the failing tests**

Whichever mechanism Step 1 settled on, cover (every snippet below verified live against
the current binary for syntax validity, since destructuring assignment in particular
turned out not to match its own doc comment's example — see the note after):
- `$x := 5` alone at root — accepted.
- A directly-written `$var.let x=5` at root — accepted (exercises Task 3's fix for this exact gap).
- `[$a $b] := $($list.of 1 2)` at root — accepted.
- `$var.use $fs` at root — accepted.
- `$cfg := $(seq 1 4 | count)` — a computed value via a *nested* pipeline inside the declaration's own value argument — accepted (this is the normal, expected shape for "compute, then declare"; `var.let`/etc. never read their own pipe input at all — confirmed in `var.rs`, `r#let`'s body never calls `context.input_stream()` — so there is no real, sensible case of an *outer* pipe feeding into `var.let`, only this nested-substitution form).
- `echo "side effect"` alone at root — rejected.
- `if (1 == 1) { $x := 5 }` at root — rejected (confirms the deliberately strict reading: control flow wrapping a declaration is not exempted).
- `$x := $(if (1 == 1) {5} else {10})` at root — accepted (confirms the suggested escape hatch for conditional exports actually works).

**Note:** `var.rs`'s own doc comment for `let_destructure` gives the example
`[$a, $b] := [1, 2]` (comma-separated, bracket-literal value) — this does not actually
parse; list literals (`[...]` as a value) are expression-mode-only syntax, invalid bare
at a module's top level (command mode). The real, working form — confirmed against
`tests/destructure.crush`, this repo's own existing test for the feature — is
space-separated names, `[$a $b]`, with the value built via a substitution,
`$($list.of 1 2)`, not a bare list literal. Use the real form, not the doc comment's.

- [ ] **Step 3: Run tests to verify they fail**

Run whatever command Step 1's mechanism implies (`cargo test --bin crush validate::module_root::tests` for the unit-test path, or the usual `cargo test --test system -- <name>` for an end-to-end path).
Expected: FAIL — `check_module_root` not defined/not wired in.

- [ ] **Step 4: Implement `check_module_root`**

For each top-level `Job` in `jobs`: take its *last* `CommandInvocation` (`Job::commands()`'s last element) and call `as_declaration` on it; if `None`, collect an error for that job's `Source`/location. `validate()` calls this only when `is_module_root` is true, before (or alongside — order doesn't matter, since this check doesn't depend on the rest of the walk) the other checks.

- [ ] **Step 5: Run tests to verify they pass**

Same command as Step 3.
Expected: PASS.

- [ ] **Step 6: Run the full suite**

Run: `cargo build && cargo test`
Expected: PASS.

- [ ] **Step 7: Commit**

```bash
git add src/lang/validate/mod.rs src/lang/validate/module_root.rs tests/validate_*.crush*
git commit -m "feat: restrict a module's root level to declarations only"
```

---

## Task 9: Regenerate docs and final whole-feature pass

**Files:**
- Modify: `docs/builtins.html` (regenerate, per this repo's own `CLAUDE.md` instructions, if any builtin's help text changed — `resolve_through_namespace`'s visibility bump and the new `Scope` method don't add user-visible builtins, so this is likely a no-op, but confirm).

- [ ] **Step 1: Run the full test suite one final time**

Run: `cargo build && cargo test`
Expected: PASS — every unit test and every `tests/*.crush` golden test, including all `validate_*` tests added across Tasks 4-8 and the pre-existing corpus.

- [ ] **Step 2: Manually re-verify every example from the design document**

Using `./target/debug/crush`, confirm live: `3 + 4s`, `sleep ..`, and `3 | sort` are all refused before producing any output; a type-changing `=` is refused; a closure with a static error in its body is refused without ever being called; `match`/`for`/`where` still work normally in ordinary use.

- [ ] **Step 3: Commit (only if Step 1 regenerated `docs/builtins.html`)**

```bash
git add docs/builtins.html
git commit -m "docs: regenerate builtins reference"
```
