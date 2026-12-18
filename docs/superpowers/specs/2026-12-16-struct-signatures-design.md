# Struct signatures, frozen classes and mixins — design

## Intent

Today every struct has the one type `struct`, so nothing — neither a closure's
parameter list nor the static checker — can say "a struct with an `x` and a `y`".
This gives the struct type a field signature, like a table's, and checks struct
types by *compatibility* (structural typing) rather than identity, so code can declare
what shape of struct it needs and have that checked: statically where the checker
can see it, at runtime always.

Making that checking trustworthy needs struct shapes that don't change behind the
checker's back, so classes are redesigned at the same time: a class is declared all
at once, in one literal, and is frozen from then on. Its instances have a fixed set
of fields. There is no inheritance; mixins add reusable fields and behaviour to classes.

This is a prototype meant to land on master and be built on, not thrown away.

## Goals

- `ValueType::Struct` carries a field signature, the same shape as
  `ValueType::Table`'s.
- A struct value's type is derived from its members, its own and its class's.
- Struct types can be written in the language: `$struct foo=$integer bar=$string`.
- `.of` on a parametrized struct type validates its arguments against it.
- Closure parameters can be typed with a struct type, `typeof` something, or a
  struct value standing for "compatible with this struct".
- Classes are declared in one literal whose parameter list declares the instance
  fields (and is `new`'s signature) and whose body declares the members. Classes
  are frozen once created; instances can't gain members.
- No inheritance chains: an instance refers to its class, and nothing else has a
  parent. Reuse is through mixins: reusable bundles of instance fields and members,
  with declared requirements on the host class, and `bind` to call a mixin's
  version of a method a class overrides.
- Every builtin that returns a struct declares which fields it returns.
- The static checker checks struct compatibility strictly.

## Non-goals

- Changing `$dict`'s meaning (bare `$dict` is `Dict(Empty, Empty)` today). Recorded
  in `todo.md` for later evaluation.
- Overloadable comparison operators.
- A `super` keyword (`bind` covers it; see Mixins).
- Caching struct types (see "A struct value's type").

## Anti-goals

- A builtin whose struct output can't be described. A builtin that returns a struct
  declares its fields; one that really can't know (the codecs, `dbus`, `grpc` calls)
  declares `Unknown` output, as it already does. The checker gets no special case
  for "a struct whose fields we don't know".
- Exact-match struct typing anywhere. A struct type never means "exactly these
  fields".
- Keeping the old mutable `class` API alongside the new one.

## The type

`ValueType::Struct(Vec<ColumnType>)`: the required fields. `$struct` is simply the
struct type with no declared or known fields. Nothing treats it specially: by the
ordinary compatibility rule it accepts every struct, because it requires nothing. Renders as `struct` when empty,
otherwise `struct foo=$integer bar=$string`, reading like `table`'s render.
`is_parametrized()` is true for a non-empty signature. Equality of two struct types
ignores field order.

## Compatibility

`ValueType::is_compatible_with(&self, actual)` (self is the expected type, as
today) becomes structural:

- `Any` accepts everything; `OneOf` accepts if any member does (unchanged).
- An expected `Struct(fields)` accepts an actual `Struct(actual_fields)` if every
  expected field is present in `actual_fields` by name with a type the expected
  field's type accepts. Extra fields are fine; order is irrelevant.
- Compatibility recurses through every parametrized type: `List(e)` accepts
  `List(a)` if `e` accepts `a`; `Dict` likewise for key and value; `Table`,
  `TableInputStream` and `TableOutputStream` accept if every expected column is
  present with an accepted type. (Deliberate: a list of wide structs is accepted
  where a list of narrow ones is expected. The language doesn't enforce variance.)
- Everything else stays `==`.

Checking a *value* (`ValueTypeExt::is`) doesn't build the value's full type first:
a struct value is checked against `Struct(fields)` by looking each expected field
up on the value (`Struct::get`, so an instance's class members count) and checking that
member recursively. This is cheap and terminates on self-referential structs,
since recursion follows the finite expected type. A list or dict value is checked
through its own declared element type.

## A struct value's type

`Value::Struct(s).value_type()` is computed on demand from the struct's current
members, its own and its class's, each member contributing a field with its value's type.
Fields are in a fixed order: the class's members before the instance's own, each in
insertion order. `Struct::keys()` today collects into a `HashSet`; it switches to a
new `OrderedSet` in the `ordered_map` crate, built directly on `OrderedMap` (a set of
keys whose iteration preserves insertion order). A struct already being visited on
the current path contributes `Struct(vec![])` (cycle guard).

Computed on demand, not cached, because data structs from `$struct.of` can contain
mutable values and a cache would need invalidation; a cache can come later if
profiling calls for it. (Classes are frozen, so a class's own type is computed
once, at creation — see Classes.)

`List::new_without_type` keeps its rule (the common type if all elements' types are
equal, else `Any`).

## Writing struct types

- `$struct` is the type value `Struct(vec![])`.
- `$struct foo=$integer bar=$string` calls the type's `__call__` with named type
  arguments, as `$list`/`$dict`/`$table` do, returning
  `Struct([foo: integer, bar: string])`. Called with arguments on an
  already-parametrized struct type it's an error; without arguments it returns the
  type unchanged — `table.__call__`'s rules.
- `typeof $v` on a struct gives its derived type.

## `.of`

`$struct.of` is a method on the struct type, called with `this` = the type.

- Unparametrized (`$struct.of foo=3 "x"`): as today; unnamed values are `_1`, `_2`,
  ... .
- Parametrized (`$xy := $($struct x=$integer y=$integer)`; `$xy.of x=1 y=2` or
  `$xy.of 1 2`): unnamed arguments fill the type's fields positionally, in order,
  then named arguments fill fields by name. Error to give a field twice, give one
  the type lacks, leave one out, or give a value its field's type doesn't accept
  (`$($struct foo=$float).of foo=3` fails: `3` is an `integer`). No coercion. The
  result is a plain, immutable data struct.

## Closure parameters

A parameter's type expression (`|$p: <expr>|`) may evaluate to:

- a `Value::Type` — as today, including parametrized struct types:
  `|$p: $($struct x=$float)|`, `|$p: $(typeof $sample)|`;
- a class or mixin (a `Value::Struct` of either kind) — new: "an instance of this
  class", or of any class including this mixin. The parameter's type is its *pattern
  type*: its members' types plus its instance fields (for a mixin, those it
  contributes). So `|$first: $point|` requires `$point`'s methods and shared values and
  its instance fields — i.e. accepts point-like instances. A plain data struct is a
  value, not a type, and is rejected (see the `Value::as_type` note below).

Anything else stays an error. Applies to all three parameter kinds (normal, `@`,
`@@`) and to `compile_signature_pure`.

> **Implementation note: `Value::as_type` (user decision).** Only a *class or mixin*
> struct reads as a type, not any struct: "If it is a type variant, it returns itself.
> If it is a class, it returns the struct signatures. Otherwise it fails." A mixin is
> accepted too (its pattern; an extension of that wording). A plain data struct is an
> error ("Expected a type or a class, got a data struct ..."); `|$p: $(typeof
> $sample)|` requires a sample's type. `Value::as_type` returns an `Arc<ValueType>`
> (a `Value::Type`'s own `Arc`, or a new one around the class's shared pattern
> `Arc<StructType>`, so no type is deep-copied) and is used everywhere a value is
> read as a type: closure parameter annotations (`compile_signature`,
> `compile_signature_pure`, the static checker's parameter seeds), `cast`, every
> `#[signature]` field declared `ValueType` (so `one_of`, `list`, `dict`, `$struct`,
> `table`, `convert`, csv columns, ... all accept a class), and `List::dump_type`.
> A method parameter may use `$self` (`|$n: $(one_of $self $empty)|`); a field type
> still can't.

## Variable reassignment and `push`

`Scope::set` (reassignment with `=`) today requires the new value's type to equal
the old value's. It becomes compatibility: the new value must be accepted by the
old value's type. So a struct variable can be reassigned a struct with at least the
old one's fields (with accepted types), and an incompatible reassignment fails.
`$list.push` uses the same rule against the list's element type. If this causes
trouble in practice, revisit it.

> **Implementation note: reassignment compares types, during validation (user
> decision).** "When it comes to reassignment, the *type* of the new value should be
> compatible with the type of the old value. Never look at the new value itself, only at
> its type. Do this during the compilation validation step." This supersedes the earlier
> note that compared the old and new values member by member. The rule is
> `old_type.is_compatible_with(new_type)`: a data struct's type is derived from its
> members, a list's or dict's type is its declared parametrization, an instance's type
> is its class's pattern. The static validator (`DeclarationKind::Set` in
> `validate::walk_jobs`) checks it whenever both static types are known, with
> `may_accept`: a static type has `any` wherever part of it isn't known, so an `any` in
> the new type "might fit" and only reassignments that can't succeed are rejected
> (`is_compatible_with` would falsely reject `$l = $($list.of 1 2)` on a `list $integer`:
> `$list.of`'s declared output is `list $any`, but the list it returns declares
> `list $integer`, so the runtime accepts it). For types without `any`, both give the
> same answer. To
> know the types in the common cases, validation now also types `$($($list $integer).new)`
> and `$($($dict $k $v).new)` (a `$(list $t)`/`$(dict $k $v)` substitution of known types
> is a known type value, `known_parametrized_type`; `new` has a `dynamic_output`) and
> `$($point.new ...)` for a `$point := $(class ...)` declared in the same code
> (`TypeEnv::set_instance_type`, through a resolver `class` installs, since a class's own
> static type lists only its members). `Scope::set` keeps a type-only runtime backstop,
> `old.value_type().is_compatible_with(&new.value_type())`, for what validation couldn't
> type (an untyped closure parameter, a command of unknown output type, code that isn't
> validated). An actual `one_of` type is now compatible when each of its types is (an
> instance with a `one_of` field, reassigned from a pup copy, compares two `one_of`s).

> **Implementation note: a variable has a declared type (user decision, "option A").**
> The runtime check used to compare against the variable's *current* value's type, so a
> struct variable ratcheted narrower with each reassignment while the static checker
> tracked its first type. Now every declaration records the variable's declared type in
> its scope, and every reassignment (`=`, `$var.set`, destructuring `=`) is checked
> against it, never against the current value's type: `$x := $($struct.of a=1); $x =
> $($struct.of a=1 b=2); $x = $($struct.of a=1)` works, and validation and the runtime
> give the same answer. The declared type is the type of the value declared with
> (`:=`, `$var.let`, destructuring `:=`, a `for` loop variable, a block's arguments, an
> unannotated closure parameter -- an instance's is its class's pattern, a list's or
> dict's its parametrization), or a closure parameter's annotation (`|$v: $(one_of
> $integer $string)|` can be reassigned a string after being bound to an integer). A
> value's type never changes (a data struct is immutable, a list or dict keeps its
> declared element types, an instance its class's pattern), so `ScopeData` stores a
> declared type, in a map beside `mapping` (lookups cost what they did), only once it
> can differ from the value's: given explicitly (a parameter's annotation, pup) or by
> the first reassignment, which records the old value's type. `$var.unset` drops it; a
> new declaration starts afresh. `$var.list` shows declared types. Pup carries a
> variable's declared type in its scope `Member` element (`declared_type`, written only
> where the scope has one); the reader checks that the value fits it, and a member
> without one (also every file written before it existed) has its value's type.
>
> **Implementation note: a parameter annotated `$any` (user decision).** "`{|$v: $any|
> …}` should make `$v` accept any later reassignment." A parameter annotated `$any`
> used to be declared with its value's type, like an unannotated one, since both
> compiled to `Any`. Now `ParameterDefinition` holds an unannotated parameter's type as
> `None`, and the compiled `Parameter` has an `annotated` flag, so an annotated `$any` is
> declared `$any` (`redeclare_typed`), an unannotated parameter still with its value's
> type. The flag only matters for `Any`: any other type is declared either way, and
> every builtin, native and class-field parameter sets it `false`. A closure's
> signature shows an annotated `$any` (`|$v: $any|`) and nothing for an unannotated
> parameter. On `@`/`@@` the annotation is the element type and the variable is
> declared as its list or dict, so the flag only changes how it is shown. The
> validator already left both kinds of parameter typed unknown, so it accepts any
> reassignment of either (the runtime refuses the unannotated one's). Pup: the compiled
> `Parameter` carries `annotated` (field 11, false in older files: a parameter
> annotated `$any` in one of them binds as before); the parameter as written still
> writes an unannotated parameter's type as the literal value `any`, as before, which
> an annotation never is (`$any` is a variable), and reads that literal back as no
> annotation, so readers of either age read what they always did.

> **Implementation note: storing vs. checking (user decision).** "`$i.l = $l` should
> absolutely validate against the actual type of the list parametrization, never what
> values it currently happens to hold." `ValueTypeExt::is` looks at what a list or dict
> declaring no element type holds (so `$list.of` of differently shaped structs passes for
> a list of a struct type); `ValueTypeExt::stores` takes a list or dict by the element
> types it declares, never by its contents. Everything that *stores* a value where a
> type is declared uses `stores`: declared fields (`new`, `__setattr__`, defaults, class
> and mixin members), `List::set`/`append`/`insert` and `push`, `Dict::insert`, a struct
> type's `.of`, a typed stream's rows (`pipe.rs`'s `validate`), a variable's
> reassignment, and pup's list and dict readers (through `List::append`/`Dict::insert`)
> and validation pass. Checks that store nothing keep `is`: `cast`, a type's
> `__is__`/`__is_not__` (`=~`, `like`, `match`'s `is` arm) and completion.
> This also restores master's behavior for `push` (49aa438f had switched it from type
> equality to `is`): pushing a `list $any` holding only integers onto a
> `list $($list $integer)` fails again.
>
> **Closure parameters (later user decision).** "Closure parameters should also check
> type, not content." A parameter holds its value, so `bind_arguments` uses `stores`
> (and `store_mismatch` for the error) for every parameter: positional, named, the
> elements an `@`/`@@` collector gathers, and a single value appended to a list-typed
> parameter given by name more than once; `new` binds through the same code. This
> removes the old disagreement where a `list $any` holding `1` was refused by name (the
> named path already compared declared element types) but accepted positionally into a
> `list $integer` parameter. Builtin `#[signature]` arguments never used `is`: they
> match on the value's variant, and a list argument is read element by element into a
> new Rust `Vec` (`dump_*`), after checking the list's declared element type with
> `is_compatible_with`, so a `list $any` is refused there too, by type.

## Checked casts: `cast`

`cast $x $target` checks that `$x` is compatible with `$target` and, if so, returns `$x`
itself: the same value, not a copy or a conversion. If not, it fails with an error
naming the first missing or mismatched field. Its only effect is on what the static
checker knows: the result's type is `$target`'s, so code after it can rely on that.

`$target` is read exactly as a closure parameter's type annotation: a type
(`$($struct x=$float)`, `$integer`, ...) or a class (`$point` requires `$point`'s
members and instance fields). (Implemented with `Value::as_type`: a plain data struct
is rejected, see Closure parameters.) `cast` isn't
limited to structs; it's equally useful for any value whose type the checker
doesn't know, such as a `$json.from` result.

## Classes

### Declaring

```shell script
$point := $(class {
    |$x: $float $y: $float = 0.0 "the y coordinate"|
    len {|| ($math.sqrt($this.x*$this.x + $this.y*$this.y))}
    __add__ {|$other: $self| $self.new x=($this.x+$other.x) y=($this.y+$other.y)}
    from_polar {|$r: $float $theta: $float| $self.new ...}
    dimensions 2
})
```

`class [mixins=<list of mixins>] <closure literal>`:

- **The closure's parameter list declares the instance fields**: names, types,
  defaults, doc strings. Only normal parameters are allowed (no `@`/`@@`).
- **The closure's body declares the members**, read from its AST without running
  it, the way `match` reads its arms: every statement must be a bareword name
  followed by exactly one expression. A closure-literal expression becomes a method;
  any other expression is evaluated to a shared value. A name given twice is an
  error.
- **`$self`** refers to the class being defined, inside member expressions. Because
  closure parameter types are evaluated when the closure is created, `class` works
  in two passes:
  1. Evaluate every member that isn't a closure literal, in order, in the
     enclosing scope (where `$self` isn't bound — a shared value can't use the
     class being defined).
  2. Create the class struct holding those values, and compute and store the
     class's complete pattern type up front: mixin members, pass-1 members, the
     closure-literal members (all of type `command`), and the instance fields.
     Then create each method closure — the class's own and every mixin's — in a
     child of its defining scope where `$self` is bound to the class struct; a
     `|$o: $self|` annotation resolves through the stored pattern type, so it's
     complete even though the closures are still being added. Insert the methods,
     then freeze the class.
- The class is frozen: it has no `__setattr__`, so `$point.x = ...` fails, and no
  member can be added after `class` returns.

### No inheritance

There are no inheritance chains. A struct's `parent` field is renamed `class` and
restricted:

- Only an instance has one, and it must be a frozen class. Classes, mixins and data
  structs have none.
- Member lookup is at most one step deep: the instance's own members (its fields),
  then its class's members.
- `class` has no `parent=` argument. What the root object provides today (`new`, the
  default `__setattr__`, `__getitem__`/`__setitem__`) becomes a built-in mixin that
  every class includes implicitly, first, so anything else overrides it.
- Reuse is through mixins. Classes are leaves; "is-a" comes from structural typing:
  a parameter typed with a mixin accepts an instance of any class that includes it.

### `new`

`$point.new <args>` binds its arguments against the class's effective parameter
list — the mixins' fields in `mixins=` order, then the class's own — exactly as a
closure call binds arguments (positional, named, defaults, type checks), and
creates the instance: a struct whose `class` is the class and whose own members are
exactly the instance fields. If the class has an `__init__` member, it's then
called with no arguments and `$this` bound to the instance, for validation or
derived setup; it can assign declared fields. Constructors that take other
arguments are ordinary shared methods (`from_polar` above).

`new`'s declared output (dynamic output, from `this`) is the class's pattern type,
which the checker can see: `class`'s own declared output is computed from its
literal argument, so a variable holding a class has a static type that includes the
instance fields. For that, a struct type carries a second, usually empty, list:
`ValueType::Struct` holds `fields` and `instance_fields`. `instance_fields` is
non-empty only for a class's (or mixin's) type; it doesn't affect whether the class
itself is compatible with anything, and it's what `new`'s dynamic output and a
struct-valued parameter type (`|$p: $point|`, statically) read. (The builder may
represent this differently, as long as a class's static type carries its instance
fields.)

> **Implementation note (revised).** A struct type is just its list of required
> fields: `ValueType::Struct(Arc<StructType>)`, `StructType` being a thin newtype
> around `Vec<ColumnType>` that gives its order-insensitive equality, hashing and
> memoization a home. There is no `instance_fields` list (user decision): a class's
> own type (`typeof $point`, `Struct::struct_type`) is its members only, so a class
> satisfies its own type. Where a class is used as a type pattern -- a parameter
> `|$o: $self|`/`|$p: $point|`, `cast`, `new`'s output -- it stands for its instances,
> via `Struct::pattern_type`: its members then its declared fields, computed once when
> the class is created and handed out shared. A mixin used as a type stands for the
> instances of a class including it: its members then the fields it contributes. The
> static checker only sees a class's members, so `new` on a receiver known only by its
> type has an unknown output; with the receiver's value known, its output is the
> pattern type.
>
> An instance's type (`Struct::struct_type`, so `value_type`) is exactly its class's
> pattern: the same `Arc`, cloned in O(1) without taking the instance's lock, also for
> an instance nested in a data struct. Its members are typed as they were when the
> class was created. `Struct::new_class` computes the pattern itself;
> `new_class_with_defaults`, which `class` and pup call with a pattern computed
> elsewhere, rejects one that isn't the class's member names, in order, then exactly its
> instance fields (the members' types aren't checked: `class` types its methods as
> commands before they exist).

> **Implementation note.** `new` binds exactly like a closure call: positional
> arguments fill only fields without a default; defaulted fields are set by name
> (`$point.new 1.0 y=2.0`). Field defaults are stored on the struct and serialized
> (`ClassKind.defaults`, `MixinKind.defaults`), so a class keeps them through pup.
> `__init__` takes no arguments and runs after binding. The root mixin's members
> (`new`, `__setattr__`, `__getitem__`, `__setitem__`) stay in class types (user
> decision), so a plain data struct can never be cast to or passed as a class type;
> duck typing uses a plain struct type. Member listing order is: mixin members (in
> mixin order), then the class's own, then the root mixin's; override precedence is
> class, then mixins, then root.
>
> A list passed by name to a list-typed field (`$k.new l=$l`) is that list, shared, as
> when passed positionally or assigned (`$i.l = $l`). It used to be copied: `new` binds
> like a closure call, and a list-typed closure parameter collects a named argument given
> several times (`x=1 x=2`, or lists, concatenated) into a new list, which it also did
> for one given once. Now the first list given by name is bound as it is (if `stores`
> accepts it); only a second one starts a new list, copying the caller's into it first.

### Instances

- An instance can't gain members: assigning a name that isn't a declared field
  fails.
- Assigning a declared field checks the value against its declared type and fails
  otherwise. This is the default `__setattr__` from the built-in root mixin. A class
  may still define its own `__setattr__` member, which replaces it (as today).
- Instances are compatible with their class as a type: they have its members
  through `class` and its fields as their own members.

> **Implementation note: representation.** `Struct` (the value behind
> `Value::Struct`) wraps one of four shapes, each a single `Arc`:
>
> - a data struct (`$struct.of`, rows): `Arc<Mutex<DataStruct>>`, its own ordered
>   name -> index map and values; it can grow.
> - a class: `Arc<ClassData>`, immutable and never locked. It holds its members (an
>   immutable `Members` list with a name -> index map built once), `instance_fields`
>   in declaration order, `field_index` (name -> position in `instance_fields`), the
>   field defaults and its pattern (instance type). Everything is built before the
>   `Arc` is created; there are no setters.
> - a mixin: `Arc<MixinData>`, immutable likewise: members, `instance_fields`,
>   `requires`, defaults, method names and its pattern (members then fields).
> - an instance: `Arc<InstanceData { class: Arc<ClassData>, values: Mutex<Vec<Value>> }>`,
>   its values in the class's `instance_fields` order, with no name map of its own.
>
> Reading or writing an instance's field is one lock-free hash lookup in the class,
> then the value under the instance's one lock; any other member is a second lookup,
> in the class's members. Listing an instance's members (`keys`, `map`, its type,
> printing) is its class's members, then its fields -- the two never share a name, so
> no set is built. No operation holds two struct locks at once, or a lock while it
> calls out (values are cloned out first); comparing two structs snapshots one, then
> the other.
>
> Because a class can't be changed after it is created, `class` and `mixin` create
> their methods with `$self` bound to a *placeholder* -- the class (or mixin) with all
> its members but its methods, and the same pattern -- then build the real one and
> rebind `$self` to it in every scope the methods see it in, before anything else can
> see them. A parameter typed `|$o: $self|` only reads the pattern, which is the
> same. A parameter *default*, also evaluated while the methods are created, can't use
> `$self` (user decision, "at least for now"): it would see the placeholder, whose
> methods are `$empty`. `class` and `mixin` check every own method's defaults on the
> code, before evaluating anything (`ValueDefinition::refers_to("self")`, which also
> looks inside substitutions and nested closure literals), and fail with "`$self` can't
> be used in a parameter default"; the static checker flags the same thing in a class
> or mixin literal. An inherited method was checked when its class or mixin was
> created. Lifting this needs the class to exist before its methods, e.g. write-once
> member slots (see `todo.md`).
>
> Pup reads a class or mixin whole -- its kind, then its members and defaults -- and
> only then creates it. A runtime class refers to itself only through mutable values
> (a method's `$self` lives in a scope; a list member can hold instances), so while
> any class, mixin, or instance whose class is still being read is being built, the
> contents of every mutable value -- data struct, instance, scope, list, dict -- are
> queued (the same mark-bounded queue the link windows use) and filled in only once
> it exists. Anything that refers to a node being built any other way can't be an
> honest value; the reader rejects it, and the writer, which runs the same traversal,
> refuses to write it.
>
> `bind` recompiles only a mixin's methods, as recorded on the closure itself (a flag
> set when the mixin compiles its methods, and serialized with it), never merely
> because the closure sees a variable named `self`.

> **Implementation note: class names and struct display (user decisions).** A class
> or mixin takes the name of the first variable it is declared to ("option 1"):
> `ClassData`/`MixinData` hold it in a write-once `OnceLock<AnyStr>` -- the one thing
> about a class that can still change, once, lock-free to read. Only a declaration
> names: `$var.let` (`:=`, in any scope: a closure's, a module's) and
> `$var.let_destructure` call `Struct::propose_name`, which sets the name if there is
> none. `=` (`$var.set`) doesn't: reassigning an existing variable is rebinding, not
> creating, and naming there would let `$tmp = $other_class` rename a class created
> and named elsewhere only if it happened to be anonymous -- surprising either way.
> Aliases, closure parameters and other bindings never name. Pup carries it as `optional string name` in `ClassKind` (4) and `MixinKind`
> (5), mirrored in `crush_restricted.proto`, with no version bump (pup is unreleased
> on this branch); an empty name is rejected as corrupt.
>
> A struct displays as the command that builds it: a data struct `$struct.of a=1
> b="x"`, an instance `$point.new x=1.0 y=2.0` (its declared fields only, in
> declaration order; `<anonymous class>.new x=1.0` if its class has no name), a class
> or mixin as a reference to it, `$point`, or `<anonymous class>`/`<anonymous mixin>`.
> A field value is written bare if it has a literal (`Repr`: `1`, `1.0`, `"x y"`,
> `5s`, `$integer`, `'/tmp'`, `*.txt`; a negative number or duration is shown as
> `n=-5`, `f=-1.5`, `d=-5s`, without the parentheses its repr has -- user decision;
> `repr` itself keeps `(-5)`, which must paste back in command mode, and
> `(-$float.infinity)` is an expression and keeps them); in `$()` if it is a data struct or instance (a command invocation);
> in `()` if it is a list or dict (an expression-mode literal; a dict now displays as
> one, `{a: 1, b: 2}`, not `dict{a: 1 b: 2}`); bare if it is a class, mixin or command.
> Anything else (the empty value, a time, binary, tables, streams, scopes) has no
> literal and is written as its usual display. Cycles still print `...`. Display is not
> `repr`: a struct still has no `repr`.

> **Implementation note: repr of trivial strings (user decision).** "Repr of trivial
> strings should not use quotes." A string whose text lexes, by the real lexer in
> command mode, as exactly one plain word (`Token::String`) with the same text in a
> command's argument position (`echo <text>`) is written bare (`abc`); anything else
> stays quoted and escaped. Ruled out besides by the lexer itself: a backslash (the
> lexer keeps a word's escapes in its text) and keywords (strings as arguments, but not
> at the start of a statement or in expression mode). `true`/`false` are plain words.
> `ValueDefinition::repr_quoting_strings` keeps a string literal quoted where a bare word
> isn't a string: as a statement's command and as the parent of a member access
> (`"a".upper`).

> **Implementation note: list and dict element display (user decision).** "List and
> dict elements should use repr." A list's elements and a dict's keys and values display
> by the same repr-or-display rule a struct's fields use (`r#struct::fmt_element`), in its
> `ElementContext::Literal` form: a nested list or dict is bare (it is already in an
> expression-mode literal, where `[[1, 2], {a: 1}]` is valid as it is), while as a struct
> field, a command-mode argument, it stays in `()`. A data struct or instance is in `$()`,
> a negative number is `-5` (a number in expression mode). So `[1.0, 2.5]`, `["a b", c]`;
> the dict literal form `{a: 1, b: 2}` is kept. A plain-word string bare is a variable in
> expression mode, so this is display, not a repr: lists and dicts still have none.
> No existing golden output changed; `tests/list_dict_display.crush` pins the format.
>
> Class naming is unchanged (user decision): "A class that is not assigned to a simple
> scope name does not get a name, it is anonymous." Only `:=` and destructuring to plain
> names name a class; `$ns.x = ...`, struct members and class members never do
> (`tests/class_names.crush` pins a struct member and an assigned instance field).

> **Implementation note: `materialize` (user decisions).** "Make the type of the field
> of the struct be the new type of the value." A data struct's type is derived from its
> values, so a materialized one's stream field is a table field as is (and
> `ValueType::materialize` materializes a struct type's fields likewise, so the static
> type agrees). "Materializing classes should always fail, even when nested": a class
> or a mixin (treated as a class) anywhere in the value fails, naming the path: "Can't
> materialize the class `$point` at `[1]`: classes and mixins are never materialized".
> Instances: "When it encounters an instance, if none of the fields of the instance
> changes type when materialized, materialize the fields and continue. Otherwise, fail
> and explain that instances can not change the type of fields, and explain what fields
> can therefore not be materialized." "Changes type" is read as: the field's declared
> type would no longer accept (`stores`) the materialized value. A field declared `$any`
> holding a stream becomes a table, which `$any` accepts; a field declared
> `$table_input_stream` can't hold a table, so it fails: "Can't materialize an instance
> of `$k`: an instance's fields can't change type, and these would: `s` (declared
> `table_input_stream`, would become `table value=$integer`)", every such field listed.
> An instance that can be materialized becomes a new instance of the same class (a
> copy). One `Materializer` (`crush-lang/src/value/materialize.rs`) per materialization
> keeps each list, dict, struct and instance's copy by id, so one met twice is copied
> once (sharing kept), and one met again while it is being copied contains itself,
> which fails ("Can't materialize a list that (directly or indirectly) contains
> itself"), as a dict already did; a list used to hang there. The path is only built
> as an error passes back out, so a success pays nothing for it. An already
> materialized table is still returned as is (the pre-existing shortcut).
>
> Internal callers: `try` and `cmd` (its argument formatting) materialize only a value
> that is itself a stream (`try` to surface a late error a stream only reports when
> drained; `cmd` to display rows rather than a stream handle); any other value is
> passed on (or displayed) as is, so `try { $point }` and `cmd echo $point` work and
> `try { $i }` returns `$i` itself, not a copy. The json, yaml and toml `to` materialize
> once, up front (they used to at every level), to read streams and to refuse a cycle
> their recursive conversion couldn't finish: an instance converts as its fields, as
> before; a class or mixin anywhere is now a clear materialize error instead of
> whatever its members converted to.

### Migration

The old form (`$(class)` or `$(class $parent)` followed by assigning members,
`__init__` taking the constructor arguments) is removed. The 11 golden tests using
`class`, `class`'s help examples, and `docs/language_reference.md` ("Creating custom
types", "Special methods") are rewritten for the new form.

## Mixins

```shell script
$ordered := $(mixin requires={|$cmp: $command|} {
    max {|$o: $self| if ($($this.cmp $o) >= 0) {$this} else {$o}}
    between {|$lo $hi| and ($($this.cmp $lo) >= 0) ($($this.cmp $hi) <= 0)}
})

$depth := $(mixin {
    |$z: $float = 0.0|
    flatten {|| $self.new x=$this.x y=$this.y}
})

$version := $(class mixins=$(list.of $ordered) {
    |$major: $integer $minor: $integer $patch: $integer|
    cmp {|$o| ...}
})
```

`mixin [requires=<closure literal>] [mixins=<list of mixins>] <closure literal>`
borrows `class`'s syntax and meaning:

- **The parameter list declares the instance fields the mixin contributes**, as a
  class's does.
- **The body declares the members**, read exactly as `class` reads its body.
- **`requires=` declares what the host must have**, as a closure literal whose
  parameter list names members or instance fields by name and type. Its body must
  be empty, and its parameters may not have defaults.
- `$self` in a mixin method means the *host* class, not the mixin. So a mixin keeps
  its methods as definitions (each closure's own signature, body and defining
  scope), and `class` compiles them into each host in pass 2 above.
- A mixin is frozen. It can't be instantiated (no `new`). A mixin's own `mixins=`
  flattens: their fields, members and requirements become this mixin's.
- **In a class**, mixin members are copied in before the class's own, in `mixins=`
  order, after the implicit root mixin. The class's own members override a mixin's.
  Two mixins defining the same member is an error unless the class itself defines
  it. A field declared by more than one of the class and its mixins must agree:
  each later declaration's type must be accepted by the earlier one's (narrowing),
  else `class` fails naming the field. After assembling the class, `class` checks
  its pattern type against every mixin's requirements and fails naming the first
  unmet one.
- **Is-a** needs nothing extra: a parameter typed with a mixin (`|$x: $ordered|`)
  accepts anything with the mixin's members and fields, by the usual structural
  typing. The mixin's pattern type is its members plus its fields.

> **Implementation note.** A mixin records the names of its methods
> (`MixinKind.methods`); only those are recompiled into each host, and any other
> command-valued member is copied unchanged. `.bind` on a command refers to the command
> itself rather than its output, the one exception to member access auto-invoking a
> command; `$($cmd).bind` reaches an output's own `bind` field.
>
> A mixin's pattern is computed from its members' types when it is created, but pup
> stores it (`MixinKind.pattern`, 6, as `ClassKind.pattern`; mirrored in
> `crush_restricted.proto`, no version bump since pup is unreleased on this branch)
> and a mixin read back uses the stored one: on reading, the data structs its members
> hold aren't filled in yet, so a recomputed pattern would lose their fields
> (`config: struct` instead of `config: struct retries=$integer`). The stored pattern
> must have a class pattern's shape (the members' names in order, then exactly the
> instance fields), and pup's validation pass checks every mixin member against it with
> `stores`, as it does a class's.

