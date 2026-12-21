//! Relocated from `crush-lang/src/validate/mod.rs`'s own `#[cfg(test)] mod tests`.
//!
//! These tests need a `Scope` with every *real* builtin command declared (see
//! `root_with_builtins` below) to exercise `validate()` against realistic code --
//! which means calling `crate::builtins::declare`. That's `crush`'s own builtins,
//! not `crush-lang`'s, so these tests can only compile and run from here, in
//! `crush` itself, not in `crush-lang` (which has no way to depend on `crush`'s
//! builtins without creating a dependency cycle that -- having been tried -- turns
//! out to be genuinely unworkable: `crush-lang`'s own `Scope`/`GlobalState` types,
//! passed through such a cycle, come back out as two distinct, incompatible types,
//! since `crush-lang` would end up compiled twice -- once normally, once as the
//! crate under test -- and Rust treats those as different types even though the
//! source is identical). This is a pure relocation, not a behavior change: every
//! test below is unchanged from its original source.
use crate::lang::ast::lexer::LanguageMode;
use crate::lang::ast::source::{Source as AstSource, SourceType};
use crate::lang::job::Job;
use crate::lang::parser::Parser;
use crate::lang::state::global_state::{GlobalState, RunMode};
use crate::lang::state::scope::Scope;
use crate::lang::validate::validate;
use crate::lang::value::{Value, ValueDefinition};

fn test_global_state() -> GlobalState {
    let (printer, _handle) = crate::lang::printer::noop();
    GlobalState::new(printer, RunMode::NonInteractive, Scope::create_root()).unwrap()
}

fn root_with_builtins() -> Scope {
    let root = Scope::create_root();
    crate::builtins::declare(&root, &test_global_state()).unwrap();
    root
}

fn parse(source: &str, env: &Scope) -> Vec<Job> {
    let src = AstSource::new(SourceType::Input, source);
    Parser::new()
        .parse(&src, env, LanguageMode::Command)
        .unwrap()
}

#[test]
fn an_unknown_bareword_command_is_rejected() {
    let env = root_with_builtins();
    let jobs = parse("totally_bogus_command_name_nobody_has 1 2 3", &env);
    assert!(validate(jobs, &env, false, &[]).is_err());
}

#[test]
fn a_known_builtin_command_is_accepted() {
    let env = root_with_builtins();
    let jobs = parse("echo hello", &env);
    assert!(validate(jobs, &env, false, &[]).is_ok());
}

#[test]
fn a_type_changing_reassignment_is_rejected() {
    let env = root_with_builtins();
    let jobs = parse("$x := 5\n$x = \"hello\"\n", &env);
    assert!(validate(jobs, &env, false, &[]).is_err());
}

#[test]
fn a_same_type_reassignment_is_accepted() {
    let env = root_with_builtins();
    let jobs = parse("$x := 5\n$x = 6\n", &env);
    assert!(validate(jobs, &env, false, &[]).is_ok());
}

#[test]
fn destructuring_declares_every_name_with_unknown_type() {
    let env = root_with_builtins();
    let jobs = parse("[$a $b] := $($list.of 1 2)\n$a = \"anything\"\n", &env);
    // $a's type is unknown after a destructure, so reassigning it to any type at
    // all is accepted -- there is nothing to lock it against.
    assert!(validate(jobs, &env, false, &[]).is_ok());
}

#[test]
fn multiple_errors_are_all_collected() {
    let env = root_with_builtins();
    let jobs = parse(
        "totally_bogus_command_name_one 1\ntotally_bogus_command_name_two 2\n",
        &env,
    );
    let message = match validate(jobs, &env, false, &[]) {
        Ok(_) => panic!("expected validate() to reject both unknown commands"),
        Err(e) => e.message(),
    };
    assert!(message.contains("totally_bogus_command_name_one"));
    assert!(message.contains("totally_bogus_command_name_two"));
}

