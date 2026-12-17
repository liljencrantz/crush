# Struct Signatures, Frozen Classes and Mixins Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give crush's struct type a field signature checked by structural compatibility, and replace the mutable, inheritance-based `class` with frozen, literal-declared classes plus mixins.

**Architecture:** `ValueType::Struct` carries a `StructType` (required fields plus, for a class, its instance fields); compatibility becomes structural and recursive. A struct's type is derived on demand from its members. `class`/`mixin` read a closure literal (parameter list = instance fields, body = members) the way `match` reads its arms, bind `$Self`, and freeze the result; instances link to their class (no inheritance chains). Pup gets one breaking version bump.

**Tech Stack:** Rust workspace (`types`, `signature` proc macro, `crush-lang`, `crush`, `ordered_map`), protobuf pup model (`crush-lang/src/crush.proto`), `.crush` golden tests.

**Spec:** `docs/superpowers/specs/2026-12-16-struct-signatures-design.md`

## Global Constraints

- Struct types are checked by compatibility (structural typing), never exact match: an expected struct type accepts any struct with every required field present by name with an accepted type; extra fields are fine; order is irrelevant.
- Compatibility recurses through `List`, `Dict`, `Table`, `TableInputStream`, `TableOutputStream`, struct fields. The language does not enforce variance.
- Equality of two struct types ignores field order.
- A struct's fields are ordered class members first, then the struct's own, each in insertion order.
- Bare `$struct` is just the struct type with no declared or known fields; nothing special-cases it (it accepts every struct only because it requires nothing). Name helpers accordingly (`empty_struct`), never "any struct". Bare `$dict` is NOT changed (stays `Dict(Empty, Empty)`).
- Pup: bump `PUP_FILE_FORMAT_VERSION` from `0` to `1` and set `PUP_SUPPORTED_LIVE_VERSIONS` to `&[(1, 2)]` only. No attempt to read or write the old format, not even for struct-free data; old peers/files fail at the preamble or handshake with the existing version-mismatch error. Simple type 15 (`STRUCT`) is removed from the decoder.
- `crush-restricted-lang` moves to the same protocol: `RESTRICTED_PUP_VERSION = 1`, and every live handshake (native commands included) accepts only (1, 2). Keep the `STRUCT = 15` number reserved in both protos so their numbering stays aligned.
- No inheritance chains: only an instance has a `class` link; member lookup is instance, then class, at most one step.
- Classes and mixins are frozen once created. Instances can't gain members; assigning a declared field is type-checked.
- `$Self` inside a class or mixin member means the host class.
- The static checker is strict for structs, with no "unknown struct" special case; a type that is `Any` at any depth counts as "might fit".
- `cargo test` needs `cargo build` first (golden tests run `./target/debug/crush`). New golden tests have no `.crush.output` unless they check printed content (CLAUDE.md).
- Commit to local master at the end of each task. Never push.

## Review Focus

1. A self-referential struct (`$s` holding itself, e.g. via a list) passed to `typeof`, used as a parameter type, or checked against a struct type — must terminate (cycle guard), not hang or overflow. Pinned in Task 4.
2. A list built from structs of differing shapes (`$list.of $($struct.of a=1) $($struct.of a=1 b=2)`, element type `Any`) passed to `|$l: $($list $($struct a=$integer))|` — a reasonable person expects it accepted, since every element has `a`: a list/dict value whose element type is `Any` is checked element by element. Pinned in Task 4.
3. Reassigning a variable holding a class instance to another instance of the same class after one of them had a field reassigned — must succeed. Pinned in Task 9.
4. A class instance sent through pup (`$users.me.do`/`$pup.to`+`$pup.from`) keeps its class link, its class stays frozen, and assigning a wrongly typed declared field still fails on the far side. Pinned in Task 8 (data) and Task 9 (behaviour).
5. A class whose instance-field list uses `$Self` (`|$next: $Self|`) — the parameter list is compiled before `class` runs, so this can't work; a reasonable person expects an error that names `Self`, not a panic or a confusing type error. Pinned in Task 9.

---

### Task 1: `OrderedSet` and ordered struct keys

**Files:**
- Create: `ordered_map/src/ordered_set.rs`
- Modify: `ordered_map/src/lib.rs` (add `mod ordered_set; pub use ordered_set::OrderedSet;`)
- Modify: `crush-lang/src/data/struct.rs:172-188` (`keys`, `fill_keys`)

**Interfaces:**
- Produces: `ordered_map::OrderedSet<K: Eq + Hash>` with `new()`, `insert(&mut self, k: K) -> bool` (false if present; position unchanged), `contains<Q>(&self, &Q) -> bool`, `remove<Q>(&mut self, &Q) -> bool`, `len`, `is_empty`, `iter() -> impl Iterator<Item=&K>` in insertion order, `IntoIterator`, `FromIterator<K>`, `Clone`, `Default`. Implemented strictly on top of `OrderedMap<K, ()>`.
- Produces: `Struct::keys(&self) -> Vec<AnyStr>` in fixed order: parent's (later: class's) keys first, then own, each in insertion order, no duplicates.

