# Todo

* Allow commands to specify the type of input they expect for better/earlier validation
* Add system tests for binary stream handling
* Add package command to create a new namespace
* pbuf:from/to command that takes a protobuf definition and uses it to deserialize protobuf data
* avro:from/to command that deserializes avro data
* Support __str__ method for string rendering
* fix dynamic loading deadlocks
* tab completions for external commands
* Make IFS configurable for cmd command
* Better syntax highlighting for expression mode
* Figure out what to do about users/groups __getitem__
* Fix help messages in dbus connections
* Completion descriptions
* Support arbitrary filenames with hex escape codes in globs and other places
* Allow setting type for varargs in closures
* $binary_stream:pipe
* Namespace completions are sometimes wonky
* Namespace highlighting is sometimes wonky
* syntax highlighting does not understand closure signatures
* syntax highlighting does not understand closure parameters
* Regular file completion of strings
* Drop chmod/chown/touch and more methods from file. Make commands where appropriate.
* Static validation pass: close the open gaps in docs/static_validation_limitations.md (missing-required-parameter check, quadratic validation cost, ...)
* pup serialization: make it incremental for stream-typed values, instead of the current read-all-input-then-run-then-write-the-one-complete-value-at-the-end design. When a remote command (via run_remote/$remote.exec/$remote.pexec, src/builtins/remote.rs + src/lang/serialization/) returns a TableInputStream, the receiving side should get each row as soon as it's fully received over the wire, not only once the whole stream has finished and been buffered. Needs a framed wire format (type/row/row/.../EOF) and a lazily-fed TableInputStream on the decode side, replacing the current single blocking read-to-completion + one-shot deserialize on both run_remote's client side and execute::pup's entry point.
