# Security fix: make the pup writer run the reader's traversal (round 4)

Status: DONE_WITH_CONCERNS. The concerns are listed at the end. None of them is a
write-then-fail-to-read case.

Commits on `install-script-orchestrator`:

- `de81654a` fix: make the pup writer run the reader's two-phase traversal
- `ad772f25` test: add known-bug repros for pup's link-walk cap and lost struct sharing

## 1. Root cause

The writer and the reader ran two different algorithms.

- **Writer (before).** It was naive depth-first recursion. On reaching a struct or
  scope, it wrote the node's links and their whole subtrees, members included,
  before going on.
- **Reader.** It runs in two phases:
  1. It resolves a node's links as member-less skeletons, recursing through links
     only. While any node is linking, every link target's members are queued.
  2. Once no node is linking, it fills members from the queue, starting at the
     mark the node took on entry (`fill_or_defer`).

Take any value where a link target's members share elements with something the
reader reaches before it fills that target. The two sides then first reach those
shared elements along different paths, so at different depths. Rounds 2 and 3 each
aligned one more ordering: struct parent before members, then a non-re-entrant
drain. That was correct for the shapes they targeted, but the algorithms still
differed.

The fourth shape comes from scopes, which have three link kinds:
- Writer: wrote `parent` completely, members included, before visiting `calling`.
- Reader: skeleton-resolves `parent`, `calling` and `uses`, with their ancestors,
  before filling anything.

If the parent's first member reaches the calling chain, the writer writes every
calling scope's members inline and shallowly. The reader reaches them only through
the parent's later members, k times deeper.

## 2. The fix: the writer now runs the reader's algorithm

`Struct::serialize` and `Scope::serialize` now mirror `Struct::deserialize` and
`Scope::deserialize` step for step:

1. Take `deferred_mark()`.
2. Reserve the element and cache it in `with_id`.
3. Snapshot the members.
4. Write the skeleton: for a scope, its name and source.
5. Call `begin_linking(idx)` and write each link (parent; or scope parent, calling,
   uses), each `nested` and each passed through `check_link`. Then call
   `end_linking`.
6. Call `write_or_defer(mark, ..)`. This is the writer's `fill_or_defer`: it queues
   the node while any node is linking. Otherwise it writes every entry queued since
   the mark, in queue order, and truncates the queue back to the mark.

The members themselves are written by `write_struct_members` and
`write_scope_members`, which mirror `fill_struct_members` and `fill_scope_members`
(return value first, then members).

The link checks are now shared. The writer and reader call the same `check_link`
function on the same links in the same order. So the writer refuses any link graph
the reader would reject: cycles, chains over `MAX_LINK_DEPTH`, or more paths than
`MAX_LINK_WALK`. Before, the writer checked none of these.

Two writer-only extra levels were removed so both sides count exactly the same
edges. Both only made the writer more conservative, so neither was unsound:
- A list's or dict's element type was wrapped in `Value::Type`, which added a level.
- An early-bound `ValueDefinition::Bound` was guarded twice.

The wire format is unchanged. Only element placement changes: members now come
after the link targets' members. There is no shipped version, and nothing depends
on exact bytes:
- I found no `.pup` fixtures and no `include_bytes!`.
- `proto_roundtrip_tests` encodes its own messages.
- crush-restricted-lang's reader follows indices, not positions. Its 37 tests and
  every `native_command_*` golden test pass.

## 3. Why this is general, not shape by shape

The claim is this: for any value, at every step of the traversal, the reader's
stack corresponds frame for frame to the writer's, at equal or lower depth. Proof
by induction over the steps. Each condition below is something I checked in the
code.