### Calling an overridden mixin method: `bind`

There is no `super`. A class method that overrides a mixin's can call the mixin's
version through the mixin itself, with a new general-purpose `bind` method on
commands:

```shell script
max {|$o: $self| echo "comparing"; $($ordered.max.bind $this) $o}
```

`$cmd.bind $value` returns the command with `$this` bound to `$value`. For a mixin
method definition, it's compiled with `$self` set to `$value`'s class, which is the
host. `bind` works on any closure that uses `$this`, e.g. to pass a method around as
a callback. Compiling on each `bind` is acceptable for the prototype; it can be
cached per class later. A mixin's members accessed directly (`$ordered.max`) can
only be called through `bind`, since they have no `$this` of their own.

## Expression mode

Everything here works in expression mode too. Calls (`$point.new(1.0, 2.0)`,
`$p.len()`, `cast($x, $point)`, `$struct(x=$float)`, `$xy.of(1, 2)`,
`$ordered.max.bind($this)`) need nothing new. Class and mixin literals do: an
expression-mode closure body is parsed as expression statements, so `class` and
`mixin` get dedicated grammar the way `match` does, desugaring to the same
command-mode invocation:

```shell script
($point := class {
    |$x: $float $y: $float = 0.0|
    len {|| $math.sqrt($this.x * $this.x + $this.y * $this.y)}
})
($version := class mixins=[$ordered] { |$major: $integer| cmp {|$o| ...} })
($ordered := mixin requires={|$cmp: $command|} { max {|$o: $self| ...} })
```

