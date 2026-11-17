# Static validation pass — design

## Intent and why

Crush is a dynamically typed language, but the long-standing design goal (deprioritized
early in the language's life, not a new direction) is to make it fail as early and as
predictably as a statically typed, compiled language would, wherever that's actually
possible, without giving up the convenience of dynamic typing where it isn't.

Right now, almost everything is caught at the moment it actually executes. A typo'd
command name three lines into a ten-line script lets the first two lines run before it's
discovered. `3 + 4s` (adding an Integer and a Duration) or `sleep ..` (passing a
parent-directory file literal where a Duration/Integer is expected) both fail — but only
once that exact line is reached, potentially after other statements have already had
real side effects.

This project adds a validation pass that runs after a line or file is fully parsed and
compiled, but before any of it executes. It checks everything that's knowable without
running the program, and refuses to run any of it at all if it finds a problem —
collecting every problem it can find, not just the first.

## Goals

- Move command-name resolution, argument-shape/type checking, and pipe-type-compatibility
  checking from "discovered at the moment that line executes" to "checked before anything
  in this file/line executes at all."
- Enforce, statically, the same "a variable's type can't change after its first
  declaration" rule the runtime already enforces dynamically (`Scope::set`,
  `src/lang/state/scope.rs:900`, checked at line 922) — so a type-changing `=` is caught
  before running, not only if and when that line is actually reached.
- Validate closure bodies as part of validating the file they're defined in, not only
  once (if ever) they happen to be called.
- When validation fails, run nothing from that file/line, and report every problem found,
  not just the first.
- Make namespace-lookup resolution permanent at compile time, as a documented language
  guarantee: once compiled, an already-resolved reference can never be changed by
  something unrelated declared elsewhere at runtime, later.
- Restrict a module's own root level to declarations only, since a module's whole purpose
  is to produce exports and nothing else happening there serves one.

## Non-goals / anti-goals

- **Not** a type-inference engine for arbitrary control flow. A variable's type is
  whatever its own `:=` initializer statically resolves to; the pass does not try to
  merge/widen types across branches, loops, or reassignment-in-a-loop. A variable whose
  initializer isn't staticlly knowable (e.g. the result of a call with `Unknown`/dynamic
  output) is simply not type-checked further — never a false positive, just reduced
  coverage.
- **Not** a replacement for runtime checks. The `#[signature(...)]`-generated argument
  parser, `Scope::set`'s type-lock check, and every command's own runtime validation stay
  exactly as they are — they're the backstop for everything this pass can't see
  statically (a value arriving through a variable of unknown type, a value from an
  external process, etc.).
- **Not** shared code with `src/util/highlight.rs`. That module approximates similar
  checks on a raw token stream specifically so it can give live feedback on a line that's
  still being typed, half-finished. This pass only ever looks at a complete, successfully
  parsed-and-compiled unit. Keeping them separate was a deliberate call in this project's
  brainstorming conversation: unifying them risks the highlighter either missing real
  errors or showing confusing "errors" on a half-typed line, and that risk was judged not
  worth taking on. The two will necessarily look similar in places (both ultimately lean
  on `OutputType`/`PipeInputType`/`dynamic_output`/`completion_data`) without literally
  sharing an implementation.
- **Not** a plugin/extensible-check framework. This is one cohesive pass; if it grows
  unwieldy later, that's a refactor for then, not a speculative abstraction now.
- Does not touch `src/lang/execute.rs`'s `pup()` path (used by `sudo`/`$remote.exec` to
  run an already-compiled, serialized closure sent from elsewhere) — there's nothing to
  parse there, so there's nothing for this pass to validate. That closure was (or wasn't)
  validated wherever it was originally compiled.

## Constraints

- Must run inside `src/lang/execute.rs`'s `source()` function (confirmed single choke
  point: `file()` and `string()` — and so every caller, including the `eval`/`source`
  builtins — both funnel into it), between `global_state.parser().parse(...)` returning
  its `Vec<Job>` and the loop that runs each job. No restructuring of the parse/compile
  pipeline is needed or wanted.
- Must not change the type of anything the existing `#[signature(...)]` macro,
  `CrushCommand` trait, or `Scope` already expose — this pass is a new, additive
  consumer of that existing machinery (`Command::completion_data()`,
  `Command::dynamic_output()`/`output_type()`, `ValueType::fields()` for per-type method
  resolution), not a redesign of it.
- A validation failure must prevent *all* execution of the file/line it was found in,
  including statements before the problem (confirmed decision: whole-file, all-or-
  nothing, not per-statement).

## Design

### Where it hooks in

`source()` already does, in order: parse text into an AST, compile the AST into a
`Vec<Job>` (`src/lang/parser.rs:67-75`), *then* loop over that `Vec<Job>` running each
one. The new pass runs on the compiled `Vec<Job>` right after it comes back from
`parser().parse(...)`, before the execution loop starts. On failure, `source()` returns
that error immediately, exactly like any other `?` already does there; nothing runs.

Its signature is **not** a pure checker (`-> CrushResult<()>`) — see "Permanent
early-binding" below, which requires the pass to *rewrite* parts of the tree, not just
approve or reject it. Something closer to `validate(jobs: Vec<Job>, env: &Scope,
is_module_root: bool) -> CrushResult<Vec<Job>>`: takes ownership, returns the (possibly
rewritten) jobs to actually execute on success, or every collected error on failure.
`source()`'s execution loop runs the *returned* jobs, never the original ones it
compiled. `is_module_root` (name/shape left to the builder) is how `source()` learns
whether this particular call is loading a module — needed because `src/lang/modules.rs:
77` already calls `execute::file(&tmp, &my_path, &black_hole(), &my_global_state)` to
load a module's file through this exact same pipeline, into a temporary scope, and that
is the one call site that needs the module-root-declaration rule turned on; every other
caller of `file()`/`string()` (a plain script, an interactive line, `eval`) does not.