- [ ] **Step 1: Write failing unit tests** in `ordered_map/src/ordered_set.rs`: `iterates_in_insertion_order` (insert `c`,`a`,`b` → `[c,a,b]`), `reinserting_keeps_first_position` (insert `a`,`b`,`a` → `[a,b]`, second insert returns `false`), `remove_then_insert_moves_to_end`. And in `crush-lang/src/data/struct.rs`'s tests: `keys_list_parent_members_before_own` — parent with `p1`,`p2`, child with `c1`,`p1` → `keys() == ["p1","p2","c1"]`.
- [ ] **Step 2: Run** `cargo test -p ordered_map && cargo test -p crush-lang keys_list_parent` — expect compile failure / FAIL.
- [ ] **Step 3: Implement** `OrderedSet` over `OrderedMap<K, ()>`, and rewrite `fill_keys` to collect into an `OrderedSet<AnyStr>`, recursing into the parent *before* inserting own keys.
- [ ] **Step 4: Run** the same commands — PASS. Run `cargo test -p crush-lang` — no regressions.
- [ ] **Step 5: Commit** `feat: add OrderedSet and give struct keys a fixed order`.

### Task 2: `StructType` and structural compatibility in the type system

**Files:**
- Create: `types/src/struct_type.rs`
- Modify: `types/src/value_type.rs`, `types/src/lib.rs`
- Modify (mechanical, every `ValueType::Struct` use; see `grep -rn "ValueType::Struct" --include='*.rs'`): `signature/src/value_type_tokens.rs`, `signature/src/simple_signature.rs`, `crush-lang/src/command/native_signature.rs`, `crush-lang/src/serialization/value_type_serializer.rs`, `crush-lang/src/value/mod.rs`, `crush-lang/src/value/value_type.rs`, `crush-lang/src/validate/{checks.rs,mod.rs}`, `crush-lang/src/pretty.rs`, `native-journal/src/main.rs`, and every `src/builtins/**` file listed by the grep.

**Interfaces:**
- Produces in `types`:
  ```rust
  #[derive(Clone, Debug, Default)]
  pub struct StructType { pub fields: Vec<ColumnType>, pub instance_fields: Vec<ColumnType> }
  // PartialEq/Eq/Hash/PartialOrd/Ord implemented by hand: order-insensitive
  // (compare/hash each list sorted by field name).
  impl StructType {
      pub const fn empty() -> StructType;                       // both lists empty
      pub fn new(fields: Vec<ColumnType>) -> StructType;      // instance_fields empty
      pub fn required(&self) -> impl Iterator<Item=&ColumnType>; // fields then instance_fields
      pub fn field(&self, name: &str) -> Option<&ColumnType>;   // searches `fields` only
      pub fn instance_type(&self) -> StructType;              // fields ++ instance_fields as `fields`, no instance_fields
  }
  ```
  `ValueType::Struct(StructType)`; helpers `ValueType::empty_struct() -> ValueType` (const) and `ValueType::struct_of(fields: &[ColumnType]) -> ValueType`.