`class` and `mixin` become keywords, as `match` is, but must keep working as
ordinary words where a keyword can't appear: member access (`$x.class`), named
arguments (`class=1`), and struct members or columns named `class`.

## Builtins returning structs

Each gets an exact declared output, from a fixed signature or via
`dynamic_output`:

| Builtin | Declared output |
| --- | --- |
| `$host.memory`, `$host.cpu.load`, `$users.me`, `$users[...]`, `$groups[...]`, `$pty.create`, `table_input_stream.pipe` | fixed field list, matching what the code builds |
| `table[...]`, `table_input_stream[...]` | `Struct` of `this`'s columns |
| `$struct.of` | from the arguments' types (unparametrized), or `this` (parametrized) |
| `$struct.join` | union of the argument structs' types, with the same `_2`/`_3` renaming the code applies |
| `class`, `mixin` | the pattern type computed from the literal (see Classes) |
| `cast` | the type its second argument denotes |
| `bind` | `command` |
| `new` | `this`'s pattern type, with its instance fields |

Columns whose cells are structs of varying shape (the journal's `data`) declare
`Struct(vec![])` — accurately, "some struct". Builtins whose output is a struct only
sometimes keep `Unknown`. The `grpc` client knows its message types' fields from
the descriptor and should use them where it builds a `ValueType` for one.

Rust signatures declaring a `Struct` parameter (`SimpleSignature::Struct`) take
`$struct`'s type. `SimpleSignature::Dict` maps to `ValueType::Struct`
today by mistake; it becomes the dict type `$dict` has today, and the checker's
exception for it (`type_is_acceptable`'s `ValueType::Struct =>
matches!(actual, Dict)`) goes away.

## Static checker

Strict: `type_is_acceptable` uses the structural `is_compatible_with`, so a struct
type missing a required field, or with a field whose known type isn't accepted, is
a static error. This is sound because no struct gains members after it's created:
data structs are immutable, classes are frozen, instances have fixed fields. A field
or value whose static type is `Any` (unknown) is treated as "might fit" at any depth
— consistent with how the checker already treats unknown types, not a struct
special case.

## Serialization (wire format change)

- `ValueType::Struct` is serialized like a table type: a new `StructType` message in
  the pup model with its field column types (and instance fields), replacing simple
  type 15.
- This is a breaking pup version, handled purely by versioning: bump
  `PUP_FILE_FORMAT_VERSION`, and make `PUP_SUPPORTED_LIVE_VERSIONS` contain only the
  new version. No attempt is made to read or write the old format, not even for
  data that contains no struct at all: an old file, or a live exchange with an
  older peer (`do`, `$remote.exec`, a native command or helper built from older
  source), fails fast at the preamble or version handshake with the existing
  version-mismatch error. Simple type 15 is simply gone from the decoder.
- Struct values gain whatever class and mixin state the design adds (`class` in
  place of `parent`, instance fields, frozen flag, mixin requirements and method
  definitions) in their serialized form.
- Native-command signatures (`native_signature.rs`'s JSON) gain a form for a
  parametrized struct type, mirroring a table type's columns.
- `crush-restricted-lang` moves to the same protocol version: `RESTRICTED_PUP_VERSION`
  becomes `1`, so every live handshake, native commands included, accepts only (1, 2).
  Its wire subset carries no structs, but one version everywhere keeps old peers
  failing fast. `STRUCT = 15` stays reserved in both protos.
- The `signature` proc macro's `value_type_tokens.rs` emits the new variant.

## What's left to the builder

- How `class`/`mixin`/instance state is stored on `StructData` (declared fields,
  frozen flag, the class's precomputed pattern type, mixin requirements and method
  definitions), and how a bound command is represented.
- The exact render of struct types in errors and `help`, as long as it reads like
  `table`'s; error message wording.
- Which tests are unit tests and which golden tests, following CLAUDE.md:
  compatibility rules, `OrderedSet` and the cycle guard as unit tests next to the
  code; `$struct ...`, `.of`, closure parameters, reassignment, `class`, `mixin` and
  the builtins' declared outputs as `.crush` golden tests.
- Ordering the work into tasks. A natural split is: struct types, compatibility and
  the wire format first; then the builtins' outputs and the checker; then classes;
  then mixins and `bind`.
- Regenerating `docs/builtins.html` and updating `docs/language_reference.md`.

## Future directions

- **Unify builtin and class-based types.** With frozen classes, declared fields and
  structural typing, a class is close to a first-class type. Consider making the
  non-struct types (`string`, `integer`, `file`, `list`, ...) indistinguishable from
  struct-based ones: their methods and any fields described the same way a class's
  are, usable as mixin hosts and in struct-typed parameters, so user-defined and
  builtin types behave alike. Out of scope for this design.