### What it walks

The *compiled* tree, not the pre-compile `Node` AST: `Job` → `CommandInvocation` →
`ArgumentDefinition` → `ValueDefinition`. This is deliberate — by the time a `Job` exists,
a literal argument's `Value` (and so its exact `ValueType`, parameterized types included —
e.g. `list<integer>` vs `list<string>` — included for free) is already embedded in
`ValueDefinition::Value(v, _)`; there's no need to re-derive anything the compiler already
resolved. `Job::commands() -> &[CommandInvocation]`,
`CommandInvocation::command() -> &ValueDefinition` and `.arguments() -> &[ArgumentDefinition]`
are the accessors to walk with (`src/lang/job.rs`, `src/lang/command_invocation.rs`).

Closures are part of this same walk, not a separate pass run later: a `ValueDefinition::
ClosureDefinition { jobs: Arc<[Job]>, signature, .. }` encountered anywhere (a command
argument, a pipe stage) has its `jobs` recursed into exactly like a top-level job list, in
a fresh child type-environment (see below) seeded with whatever its `signature`'s
parameter type annotations statically resolve to.

A substitution written as an argument — `echo (3+4s)` (plain `(...)`, expression mode) or
`echo $(ls)` (`$(...)`, command mode) — is a *different* case from a closure, and is also
in scope: it compiles to `ValueDefinition::JobListDefinition(Arc<[Job]>, Source)` or
`ValueDefinition::JobDefinition(Arc<Job>)` (`src/lang/value/value_definition.rs`), not
`ClosureDefinition`, so the closure-recursion rule above doesn't reach it on its own —
confirmed by a fresh builder-check against the real code, and a real gap in an earlier
draft of this document. Walking into one is the same idea as walking into a closure's
`jobs` (recurse into its `Job`/`Vec<Job>` exactly like a top-level job list), with one
difference: a substitution introduces no new scope or parameter bindings of its own, so
it's walked in the *same* type-environment frame as whatever it's embedded in, not a
fresh child frame the way a closure gets one.

### Resolving a command (or method) name

**Correction found by a fresh builder-check, not assumed going in:** resolving a bareword
command purely by looking it up in `env` (the real `Scope`) cannot work for anything this
same file/module declares itself. `source()`'s hook point runs this pass strictly between
`parser().parse(...)` returning and the execution loop that actually runs each job
(`src/lang/execute.rs:106-146`) — so at validation time, `env` reflects only whatever
existed *before* this file started loading; none of its own `:=` declarations have
landed in the real `Scope` yet, no matter their position in the text. Without accounting
for this, the ordinary pattern of declaring a helper closure and calling it elsewhere in
the same file — or two closures calling each other — would be flagged as an unknown
command, which would be a pervasive false positive, not an edge case.

So: for a bareword (`ValueDefinition::Identifier`) in command position, resolve it by
checking the *same lexical tracker* described under "Variable type-locking" above first
(a locally `:=`-declared name, subject to that section's order rules — strict order at
the top level, order-independent within a closure), and only fall back to looking it up
in `env` (the real `Scope` the file is being compiled/validated against, for anything
declared *before* this file/module started loading) when the tracker has nothing for
that name — the same direct lookup `src/util/highlight.rs` already does for live
highlighting. Checking `env` is deliberately *more eager* than `command_invocation.rs`'s
own `resolve_through_namespace`
(`src/lang/command_invocation.rs:68`, currently private — needs `pub(crate)`), which
refuses to resolve a plain global name like `ls` because it's bound in an ordinary,
reassignable scope and so isn't provably stable between compile time and eval time.
`resolve_through_namespace`'s stricter rule exists to keep `can_block` sound (wrongly
assuming non-blocking is a real correctness bug there); for *validation*, resolving the
name that exists *right now* and flagging a real problem with it is worth the accepted,
narrow edge case where a script deliberately reassigns a builtin's name between parsing
and running it — rare enough, and low-enough-stakes (a slightly stale error message, not
silent wrong behavior), to accept. `resolve_through_namespace` itself should still be
reused as-is for the one thing it's already sound for: resolving a `GetAttr` chain through
a read-only namespace (`$fs.create_directories`, and — important for this project — a
closure parameter's type annotation like `$integer`, which is itself a `ValueDefinition`
that has to be resolved to the `Value::Type` it names).

A `GetAttr(parent, name)` where `parent`'s static type is known (a literal, a variable
whose locked-in type is known, or a nested call whose own output type is known) resolves
the method the same way the real runtime does it (`Value::field`, `src/lang/value/mod.rs:
454`): look up `name` in that `ValueType`'s own method table, via the already-public
`ValueTypeExt::fields()` (`src/lang/value/value_type.rs:49`) — no `Value` instance needed,
just the `ValueType`. This is what makes `3 + 4s` validate-able at all: operators desugar
to method calls at compile time (confirmed in `src/lang/ast/mod.rs`'s `operator_function`/
`operator_method`), so `3 + 4s` is, by the time it's a `Job`, indistinguishable in shape
from `(3).__add__(4s)` — an ordinary `GetAttr`-resolved method call with one argument, the
same thing argument-type validation below already needs to handle for every other
command.