1. **Same memoization.**
   - Composites (struct, scope, list, dict) are cached on first entry on both
     sides, before any child is visited (`with_id`, or `structs`/`scopes`/`lists`/
     `dicts`).
   - Every element the writer references more than once is one the reader also
     memoizes, or a leaf with no guarded edges below it:
     - `with_id` holds only those four kinds.
     - `values` holds only simple values, integers, durations and strings.
   - Kinds the reader memoizes but the writer doesn't (commands, closures, types,
     tables, rows, columns) are written afresh on every reference. The reader
     therefore never sees one of them twice.
   - So a step is a cache hit on the writer exactly when it is one on the reader.
2. **Same child order and same guarded edges.** I paired every `nested`/`enter` on
   the reader with one on the writer: `Value` (on a miss), `ValueType`, struct
   parent, scope parent/calling/uses, bound command, and closure
   `value_definition`. The writer's `Value` guard also counts hits, which only
   makes it deeper, and hits are leaves. Child order matches in every serializer
   pair. Round 3 aligned the closure fields, and I re-checked them here.
3. **Same deferral predicate.**
   - "Some node is linking" changes at corresponding points on both sides.
   - Scopes mark themselves linking after the skeleton and unmark before the drain.
     Structs do the same only when they have a parent.
   - Inside a link window, only link targets and their leaf skeletons are visited.
   - So both queues hold the same nodes in the same order at every step, and both
     marks are equal.
   - Each drain then processes the same segment at the same depth.
4. **Same link verdicts.** Both sides run the same function on the same inputs.

From 1–3: the first visit of every composite happens at the same step and at the
same depth on both sides. Everything below a composite is walked by identical code,
so the reader's maximum depth is at most the writer's, which is at most
`MAX_SERIALIZATION_DEPTH`. That is below `MAX_DESERIALIZATION_DEPTH`. From 4: the
writer rejects every link graph the reader would. The argument doesn't depend on
the value's shape. It depends only on the two procedures being the same algorithm,
which is now a property of the code.

**Making the claim checkable.** Test-only instrumentation (`Trace`, enabled through
`trace_round_trip`) records `(element id, depth)` for the first visit of every
struct, scope, list and dict on both sides, plus the maximum depth. The property
under test is exact equality of the two first-visit sequences, plus read max ≤
write max.

This doesn't need deep values. A single level of divergence anywhere shows up, even
in a 3-node graph. I validated the oracle by mutation: each of these mutations,
applied on its own, makes the suite fail:
- Re-inlining link targets' members, which is the old writer's behavior.
- A re-entrant drain on the writer side.
- A re-entrant drain on the reader side, which was round 3's bug.
- Dropping the writer's `calling` guard.
- Writing `uses` before `calling`.
- Writing the return value after the members.
- Writing the closure env after its jobs.

Mutations that only make the writer deeper (the double `Bound` guard, the
list-type wrapper), or that change nothing (writing table rows in reverse, which
the reader then reads in that same order), are correctly *not* flagged.

## 4. RED/GREEN for the scope repro

The Rust test `whatever_pup_writes_through_a_multi_link_scope_it_can_read_back` uses
k=4 calling scopes and len=500:
- RED at HEAD `63f6306e`: `pup wrote a value it can't read back: pup value is nested
  more than 2000 levels deep (or refers to itself)`.
- GREEN: the writer now sees the same ~2500 depth and refuses cleanly.

The golden test `tests/pup_round_trips_closure_with_multi_link_env.crush` is an
ordinary script: a closure returned from 4 nested calls, where the defining scope
holds an earlier closure over the innermost caller and then a long chain into the
callers' chains.
- At len 150 it must round-trip, and it checks all 5×151 levels plus the `"end"`
  marker.
- At len 500, `$pup.to` must either refuse with exactly "Value is nested more than
  1000 levels deep, too deep to serialize with pup", or the result must read back.

Results:
- HEAD binary (separate worktree build): exit 1. The len-500 value was written,
  then `global.io.pup.from: pup value is nested more than 2000 levels deep (or
  refers to itself)`.
- Fixed binary: exit 0.

