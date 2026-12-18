/*!
`TypeEnv` is the shared lexical/type tracker used by the static validation pass (see
`crate::lang::validate`). It is deliberately a separate, lightweight stack of frames rather
than the real `Scope` (`crate::lang::state::scope::Scope`): the validation pass walks the AST
*before* anything is executed, so it needs to answer "what does this name mean, statically,
right here" using only what a single linear/lexical scan has seen so far -- not the fully
dynamic, mutex-protected runtime namespace `Scope` provides.

The same tracker answers three different questions for later tasks in the static validation
pass, which is why it exists as one shared type instead of three:
- type-locking: is a variable's type changing on reassignment?
- command-name resolution: is this bareword a locally-declared name?
- namespace-shadow detection: does a local declaration shadow a builtin?

All three are really "what does this name mean, here, statically?" asked for different
purposes.
*/

use crate::lang::any_str::AnyStr;
use crate::lang::value::ValueType;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

/// One lexical frame: `bindings` is everything `lookup` can see there (seeded dynamic
/// bindings -- a `for` loop variable, a collected sibling closure's own declarations --
/// as well as real declarations), while `declared_here` is the narrower subset actually
/// put there by `TypeEnv::declare` itself, as opposed to one of the `enter_*_with`/
/// `enter_collected_child` seeding calls. The distinction matters only for
/// `declared_in_current_frame`: a closure that is the value of a `:=` gets a frame
/// pre-seeded with every sibling declaration so its body can reference them regardless
/// of text order (see `enter_collected_child`) -- but those names were never actually
/// declared *by* that closure's own body, so the closure redeclaring one of them (a
/// legitimate, fresh local in its own real runtime scope, shadowing the outer one) must
/// not be flagged as redeclaring something already there. Same reasoning for a `for`
/// loop variable or a `where` column binding seeded via `enter_strict_child_with`.
///
/// `instance_types` holds, for a name in `bindings` known to hold a class, the type of
/// that class's instances (its pattern), so that `$($point.new ...)` has a known type: a
/// class's own type lists only its members, not the fields its instances have. See
/// `TypeEnv::set_instance_type`.
#[derive(Default)]
struct Frame {
    bindings: HashMap<AnyStr, Option<ValueType>>,
    declared_here: HashSet<AnyStr>,
    instance_types: HashMap<AnyStr, ValueType>,
}