// --- Task 7: permanent early-binding ---------------------------------------------
//
// Each test below validates one snippet and inspects the tree `validate()` actually
// *returns*: a reference that got baked in no longer appears anywhere in it as an
// `Identifier`, one that didn't still does. Between them they reach every recursive
// call site in `walk_jobs`/`recurse_into_argument_value`/`walk_closure`/
// `handle_match_body`/`handle_for_body`/`handle_row_binding_body` that has to thread a
// rewrite back up -- a call site that silently dropped its rewrite would leave the
// old `Identifier` in place, and fail its test here.

/// Every `Identifier` name anywhere in `jobs`, at any nesting depth: command
/// positions, argument values, `GetAttr` parents, closure bodies and substitutions.
fn remaining_identifiers(jobs: &[Job]) -> Vec<String> {
    fn value(v: &ValueDefinition, out: &mut Vec<String>) {
        match v {
            ValueDefinition::Identifier(name, _) => out.push(name.text().to_string()),
            ValueDefinition::GetAttr(parent, _) => value(parent, out),
            ValueDefinition::ClosureDefinition { jobs, .. } => job_list(jobs, out),
            ValueDefinition::JobDefinition(job) => job_list(std::slice::from_ref(job.as_ref()), out),
            ValueDefinition::JobListDefinition(jobs, _) => job_list(jobs, out),
            ValueDefinition::Value(_, _) | ValueDefinition::Path(_, _) | ValueDefinition::Bound { .. } => {}
        }
    }
    fn job_list(jobs: &[Job], out: &mut Vec<String>) {
        for job in jobs {
            for invocation in job.commands() {
                value(invocation.command(), out);
                for arg in invocation.arguments() {
                    value(&arg.value, out);
                }
            }
        }
    }
    let mut out = Vec::new();
    job_list(jobs, &mut out);
    out
}

/// Validates `source` (which must validate cleanly) and returns every `Identifier`
/// name left in the returned, possibly-rewritten tree. Also asserts `name` *was* an
/// `Identifier` somewhere in the tree before validation, so an `assert_baked` can
/// never pass vacuously just because the snippet didn't parse the way the test
/// assumed.
fn identifiers_after_validate(source: &str, name: &str) -> Vec<String> {
    let env = root_with_builtins();
    let jobs = parse(source, &env);
    assert!(
        remaining_identifiers(&jobs).iter().any(|id| id == name),
        "test snippet {:?} never contained `{}` as an Identifier in the first place",
        source,
        name
    );
    let rewritten = match validate(jobs, &env, false, &[]) {
        Ok(jobs) => jobs,
        Err(e) => panic!("expected {:?} to validate, got: {}", source, e.message()),
    };
    remaining_identifiers(&rewritten)
}

fn assert_baked(source: &str, name: &str) {
    let ids = identifiers_after_validate(source, name);
    assert!(
        !ids.iter().any(|id| id == name),
        "expected `{}` to be baked in everywhere in {:?}, but it's still an Identifier (remaining: {:?})",
        name,
        source,
        ids
    );
}

fn assert_not_baked(source: &str, name: &str) {
    let ids = identifiers_after_validate(source, name);
    assert!(
        ids.iter().any(|id| id == name),
        "expected `{}` to stay an ordinary Identifier in {:?} (remaining: {:?})",
        name,
        source,
        ids
    );
}

#[test]
fn bakes_top_level_command_position() {
    assert_baked("files", "files");
}

#[test]
fn bakes_getattr_root_in_argument_position() {
    assert_baked("echo $fs.files", "fs");
}

#[test]
fn bakes_getattr_root_in_command_position() {
    assert_baked("$fs.files", "fs");
}

#[test]
fn bakes_inside_closure_argument() {
    assert_baked("echo {|| files}", "files");
}

#[test]
fn bakes_inside_job_substitution() {
    assert_baked("echo $(files | count)", "files");
}