- Produces: `ValueType::is_compatible_with(&self, actual: &ValueType) -> bool` (self = expected), structural per Global Constraints. For struct: every `self.required()` field must be found in `actual`'s `fields` (not its `instance_fields`) with `expected_field.cell_type.is_compatible_with(&actual_field.cell_type)`. Tables/streams: same rule over columns.
- Produces: `ValueType::may_accept(&self, actual: &ValueType) -> bool` — the static variant: identical, except an `actual` that is `Any` at any depth is accepted.
- Display: `struct` when both lists empty; otherwise `struct` followed by each field rendered as `table` renders columns, then, if `instance_fields` is non-empty, ` instance` followed by those. `is_parametrized()` true when either list is non-empty; `simple_name()` returns `None` for `Struct`.
- `SimpleSignature::Struct` → `ValueType::empty_struct()`. `SimpleSignature::Dict` → `ValueType::Dict(Box::new(ValueType::Any), Box::new(ValueType::Any))` (a Rust `Dict` parameter accepts any dict; the spec's "the type `$dict` has today", `Dict(Empty, Empty)`, would make the strict checker reject every real dict argument). Remove `type_is_acceptable`'s `ValueType::Struct => matches!(actual, Dict)` arm.
- `value_type_tokens.rs`: emit `ValueType::empty_struct()` for an empty `StructType`; a non-empty one panics like `Table` does today.
- Until Task 3, the serializer writes any struct type as simple type 15 and reads 15 as `empty_struct()` (temporary; Task 3 replaces it).
- `Value::Struct(_).value_type()` returns `ValueType::empty_struct()` until Task 4.

- [ ] **Step 1: Write failing unit tests** in `types/src/value_type.rs` (or `struct_type.rs`):
  ```rust
  fn st(f: &[(&str, ValueType)]) -> ValueType  // helper building Struct(StructType::new(...))
  #[test] fn struct_accepts_superset() { assert!(st(&[("x", Float)]).is_compatible_with(&st(&[("x", Float), ("y", Float)]))) }
  #[test] fn struct_rejects_missing_field() { assert!(!st(&[("x", Float)]).is_compatible_with(&st(&[("y", Float)]))) }
  #[test] fn struct_rejects_wrong_field_type() { assert!(!st(&[("x", Float)]).is_compatible_with(&st(&[("x", Integer)]))) }
  #[test] fn empty_struct_accepts_empty_struct() { assert!(ValueType::empty_struct().is_compatible_with(&st(&[("x", Float)]))) }
  #[test] fn struct_type_equality_ignores_order() { assert_eq!(st(&[("a", Integer), ("b", String)]), st(&[("b", String), ("a", Integer)])) }
  #[test] fn compatibility_recurses_through_lists() { /* List(st x) accepts List(st x,y) */ }
  #[test] fn compatibility_recurses_through_nested_struct_fields() { /* st(p: st(x)) accepts st(p: st(x,y)) */ }
  #[test] fn instance_fields_are_required_but_not_provided() {
      // expected {fields: [len: command], instance_fields: [x: float]} rejects actual {fields:[len]}, accepts {fields:[len, x]};
      // an actual with x only in instance_fields is rejected.
  }
  #[test] fn may_accept_treats_nested_any_as_fitting() { assert!(st(&[("x", Float)]).may_accept(&st(&[("x", Any)]))); assert!(!st(&[("x", Float)]).is_compatible_with(&st(&[("x", Any)]))) }
  #[test] fn display_renders_fields() { assert_eq!(st(&[("x", Float)]).to_string(), /* same column render table uses */) }
  ```
- [ ] **Step 2: Run** `cargo test -p types` — FAIL (doesn't compile).
- [ ] **Step 3: Implement** `StructType`, the variant change, `is_compatible_with`, `may_accept`, Display, then fix every compile error across the workspace mechanically (`ValueType::Struct` → `ValueType::empty_struct()` in expressions, `ValueType::Struct(_)` in patterns). `native_signature.rs` keeps rendering an empty struct as `"struct"`; a parametrized one errors until Task 3.
- [ ] **Step 4: Run** `cargo build && cargo test -p types && cargo test -p signature && cargo test` — new tests PASS; the full suite has no new failures (the known pty/`do` failures listed in CLAUDE.md excepted).
- [ ] **Step 5: Commit** `feat: give the struct type a field signature with structural compatibility`.

### Task 3: Pup wire format for struct types (version bump)

**Files:**
- Modify: `crush-lang/src/crush.proto` (new `StructType` message, new oneof arm in `Type`; `STRUCT = 15` stays declared but is never produced or accepted)
- Modify: `crush-lang/src/serialization/value_type_serializer.rs`, `crush-lang/src/serialization/mod.rs:796,804`
- Modify: `crush-lang/src/command/native_signature.rs`
- Test: `crush-lang/src/serialization/proto_roundtrip_tests.rs` (or the serializer's own tests), `tests/pup_struct_type_round_trip.crush`

**Interfaces:**
- Consumes: `StructType` (Task 2).
- Produces: `message StructType { repeated uint64 fields = 1; repeated uint64 instance_fields = 2; }` (column-type element ids, exactly as `TableType.column_types`), serialized/deserialized with the same node-budget accounting as `TableType`.
- `PUP_FILE_FORMAT_VERSION = 1`, `PUP_SUPPORTED_LIVE_VERSIONS = &[(1, 2)]`.
- Native signature JSON: an empty struct stays `"struct"`; a parametrized one is rendered the way a table type's columns are rendered there today (mirror that code), and parsed back.

- [ ] **Step 1: Write failing tests:** unit `struct_type_round_trips` (a `Struct` with fields `x: float`, `p: struct y=$integer` and instance field `z: string` serializes and deserializes equal); unit `simple_type_15_is_rejected` (a hand-built element with `SimpleType(15)` fails to deserialize); unit `file_version_mismatch_fails_fast` (a preamble written with version `0` is rejected by `read_file_preamble`); native-signature unit test round-tripping a parametrized struct type through JSON. (The golden round-trip test needs `$struct x=$float`, so it lives in Task 5.)
- [ ] **Step 2: Run** `cargo test -p crush-lang struct_type_round_trips simple_type_15 file_version_mismatch` — FAIL.
- [ ] **Step 3: Implement** the message, serializer arms (remove the Task 2 temporary mapping), the version constants, and the native-signature form.
- [ ] **Step 4: Run** `cargo build && cargo test` — PASS, no new failures (system tests that spawn `native-*`/`*-service` binaries rebuild them from this source, so the handshake matches).
- [ ] **Step 5: Commit** `feat!: serialize struct field signatures in pup (pup version 1)`.

### Task 4: A struct value's type and value-level compatibility

**Files:**
- Modify: `crush-lang/src/value/mod.rs:576` (`value_type` for `Value::Struct`)
- Modify: `crush-lang/src/data/struct.rs` (new `Struct::value_type`)
- Modify: `crush-lang/src/value/value_type.rs:99` (`ValueTypeExt::is`)
- Test: unit tests in `crush-lang/src/data/struct.rs` and `crush-lang/src/value/value_type.rs`

**Interfaces:**
- Produces: `Struct::struct_type(&self) -> StructType` — fields from `keys()` order (Task 1), each `ColumnType` named after the member with the member value's `value_type()`, `ColumnFormat::None`. Cycle guard: a struct already on the current path contributes `ValueType::empty_struct()` (track visited struct identities, e.g. `Arc::as_ptr`, in a set threaded through a private recursive helper that also covers lists/dicts holding structs). `Value::Struct(s).value_type() == ValueType::Struct(s.struct_type())`. (Task 8 adds a class's `instance_fields`.)
- Produces: `ValueTypeExt::is(&self, value: &Value) -> bool`:
  - expected `Struct(t)`, value `Struct(s)`: for every `t.required()` field, `s.get(name)` is `Some(v)` and `field.cell_type.is(&v)`. Never builds `s`'s full type.
  - expected `List(e)`, value `List(l)`: `e.is_compatible_with(&l.element_type())`, or, if `l.element_type()` is `Any`, every element satisfies `e.is(elem)`. `Dict` likewise for keys and values.
  - everything else: unchanged (`is_compatible_with(&value.value_type())`).

- [ ] **Step 1: Write failing unit tests:** `struct_value_type_lists_members` (`{a: 1, b: "x"}` → fields `a: integer, b: string` in that order); `self_referential_struct_type_terminates` (struct whose member `me` is a list containing the struct itself → `value_type()` returns, `me`'s element type is `empty_struct()`); `is_checks_required_fields_only` (`{x: 1.0, y: 2.0}` is `struct x=$float`, isn't `struct z=$float`); `is_on_self_referential_struct_terminates`; `any_typed_list_is_checked_per_element` (list of `{a:1}` and `{a:1,b:2}` with element type `Any` is `list $(struct a=$integer)`; adding `{b:2}` makes it not).
- [ ] **Step 2: Run** `cargo test -p crush-lang struct_value_type self_referential is_checks any_typed_list` — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo build && cargo test` — PASS, no new failures. If a golden test's printed output changes because it prints a struct's type, update its `.crush.output` and say so in the commit message.
- [ ] **Step 5: Commit** `feat: derive a struct value's type from its members`.

### Task 5: `$struct` type constructor and parametrized `.of`

**Files:**
- Modify: `src/builtins/types/struct.rs` (add `__call__`; rework `of`, add `dynamic_output` for `of` and `join`)
- Test: `tests/struct_type_constructor.crush`, `tests/struct_of_parametrized.crush`, `tests/pup_struct_type_round_trip.crush`

**Interfaces:**
- Consumes: `StructType`, `ValueType::struct_of` (Task 2).
- Produces: `types.struct.__call__` — `$struct foo=$integer bar=$string` → `Value::Type(Struct(StructType::new([foo: integer, bar: string])))`; with arguments on an already-parametrized struct type → error `"Tried to set fields on a struct type that already has fields"`; without arguments → returns `this` unchanged (mirror `table.__call__`, `src/builtins/types/table.rs:40`).
- `types.struct.of` reads `context.this` (a `Value::Type`): unparametrized → today's behaviour; parametrized → unnamed args fill fields positionally in order, then named args by name; errors (each naming the field): given twice, not in the type, missing, value not `is` the field type. No coercion.
- `of`'s `dynamic_output`: parametrized receiver → `Struct(receiver_type.instance_type())`; unparametrized → fields from the arguments (named by name, unnamed `_1`, `_2`, ...; type from `ArgumentValue::Value`/`Type`, `Any` for `Unknown`).
- `join`'s `dynamic_output`: union of argument struct types with the same `_2`/`_3` renaming `join` applies at runtime; `Unknown` if any argument's type is unknown.

- [ ] **Step 1: Write failing golden tests.** `tests/struct_type_constructor.crush`:
  ```
  $P := $($struct x=$float y=$float)
  assert ($(typeof $($P.of 1.0 2.0)) == $P)
  assert ($(typeof $($struct.of x=1.0 y=2.0)) == $P)
  try { $P x=$integer } catch { |$e| $msg = $e }; assert ($msg =~ *already has fields*)
  ```
  `tests/struct_of_parametrized.crush`: `$($struct foo=$float).of foo=3` fails (`try`/`catch`, message names `foo`); missing field, unknown field, field given twice each fail naming the field; `$P.of y=2.0 x=1.0` succeeds; `$struct.of foo=3` still works. `tests/pup_struct_type_round_trip.crush`: `$t := $($struct x=$float p=$($struct y=$integer))`, round-trip `$t` through `$pup.to`/`$pup.from` and assert equality.
- [ ] **Step 2: Run** `cargo build && cargo test --test system struct_type_constructor struct_of_parametrized pup_struct_type_round_trip` — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the same — PASS; then `cargo test`, no new failures.
- [ ] **Step 5: Commit** `feat: parametrized struct types and validating .of`.

### Task 6: Struct values as parameter types; compatible reassignment and push

**Files:**
- Modify: `crush-lang/src/command/closure.rs:707-870` (`compile_signature`, `compile_signature_pure`)
- Modify: `crush-lang/src/state/scope.rs` (~line 1120, `set`)
- Modify: `src/builtins/types/list.rs` (~line 289/322, `push`)
- Test: `tests/closure_struct_parameter_types.crush`, `tests/reassignment_compatibility.crush`

**Interfaces:**
- Consumes: `Struct::struct_type`, `StructType::instance_type` (Tasks 2, 4).
- Produces: a parameter type expression evaluating to `Value::Struct(s)` resolves to `ValueType::Struct(s.struct_type().instance_type())` — the struct's members plus (from Task 8 on) a class's instance fields, all required. All three parameter kinds; the pure path accepts it when `eval_pure` yields the struct.
- `Scope::set` accepts the new value iff `old_value.value_type().is(&new_value)`; error message unchanged in shape. `$list.push` accepts an element iff `element_type.is(&value)`.

- [ ] **Step 1: Write failing golden tests.** `tests/closure_struct_parameter_types.crush`:
  ```
  $sample := $($struct.of x=1.0 y=2.0)
  $f := {|$p: $sample| $p.x}
  assert ($($f $($struct.of x=3.0 y=4.0 z=5.0)) == 3.0)
  try { $f $($struct.of x=3.0) } catch { |$e| $msg = $e }; assert ($msg =~ *y*)
  $g := {|$p: $($struct x=$float)| $p.x}
  $h := {|$p: $(typeof $sample)| $p.y}
  ```
  with assertions that `$g`/`$h` accept wider structs and reject a struct whose `x` is an `integer`. `tests/reassignment_compatibility.crush`: `$s := $($struct.of a=1); $s = $($struct.of a=2 b=3)` succeeds; `$s = $($struct.of b=1)` fails; `$l := $($list $($struct a=$integer)).new; $l.push $($struct.of a=1 b=2)` succeeds, pushing `$($struct.of b=1)` fails; `$i := 1; $i = "x"` still fails.
- [ ] **Step 2: Run** `cargo build && cargo test --test system closure_struct_parameter_types reassignment_compatibility` — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — PASS; `cargo test`, no new failures.
- [ ] **Step 5: Commit** `feat: struct values as parameter types; compatible reassignment`.

### Task 7: Builtins declare their struct outputs; strict static checking

**Files:**
- Modify: `src/builtins/host.rs` (`memory`, `cpu.load`), `src/builtins/users.rs` (`me`, `__getitem__`), `src/builtins/groups.rs` (`__getitem__`), `src/builtins/pty/create.rs`, `src/builtins/types/table_input_stream.rs` (`__getitem__`, `pipe`), `src/builtins/types/table.rs` (`__getitem__`), `src/builtins/grpc/client.rs` (message types from descriptors), `native-journal/src/main.rs` (`data` column stays `empty_struct()`)
- Modify: `crush-lang/src/validate/checks.rs` (`type_is_acceptable`)
- Test: `tests/validate_struct_outputs.crush`, `src/lang_tests/validate_tests.rs`

**Interfaces:**
- Consumes: `ValueType::struct_of`, `may_accept` (Task 2).
- Fixed outputs: a `static <NAME>_OUTPUT_TYPE: [ColumnType; N]` per builtin (pattern: `MEMBERS_OUTPUT_TYPE` in `src/builtins/types/mod.rs`) whose names and types match exactly what the builtin's code builds; `output = Known(ValueType::struct_of(&<NAME>_OUTPUT_TYPE))`. `$users.me`/`$users[...]` share one list, matching the users table's columns.
- `table.__getitem__`/`table_input_stream.__getitem__`: `dynamic_output` returning `Struct` of the receiver type's columns (`Unknown` if the receiver type is unknown).
- `type_is_acceptable(expected, actual)` uses `expected.may_accept(actual)` in place of `is_compatible_with`; its other documented exceptions stay.

- [ ] **Step 1: Write failing tests.** Rust validate tests (existing style in `src/lang_tests/validate_tests.rs`): `struct_output_missing_field_is_flagged` (`{|$p: $($struct nosuch=$integer)|} $($host.memory)` flagged); `struct_output_with_required_fields_passes` (a parameter needing one real `host.memory` field isn't flagged); `table_getitem_has_table_columns` (indexing a statically-typed table gives a struct with its columns); `nested_any_field_is_not_flagged`. A golden `tests/validate_struct_outputs.crush` asserting at runtime that `$($host.memory)` is its declared type: `assert ($(typeof $($host.memory)) =~ $($struct ...declared fields...))`, likewise `$users.me`.
- [ ] **Step 2: Run** `cargo build && cargo test struct_output table_getitem nested_any_field validate_struct_outputs` — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — PASS; then `cargo test`: every existing golden test must still pass static validation; any that is now flagged is either a real bug (write it down in `todo.md` with a repro, per CLAUDE.md) or a checker false positive (fix the checker).
- [ ] **Step 5: Commit** `feat: struct-returning builtins declare their fields; strict struct checking`.

### Task 8: Struct data model for classes, mixins and instances

**Files:**
- Modify: `crush-lang/src/data/struct.rs` (`StructData`)
- Modify: `crush-lang/src/crush.proto` (`Struct` message), `crush-lang/src/serialization/struct_serializer.rs`, `crush-lang/src/serialization/capture.rs:288`, `crush-lang/src/serialization/scope_serializer.rs:114`, `crush-lang/src/serialization/mod.rs:1987`, `crush-lang/src/helper/protocol.rs:276`
- Test: unit tests in `struct.rs` and `struct_serializer.rs`

**Interfaces:**
- Produces in `StructData`: `class: Option<Struct>` (renames `parent`) and `kind: StructKind`:
  ```rust
  pub enum StructKind {
      Data,                                  // $struct.of, row structs, instances
      Class { instance_fields: Vec<ColumnType>, pattern: StructType },
      Mixin { instance_fields: Vec<ColumnType>, requires: Vec<ColumnType> },
  }
  ```
  Constructors: `Struct::new(members, None)` (data), `Struct::new_instance(fields: Vec<(AnyStr, Value)>, class: Struct) -> CrushResult<Struct>` (errors unless `class` is a `Class`), `Struct::new_class(members, instance_fields, pattern) -> Struct`, `Struct::new_mixin(members, instance_fields, requires) -> Struct`. Accessors `kind()`, `class()`, `is_frozen()` (true for `Class`/`Mixin`).
- Lookup (`get`, `keys`, `map`) goes instance → class, one step; the class has no `class`. `set_parent`/`parent()` are removed; callers use `class()`.
- `struct_type()` (Task 4): for a `Class`, `pattern` as stored (computed once at creation); for a `Mixin`, members' types plus `instance_fields` as `instance_fields`; for data/instances, derived as before.
- Pup `Struct` message: replace the `parent` oneof with `class` (same shape), add `kind` (oneof: data / `ClassKind { instance_fields, pattern }` / `MixinKind { instance_fields, requires }`, column-type ids). Version stays `1` (Task 3's bump; nothing released in between).
- Old `class`/`new` (`src/builtins/types/mod.rs`) keep compiling by building instances with `new_instance`, but parent chains (`class $parent`) error from here until Task 9 replaces `class`. Golden tests that depend on chains (`pup_round_trips_instance_of_deep_class_chain`) may fail between Task 8 and Task 9; Task 9 rewrites them.

- [ ] **Step 1: Write failing unit tests:** `instance_looks_up_class_members` (instance `{x}` with class `{len}`: `get("len")` found, `keys() == [len, x]`); `new_instance_requires_a_class` (data struct as class → error); `class_struct_type_is_its_pattern`; `class_instance_round_trips_through_pup` (instance + class serialize/deserialize; class link, kind and instance fields preserved; two instances of one class share one class after deserializing).
- [ ] **Step 2: Run** `cargo test -p crush-lang instance_looks_up new_instance_requires class_struct_type class_instance_round_trips` — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — PASS; `cargo build && cargo test`, no new failures beyond deep-chain class tests noted above.
- [ ] **Step 5: Commit** `refactor!: replace struct parents with a one-step class link`.

### Task 9: New `class`, `new` and the root mixin

**Files:**
- Create: `src/builtins/types/class.rs` (move `Class`, `new`, `root_struct_value`, `SetAttr`, `GetItem`, `SetItem` here from `src/builtins/types/mod.rs`)
- Modify: `src/builtins/types/mod.rs` (TYPES_ENTRIES, declarations)
- Modify: `crush-lang/src/validate/mod.rs` (carve-out for class bodies)
- Modify: the 11 golden tests using `class` (`grep -l "(class" tests/*.crush`), `class`'s help examples, `src/lang_tests/{validate_tests,highlight_tests}.rs` cases using `class`
- Test: `tests/class.crush` (rewritten), `tests/class_frozen.crush`, `tests/class_instances.crush`, `tests/class_self_reference.crush`

**Interfaces:**
- Consumes: Task 8's constructors; `Closure` jobs via `CrushCommand::jobs()`; `match`'s AST-reading pattern (`src/builtins/control/match.rs:75-105`).
- `class [mixins=<list>] <command>` (`mixins` consumed in Task 10; here it must be absent or empty):
  - The argument must be a closure with a signature (`ClosureType::Command`); its compiled parameters (`CrushCommand::arguments()`) give the instance fields: name, `value_type`, `default`, description. Only normal parameters; `@`/`@@` → error.
  - Each body job must be one invocation whose command is a bare `Identifier` (the member name) with exactly one argument; else error naming the statement. Duplicate names → error.
  - Pass 1: evaluate non-`ClosureDefinition` arguments in the body closure's defining scope (add `CrushCommand::definition_scope(&self) -> Option<Scope>`, implemented by `Closure`).
  - Build the pattern `StructType { fields: root-mixin members + pass-1 members + one `command` field per closure-literal member, instance_fields }`, create the class with `Struct::new_class`, then pass 2: evaluate each `ClosureDefinition` in a child of the defining scope where `Self` is declared as the class struct, and insert it. Freezing = the struct is a `Class`.
- The root mixin: a `Mixin`-kind struct with `new`, `__setattr__`, `__getitem__`, `__setitem__`; its members are copied into every class first (anything later overrides). `$Self`-free, so it needs no recompilation.
- `new` (`this` = the class): binds its arguments against the instance-field parameters exactly as a closure call binds (reuse `bind_arguments`, `crush-lang/src/command/closure.rs:158`, exposing what's needed), creates the instance with `Struct::new_instance`, then, if the class has an `__init__` member, calls it with no arguments and `this` = the instance; a failure propagates. Calling `new` on a non-class → error.
- `__setattr__`/`__setitem__` (`this` = target): allowed only when the target is an instance and the name is a declared instance field of its class and the value `is` that field's type; otherwise an error naming the name and class (assigning on a class: "classes are frozen").
- Dynamic outputs: `class` → `Struct(pattern)` computed from the literal when the argument is `ArgumentValue::Value(Value::Command(c))` (member types: `command` for closure literals, a literal value's type, else `Any`), otherwise `Unknown`; `new` → `Struct(receiver.instance_type())`, `Unknown` if the receiver type is unknown.
- Validator: `CarveOutKind::ClassBody` for `global.types.class` (and `global.types.mixin`, Task 10): a body statement's leading identifier is exempt from command resolution; closure-literal members are validated as closures with `this` and `Self` seeded as unknown.
- `cast <value> <type-or-struct>` (new builtin, `src/builtins/types/mod.rs`, declared like `convert`): resolves its second argument exactly as a closure parameter annotation does (a `Value::Type` as-is; a `Value::Struct` via `struct_type().instance_type()` — factor that resolution out of `compile_signature` into one shared function and use it in both places). If the resulting type `is` the value, send the value itself unchanged; otherwise error naming the first missing or mismatched field (add `fn mismatch(&self, value: &Value) -> Option<String>` next to `ValueTypeExt::is`, returning a description of the first failure, and use it for this message and for closure-argument type errors). `dynamic_output`: the resolved type when the second argument is statically known (`ArgumentValue::Value`), else `Unknown`.
- Self-referencing field types (`|$next: $Self|`) fail when the body closure is created; the error must name `Self` — make the existing unknown-variable error do so (no special case if it already does).

- [ ] **Step 1: Write failing golden tests.** `tests/class.crush` (rewritten): the spec's `$Point` (`len`, `__add__ {|$other: $Self| ...}`, `from_polar`, `dimensions 2`); `$($Point.new 1.0)` gets `y == 0.0`; `+` works; `$Point.dimensions == 2`; `__init__` runs with no arguments and can set a field. `tests/class_frozen.crush`: `$Point.len = {...}` fails; `$p.z = 1.0` fails naming `z`; `$p.x = "s"` fails naming `x`; `$p.x = 5.0` works. `tests/class_instances.crush`: `|$q: $Point|` accepts a `$Point` instance and rejects `$($struct.of x=1.0 y=2.0)` (no `len`); reassigning `$p` to another instance after `$p.x = 9.0` succeeds (Review Focus 3); an instance round-trips through `$pup.to`/`$pup.from` and `$q.x = "s"` still fails on the copy (Review Focus 4). `tests/class_self_reference.crush`: `class {|$next: $Self|}` fails with a message containing `Self` (Review Focus 5). `tests/cast.crush`: `$i := $($Point.new 1.0 2.0); $j := $(cast $i $Point); $j.x = 5.0; assert ($i.x == 5.0)` (the same value comes back, not a copy); `cast $($struct.of x=1.0 y=2.0) $Point` fails naming `len`; `cast 5 $integer` returns `5`; `cast "a" $integer` fails. Plus validate tests: `$v := $(cast $($json.from ...) $($struct x=$float))` then `{|$q: $($struct x=$float)| ...} $v` is not flagged, while `{|$q: $($struct y=$float)| ...} $v` is (the cast made the type known).
- [ ] **Step 2: Run** `cargo build && cargo test --test system class` — FAIL.
- [ ] **Step 3: Implement**, then migrate every remaining `class` user (golden tests, help examples, lang tests). `pup_round_trips_instance_of_deep_class_chain.crush` becomes `pup_round_trips_class_instance.crush` (an instance with a class whose members include a closure capturing another instance).
- [ ] **Step 4: Run** `cargo build && cargo test` — PASS, no new failures.
- [ ] **Step 5: Commit** `feat!: frozen classes declared from a closure literal`.

### Task 10: Mixins and `bind`

**Files:**
- Modify: `crush-lang/src/command/closure.rs` (keep `signature: Arc<[ParameterDefinition]>` in `ClosureType::Command`; serialize it; `recompile`)
- Modify: `crush-lang/src/command/mod.rs` (trait methods), `crush-lang/src/crush.proto` (`CommandClosure` gains a `SignatureDefinition`; new `BoundCommand` message)
- Create: `crush-lang/src/command/bound.rs` (`BoundCommand`)
- Create: `src/builtins/types/command.rs` (methods table for `ValueType::Command` with `bind`; wire into `resolve_fields`)
- Modify: `src/builtins/types/class.rs` (`mixin`, `mixins=` in `class`)
- Test: `tests/mixin.crush`, `tests/mixin_conflicts.crush`, `tests/bind.crush`, unit tests for `recompile` and `BoundCommand` serialization

**Interfaces:**
- Consumes: Task 8 `Struct::new_mixin`, Task 9 class assembly.
- Produces: `CrushCommand::recompile_with_self(&self, self_value: &Value, state: &GlobalState) -> Option<CrushResult<Command>>` — default `None`; `Closure` rebuilds itself with `Closure::command(name, signature, jobs, &child_of_parent_scope_with_Self_declared, state, source)`. Closure pup form carries the `SignatureDefinition` (existing `signature_definition` serializer).
- `mixin [requires=<command>] [mixins=<list>] <command>`: body read exactly like `class` (fields, members, pass 1/2) except pass 2 binds `Self` to the mixin itself; result via `Struct::new_mixin`. `requires`: a closure literal whose parameters give `requires` (name + type); non-empty body or a default → error. Nested `mixins=` flatten (fields, members, requires).
- `class mixins=...`: after the root mixin, for each mixin in order copy its members, recompiling every closure member with `recompile_with_self(class)`, and append its instance fields; then the class's own members and fields. Same member from two mixins, not defined by the class → error naming member and both mixins. A field declared again must be accepted by the earlier declaration (`earlier.is_compatible_with(later)`), else error naming the field. `new`'s parameters: mixins' fields in order, then the class's own. After assembly, the class's pattern must satisfy every mixin's `requires` (`StructType::new(requires).instance_type()` compatible with the class pattern's instance type) — else error naming the first unmet requirement and the mixin.
- `$cmd.bind $value` → `BoundCommand { inner, this: value }`; invoking it evaluates `inner` with `context.this = Some(value)`. If `value` is an instance and `inner` supports `recompile_with_self`, `inner` is first recompiled with `Self` = the instance's class. Help/arguments delegate to `inner`. Pup: `message BoundCommand { uint64 command = 1; uint64 this = 2; }`.
- Mixin dynamic output: its `struct_type()` computed from the literal, as `class`'s.
- Calling a mixin member directly (`$Ordered.max ...`) binds `this` to the mixin like any member call; it is meaningful only through `bind`.

- [ ] **Step 1: Write failing tests.** `tests/mixin.crush`: the spec's `$Ordered` (`requires={|$cmp: $command|}`, `max`, `between`) and `$Version` with `cmp`; `$($v1.max $v2)` returns the larger; a `$Depth` mixin contributing `|$z: $float = 0.0|` in a class with `|$x: $float $y: $float|`: mixin fields come first, so `$($C.new 1.0 2.0 3.0)` gives `z == 1.0`, `x == 2.0`, `y == 3.0`; `|$x: $Ordered|` accepts a `$Version` instance; a mixin method's `|$o: $Self|` rejects an instance of another class. `tests/mixin_conflicts.crush`: missing requirement fails naming `cmp`; two mixins defining `max` fails unless the class defines `max`; conflicting field types fail naming the field; `requires` with a body or default fails; `$Ordered.new` fails. `tests/bind.crush`: a class overriding `max` calls `$($Ordered.max.bind $this) $o` and gets the mixin's result; `bind` on an ordinary method passes it as a callback; a bound command round-trips through pup. Unit: `recompiled_closure_sees_new_self`, `closure_signature_definition_round_trips`.
- [ ] **Step 2: Run** `cargo build && cargo test --test system mixin bind && cargo test -p crush-lang recompiled_closure closure_signature_definition` — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — PASS; `cargo test`, no new failures.
- [ ] **Step 5: Commit** `feat: mixins and command bind`.

### Task 11: Classes, mixins, struct types and `cast` in expression mode

In expression mode a closure body is parsed as expression-mode statements, so `len {...}` inside `(class {...})` doesn't parse as a member declaration. `match` has the same shape and is handled with dedicated grammar; classes and mixins follow that precedent exactly.

**Files:**
- Modify: `crush-lang/src/lalrparser.lalrpop` (alongside `match`'s rule, line ~152, and `MatchArmList`/`MatchArm`, ~237-257)
- Modify: `crush-lang/src/ast/lexer.rs` (`keyword_token`, ~749), `crush-lang/src/ast/node.rs` (new `class_expr`, next to `match_expr`, ~768), `crush-lang/src/ast/mod.rs` if the depth check needs the new node
- Modify: `crush-lang/src/validate/mod.rs` only if the desugared form isn't already recognised by Task 9/10's carve-out
- Test: `tests/expression_mode_classes.crush`, lexer/parser unit tests next to the existing `match` ones

**Interfaces:**
- Consumes: Task 9/10's `class`/`mixin` commands, unchanged. The grammar only desugars; there is no second implementation.
- Expression-mode syntax:
  ```
  ($Point := class {
      |$x: $float $y: $float = 0.0|
      len {|| $math.sqrt($this.x * $this.x + $this.y * $this.y)}
      __add__ {|$other: $Self| $Self.new(x=$this.x + $other.x, y=$this.y + $other.y)}
      dimensions 2
  })
  ($V := class mixins=[$Ordered] { |$major: $integer| cmp {|$o| $this.major - $o.major} })
  ($Ordered := mixin requires={|$cmp: $command|} { max {|$o: $Self| ...} })
  ```
  `class`/`mixin` optionally take named arguments written as in command mode (`name=<expr>`, no parentheses), then a block. The block's optional leading signature is the field list; each following statement is a member: a bareword name followed by one expression, mirroring a match arm's keyword-then-value shape. `Node::class_expr(keyword_location, kind: ClassKind /* Class | Mixin */, arguments: Vec<Node>, signature, members: Vec<(TrackedString, Node)>, end_location) -> Box<Node>` desugars to the same command-mode invocation of `global.types.class`/`global.types.mixin` that Task 9/10 read — the AST of a command-mode class literal — so `class` reads both identically.
- `class` and `mixin` become keywords via `keyword_token`, as `match` is. Command-mode `$(class {...})` must keep working (add the command-mode grammar rule `match` has, if `match` has one; otherwise make the keyword desugar to the same invocation in both modes), and these must keep working as ordinary words: member access `$x.class`, a named argument `class=1`, a column or field named `class`, and a quoted `"class"`. If any of them can't be kept, stop and report it as a ruling.

- [ ] **Step 1: Write failing tests.** Parser unit tests (next to `match`'s): the class and mixin forms above parse, including with several named arguments (`mixin requires={...} mixins=[$A] {...}`), and desugar to the same AST as their command-mode forms. Golden `tests/expression_mode_classes.crush`, entirely in expression mode:
  - define `$Point` as above; `$p := $Point.new(1.0, 2.0)`; `$p.len()` is `sqrt(5)`; `($p + $Point.new(1.0)).x == 2.0`; `$Point.dimensions == 2`;
  - a class with `mixins=[$Ordered]` and `cmp`; `$a.max($b)` returns the larger; a super-call `$Ordered.max.bind($this)($o)` works — if expression mode can't call a call's result, assert the two-step form `$m := $Ordered.max.bind($this); $m($o)` and add the chained form to `todo.md` as a bug with this repro (CLAUDE.md);
  - `$P := $struct(x=$float, y=$float)`; `$P.of(1.0, 2.0)` and `$P.of(x=1.0, y=2.0)` work; `$P.of(x=1)` fails naming `x`;
  - `cast($p, $Point)` returns `$p`; `cast($($struct.of x=1.0), $Point)` fails;
  - `$x.class`, `class=1` as a named argument, and a struct member named `class` still work.
- [ ] **Step 2: Run** `cargo build && cargo test --test system expression_mode_classes && cargo test -p crush-lang class_expr` — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — PASS; `cargo test`, no new failures (the full golden suite also re-checks that no existing script uses `class`/`mixin` as a bare word in a way the new keywords break).
- [ ] **Step 5: Commit** `feat: class and mixin literals in expression mode`.

### Task 12: Documentation

**Files:**
- Modify: `docs/language_reference.md` ("Crush types" → "Parameterized types": struct types and compatibility; "Creating custom types": `$struct`/`.of`, `class`, mixins, `bind`, `cast`, `$Self`, frozen classes, each shown in both command and expression mode; "Syntactic sugar in expression mode": `class`/`mixin`; "Special methods": `__init__` takes no arguments, `__setattr__` rules; "Closures": struct-typed parameters; "Reassigning a variable": compatibility)
- Modify: `docs/builtins.html` (regenerate)
- Modify: `todo.md` (remove anything this work resolved)

- [ ] **Step 1:** Update the reference; every shell example in the changed sections must run: paste each into a scratch `.crush` file and run it with `./target/debug/crush`.
- [ ] **Step 2:** `cargo build && ./target/debug/crush generate_docs.crush > docs/builtins.html`.
- [ ] **Step 3: Run** `cargo test` — no new failures.
- [ ] **Step 4: Commit** `docs: struct signatures, classes and mixins`.