/// A stack of lexical frames, each mapping a locally-declared name to its statically known
/// type (or `None` if the name is locally bound but no static type can be said, e.g. a
/// `for` loop variable).
///
/// `lookup` walks the stack top-down (innermost frame first), mirroring ordinary lexical
/// scoping: an inner declaration shadows an outer one with the same name.
pub struct TypeEnv {
    frames: Vec<Frame>,
    /// Set by the validator's walker (`crate::lang::validate::walk_jobs`) whenever the
    /// code it's currently looking at may run after a dynamic scope mutation
    /// (`source`/`eval`/`var.use`/a spread declaration -- see `walk_jobs`'s own doc
    /// comment on `past_dynamic_scope_mutation`). From that point on, a name this
    /// tracker has no binding for may resolve to something this pass can't see, so the
    /// real `Scope`'s *current* answer for it says nothing about its static type --
    /// see `globals_untrusted`.
    globals_untrusted: bool,
    /// Memoizes `checks::job_output_type`'s result for a `Job`, keyed by the stable
    /// address of its `Arc<[CommandInvocation]>`-backed command list (`Job::commands()
    /// .as_ptr()`) -- not `&Job as *const Job`, since `Job` is cheaply `Clone`d (an Arc
    /// refcount bump) on every dispatch, which would give two different addresses for
    /// what is semantically the same job.
    ///
    /// This exists because `static_type_of`'s `GetAttr` arm independently re-derives
    /// its own parent's type via two separate call paths (`member_parent_type`, for
    /// resolving the method itself, and `value_def_to_argument_value`'s generic
    /// fallback, for the method's `dynamic_output` receiver) -- and for a left-nested
    /// chain of method calls (`1+1+1+...`, since `+` desugars to `.__add__`), each
    /// level's parent *is* the previous level's whole job, so both paths recurse into
    /// `job_output_type` for it independently. Without memoizing, that is
    /// `T(n) = 2*T(n-1) + O(1)`, i.e. `Theta(2^n)` -- measured in the tens of seconds
    /// by 25 terms and effectively unusable well before 30. Caching here only (not a
    /// broader `static_type_of` cache) is deliberately the smallest fix that still
    /// collapses the recurrence to `T(n) = T(n-1) + O(1)`, since `job_output_type` is
    /// the one point both paths' recursion actually passes back through.
    ///
    /// Sound to key purely by address, with no `TypeEnv` state included in the key:
    /// every function `job_output_type` recurses into (`compute_pipe_inputs`,
    /// `resolve_command_value`, `value_def_to_argument_value`, `static_type_of`,
    /// `member_parent_type`) takes `&TypeEnv` and never calls `declare`/`undeclare`/
    /// `enter_*`/`exit_*` on it -- this whole call graph is a read-only computation
    /// over the AST for whichever `TypeEnv` state was already in effect when it
    /// started. Its one effect outside the AST is that it may ask a native command's
    /// helper for an output type (through the `HelperAccess` passed in, which may start
    /// the helper). That request is built from the same job under the same `TypeEnv`
    /// state, so the reasoning below holds for its answer too: a cached result is what
    /// asking again would give. The *outer* walk (`validate::walk_jobs`) is the only thing that
    /// ever mutates a `TypeEnv`'s frames, strictly between separate top-level calls
    /// into this cycle, never during one -- and since a given `Job`/`ValueDefinition`
    /// node has exactly one position in the AST, every call that ever reaches it again
    /// (from whichever of the two redundant paths, or a later sibling invocation) does
    /// so under the identical frame state its first visit saw.
    job_output_type_cache: RefCell<HashMap<usize, Option<ValueType>>>,
}

impl TypeEnv {
    /// Creates a new, empty tracker with a single (root) frame.
    pub fn new() -> TypeEnv {
        TypeEnv {
            frames: vec![Frame::default()],
            globals_untrusted: false,
            job_output_type_cache: RefCell::new(HashMap::new()),
        }
    }

    /// Returns `key`'s cached `job_output_type` result if there is one, otherwise runs
    /// `compute` and caches whatever it returns (including `None`) under `key` before
    /// handing it back. See `job_output_type_cache`'s own doc comment for why keying
    /// purely by address is sound here, and why only this one function is memoized.
    /// `compute` is only ever called with no outstanding borrow of the cache held, so a
    /// recursive call back into this same method (the common case: a nested job's own
    /// type needs resolving too) can never panic on a double-borrow.
    pub(super) fn cached_job_output_type(
        &self,
        key: usize,
        compute: impl FnOnce() -> Option<ValueType>,
    ) -> Option<ValueType> {
        if let Some(cached) = self.job_output_type_cache.borrow().get(&key) {
            return cached.clone();
        }
        let result = compute();
        self.job_output_type_cache.borrow_mut().insert(key, result.clone());
        result
    }

    /// See `globals_untrusted`.
    pub fn set_globals_untrusted(&mut self, untrusted: bool) {
        self.globals_untrusted = untrusted;
    }

    /// Whether a name with no binding in this tracker must be treated as having an
    /// unknown static type (and an unknown value), rather than whatever the real `Scope`
    /// resolves it to right now -- true once the code being validated may run after a
    /// dynamic scope mutation that could shadow any name.
    pub fn globals_untrusted(&self) -> bool {
        self.globals_untrusted
    }

    /// Records `name` in the current (innermost) frame, both for `lookup` and as a
    /// real local declaration for `declared_in_current_frame`. `ty: None` means "known
    /// to be locally bound, but no static type can be said" -- used e.g. for a `for`
    /// loop's loop variable, whose type depends on the (not statically known) stream it
    /// iterates.
    pub fn declare(&mut self, name: impl Into<AnyStr>, ty: Option<ValueType>) {
        let name = name.into();
        let frame = self
            .frames
            .last_mut()
            .expect("TypeEnv always has at least one frame");
        frame.declared_here.insert(name.clone());
        frame.instance_types.remove(&name);
        frame.bindings.insert(name, ty);
    }