#[test]
fn bakes_inside_getitem_job_definition() {
    // `a[b]` compiles to a `JobDefinition` (a one-job `a.__getitem__ b` call) --
    // unlike `$(...)`, which compiles to a `JobListDefinition`.
    assert_baked("echo $crush.env[\"HOME\"]", "crush");
}

#[test]
fn bakes_inside_job_list_substitution() {
    assert_baked("echo $(echo 1; files)", "files");
}

#[test]
fn bakes_substitution_in_command_position() {
    assert_baked("$(files | count)", "files");
}

#[test]
fn bakes_inside_let_declared_closure() {
    assert_baked("$f := {|| files}", "files");
}

#[test]
fn bakes_let_declared_reference() {
    assert_baked("$f := $fs.files", "fs");
}

#[test]
fn bakes_inside_set_declared_closure() {
    assert_baked("$f := {|| 1}\n$f = {|| files}", "files");
}

#[test]
fn bakes_let_destructure_value() {
    assert_baked("[$a $b] := $($list.of 1 2)", "list");
}

#[test]
fn bakes_set_destructure_value() {
    assert_baked("$a := 1\n$b := 2\n[$a $b] = $($list.of 3 4)", "list");
}

#[test]
fn bakes_directly_written_declaration_command() {
    assert_baked("$var.let x=1", "var");
}

#[test]
fn bakes_every_directly_written_declaration_command() {
    assert_baked("$x := 1\n$var.set x=2", "var");
    assert_baked("$var.let_destructure \"a\" \"b\" value=1", "var");
    assert_baked("$a := 1\n$b := 1\n$var.set_destructure \"a\" \"b\" value=1", "var");
    assert_baked("$var.use $math", "var");
}

#[test]
fn bakes_use_argument() {
    assert_baked("$var.use $math", "math");
}

#[test]
fn bakes_match_subject_and_arm_bodies_but_never_arm_keywords() {
    let source = "match $true {\n case $true {files}\n any $false {files}\n default {files}\n}";
    assert_baked(source, "files");
    // `true` appears as the subject and as an arm value -- both ordinary references.
    assert_baked(source, "true");
    // ...but each arm's own keyword must stay a raw `Identifier`: `match` reads it
    // straight off the AST, and `any` is itself a real, read-only global builtin.
    assert_not_baked(source, "case");
    assert_not_baked(source, "any");
    assert_not_baked(source, "default");
}

#[test]
fn bakes_for_iterator_and_body_but_not_loop_variable() {
    let source = "for i=$(seq 2) {files; echo $i}";
    assert_baked(source, "files");
    assert_baked(source, "seq");
    assert_not_baked(source, "i");
}

#[test]
fn bakes_known_schema_row_binding_body_but_not_its_columns() {
    // `files`'s output columns are statically known (`type`, `file`, ...); `type`
    // is also a real global, but here it's a column, seeded into the body's frame.
    let source = "files | where {($type == \"file\")} | each {files}";
    assert_baked(source, "files");
    assert_not_baked(source, "type");
}

#[test]
fn bakes_row_binding_non_closure_argument() {
    assert_baked("seq 1 6 | fold {($acc + $value)} initial=$(seq 1 | count)", "count");
}

#[test]
fn does_not_bake_inside_unknown_schema_row_binding_body() {
    let source = "$t := $($json.from \"[]\")\n$t | where {$definition.starts_with \"x\"} | count";
    assert_not_baked(source, "definition");
    // ...nor inside a closure nested in that body.
    assert_not_baked(
        "$t := $($json.from \"[]\")\n$t | each {if $true {echo $definition}}",
        "definition",
    );
}

#[test]
fn does_not_bake_after_eval_in_same_job_list() {
    assert_not_baked("eval \"1\"\nfiles", "files");
    assert_not_baked("eval \"1\"\n$f := {|| files}", "files");
    // An `eval` inside a closure only affects that closure's own scope.
    assert_baked("$g := {|| eval \"1\"}\nfiles", "files");
}

