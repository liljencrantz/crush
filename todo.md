# Todo

* Allow commands to specify the type of input they expect for better/earlier validation
* Add system tests for binary stream handling
* Add package command to create a new namespace
* $pbuf.from/to command that takes a protobuf definition and uses it to deserialize protobuf data
* $avro.from/to command that deserializes avro data
* Support __str__ method for string rendering
* fix dynamic loading deadlocks
* Make IFS configurable for cmd command
* Better syntax highlighting for expression mode
* Figure out what to do about users/groups __getitem__
* Fix help messages in dbus connections
* Support arbitrary filenames with hex escape codes in globs and other places
* $binary_stream.pipe
* syntax highlighting does not understand closure signatures
* syntax highlighting does not understand closure parameters
* Regular file completion of strings
* Static validation pass: close the open gaps in docs/static_validation_limitations.md (missing-required-parameter check, quadratic validation cost, ...)
* pup serialization is now incremental for the simple case -- a *top-level* table_input_stream/binary_stream value, not one nested inside a struct field, table cell, etc. (still out of scope; those still go through Value::materialize's existing eager, read-everything-first handling, and error out exactly as before if they contain a stream). See src/lang/serialization/mod.rs's own doc comments (serialize_writer/deserialize_reader, the StreamHeader/TableStreamFrame/BinaryStreamFrame framing in crush.proto) and the new TableInputStream::with_producer/BinaryReader::set_producer generalization in src/lang/pipe.rs/src/lang/data/binary.rs. execute::pup's own output (used by both `sudo`/users.rs's `do` and $remote.exec/$remote.pexec) and users.rs's `do` input side both use this now, confirmed end to end with a genuinely unbounded producer (`$users.me.do {schedule 1s}`, read incrementally via `| head`). Remaining gap: src/builtins/remote.rs's own `run_remote` (the SSH path) only updated to speak the new framing correctly -- it still buffers the whole SSH response into memory before decoding (its own polling loop, interleaved with job-control messages, isn't a plain `Read` `deserialize_reader` can be handed directly) -- making that genuinely incremental too is a separate follow-up.
* Add support for external commands that are crush-native via pup serialization.
* Move proc as an external pup-native command
* Further shrink crush-lang's dependency footprint by moving the parser/lexer/
  lalrpop grammar out of it too (lalrpop + ~15 small transitive crates). Investigated
  and punted for now: crush-lang's own GlobalState holds a concrete Parser field
  constructed unconditionally in GlobalState::new(), and the parser is used directly
  throughout crush-lang's own REPL/execute/completion/highlight/validate modules
  (which moved into crush-lang, not crush, in the earlier split). Doing this for real
  means either reversing a chunk of that split or redesigning GlobalState to take an
  injected/trait-object parser -- a real architectural change, not a file move. The
  type-level separation (AST node types vs. lexer/grammar/parser-driver) is otherwise
  clean, so this is tractable whenever it's worth doing.
* Fix src/lang/modules.rs: a module command whose full path collides with an existing builtin actually DOES shadow the builtin (contrary to that file's own doc comment), rather than the builtin always winning. Found while assessing the regression blast radius of the `cmd` nonzero-exit-code fix -- previously fully masked by that bug, since the nested test process that exercises it always exited nonzero without the outer test ever seeing it. Parked deliberately: tests/module_builtin_collision_is_shadowed.crush is left genuinely failing as the single, visible repro/reminder -- don't patch or weaken that test, fix modules.rs itself.