    /// Records that `name`, which `declare` just declared in the current frame, holds a
    /// class whose instances have the type `instance_type` (its pattern): see `Frame`.
    pub fn set_instance_type(&mut self, name: impl Into<AnyStr>, instance_type: ValueType) {
        self.frames
            .last_mut()
            .expect("TypeEnv always has at least one frame")
            .instance_types
            .insert(name.into(), instance_type);
    }

    /// The type of the instances of the class `name` holds, if `name` is known to hold
    /// one: looked up in the innermost frame binding `name`, as `lookup` does. Unknown
    /// once the code may run after a dynamic scope mutation (`globals_untrusted`): an
    /// `eval`/`source` may have reassigned `name` to another class.
    pub fn instance_type(&self, name: &str) -> Option<&ValueType> {
        if self.globals_untrusted {
            return None;
        }
        self.frames
            .iter()
            .rev()
            .find(|frame| frame.bindings.contains_key(name))?
            .instance_types
            .get(name)
    }

    /// Forgets the instance type of `name` in every frame: `name` is reassigned, so the
    /// class it holds may be another one from then on.
    pub fn forget_instance_type(&mut self, name: &str) {
        for frame in self.frames.iter_mut() {
            frame.instance_types.remove(name);
        }
    }

    /// Forgets every instance type in every frame: code may reassign any class
    /// variable in ways not visible here (an `eval`, say).
    pub fn forget_all_instance_types(&mut self) {
        for frame in self.frames.iter_mut() {
            frame.instance_types.clear();
        }
    }

    /// Searches frames top-down (innermost first) for `name`.
    ///
    /// - `None`: not locally bound at all -- falls through to real-`Scope`/namespace
    ///   resolution elsewhere.
    /// - `Some(None)`: locally bound, but with no statically known type.
    /// - `Some(Some(t))`: locally bound with known type `t`.
    pub fn lookup(&self, name: &str) -> Option<Option<&ValueType>> {
        for frame in self.frames.iter().rev() {
            if let Some(ty) = frame.bindings.get(name) {
                return Some(ty.as_ref());
            }
        }
        None
    }

    /// Whether `name` was itself declared (via `declare`) into the current (innermost)
    /// frame specifically, as opposed to an enclosing one *or* merely seeded there for
    /// lookup purposes (see `Frame`'s own doc comment -- a dynamic binding like a `for`
    /// loop variable, or a sibling name a stored closure's frame was pre-populated
    /// with, was never actually declared *by* this frame's own body). Unlike `lookup`,
    /// this does not walk outward either way: `Scope::declare`'s own runtime check
    /// (`data.mapping.contains_key`) only ever looks at the scope being declared into,
    /// never a parent, so redeclaring a name that merely *shadows* an outer binding is
    /// legal (a new, inner scope), while redeclaring one already bound in this exact
    /// frame is the real runtime error this is meant to catch ahead of time.
    pub fn declared_in_current_frame(&self, name: &str) -> bool {
        self.frames
            .last()
            .expect("TypeEnv always has at least one frame")
            .declared_here
            .contains(name)
    }

    /// Removes `name` from the innermost frame that has it, searching outward the same
    /// way `lookup` does -- mirroring `Scope::remove_here`'s own runtime search order
    /// (checked locally first, then recursively in the parent scope). Used for
    /// `$var.unset`, so that a name declared, unset, and declared again -- even across
    /// a frame boundary unset legitimately reaches through, like a module-level name a
    /// nested block unsets -- is not wrongly flagged as still bound by
    /// `declared_in_current_frame` on the second declaration. A no-op if `name` isn't
    /// bound in any frame (unsetting a name this tracker never saw declared, e.g. a
    /// real global).
    pub fn undeclare(&mut self, name: &str) {
        for frame in self.frames.iter_mut().rev() {
            if frame.bindings.remove(name).is_some() {
                frame.declared_here.remove(name);
                frame.instance_types.remove(name);
                return;
            }
        }
    }