#[test]
fn does_not_bake_after_a_spread_declaration_in_same_job_list() {
    assert_not_baked("$d := $($dict.of a=1)\n$var.let @@ $d\nfiles", "files");
    assert_not_baked("$d := $($dict.of a=1)\n$var.set @@ $d\nfiles", "files");
    assert_not_baked(
        "$l := $($list.of 1)\n$var.let_destructure @ $l value=$($list.of 1)\nfiles",
        "files",
    );
    // ...but only from that point on.
    assert_baked("files\n$d := $($dict.of a=1)\n$var.let @@ $d", "files");
}

#[test]
fn does_not_bake_inside_a_carve_out_nested_in_an_unknown_schema_body() {
    let prefix = "$t := $($json.from \"[]\")\n";
    for body in [
        "$t | each {for i=$(seq 1) {echo $definition}}",
        "$t | each {match $true {case $true {echo $definition}}}",
        "$t | each {files | each {echo $definition}}",
        "$t | each {files | where {($definition == \"x\")} | count}",
    ] {
        assert_not_baked(&format!("{}{}", prefix, body), "definition");
    }
}

#[test]
fn does_not_bake_after_use_in_same_job_list() {
    assert_not_baked("$var.use $math\nfiles", "files");
}

#[test]
fn does_not_bake_inside_a_signature_less_block() {
    // A block binds whatever named arguments its caller passes -- see
    // `WalkMode::suppress_resolution`.
    assert_not_baked("$f := {files}", "files");
    assert_not_baked("echo {files}", "files");
    // ...including inside anything nested in it.
    assert_not_baked("$f := {$g := {|| files}; $g}", "files");
    assert_not_baked("$f := {echo $(files)}", "files");
    assert_not_baked("$f := {for i=$(seq 1) {files}}", "files");
    assert_not_baked("$f := {for i=$(files) {echo $i}}", "files");
    assert_not_baked("$f := {match $true {case $true {files}}}", "files");
    // (`files`'s own output columns are statically known, so the `each` body isn't
    // already suppressed for an unknown schema -- only for being inside the block.)
    assert_not_baked("$f := {files | each {seq 1}}", "seq");
    assert_not_baked("$f := {echo $crush.env[\"HOME\"]}", "crush");
    // A closure *with* a signature (even an empty one) is still baked.
    assert_baked("$f := {|| files}", "files");
    assert_baked("$f := {|| files | each {seq 1}}", "seq");
}

#[test]
fn a_match_arm_body_is_baked_but_a_block_inside_it_is_not() {
    // The arm body itself is invoked by `match`, with no arguments...
    assert_baked("match $true {case $true {files}}", "files");
    // ...but a block it merely passes on to some other command is not.
    assert_not_baked("match $true {case $true {echo {files}}}", "files");
}

#[test]
fn does_not_bake_a_locally_declared_name() {
    assert_not_baked("$files := {|| 1}\nfiles", "files");
    // Order-independent for a `:=`-stored closure, same as sibling visibility.
    assert_not_baked("$f := {|| files}\n$files := {|| 1}", "files");
}

#[test]
fn does_not_bake_a_writable_origin() {
    let env = root_with_builtins();
    let local = env.create_child(&env, crate::lang::state::scope::ScopeType::Namespace);
    local.declare("counter", Value::Integer(1)).unwrap();
    let jobs = parse("$later := {|| counter}", &local);
    let rewritten = validate(jobs, &local, false, &[]).unwrap();
    assert!(remaining_identifiers(&rewritten).iter().any(|id| id == "counter"));
}