A name that resolves to nothing at all (not a known command, not a resolvable method on
a known type) is reported — but only after also trying the same fallback
`src/util/highlight.rs` itself falls back to (`highlight.rs:993-994`): a bareword not
found in `env` is not automatically unresolved, it's first tried against
`resolve_external_command`/`is_runnable_as_command`, since crush has no builtin `ls`,
`git`, `curl`, etc. at all — those only ever resolve via `$PATH`. Skipping this fallback
would flag nearly every ordinary shell-style line in existence as an unknown command;
this isn't an edge case, it's the common case for a huge fraction of real scripts.
A name whose receiver's type isn't statically known (most commonly: a variable with no
locked-in static type) is left unchecked, not flagged — consistent with the non-goals
above.

One further carve-out, found by checking `match`'s own implementation against this rule:
a `match` arm's keyword (`case`/`is`/`any`/`default`) compiles down to an ordinary
bareword `ValueDefinition::Identifier` sitting in command position of its own
`CommandInvocation`, inside the match's closure-like body — structurally
indistinguishable, to a generic walk, from a real command invocation. But
`src/builtins/control/match.rs` never resolves it as one; it reads that identifier
straight off the AST as a literal keyword by design (its own comment says so explicitly).
Resolving it as a command here would flag every `case`/`is`/`any`/`default` in every
`match` statement as unknown. The walk needs to recognize when the `ClosureDefinition`
it's about to recurse into is one of `match`'s own arm bodies (i.e., an argument of a
`CommandInvocation` that resolved to `global.control.match`) and skip bareword-as-command
resolution for that one keyword position specifically — the rest of the arm (its value
expression and its body) is walked normally.

A second, related carve-out: `for name=$stream { body }` and `where`'s own condition
closure both inject bindings into a body/condition's scope *dynamically*, at call time,
via a named argument — not through the closure's own `signature` parameters the walk
otherwise reads type annotations from. `for` always injects exactly one name (whatever
its own named argument was called); `where` injects one binding per column of its pipe
input. Per this project's decision, both are special-cased explicitly (confirmed `for`
and `where` are the only two builtins that do this): when recursing into the `body`
argument of a `CommandInvocation` resolved to `global.control.for`, the walk adds that
same named argument's *name* (not value) as a binding in the fresh child scope it creates
for that closure, with an unknown static type (its runtime value varies per iteration, so
nothing more specific can be said) — this is enough to stop it being wrongly treated as
an unshadowed namespace reference by the early-binding rule below, even without a static
type to check arguments against. For `where`'s condition closure (`global.stream.where`,
or wherever it's actually declared — confirm the exact path), the walk adds one binding
per column *when the pipe input's column types are statically known* (a `Known`
`Table`/`TableInputStream`/`TableOutputStream` type carries its column list and types for
free, so each binding gets a real, checkable static type this time, not just "unknown"
like `for`'s); when the pipe input's type isn't statically known, the condition closure's
body is walked leniently instead, with no column bindings assumed at all — consistent
with "unknown types are never a false positive, only reduced coverage" elsewhere in this
design.

### Argument validation

For a resolved command, check its arguments against `Command::completion_data() -> &[Parameter]`
(`src/lang/command/mod.rs`), the exact same metadata `src/util/highlight.rs` already
checks named arguments against:

- An unknown named argument (a name not present in `completion_data()`, and the command
  doesn't accept arbitrary ones) is reported.
- A required parameter (`Parameter.default.is_none()` — there's no separate `required`
  field, and this must exclude a spread/variadic-only parameter the same way the
  argument-count bullet below already has to, or an ordinary zero-arg call to a
  variadic-only command gets wrongly flagged as missing a required argument) with no
  corresponding argument supplied is reported.
- Where an argument's own static type is knowable (see above), compare it against the
  matching `Parameter.value_type`; a mismatch is reported. This is what catches `sleep ..`
  — `..` is a `File` literal, `sleep`'s parameter expects a `Duration`/`Integer`.
- Argument *count* for unnamed/positional arguments, likewise checked against how many
  positional parameters the signature declares (accounting for any spread/variadic
  parameter) — reported if there are provably too many or too few required ones.

`ArgumentDefinition` (what the real AST carries: `BaseArgument<ArgumentType,
ValueDefinition>`, `src/lang/argument.rs:80`) is a different shape from
`ValidationArgument` (`BaseArgument<Option<String>, ArgumentValue>`, used by
`dynamic_output` functions and built fresh by `highlight.rs` from token info, `src/lang/
argument.rs:154`). The validator needs its own small `ArgumentDefinition ->
ValidationArgument` conversion (name, and `ArgumentValue::Value`/`Type`/`Unknown` from
whatever's statically known about each argument's `ValueDefinition`) to call existing
`dynamic_output` functions — see pipe validation below, which needs this same conversion
for the exact same reason.

### Pipe validation

This turns out to need no new signature metadata at all. A command's existing,
already-shipped `output_type()`/`dynamic_output()` (`CrushCommand` trait,
`src/lang/command/mod.rs`) *already* encodes what it expects flowing in, for every
command that cares — confirmed directly in `sort`'s own `sort_dynamic_output`
(`src/builtins/stream/sort.rs`), which explicitly returns `command_error("Expected a
stream as input.")` for a non-stream `PipeInputType::Known`, or `PipeInputType::None`.
`output = Passthrough` on its own only describes "my output mirrors my input's shape";
it's each command's `dynamic_output` function that actually *rejects* an incompatible
input, and that's exactly the mechanism `src/util/highlight.rs`'s `finalize_command`/
`resolve_output` already drives off of for the same `3 | sort` case the highlighter
already flags.

So: for each stage in a `Job`'s pipeline (`Job::commands()`, consumed in order), compute
what flows into it — `PipeInputType::None` for the first stage, otherwise the previous
stage's resolved output — and feed it to the next stage's `dynamic_output()` if it has
one (falling back to `output_type()` otherwise), mirroring `highlight.rs::
finalize_command`/`resolve_output`'s existing logic exactly, just driven by real,
already-resolved types from the compiled `Job` instead of approximated ones from a token
stream. A stage whose own input/output can't be statically pinned down (an `Unknown`
anywhere upstream) simply can't rule anything out further downstream — not a false
positive, reduced coverage, same principle as everywhere else in this design.