    /// Pushes a fresh, empty frame. Used for an inline `if`/`while`/`for`/`match`/`try`
    /// body, or a closure passed directly as an argument -- anything whose own declarations
    /// must not be visible once the frame is popped, and which starts with no bindings of
    /// its own beyond what the enclosing frames already had.
    pub fn enter_strict_child(&mut self) {
        self.frames.push(Frame::default());
    }

    /// Like `enter_strict_child`, but additionally seeds the new frame with `extra`
    /// bindings up front. Used to inject a dynamic binding a construct introduces for its
    /// own body -- e.g. `for`'s loop variable or `where`'s column bindings -- without that
    /// binding leaking into the enclosing frame once the body is done. These are seeded
    /// bindings, not real declarations (see `Frame`'s own doc comment): the body
    /// redeclaring the same name (shadowing it with a genuine local) is not flagged by
    /// `declared_in_current_frame`.
    pub fn enter_strict_child_with(
        &mut self,
        extra: impl IntoIterator<Item = (AnyStr, Option<ValueType>)>,
    ) {
        self.frames.push(Frame {
            bindings: extra.into_iter().collect(),
            ..Frame::default()
        });
    }

    /// Pushes a fresh frame pre-populated with every name in `declared`. Used only for a
    /// closure that is itself the value of a `:=`/`=` declaration, so that the closure body
    /// can see sibling declarations regardless of their text order -- the caller is
    /// expected to have already collected the full set of names the closure's scope should
    /// know about before calling this. Like `enter_strict_child_with`, these are seeded
    /// bindings, not real declarations (see `Frame`'s own doc comment) -- the closure's
    /// own body redeclaring one of them is a fresh local in its own real runtime scope,
    /// not a redeclaration of anything that frame itself ever declared.
    pub fn enter_collected_child(
        &mut self,
        declared: impl IntoIterator<Item = (AnyStr, Option<ValueType>)>,
    ) {
        self.frames.push(Frame {
            bindings: declared.into_iter().collect(),
            ..Frame::default()
        });
    }

    /// Pops the current (innermost) frame.
    ///
    /// # Panics
    ///
    /// Panics if this would pop the root frame `new()` seeded -- i.e. if called without a
    /// matching `enter_strict_child`/`enter_strict_child_with`/`enter_collected_child`.
    /// `Vec::pop` on its own silently no-ops past empty, which would otherwise leave
    /// `TypeEnv` in a corrupted zero-frame state with no signal at the call site -- the
    /// failure would only surface later, at a distance, as a panic inside `declare`'s
    /// `.expect(...)` on some unrelated subsequent call. Panicking here instead, right at
    /// the unbalanced call, is deliberate: every later task in the static validation pass
    /// drives this type through a recursive AST walk where `enter_*`/`exit_child` calls
    /// must stay balanced, and catching a push/pop imbalance at its source is far cheaper
    /// to debug than catching it downstream.
    pub fn exit_child(&mut self) {
        assert!(
            self.frames.len() > 1,
            "exit_child called without a matching enter_strict_child/enter_strict_child_with/enter_collected_child -- TypeEnv must always keep at least its root frame"
        );
        self.frames.pop();
    }
}