#[test]
fn a_baked_tree_renders_exactly_like_the_original() {
    // A baked reference (`ValueDefinition::Bound`) renders as the reference written,
    // not as its value -- so a closure's `definition` still re-parses to the same
    // thing (`$struct.of`'s scope would otherwise print as a bare `struct`).
    let env = root_with_builtins();
    let source = "echo {|| files; $fs.files; $struct.of a=$true}";
    let jobs = parse(source, &env);
    let before: Vec<String> = jobs.iter().map(|j| j.to_string()).collect();
    let rewritten = validate(jobs, &env, false, &[]).unwrap();
    assert!(!remaining_identifiers(&rewritten).iter().any(|id| id == "struct"));
    let after: Vec<String> = rewritten.iter().map(|j| j.to_string()).collect();
    assert_eq!(before, after);
}

#[test]
fn unchanged_jobs_are_returned_as_is() {
    let env = root_with_builtins();
    let jobs = parse("\"hello\"", &env);
    let original = jobs[0].commands().as_ptr();
    let rewritten = validate(jobs, &env, false, &[]).unwrap();
    assert!(std::ptr::eq(original, rewritten[0].commands().as_ptr()));
}

// --- Final review: closure invocation timing ----------------------------------------

fn assert_validates(source: &str) {
    let env = root_with_builtins();
    let jobs = parse(source, &env);
    if let Err(e) = validate(jobs, &env, false, &[]) {
        panic!("expected {:?} to validate, got: {}", source, e.message());
    }
}

fn assert_rejected(source: &str) {
    let env = root_with_builtins();
    let jobs = parse(source, &env);
    assert!(validate(jobs, &env, false, &[]).is_err(), "expected {:?} to be rejected", source);
}

#[test]
fn an_unknown_caller_closure_is_not_baked_after_a_later_mutation() {
    for later in [
        "eval \"1\"",
        "source \"/dev/null\"",
        "$var.use $math",
        "$var.let @@ $($dict.of)",
        "$ignored := $($files := {|| 1})",
        "$files := {|| 1}",
    ] {
        assert_not_baked(&format!("$f := {{|| files}}\n{}", later), "files");
        assert_not_baked(&format!("echo {{|| files}}\n{}", later), "files");
        assert_not_baked(&format!("$my_class := $(class {{|| show {{|| files}}}})\n{}", later), "files");
        assert_not_baked(&format!("$d := $($dict.of show={{|| files}})\n{}", later), "files");
    }
}

#[test]
fn an_unknown_caller_closure_sees_mutations_anywhere_in_its_scope_chain() {
    // A mutation in an enclosing scope's job list, after the closure...
    assert_not_baked("if $true {$f := {|| files}}\neval \"1\"", "files");
    // ...and a later plain declaration there too.
    assert_not_baked("if $true {$my_class := $(class {|| show {|| files}})}\n$files := {|| 1}", "files");
    assert_validates("if $true {$g := {|| later_helper}}\n$later_helper := {|| 1}");
    // But not a mutation inside some other closure's own, separate scope.
    assert_baked("$f := {|| files}\n$g := {|| eval \"1\"}", "files");
}

#[test]
fn an_inline_body_is_baked_even_without_a_signature() {
    assert_baked("if $true {files}", "files");
    assert_baked("if $false {echo 1} else {files}", "files");
    assert_baked("while {$false} {files}", "files");
    assert_baked("loop {files; break}", "files");
    assert_baked("try {files} catch {files}", "files");
    assert_baked("timeit {files} number=1 repeat=1", "files");
    assert_baked("$f := {|| if $true {files}}", "files");
    // ...but only up to a mutation that really runs before it.
    assert_baked("if $true {files}\neval \"1\"", "files");
    assert_not_baked("eval \"1\"\nif $true {files}", "files");
    // And a block nested inside an unknown-caller block still sees that block's
    // caller's named arguments.
    assert_not_baked("$f := {if $true {files}}", "files");
}