`multi_link_scope_round_trips_up_to_the_write_cap_and_is_refused_past_it` sweeps
len 150..250 at k=4:
- Each length is either refused when writing or read back with full chain lengths.
- The sweep contains both outcomes.
- No length writes and then fails to read.

## 5. Adversarial shapes tried (all in `writer_reader_symmetry_tests.rs`)

Every row passes on the fix. "trace" means the first-visit sequences are identical.

| Shape | Result |
|---|---|
| Scope repro, deep (k=4, len=500) | writer refuses; never writes something unreadable |
| Scope repro, cap sweep (len 150..250) | accepted ones read back whole, the rest are refused cleanly |
| Scope repro, small (k=4, len=20) | trace identical |
| All 32 combinations of parent / calling / uses(1) / uses(2) / link targets referencing each other through members, every target sharing a chain with the others and with the scope's own members | trace identical, all 32 |
| Diamond link DAG (parent and calling share a parent; `uses` the shared ancestor; members reach back up and across) | trace identical |
| 6 closures created down a call chain (each call scope: parent = def env, calling = previous call); stored in each other's scopes and bodies; bodies hold values plus early-bound references | trace identical for each of the 6 as the root |
| 5-deep bound-command chain bound to class instances sharing the closure env's members | trace identical |
| Struct shapes from rounds 2 and 3 (instances plus parent chain into classes; 5-level class hierarchy with chains) | trace identical |
| A link to a node an outer drain has queued but not yet filled (struct and scope variants) | trace identical |
| Lists and dicts carrying link targets and shared chains | trace identical |
| **Random graphs**: 2–31 nodes each. Node kinds: structs with or without parents; scopes with any parent/calling/multiple uses, including `create_child` call scopes and the named root `global` (written as `InternalScope`, resolved on read); lists; dicts; tables; struct chains; block closures with nested closure definitions and `Bound` references; command closures with parameter defaults; bound commands; leaves. Scope members and return values point anywhere, including back-references. | **3000 seeds** in the default run; **200,000 seeds** and **100,000 seeds** (after adding command closures and tables) run explicitly with `PUP_SYMMETRY_ITERATIONS`: all identical |

Round 3's struct-side fix was re-verified after these changes:
- Its tests still pass: `instance_of_a_deep_class_chain_written_at_the_cap_reads_back`,
  `whatever_pup_writes_through_shared_parents_it_can_read_back`,
  `shared_parents_within_the_cap_round_trip`, the 44 hostile-graph tests, and
  `tests/pup_round_trips_instance_of_deep_class_chain.crush`.
- Its shapes are also in the trace suite above.
- The mutation run confirms the trace oracle catches round 3's re-entrant-drain bug
  if it is reintroduced.

## 6. Full test suite

`cargo build && touch tests/system.rs && cargo test --no-fail-fast`:
- crush unit tests: 236 passed
- crush-lang unit tests: 446 passed (10 new)
- native_command_lib: 1 passed
- system/golden tests: 346 passed, 2 failed. The two are
  `test_pty_ctrl_z_nested_cmd_then_bg_signal_shows_terminated` and
  `test_pty_terminate_and_signal_external_job`. Both also fail on HEAD (re-run in a
  HEAD worktree this round).
- `cargo test -p crush-restricted-lang`: 29 + 8 passed

## 7. Self-review

**What the proof depends on.** Condition 2 (same child order and guards) is a
manual audit of code ordering, backed by the random graphs. The random graphs don't
cover a few shapes:
- closures whose parameter defaults are structs/lists/dicts (those panic for an
  unrelated reason, see below);
- `allowed` values;
- `Named`/`Meta` parameter definitions;
- `JobList`/`GetAttr`/`Identifier` definitions (these hold only sources, i.e.
  leaves).

I audited each of those writer/reader pairs by hand and found them in matching
order. A future serializer edit that reorders fields would break the property. The
trace suite would catch that for every kind the generator builds, but not for the
uncovered ones.