impl Default for TypeEnv {
    fn default() -> TypeEnv {
        TypeEnv::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_finds_a_declared_name_in_the_current_frame() {
        let mut env = TypeEnv::new();
        env.declare("x", Some(ValueType::String));
        assert_eq!(env.lookup("x"), Some(Some(&ValueType::String)));
    }

    #[test]
    fn lookup_finds_a_name_declared_in_an_enclosing_frame() {
        let mut env = TypeEnv::new();
        env.declare("x", Some(ValueType::String));
        env.enter_strict_child();
        assert_eq!(env.lookup("x"), Some(Some(&ValueType::String)));
    }

    #[test]
    fn lookup_does_not_see_a_name_declared_in_a_sibling_frame_after_it_exits() {
        let mut env = TypeEnv::new();
        env.enter_strict_child();
        env.declare("x", Some(ValueType::String));
        env.exit_child();
        assert_eq!(env.lookup("x"), None);
    }

    #[test]
    fn strict_child_does_not_see_a_name_declared_later_at_the_same_level() {
        let mut env = TypeEnv::new();
        env.declare("a", Some(ValueType::String));
        env.enter_strict_child();
        // "b" has not been declared anywhere yet -- the strict child does not somehow know
        // about it in advance.
        assert_eq!(env.lookup("b"), None);
        env.exit_child();
        // Only *after* that check does "b" get declared, back in the parent frame. A buggy
        // implementation that pre-scanned or otherwise gave a strict child advance knowledge
        // of later sibling declarations would have falsely found "b" above.
        env.declare("b", Some(ValueType::String));
        assert_eq!(env.lookup("b"), Some(Some(&ValueType::String)));
    }

    #[test]
    fn collected_child_sees_a_name_declared_later_at_the_enclosing_level() {
        let mut env = TypeEnv::new();
        // Built as if a later sibling declaration had already been scanned ahead of time --
        // the actual scanning-ahead is a later task's job; this only proves the frame, once
        // given the full set, honors it.
        let declared: Vec<(AnyStr, Option<ValueType>)> = vec![
            (AnyStr::from("a"), Some(ValueType::String)),
            (AnyStr::from("b"), Some(ValueType::Integer)),
        ];
        env.enter_collected_child(declared);
        assert_eq!(env.lookup("b"), Some(Some(&ValueType::Integer)));
    }

    #[test]
    fn unknown_type_declaration_is_locally_bound_but_has_no_static_type() {
        let mut env = TypeEnv::new();
        env.declare("x", None);
        assert_eq!(env.lookup("x"), Some(None));
    }

    #[test]
    fn enter_strict_child_with_seeds_the_new_frame_with_given_bindings() {
        let mut env = TypeEnv::new();
        env.enter_strict_child_with(vec![(AnyStr::from("line"), Some(ValueType::String))]);
        assert_eq!(env.lookup("line"), Some(Some(&ValueType::String)));
    }

    #[test]
    fn exit_child_pops_only_the_innermost_frame() {
        let mut env = TypeEnv::new();
        env.declare("outer", Some(ValueType::String));
        env.enter_strict_child();
        env.declare("inner", Some(ValueType::Integer));
        assert_eq!(env.lookup("outer"), Some(Some(&ValueType::String)));
        assert_eq!(env.lookup("inner"), Some(Some(&ValueType::Integer)));
        env.exit_child();
        assert_eq!(env.lookup("outer"), Some(Some(&ValueType::String)));
        assert_eq!(env.lookup("inner"), None);
    }

    #[test]
    #[should_panic(expected = "exit_child called without a matching enter_strict_child")]
    fn exit_child_panics_loudly_on_an_unbalanced_call_past_the_root_frame() {
        let mut env = TypeEnv::new();
        env.enter_strict_child();
        env.exit_child(); // balanced -- back down to just the root frame
        env.exit_child(); // unbalanced -- one more exit_child than enter_* -- must panic,
        // not silently leave TypeEnv with zero frames.
    }

    #[test]
    fn declared_in_current_frame_is_true_for_a_name_declared_here() {
        let mut env = TypeEnv::new();
        env.declare("x", Some(ValueType::String));
        assert!(env.declared_in_current_frame("x"));
    }

    #[test]
    fn declared_in_current_frame_is_false_for_a_name_only_declared_in_an_enclosing_frame() {
        let mut env = TypeEnv::new();
        env.declare("x", Some(ValueType::String));
        env.enter_strict_child();
        // Visible via lookup (shadowing is legal -- a new, inner scope), but not "in
        // the current frame" -- that's the distinction this method exists for.
        assert_eq!(env.lookup("x"), Some(Some(&ValueType::String)));
        assert!(!env.declared_in_current_frame("x"));
    }

    #[test]
    fn undeclare_removes_a_name_from_the_current_frame() {
        let mut env = TypeEnv::new();
        env.declare("x", Some(ValueType::String));
        env.undeclare("x");
        assert_eq!(env.lookup("x"), None);
        assert!(!env.declared_in_current_frame("x"));
    }

    #[test]
    fn undeclare_reaches_through_to_an_enclosing_frame_when_not_locally_bound() {
        let mut env = TypeEnv::new();
        env.declare("x", Some(ValueType::String));
        env.enter_strict_child();
        env.undeclare("x");
        assert_eq!(env.lookup("x"), None);
    }

    #[test]
    fn undeclare_of_an_unknown_name_is_a_no_op() {
        let mut env = TypeEnv::new();
        env.declare("x", Some(ValueType::String));
        env.undeclare("y");
        assert_eq!(env.lookup("x"), Some(Some(&ValueType::String)));
    }

    #[test]
    fn declare_after_undeclare_sees_a_clean_slate() {
        let mut env = TypeEnv::new();
        env.declare("x", Some(ValueType::String));
        env.undeclare("x");
        env.declare("x", Some(ValueType::Integer));
        assert_eq!(env.lookup("x"), Some(Some(&ValueType::Integer)));
    }

    #[test]
    fn an_instance_type_is_seen_through_the_frame_binding_the_name() {
        let mut env = TypeEnv::new();
        env.declare("point", Some(ValueType::Command));
        env.set_instance_type("point", ValueType::Integer);
        env.enter_strict_child();
        assert_eq!(env.instance_type("point"), Some(&ValueType::Integer));
        // A name seeded or declared in an inner frame shadows the class.
        env.enter_collected_child(vec![(AnyStr::from("point"), None)]);
        assert_eq!(env.instance_type("point"), None);
        env.exit_child();
        env.declare("point", None);
        assert_eq!(env.instance_type("point"), None);
        env.exit_child();
        assert_eq!(env.instance_type("point"), Some(&ValueType::Integer));
    }

    #[test]
    fn an_instance_type_is_unknown_past_a_dynamic_scope_mutation() {
        let mut env = TypeEnv::new();
        env.declare("point", None);
        env.set_instance_type("point", ValueType::Integer);
        env.set_globals_untrusted(true);
        assert_eq!(env.instance_type("point"), None);
        env.set_globals_untrusted(false);
        assert_eq!(env.instance_type("point"), Some(&ValueType::Integer));
    }

    #[test]
    fn an_instance_type_is_dropped_by_redeclaring_unsetting_or_reassigning() {
        let mut env = TypeEnv::new();
        env.declare("point", None);
        env.set_instance_type("point", ValueType::Integer);
        env.declare("point", None);
        assert_eq!(env.instance_type("point"), None);

        env.set_instance_type("point", ValueType::Integer);
        env.undeclare("point");
        env.declare("point", None);
        assert_eq!(env.instance_type("point"), None);

        env.set_instance_type("point", ValueType::Integer);
        env.enter_strict_child();
        env.forget_instance_type("point");
        env.exit_child();
        assert_eq!(env.instance_type("point"), None);
    }

    /// Pins the regression `declared_in_current_frame` originally caused: a closure
    /// that is the value of a `:=` gets its own frame pre-seeded (via
    /// `enter_collected_child`) with every sibling declared anywhere in the same
    /// enclosing job list, purely so the closure body can reference them regardless of
    /// text order. The closure's own body then redeclaring one of those names is a
    /// fresh local in its own real runtime scope (shadowing the outer one), not a
    /// redeclaration of anything the closure's own frame ever actually declared --
    /// `lookup` must still see the seeded name, but `declared_in_current_frame` must
    /// not.
    #[test]
    fn declared_in_current_frame_is_false_for_a_name_only_seeded_via_enter_collected_child() {
        let mut env = TypeEnv::new();
        env.enter_collected_child(vec![(AnyStr::from("x"), Some(ValueType::String))]);
        assert_eq!(env.lookup("x"), Some(Some(&ValueType::String)));
        assert!(!env.declared_in_current_frame("x"));
    }

    /// Same reasoning as the `enter_collected_child` case above, for a `for` loop
    /// variable or a `where` column binding seeded via `enter_strict_child_with`.
    #[test]
    fn declared_in_current_frame_is_false_for_a_name_only_seeded_via_enter_strict_child_with() {
        let mut env = TypeEnv::new();
        env.enter_strict_child_with(vec![(AnyStr::from("line"), Some(ValueType::String))]);
        assert_eq!(env.lookup("line"), Some(Some(&ValueType::String)));
        assert!(!env.declared_in_current_frame("line"));
    }
}