#[test]
fn a_signature_less_unknown_caller_block_is_not_checked() {
    assert_validates("$f := {$cb \"hi\"}");
    assert_validates("$f := {$type.upper}");
    assert_validates("$f := {$x = \"str\"}\n$x := 1");
    // A signature means no caller-supplied names, so it's still checked...
    assert_rejected("$f := {|| totally_bogus_command_name}");
    // ...and so is an inline block.
    assert_rejected("if $true {totally_bogus_command_name}");
}

#[test]
fn a_dynamic_scope_mutation_untrusts_global_types() {
    assert_validates("eval \"1\"\necho $($true.upper)");
    assert_validates("eval \"1\"\n$true.upper");
    // A local shadowing a namespace isn't checked against the namespace's member.
    assert_validates("$fs := $($struct.of files={|$x| $x})\n$fs.files x=1");
    // Without the mutation, the global's type is trusted as before.
    assert_rejected("echo $($true.upper)");
}

#[test]
fn an_env_mutation_anywhere_reaches_an_unknown_caller_closure() {
    assert_validates("$f := {|| totally_bogus_command_name}\n$crush.env[\"PATH\"] = \"/tmp\"");
    // An inline body really runs before the mutation, so it's still checked.
    assert_rejected("if $true {totally_bogus_command_name}\n$crush.env[\"PATH\"] = \"/tmp\"");
}

#[test]
fn a_collected_name_is_typed_only_by_a_single_earlier_declaration() {
    // Declared once, before the closure: its type is still checked.
    assert_rejected("$x := 5\n$f := {|| $x.upper}");
    // Declared after the closure, or more than once: name known, type not.
    assert_validates("$f := {|| $x.upper}\n$x := 5");
    assert_validates("$x := \"abc\"\n$f := {|| $x.upper}\n$var.unset \"x\"\n$x := 5");
    assert_validates("$x := \"abc\"\n$r := {|| timeout 5s {|| $x.upper}; $x := 1}");
}

#[test]
fn and_or_bodies_are_inline() {
    assert_rejected("and $true {totally_bogus_command_name}");
    assert_rejected("or $false {totally_bogus_command_name}");
    assert_baked("and $true {files | count}", "files");
}

#[test]
fn a_getattr_in_value_position_is_a_command() {
    assert_validates("$s := \"abc\"\n$m := $s.len\n$m = $s.upper");
    assert_rejected("$s := \"abc\"\n$m := $s.len\n$m = 5");
    // In command position the chain's parent is invoked first.
    assert_validates("$s := \"abc\"\n$s.upper.len");
    assert_rejected("$s := \"abc\"\n$s.upper.totally_bogus_method");
}

#[test]
fn several_errors_are_numbered_with_their_own_locations() {
    let env = root_with_builtins();
    let jobs = parse("echo 1\nbogus_one\nbogus_two", &env);
    let message = validate(jobs, &env, false, &[]).err().unwrap().message();
    assert!(message.starts_with("Found 2 errors:\n"), "{}", message);
    assert!(message.contains("\n1. line 2: Unknown command name `bogus_one`"), "{}", message);
    assert!(message.contains("\n2. line 3: Unknown command name `bogus_two`"), "{}", message);
    // A single error is reported exactly as before.
    let jobs = parse("bogus_one", &env);
    assert_eq!(validate(jobs, &env, false, &[]).err().unwrap().message(), "Unknown command name `bogus_one`");
}

// --- Task 8: module root-level restriction -- wiring ------------------------------
//
// The rule itself (which shapes count as a declaration) is covered exhaustively by
// `module_root`'s own tests, which call `check_module_root` directly; these two just
// confirm `validate()` actually consults it, and only when `is_module_root` is true.

#[test]
fn is_module_root_rejects_a_non_closure_top_level_statement() {
    let env = root_with_builtins();
    let jobs = parse("echo \"side effect\"", &env);
    assert!(validate(jobs, &env, true, &[]).is_err());
}