### Variable type-locking

**Important correction from research, not assumed going in:** `$x := v` and `$x = v`
don't compile to a dedicated "Assignment" node surviving into the `Job` tree — by compile
time, *both* are an ordinary `CommandInvocation` calling a builtin (`global.var.let` for
`:=`, `global.var.set` for `=`) with one named argument, whose name is the target
variable and whose value is `v`'s own `ValueDefinition` (`Node::compile_standalone_
assignment`, `src/lang/ast/node.rs:410-500`). There is no separate node type to match on;
the validator recognizes an assignment by recognizing *which* command a `CommandInvocation`
resolved to.

The validator carries a type environment alongside its walk — conceptually mirroring the
real `Scope` chain it's validating against, but mapping names to statically-known
`ValueType`s instead of runtime `Value`s, and created/discarded at exactly the points a
real child `Scope` would be (entering a closure body, most notably — matching the
confirmed runtime behavior that a `:=` inside a closure shadows in its own child scope
and never touches an outer binding of the same name). This same tracker is shared, as one
piece of machinery, by variable type-locking, command-name resolution (below), and
namespace-shadow detection (see "Permanent early-binding") — all three are really the
same question (what does this name mean, here, statically?) asked for different purposes.

**Visibility is order-sensitive almost everywhere — the one exception is a closure
that's actually stored as a value, not just any `ClosureDefinition`-shaped body.** A
direct top-level statement runs immediately, in text order, so a name is only visible to
it if an earlier top-level statement already declared it — exactly like the type-locking
rule already assumes. The same is true of `if`/`while`/`for`/`match`/`try`'s own body
argument, and of a closure passed *directly* as an argument to anything else (`where
{...}`, `each {...}`, ...) without first being bound to a name: a fresh builder-check
confirmed these all run *inline*, synchronously, at the exact point they're reached in
the enclosing level's own sequential execution (`if.rs`/`match.rs` both call
`body.eval(...)` directly; `for`'s body runs per-iteration, immediately, as part of
`for`'s own execution) — they are not deferred the way a genuinely stored closure is, so
giving them order-independent visibility would be a real soundness hole: it would let an
inline body see a name a *later* top-level statement declares, even though at actual
runtime that later statement hasn't run yet by the time this inline body does. These are
walked as a continuation of the exact same strict order as their enclosing level (still
getting their own fresh child scope for whatever they declare internally, matching real
runtime scoping — they just don't get early visibility into declarations that haven't
happened yet at their real point of execution).

The one case that *is* order-independent: a closure literal that is itself the value of
a `:=`/`=` declaration — i.e., encountered as the argument `ValueDefinition::
ClosureDefinition` of a `CommandInvocation` resolving to `global.var.let`/`global.var.
set`. *That* closure genuinely isn't invoked until something calls it later, by name,
and by then every declaration anywhere in its enclosing level has already run, regardless
of where in the text the closure itself appears — confirmed as the intended behavior for
this project: two sibling closures-bound-to-names can call each other, and one can call a
helper declared later in the same file, because neither actually runs until the whole
enclosing level has finished declaring. For exactly this case: before walking the
closure's body, the tracker first collects every name declared anywhere directly at its
enclosing level (one level, not recursing into further nested such closures at this
collection step) into the child scope it creates for the closure, *then* walks the
closure's statements — closer to how a compiled language's top-level function
declarations are visible throughout a module regardless of order, than to ordinary block
scoping. The same rule recurses: a name-bound closure declared inside another name-bound
closure's body gets the same "collect this enclosing body's own declarations first"
treatment relative to its immediate parent, not the whole program — but an inline body
(if/while/for/match/try, or a closure passed directly as an argument) nested anywhere in
that chain still only ever gets the strict, sequential treatment, never this one.

- On a `CommandInvocation` resolving to `global.var.let`: infer the RHS `ValueDefinition`'s
  static type (recursively, using the same resolution this design already needs
  elsewhere — a literal's embedded `Value`, a variable already in the type environment,
  or a nested call's known output type) and record it against the target name in the
  *current* scope's type environment. An RHS whose type isn't staticlly knowable simply
  isn't recorded — that variable stays unchecked from then on, not flagged.
- On a `CommandInvocation` resolving to `global.var.set`: if the target name has a
  recorded type in a *visible* (current or enclosing) scope's type environment, and the
  RHS's own static type is knowable and provably different, report it — the same message
  shape as the existing runtime check in `Scope::set` (`src/lang/state/scope.rs:922`), just
  raised before execution instead of only when that `=` actually runs.
- Recognizing "this `CommandInvocation` is `global.var.let`/`global.var.set`" (and,
  per the module-root section below, `global.var.let_destructure`/`global.var.set_
  destructure`/`global.var.use`) uses one general mechanism for all five, not two: the
  same `resolve_through_namespace`-style `GetAttr`/namespace resolution this design
  already needs elsewhere, checked against the known path of each. This was explicitly
  reconsidered after finding a gap in an earlier draft's narrower approach (an
  `Arc::ptr_eq` check against the pre-baked `Command` `compile_standalone_assignment`
  embeds for `:=`/`=`-sugar specifically, via `ctx.env.global_static_cmd(PATH)`) — that
  check alone misses a *directly*-written `$var.let x=5` or `$var.set_destructure`
  call, both legal, documented forms per `var.rs`'s own examples, which don't go through
  `compile_standalone_assignment` at all and so never get the pre-baked `Value`. Rather
  than add a second, narrower mechanism just for that case (or build a dedicated
  declaration AST node, considered and set aside: it wouldn't eliminate the namespace-
  resolution path either, since `var.use` and a direct `$var.let` call are genuine
  invocations, not sugar — and it would mean changing real compiler/execution code, not
  just this validator), the resolution path already needed for `var.use` is simply the
  *one* mechanism for all five names; the pre-baked `Value` from the `:=`/`=` sugar case
  is used only as a free fast-path when it's already sitting right there, never as a
  separate code path with its own gap.

### Module root-level restriction

A module (`src/lang/modules.rs`) is a namespace written in crush itself: a `.crush` file
under `/etc/crush/modules` or `~/.config/crush/modules`, lazily loaded the first time its
name is touched under `$global`, by running the file (via this same `source()` pipeline,
confirmed at `modules.rs:77`) into a temporary scope and exporting whatever got declared
at its top level. A module's whole purpose is to produce declarations to export; nothing
else happening at its root level serves any purpose — it would just be a one-time side
effect at first-touch, and arguably a mistake.

This pass enforces, as an explicit rule and only when `is_module_root` is set: every
top-level entry in the module's own `Vec<Job>` must be a declaration — a `Job` whose
*last* stage is a `CommandInvocation` resolving to one of `global.var.let` (`:=`),
`global.var.set` (`=`, per this project's decision: reassigning an already-declared
top-level name before export doesn't violate the rule's intent, so both are allowed), or
`global.var.let_destructure`/`global.var.set_destructure` (`[$a $b] := expr`/`[$a $b] =
expr`, space-separated names, confirmed against `tests/destructure.crush` — found
missing from an earlier draft's identity check; each destructured name counts as its own
declaration for shadow-tracking purposes), or `$var.use $fs` (bringing
a namespace into scope; *not* a bareword `use`, which doesn't exist — `var` is
deliberately never imported into the global scope, confirmed in `var.rs`'s own `declare()`
comment, so this always needs the explicit `$var.` prefix — also found missing from an
earlier draft). All five are recognized by the one identity-check mechanism described
under "Variable type-locking" above (namespace resolution by known path, with the
`:=`/`=` sugar's pre-baked `Value` used only as a fast-path) — deliberately not two
different mechanisms, after finding that a `ptr_eq`-only approach misses a directly-
written `$var.let`/`$var.set_destructure` call. Anything else at root level — a bare
command invocation on its own, a loop, a bare expression — is reported.

A computed value, e.g. one built from a pipeline, is still fully expressible: `$var.let`/
`$var.set`/etc. never read their own pipe input at all (confirmed directly in `var.rs` —
`r#let`'s body never calls `context.input_stream()`), so computing a value via a
pipeline means nesting it inside the declaration's own value argument — `$cfg :=
$(fetch_remote_config | normalize)` — not piping into `var.let` itself, which would
silently discard whatever flowed in. The "last stage" wording above exists only to cover
the rare, likely never-actually-written case of a multi-stage pipe whose last element
happens to be a direct `$var.let`/etc. call; the normal, expected shape is a single
`CommandInvocation` resolving to one of the five names, with any computation nested in
its own argument instead.

This is deliberately strict: per the original wording of this rule ("the only root-level
*expression* that is allowed is a declaration"), wrapping a declaration in `if`/`while`/
`for`/`match`/`try` at the module's root is *not* exempted either — that control-flow
invocation itself doesn't identity-match any of the names above, so it's reported the
same as any other non-declaration. This doesn't actually cost any expressiveness: a
conditional export is written as `$x := $(if $platform_is_mac {5} else {10})` — the
conditional logic lives inside the declaration's own value expression, not as a
statement wrapping the declaration — so the rule stays flat and simple without losing the
ability to compute a value conditionally. Applies only to the *root* `Vec<Job>` itself —
code inside a declared closure's own body is, as always, unrestricted; a module's whole
point is to declare closures/values that do arbitrary things once called.

### Permanent early-binding of namespace lookups

This is a real change to the language's execution semantics, not merely an added check —
closing a specific soundness gap: today, a bareword or `$a.b.c` chain is re-resolved every
time its `CommandInvocation` actually runs (`command_invocation.rs`'s own doc comment:
"it is not until we get to this point in the execution... that we will figure out" what
it resolves to). That means code already compiled and validated against one signature
(e.g. a plain `files` resolving to the `$fs.files` builtin) can, at the moment it actually
runs, silently resolve to something else instead — if some *separately compiled* piece of
code that happens to run first declares its own `$files` in a scope that's an ancestor of
where the already-compiled code executes. "Separately compiled" matters precisely:
**correction found while writing this project's implementation plan, not assumed going
in** — within *one* compiled unit (one file, one `eval`'d string), shadow detection and
ordinary name visibility are now the same tracker and the same order rules, including the
order-independent case for a name-bound closure (see below); a `$files :=` declared
*anywhere* in that same file already makes every `files` reference in it resolve to the
local variable, never the namespace, regardless of position — so the soundness gap this
section closes is specifically about a shadow introduced by a genuinely separate,
*already-run* `source()` call this compiled unit has no way to see ahead of time: another
interactive line, or a nested `eval` that ran before this one — not a later statement in
the same file, which the shared tracker already sees. The new rule: a namespace lookup
resolves *once*, at the point this pass runs, using only what its own compiled unit's text
can show, and that resolution is permanent — nothing that happens later, in a separately
compiled unit, can change what an already-compiled reference does. This directly
supersedes the caveat `resolve_through_namespace`'s own doc comment currently has to
accept as a known limitation for `can_block`'s soundness — once every namespace lookup is
genuinely early-bound, that function's resolution is no longer an assumption being made
for one specific optimization, it's the real, guaranteed behavior, usable with no
remaining caveat.

Per this project's decision, this is a general rule, everywhere (not module-specific),
and applies to *any* namespace-rooted reference, not only one being invoked as a command
— `$x := $fs.files` (storing a reference, never calling it) is early-bound exactly the
same way `files arg` (calling it) is.

**Shadowing still works, and is not early-bound** — only the namespace *fallback* is.
`$files := {...}; files` is explicitly still allowed (confirmed by the person who asked
for this feature), and so, per this project's explicit decision (reconsidered while
writing this project's implementation plan, after finding it in tension with the
order-independent sibling-closure rule below), is `$print_files := {|| files};
$files := {...}` — the shadow still applies even though it's declared *after* the closure
referencing `files`, as long as both are declared within the same compiled unit: this is
the exact same lexical tracker, and the exact same order rules (strict almost everywhere,
with order-independent visibility only for a closure genuinely stored as a `:=`/`=`
value, never for an inline `if`/`while`/`for`/`match`/`try` body or a closure passed
directly as an argument) — described under "Variable type-locking" above, applied
identically here: *this* compiled unit's own text already tells the compiler, with no
runtime information needed, that `files` here means the local variable, not `$fs.files`,
regardless of which one is declared first. A namespace lookup only
ever falls through to global/namespace resolution (and so only ever
gets permanently baked in) when that same tracking finds no visible local declaration of
the same name. A shadowing local variable itself remains an ordinary, dynamically-
looked-up variable in every other respect, including the existing type-lock rule.

**The fallback itself needs a soundness gate, found by a fresh builder-check — not every
successful lookup in `env` is safe to freeze.** `resolve_through_namespace`'s existing
`GetAttr` case only trusts a lookup through a parent whose scope `is_read_only()` —
without an equivalent gate on the new bareword-to-ordinary-value case this design adds,
the same extension could permanently freeze a reference to an ordinary *mutable*
variable sitting in some writable ancestor scope (a prior interactive-session `:=`, or an
outer scope reached through a nested `eval`/`source` call) — silently breaking normal
variable reassignment across separate top-level statements or REPL lines, not just
namespace members. Per this project's decision, this is worth a small, new `Scope`
primitive (exact shape left to the builder) that reports whether the scope frame a
lookup actually resolved in is read-only, not just the value found — `Scope::get` alone
can't answer this today, since it walks up the parent chain and doesn't say which frame
the match came from. The bareword extension to `resolve_through_namespace` only resolves
(and so only ever bakes in) a lookup when this new primitive confirms the match's own
origin frame is read-only — the same standard the existing `GetAttr` case already holds
itself to, just made checkable for a plain bareword too. Confirmed by a fresh
builder-check: `Scope::get` resolves through its own mapping, then its `uses` chain
(populated by `$var.use`, now itself whitelisted at module root), then `parent_scope`,
recursively (`src/lang/state/scope.rs:981-1010`) — the new primitive has to walk that
exact same order, `uses` included, or it can disagree with what a plain `get()` would
actually find, silently breaking the one guarantee it exists to provide.

Mechanically, this makes the pass a genuine tree rewrite: wherever a namespace lookup
falls through to (and resolves via) the global/namespace fallback, gated as above — the
pass replaces that `ValueDefinition::Identifier`/`GetAttr` node with
`ValueDefinition::Value(resolved, source)` in the tree it returns, reconstructing the
enclosing `CommandInvocation`/`Job`/`ClosureDefinition` as needed via their existing
public constructors (`CommandInvocation::new`, `Job::new`, a `ClosureDefinition { ..,
jobs: new_jobs }` struct-update — all confirmed to exist and be usable from outside their
own modules). The rewritten tree behaves identically to the original for everything
*except* this one resolution, which is now fixed instead of re-derived at eval time.

### Error collection and reporting

Walk everything; collect every problem found into a `Vec` rather than returning on the
first one. If the file/line validates clean, execution proceeds completely normally — this
pass has no effect on the success path. If not, nothing executes, and every collected
problem is reported together, each with its own location (every `ValueDefinition`/
`ArgumentDefinition`/`CommandInvocation` already carries a `Source`/`.location()` for
this). Per this project's brainstorming conversation: a large number of errors should
still report a count even if the full list is truncated for display — e.g. show the
first 20 in full, then "...and N more errors" — the exact cap is an implementation detail
free to pick a sensible default and adjust later, not a design commitment.

## What's left to the builder

- The exact module path/name for the new pass (a natural fit: a new file in `src/lang/`,
  e.g. `src/lang/validate.rs`), and its precise public function signature.
- Bumping `resolve_through_namespace` to `pub(crate)` (or otherwise exposing an equivalent)
  for reuse by the new module.
- The exact `ArgumentDefinition -> ValidationArgument` conversion's handling of each
  `ValueDefinition` variant (straightforward for `Value`/`Identifier`-with-known-type;
  `Unknown` for anything not staticlly resolvable).
- The precise shape of the type environment (a `HashMap<String, ValueType>` per scope
  frame, a `Vec` of frames, or similar). *When* a new frame is pushed/popped, and with
  what visibility, is settled above (every `ClosureDefinition`-shaped body gets its own
  fresh child frame for whatever it declares internally, matching the real runtime
  `Scope` tree — but only a closure genuinely stored as a `:=`/`=` value gets the
  order-independent "collect this level's declarations first" treatment; an inline
  `if`/`while`/`for`/`match`/`try` body, or a closure passed directly as an argument, is
  walked in strict order instead) — left to the builder is only the concrete
  representation of a frame, not this rule.
- Wiring the one namespace-resolution-based identity check for all five names
  (`global.var.let`/`.set`/`.let_destructure`/`.set_destructure`/`.use`) cleanly, with
  the `:=`/`=` sugar's pre-baked `Value` consulted first as a fast-path before falling
  back to a fresh resolution — not two separate mechanisms (an earlier draft's `Arc::
  ptr_eq`-only approach was found to miss a directly-written `$var.let`/`$var.set_
  destructure` call, which doesn't go through `compile_standalone_assignment` at all).
  A dedicated declaration AST node was considered and explicitly set aside: it wouldn't
  have removed the namespace-resolution path either (`var.use` and a direct `$var.let`
  call are genuine invocations, not sugar), and would have meant changing real
  compiler/execution code, not just this validator.
- The exact error type/message format for a validation failure, and the chosen display
  cap for a large error count.
- Confirming `where`'s own command path (`global.stream.where`, presumed but not
  verified against the real declaration) for the carve-out that injects one binding per
  pipe-input column into its condition closure.
- The exact shape of the new `Scope` primitive needed for the early-binding fallback's
  read-only-origin check (e.g. a method returning both the resolved `Value` and whether
  the frame it was found in is read-only, alongside or instead of the plain `get`).
- The exact plumbing for `is_module_root` from `modules.rs:77`'s call site through
  `execute::file`/`string`/`source()` (a new parameter on existing functions vs. a
  dedicated wrapper function used only by the module loader) — the document settles that
  this signal needs to exist and exactly where it's read, not its precise shape.
- The lexical-scope/binding tracker needed for both variable type-locking and namespace
  shadowing detection is one piece of shared machinery, not two — confirm it's built once
  and consulted by both features, rather than accidentally duplicated.
- Confirming `ClosureDefinition`'s fields are genuinely public (struct-update syntax
  usable from the new validator module) rather than needing a constructor added.
- Whether `compute_can_block` (`command_invocation.rs:97`) should be simplified once
  every namespace lookup is genuinely pre-resolved by this pass before it ever runs (it
  may no longer need its own, separate call to `resolve_through_namespace` with a
  conservative fallback, since by the time it runs the tree has already been rewritten) —
  worth a look during implementation, not a commitment here.
- Test strategy: this is an excellent fit for this project's plain `.crush`/
  `.crush.output` golden-test convention — a script with a known static error should fail
  with a specific exit status and (where the message itself matters) a specific caught
  message, per this repo's `CLAUDE.md`. Should cover, at minimum: each of the examples in
  this document (`3 + 4s`, `sleep ..`, `3 | sort`, a type-changing `=`, a non-declaration
  at a module's root, a shadowed namespace lookup via a `:=` in the same compiled unit
  regardless of whether it's declared before or after the closure referencing it, and the
  early-binding guarantee itself — this one genuinely needs two *separate* compiled units
  to exercise, since within one unit the shared tracker already sees every declaration in
  it: one interactive line (or `eval` call) defining `$print_files := {|| files}` with
  nothing else in scope yet, completing on its own; a second, separate line declaring a
  shadowing `$files`; a third calling `$print_files` and confirming it still resolves to
  the original `$fs.files`, never the later line's `$files` — a closure whose body has a static error
  validated without ever being called, two sibling closures-bound-to-names calling each
  other (order-independence for genuinely stored closures), an `if`/`while` body that
  wrongly *wouldn't* see a name declared by a later top-level statement if it (incorrectly)
  got order-independent treatment (pins down the inline-vs-stored distinction), a
  `for`/`where` body correctly seeing its injected loop/column binding without a false
  "unresolved" or wrongly-early-bound flag, a module using `[$a $b] := expr` and
  `$var.use $fs` at its root (both accepted) alongside a conditional-via-`$x := $(if
  ...)` (accepted) and a bare `if { $x := 5 }` wrapping a declaration directly (rejected,
  per this design's deliberately strict reading), a module using a *directly-written*
  `$var.let x=5` at its root instead of `$x := 5` (also accepted — the gap found and
  fixed by unifying the identity check), a multi-error file reporting more than one
  problem and the correct count, and confirmation that a perfectly valid file's behavior
  is completely unchanged (no new output, no behavior change on the success path).

## As-Built Addendum

This section reconciles the design above with what actually shipped, after 9
implementation tasks plus a whole-branch review and three further fix rounds. The
full decision trail lives in this plan's execution ledger (now deleted along with the
rest of its gitignored workspace, per this project's own process — its substance is
captured here and in `docs/static_validation_limitations.md`). Read this section as
the authoritative description of current behavior wherever it conflicts with the body
above.

- **Permanent early-binding representation.** The design's proposed
  `ValueDefinition::Value(resolved, source)` replacement node turned out to lose the
  original source text needed for `definition`/`Display`/pup serialization, and to
  panic for several value types. The shipped representation is
  `ValueDefinition::Bound { value, reference }`: it evaluates as `value` (no lookup)
  but displays, reports its source location, and serializes as `reference` (the
  original, unresolved node) everywhere else. A closure serialized across a process
  boundary (`sudo`/`$remote.exec`) resolves `reference` dynamically again on the far
  side rather than carrying the baked value across — the early-binding guarantee does
  not extend across that boundary.
- **Closure invocation timing is the central soundness mechanism, not an afterthought.**
  A closure argument to a command this pass doesn't specifically recognize as invoking
  it immediately, synchronously, with no caller-injected named arguments, is treated as
  having *unknown* invocation timing: it gets the same order-independent visibility
  tier as a `:=`/`=`-stored closure, its entire body is left completely unchecked and
  never baked (not just partially suppressed), and it inherits scope-mutation
  suppression from a dynamic mutation (`source`/`eval`/`use`/a spread declaration/a
  declaration inside a substitution) occurring *anywhere* in its enclosing job list,
  not just textually before it. The closed allow-list of commands known to invoke a
  closure argument immediately, synchronously, with no injected arguments is:
  `if`/`while`/`loop`/`try`/`timeit`/`timer`/`for`/`match`/`and`/`or`/the six row-
  binding commands (`where`/`each`/`select`/`fold`/`any_match`/`all_match`).
  `timeout` is deliberately excluded — its closure can outlive the call. This list is
  reviewed and hand-verified against the real `.eval(...)` call sites in
  `src/builtins/`, not derived from signatures alone; adding a new builtin that invokes
  a closure argument immediately with no arguments should add it here too, or accept
  reduced coverage (never a false positive) for it by omission.
- **The "collected" visibility tier types a name from at most one declaration, never a
  later or repeated one.** A name declared more than once in the same enclosing job
  list, or declared textually after an unknown-timing closure's own position, is still
  recognized as locally bound (so referencing it is never falsely flagged as
  unresolved) but contributes no type — no type-dependent check (e.g. method
  existence) runs against it. Only a name declared exactly once, strictly before the
  closure, gets real type checking in this tier.
- **The missing-required-parameter argument check (one of four the design calls for) was
  never implemented**, and is now a permanent, accepted gap, not a deferred one. The
  design's own stated detection heuristic (`Parameter.default.is_none()`) cannot
  distinguish a genuinely required field from an `Option<T>` field with no explicit
  `#[default(...)]`, which is already implicitly optional — shipping it caused real
  regressions across builtins with `Option<T>` fields (`seq`, and everything built on
  it). A sound fix needs a new field on the `signature` macro's `Parameter` type,
  outside this feature's own file scope. A required argument omitted entirely is
  caught only at runtime, same as before this feature existed.
