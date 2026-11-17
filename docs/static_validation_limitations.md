# Static validation: known gaps and limitations

The static validation pass (`src/lang/validate/`, user-facing description in
[the language reference](language_reference.md#checking-code-before-it-runs)) checks each
unit of code before running it, and permanently binds builtin references it can prove
stable. Its governing rule: anything whose meaning can't be known ahead of time is left
unchecked, never flagged -- and for early binding, never bound. Everything below is a
place where that rule currently costs coverage, a deliberate behavior change worth
knowing about, or an open problem. Remove an entry once it's fixed.

## Open gaps

- **Missing required parameters are never caught statically.** Of the four argument
  checks the design called for (unknown named argument, wrong type, wrong count, missing
  required parameter), the last is not implemented. `Parameter.default.is_none()` can't
  tell a genuinely required field from an `Option<T>` field with no explicit
  `#[default(...)]`, which is implicitly optional -- using it flagged `seq`'s optional
  `from`/`to`/`step` and broke everything built on `seq`. Proper fix: have the
  `signature` macro emit an explicit `required` flag on `Parameter`. The runtime parser
  still rejects such a call; only the "nothing runs if anything is wrong" guarantee is
  lost for it.
- **Validation cost is quadratic in the number of declarations.** `as_declaration`
  re-resolves all five `var.*` command paths on every call, and every closure whose
  caller is unknown -- since the closure-invocation-timing fix, that means every closure
  argument to any command not on the inline allow-list, not only `:=`-stored ones --
  re-collects the declarations of every job list in its scope chain
  (`collect_top_level_declarations`) and re-scans its own body for dynamic scope
  mutations. Measured: 1500 `:=` declarations take ~6s to validate versus ~0.03s
  before validation existed; 1500 closures passed to a non-allow-listed command take
  ~16s versus ~0.14s before that fix widened the scope. Fix: resolve the declaration
  commands once per `validate()` call and collect each job list's declarations once,
  not once per closure.
- **An unresolved bareword as an operator's left operand** (`($bogus > 0)`) is never
  flagged, in any context: the operator compiles to a `GetAttr` (`__gt__`) whose parent's
  type is unknown, which is left unchecked.
- **A `GetAttr` on a substitution** (`$(...).x`, `(expr).method`) is never walked, so
  nothing inside the substitution is checked or early-bound.
- **A declaration builtin reached through an alias** (`$l := $var.let; $l files=...`)
  isn't recognized as a declaration, so the names it declares are invisible to the pass
  and a later reference to one of them may still be early-bound to a builtin of the
  same name.
- **The closure-invocation allow-list is hardcoded.** Only `if`/`while`/`loop`/`try`/
  `timeit`/`timer`/`and`/`or`/`for`/`match` and the row-binding commands
  (`where`/`each`/`select`/`fold`/`any_match`/`all_match`) are known to run a closure
  argument right away with no caller-supplied named arguments (`CarveOutCommands` in
  `src/lang/validate/mod.rs`). A closure passed to anything else is assumed to be
  stored and called later with unknown arguments, so a signature-less `{...}` block
  passed to it isn't checked at all and nothing in it is early-bound. A per-parameter
  annotation in the `signature` macro would be the data-driven replacement.
- **Type-locking continues after `source`/`eval`.** A sourced file could
  `$var.unset` a variable this script tracks and redeclare it with a different type;
  the pass would then wrongly keep the old type. Contrived; left as-is.
- **`for` doesn't check for termination each iteration** the way `while`/`loop` now
  do. Not caused or worsened by early binding (a loop variable is never bound), but the
  same shape of job-control gap.

## Accepted limitations

- `declare::named_pairs` returns an empty declaration rather than "not a declaration"
  for a malformed, directly-written `$var.let 5` with no named arguments. Harmless.
- A module whose top level contains a zero-command job is silently accepted (not
  produced by the real parser).
- `tests/validate_source_helper.crush` is picked up as its own trivial golden test, like
  `tests/pty_test_helpers.crush`.
- The ancestor walk in `GlobalState::termination_requested_including_ancestors` (polled
  once per `while`/`loop` iteration) takes a lock and scans the job table; a possible
  future optimization, not a correctness problem.

- **Unverified:** `GlobalState::warn_always` (used to report a module that fails to
  load) prints unconditionally, so interactive tab completion or syntax highlighting
  that happens to touch a failing module's namespace could in principle print the
  warning in the middle of editing a line. Not reproduced; worth checking.

## Deliberate behavior changes

- **Validating a script can load a module, so a failing module's warning can print
  before the script's own output.** Resolving `$global.some_module.member` at
  validation time triggers the module's lazy load; if the module fails, its one-time
  warning is printed then, before any of the script has run.

- **Statically detectable mistakes inside `try` are no longer caught by `try`.** The
  whole unit is rejected before it runs; only genuinely runtime-only failures reach a
  `catch`.
- **A baked bareword command computes a precise `can_block`.** An invocation whose
  command position was a bareword used to get a conservative `can_block` default;
  once early-bound, `CommandInvocation::new` sees the real command and uses its own
  flag. Intentional, not a defect.
- **An early-bound reference is shown as written, not as its value.**
  (`ValueDefinition::Bound` keeps the original reference for `definition`, help text and
  serialization.) A closure serialized to another process (`sudo`, `$remote.exec`)
  therefore looks its names up again on the far side rather than carrying the binding
  across.