#[test]
fn is_module_root_false_does_not_apply_the_restriction() {
    let env = root_with_builtins();
    let jobs = parse("echo \"side effect\"", &env);
    assert!(validate(jobs, &env, false, &[]).is_ok());
}

// --- static_type_of seeing through a $(...)/(...) substitution ---------------------

#[test]
fn a_pipe_type_mismatch_through_a_substitution_is_rejected() {
    let env = root_with_builtins();
    // The substitution's own last stage is a bare literal `3` -- unstreamable --
    // same shape as the already-established `3 | sort` case, just reached through
    // `$(...)` instead of written directly.
    let jobs = parse("$(echo \"x\"; 3) | sort", &env);
    assert!(validate(jobs, &env, false, &[]).is_err());
}

#[test]
fn a_method_call_on_a_parenthesized_expression_sees_its_real_type() {
    let env = root_with_builtins();
    // `(1h)` is expression mode's own synthetic `$global.types.val`-wrapped job
    // (see `Node::val`'s doc comment) -- resolving it via `job_output_type` is
    // what lets this bogus method name be rejected ahead of time at all.
    let jobs = parse("(1h).bogus_method_nobody_has(5)", &env);
    assert!(validate(jobs, &env, false, &[]).is_err());
}

#[test]
fn a_struct_receiver_is_never_flagged_for_a_missing_field() {
    let env = root_with_builtins();
    // A class instance's members (`__setattr__` among them) are reached through its
    // class, which `ValueType::Struct`'s static `fields()` table never lists -- a real
    // false positive once a class's own type became resolvable at all (confirmed
    // regression, fixed by excluding `Struct` from the "missing field" check). Whether
    // `anything` is a declared field is only checked when it's assigned.
    let jobs = parse("$my_class := $(class {||})\n$p := $($my_class.new)\n$p.anything = 1\n", &env);
    assert!(validate(jobs, &env, false, &[]).is_ok());
}

#[test]
fn a_background_job_types_as_its_own_integer_job_id_not_its_last_stage() {
    let env = root_with_builtins();
    // `cmd &`'s own real runtime value is always its own job id (an `Integer`),
    // regardless of what its last stage would otherwise produce -- so adding an
    // `Integer` to it must be accepted, not rejected against whatever the bare
    // `echo "x"` literal job would otherwise resolve to.
    let jobs = parse("$id := $(echo \"x\" &)\necho ($id + 1)\n", &env);
    assert!(validate(jobs, &env, false, &[]).is_ok());
}

// --- Struct-returning builtins declare their fields; strict struct checking -------
//
// The static checker doesn't check a closure call's arguments against the closure's
// parameter types (its type expressions aren't evaluated statically), so these use a
// reassignment, which is checked with `may_accept`: `$p := <value of type T>` then
// `$p = <builtin output>` is accepted exactly when T accepts the builtin's declared
// output type.

#[test]
fn struct_output_missing_field_is_flagged() {
    assert_rejected("$p := $($struct.of nosuch=1)\n$p = $($host.memory)");
    // A field that exists but with the wrong type is flagged too.
    assert_rejected("$p := $($struct.of total=\"x\")\n$p = $($host.memory)");
}

#[test]
fn struct_output_with_required_fields_passes() {
    assert_validates("$p := $($struct.of total=1)\n$p = $($host.memory)");
    assert_validates("$p := $($struct.of free=1 swap_free=2)\n$p = $($host.memory)");
    assert_validates("$p := $($struct.of one=1.0)\n$p = $($host.cpu.load)");
    assert_validates("$p := $($struct.of uid=1 name=\"x\")\n$p = $($users.me)");
    assert_validates("$p := $($struct.of gid=1 username=\"x\")\n$p = $($users[\"root\"])");
    assert_validates("$p := $($struct.of gid=1)\n$p = $($groups[\"wheel\"])");
}