- **The row-column-binding carve-out generalized beyond `where`** to cover `each`,
  `select`, `fold` (plus its own `acc` binding), `any_match`, and `all_match` — every
  builtin that injects the upstream row's columns as named bindings into a closure
  argument, confirmed by reading their shared `Argument::named(column_name, cell, ...)`
  construction pattern. This remains a hardcoded, hand-verified list of command names,
  not a data-driven mechanism; a future builtin with the same shape needs adding here
  by hand.
- **A validation error is a distinct, discriminable error type with its own exit
  status**, added after initial implementation at the user's explicit request:
  `CrushErrorType::ValidationError`, exiting a non-interactive script with status 2
  (an ordinary runtime error keeps status 1), and catchable/discriminable via
  `$e.type == "ValidationError"`.
- **A module that fails to load prints its error once and loads empty**, rather than
  propagating a catchable load failure or crashing — `Scope::is_read_only()`'s
  pre-existing unwrap-panic (reachable by any module validation error once this
  feature made validation errors routine at module-load time) was fixed to propagate
  instead of panicking, and the module loader catches the resulting error, warns once,
  and exports nothing from the partially-executed module rather than letting anything
  it declared before failing survive.
- **Known, permanent, accepted limitations**, with detail and reasoning in
  `docs/static_validation_limitations.md`: the quadratic-ish validation cost of
  re-scanning/re-resolving declarations for every unknown-timing closure (confirmed,
  not yet fixed); an unresolved bareword as an operator's left operand is never
  flagged; a `GetAttr` whose parent is a substitution is never walked by this pass at
  all; `for`'s own loop-termination-checking gap (separate from the `while`/`loop` fix
  this feature did make necessary); the aliased-declaration-command case; `$crush.env`
  mutation suppression being sticky in walk order, not execution order; validating a
  script can itself trigger a lazy module load, so a failing module's warning can
  print before the script's own output.