**Behavior change: the writer is now stricter.** The writer measures the reader's
real depth, so a multi-link or shared value whose read depth falls between 1000 and
2000 is now refused when writing. Before, it was written (measured shallowly) and
did read back. The writer is never stricter than the reader would be at 2× margin,
and I kept the 2× read cap as defense in depth given this bug's history. If that
band matters in practice, raising `MAX_SERIALIZATION_DEPTH` toward the read cap is
now justified by §3, but I didn't measure the writer's stack use at 2000 levels.

**The writer also refuses link graphs it used to write.** It now refuses link
graphs the reader rejects:
- `MAX_LINK_DEPTH` 256 chains;
- `MAX_LINK_WALK` path counts;
- cycles.

These used to be written and then fail on read. That is intended, but it exposed
the first concern below.

**What `trace_round_trip` does not cover.** It skips the protobuf encode and decode
between writing and reading. Prost round-trips losslessly, and the real-path tests
(`serialize_writer_sync`/`deserialize_reader_sync`, golden tests) cover the bytes.

## Concerns (found, not fixed; both have known-bug repros and todo.md entries)

1. **Closures from shallow recursion can't cross pup at all.**
   - Shape: `$rec := {|$n| if ($n == 0) { val {|| "deep"} } else { $rec ($n - 1) } }`.
     Depth 6 works; depth 7 fails.
   - Cause: each call's calling scope is the caller's `if` block, whose parent and
     calling are both the caller's scope. Paths multiply per level, and
     `MAX_LINK_WALK` counts paths.
   - At HEAD the value was written and then rejected on read as "Corrupt pup value".
     Now it is refused when writing.
   - An honest closure from an 8-deep recursion still can't go through
     `$users.me.do`/`$remote.exec`.
   - The real fix is to make the runtime walks the cap protects (`Scope::do_exit`,
     `Scope::get`) visit each scope once, then cap distinct scopes. That is a design
     change, so I left it.
   - Repro: `tests/pup_closure_from_shallow_recursion_link_walk_cap_bug.crush`.
2. **`Value::materialize` unshares structs.**
   - A struct held in two fields comes back as two unrelated structs.
   - A shared DAG writes exponentially: 20 levels of `$($struct.of x=$n y=$n)` wrote
     57 MB in 6 s.
   - This is pre-existing and not a read-back failure. It is probably the same fix
     as the known self-referential-struct deadlock.
   - Repro: `tests/pup_shared_struct_is_unshared_bug.crush`.
3. While building command closures for the random tests, I also hit the already
   tracked `Value::repr` `panic!()` arms. They are reached by a struct/list default,
   by a scope or closure-body default that contains one, and by a closure's
   `Display`. No new entry was needed; the generator avoids them.

## Files changed

- `crush-lang/src/serialization/mod.rs`: writer state (`linking`, `link_depth`,
  `deferred`); `DeferredWrite`; `write_or_defer`; the shared `check_link`; `Trace`
  and `trace_round_trip`; the rewritten `MAX_SERIALIZATION_DEPTH` doc.
- `crush-lang/src/serialization/struct_serializer.rs`: two-phase writer;
  `write_struct_members`; reader trace hook.
- `crush-lang/src/serialization/scope_serializer.rs`: two-phase writer;
  `write_scope_members`; reader trace hook.
- `crush-lang/src/serialization/list_serializer.rs`,
  `crush-lang/src/serialization/dict_serializer.rs`: bare element types; trace
  hooks.
- `crush-lang/src/command/closure.rs`: single guard for `Bound` references.
- `crush-lang/src/serialization/writer_reader_symmetry_tests.rs` (new).
- `tests/pup_round_trips_closure_with_multi_link_env.crush` (new).
- `tests/pup_closure_from_shallow_recursion_link_walk_cap_bug.crush` (new,
  known bug).
- `tests/pup_shared_struct_is_unshared_bug.crush` (new, known bug).
- `todo.md`: two entries.