#[test]
fn table_getitem_has_table_columns() {
    assert_validates("$t := $(files | materialize)\n$p := $($struct.of size=1)\n$p = $t[0]");
    assert_rejected("$t := $(files | materialize)\n$p := $($struct.of nosuch=1)\n$p = $t[0]");
    assert_validates("$p := $($struct.of size=1)\n$p = $(files)[0]");
    assert_rejected("$p := $($struct.of nosuch=1)\n$p = $(files)[0]");
}

#[test]
fn nested_any_field_is_not_flagged() {
    // `$x`'s type isn't statically known after a destructure, so the struct's `x` field
    // is `Any`: it might be a struct with a `y`, so it isn't flagged.
    assert_validates(
        "[$a $b] := $($list.of 1 2)\n$p := $($struct.of x=$($struct.of y=1))\n$p = $($struct.of x=$a)",
    );
    // A known, wrong nested field type still is.
    assert_rejected("$p := $($struct.of x=$($struct.of y=1))\n$p = $($struct.of x=$($struct.of y=\"s\"))");
}

// --- class bodies and cast ------------------------------------------------------

#[test]
fn class_member_names_are_not_resolved_as_commands() {
    assert_validates("$my_class := $(class {|$x: $float| len {|| $this.x}; nosuch_member_name 2})");
}

#[test]
fn class_methods_are_still_checked() {
    assert_rejected("$my_class := $(class {|| m {|| totally_bogus_command_name_nobody_has}})");
    // A shared value is evaluated in the enclosing scope, so it's checked there too.
    assert_rejected("$my_class := $(class {|| v $(totally_bogus_command_name_nobody_has)})");
}

#[test]
fn class_methods_see_self_and_this() {
    assert_validates("$my_class := $(class {|| m {|| $self.new; $this.m}})");
}

#[test]
fn class_member_name_is_never_baked() {
    // `files` is a real, read-only global: a member named `files` must stay the bare
    // name `class` reads, while a reference to `files` inside a method is baked.
    let ids = identifiers_after_validate("$my_class := $(class {|| files {|| files}})", "files");
    assert_eq!(ids.iter().filter(|id| *id == "files").count(), 1, "{:?}", ids);
}

/// `source`, validated in a scope where `$t` is the struct type `$($struct x=$float)`, as
/// an earlier interactive statement could have declared it.
fn validate_with_struct_type_t(source: &str) -> bool {
    use crate::lang::data::table::ColumnType;
    use crate::lang::value::ValueType;
    use crate::lang::state::scope::ScopeType;
    let root = root_with_builtins();
    let env = root.create_child(&root, ScopeType::Block);
    env.declare(
        "t",
        ValueType::struct_of(&[ColumnType::new("x", ValueType::Float, "x.")]).into(),
    )
    .unwrap();
    let jobs = parse(source, &env);
    validate(jobs, &env, false, &[]).is_ok()
}

#[test]
fn cast_makes_the_type_known() {
    // Without the cast, `$json.from`'s output could be anything, so nothing is flagged.
    assert!(validate_with_struct_type_t(
        "$v := $($json.from data.json)\n$q := $($struct.of y=1.0)\n$q = $v"
    ));
    // With it, the value is known to have an `x`...
    assert!(validate_with_struct_type_t(
        "$v := $(cast $($json.from data.json) $t)\n$q := $($struct.of x=1.0)\n$q = $v"
    ));
    // ...and nothing else, so it's flagged where a `y` is required.
    assert!(!validate_with_struct_type_t(
        "$v := $(cast $($json.from data.json) $t)\n$q := $($struct.of y=1.0)\n$q = $v"
    ));
}

#[test]
fn cast_to_a_builtin_type_is_known() {
    assert_rejected("$v := $(cast $($json.from data.json) $integer)\n$s := \"a\"\n$s = $v");
    assert_validates("$v := $(cast $($json.from data.json) $integer)\n$i := 1\n$i = $v");
}
