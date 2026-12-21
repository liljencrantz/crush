# Crush language reference

This document describes Crush's syntax and core language features in depth. If you're
new to Crush, read [the overview](overview.md) first for a narrative tour; come back here
for the details it doesn't have room for.

## Lexical analysis

This section covers the low-level rules for how Crush reads source text into tokens --
comments, how one statement ends and the next begins, whitespace, names, and literals --
independent of what any of it means once parsed.

### Comments

`#` starts a comment that runs to the end of the line; it's stripped before anything
else is parsed, so it can appear after real code on the same line as well as on a line
of its own. Inside a quoted string or a path literal, `#` is just an ordinary character,
not a comment:

```shell script
echo hello # this comment is ignored
echo "a # b" # prints "a # b" -- the one inside quotes isn't a comment
```

There's no block-comment syntax; every comment runs to the end of its line.

### Statement separators and whitespace

A newline or a `;` ends one job and starts the next, so writing two jobs on a single
line separated by `;` is the same as writing them on two separate lines:

```shell script
echo one; echo two
```

Beyond separating jobs, whitespace is not significant. Crush has no indentation rules
of any kind, how a block is indented has no effect on what it means:

```shell script
if $true {
echo "indentation doesn't matter"
        echo "however much or little you use"
}
```

### Names and keywords

An unquoted sequence of letters, digits, and underscores is a name -- used for
variables, commands, and struct/dict member access alike, since they all share one
namespace (see [Variables](#variables) below). A name starting with `__` is reserved
for Crush's own internal use; the [special methods](#special-methods) a custom type
implements are the main place you'll see this. A handful of keywords -- `global`,
`true`, `false`, `if`, `else`, `for`, `while`, `try`, `catch`, `match`, `break`,
`continue`, `help`, `loop`, `return`, `throw` -- can't be used as a declared variable
name at all.

### Literals

A character sequence enclosed in double quotes is a string literal, e.g. `"hello"`.
Unquoted character sequences containing only letters, digits and underscore are also
strings, e.g. `user` or `hat`.

#### Escape sequences

Inside a quoted string, `\` starts an escape sequence. The exact same escapes also
work inside an *unquoted* bareword, path literal, or glob (command mode only -- not inside expression mode's `(...)`),
including `\ ` for a literal space: this is what lets an otherwise-unquoted token
contain a space instead of being split into two:

```shell script
crush# echo foo\ bar
foo bar
```

| Escape        | Meaning                                                              |
|---------------|-----------------------------------------------------------------------|
| `\n`          | newline                                                                |
| `\r`          | carriage return                                                        |
| `\t`          | tab                                                                    |
| `\0`          | null byte                                                              |
| `\e`          | escape (`0x1b`)                                                        |
| `\xHH`        | the byte with hex value `HH` (exactly two hex digits)                  |
| `\yHH`        | the *raw byte* `HH`, `80`..`ff` (exactly two hex digits), see below   |
| `\uHHHH`      | the Unicode code point `U+HHHH` (exactly four hex digits)              |
| `\UHHHHHHHH`  | the Unicode code point `U+HHHHHHHH` (exactly eight hex digits)        |
| `\` + anything else | that character literally, e.g. `\\` is a single backslash, `\"` a literal quote |

```shell script
crush# echo --raw "snowman: \u2603, fox: \U0001F98A"
snowman: ☃, fox: 🦊
```

`\x` takes only `00`..`7f`, the ASCII characters (a standalone `\xff` is an error,
since `0xff` isn't valid UTF-8 on its own; write the character `ÿ` as `\u00ff`, or the
raw byte as `\yff`). That goes for path literals too: a path is a string, and a byte
of a file name that isn't valid UTF-8 is written as a raw byte, `\yHH`.

#### Raw bytes

A shell meets text that isn't valid UTF-8 all the time: file names, environment
variables, command line arguments and the output of external commands are all just
bytes to the operating system, and nothing stops them from holding bytes that aren't
UTF-8 (a "broken" file name). Crush's strings hold such bytes too, as **raw bytes**:
each byte `80`..`ff` that isn't part of a valid UTF-8 sequence is one character of its
own, written `\yHH` (bytes `00`..`7f` are always ordinary characters, so `\y00`..`\y7f`
is an error). Wherever crush turns bytes into a string -- a directory listing, a glob, an
environment variable, an argument, a line of a command's output, `convert $string` of a
binary -- an invalid byte becomes its raw byte, and wherever a string goes back to bytes
-- a file name, an argument or environment variable handed to another program,
`convert $binary`, `$bin.from` -- a raw byte becomes the byte it stands for. So nothing
is lost on the way:

```shell script
crush# $name := $(convert $string $("61ff62" | $hex.from | materialize))
crush# repr $name
"a\yffb"
crush# $name.len
3
crush# $(convert $binary $name) | $hex.to
61ff62
```

A raw byte counts as one character, for length, indexing and slicing, and as one byte
for `$string.bytes`. It is never equal to a Unicode character: `"\yff"` is not `"\u00ff"`.
A raw byte can only be written `\yHH`: `\U` (or `\u`) of one of the reserved code points
below is an error, so no escape produces a raw byte by accident.
`repr` writes raw bytes as `\yHH`, so the result pastes back as an equal string, and a
string with a raw byte is never written bare. Printing a string writes its raw bytes to
the terminal as the bytes they stand for, the way `ls` prints a broken file name; a
table writes them as `\yHH` instead, since a terminal would draw the bytes as some
replacement glyph or run them together with their neighbours, breaking the column
widths.

Inside a string, a raw byte is one of 128 reserved Unicode characters, U+10FF80..U+10FFFF
(the last 128 code points of Supplementary Private Use Area B), byte `HH` being
U+10FF`HH`. Should a string of real text ever contain one of these code points (e.g.
read from a valid UTF-8 file), each of its four UTF-8 bytes becomes a raw byte instead,
so that writing the string back out gives the same bytes. The one way to tell the
difference is to build a string by hand from raw bytes that together form valid UTF-8:
`"\yc3\ya9"` is two raw bytes, not equal to `"é"`, but written out, both are the bytes
`c3 a9`.

Where the data must be real text, a raw byte is an error rather than something
silently passed on: a D-Bus string, a DNS name, an HTTP URI, a ping host name. Parsing
JSON, YAML, TOML or CSV requires valid UTF-8 input. Writing a string with raw bytes as
JSON, YAML, TOML or CSV currently writes the reserved characters as they are.

`echo` (and other places that print a string as part of a larger structure) show
control characters -- including a literal `\n` -- escaped back out by default, so an
embedded newline doesn't visibly disrupt the output; pass `echo --raw` to print the
string's actual bytes instead:

```shell script
crush# echo "foo\nbar"
"foo\nbar"
crush# echo --raw "foo\nbar"
foo
bar
```

An unquoted character sequence containing a wildcard character (`*` or `?`) is a
**glob**, an object used for matching against text, see
[matching](#matching) below.

An unquoted sequence that contains a dot (`.`) or a slash (`/`), or that begins with a
tilde (`~`), is a **path** literal, e.g. `Cargo.toml`, `./build.sh`, `/etc` or
`~/.ssh`. A path literal is just a string -- there is no separate file type, see
[Paths](#paths) below -- with two differences from a bareword: a leading `~` or
`~user` is expanded to that user's home directory, and written at the head of a job
with a `/` in it (`./build.sh`, `/usr/bin/env`, `sub/`) it runs the file it names, or
`cd`s into it if it is a directory and no arguments follow (as do `.` and `..`). Only
the literal does that: a variable or field holding the same string is just a string.

A command name without a `/` -- `ls`, but also `build.sh` or `python3.11` -- is looked
up on `$PATH` only, never in the current directory: a program there runs only written
as `./build.sh`, or if `.` is on `$PATH`. Unlike in a POSIX shell, an empty `$PATH`
entry (`/bin::/usr/bin`, or a leading or trailing `:`) is ignored rather than meaning
the current directory: list `.` explicitly to search it. Nor does a
bare directory name `cd` (`sub.d` is a command name; `sub.d/` or `./sub.d` `cd`s). When
such a name isn't found on `$PATH` but names something in the current directory, the
error says so: ``Unknown command name `build.sh`, did you mean `./build.sh`?``. `cmd`
follows the same rule.

Single quotes are reserved for future binary literals. For now, a single-quoted
literal (`'abc'`) is an error that says so; use double quotes for a string.

A character sequence starting with a dollar sign (`$`) is a variable lookup. The first
word of a command (i.e. the command name) is interpreted as a variable lookup even
without the leading `$` -- commands live in the same namespace as all other variables,
which is why `$echo` and `echo` refer to the same value. The two aren't always
interchangeable, though -- see [Variables](#variables) and [Specifying which command to
run](#specifying-which-command-to-run) below for the declare/reassign/drop operations
on variables in general, and exactly how bare vs. `$`-qualified command names differ
when a name isn't bound to anything.

A whole number immediately followed (no space) by one of `ns`, `ms`, `m`, `h`, or `s` is
a **duration** literal -- nanoseconds, milliseconds, minutes, hours, or seconds,
respectively -- e.g. `5s` is exactly `$duration.of seconds=5`. There's no literal syntax
for a duration made of more than one unit (e.g. an hour and a half); use 
`$duration.of hours=1 minutes=30`.

## Running Crush code

Crush runs in one of three modes, chosen by how it's invoked from the command line:

* **Interactive** (the default, when given no file argument): reads commands one at a
  time from standard input, normally a terminal. Each top-level expression's result is
  printed automatically -- the examples throughout this document showing a bare value
  after a `crush#` prompt rely on this. An error on one line is printed and execution
  returns to the prompt; the session itself keeps going.
* **File** (`crush script.crush`): reads and runs the whole file non-interactively,
  with no implicit printing of results (use `echo` to produce output). An uncaught
  error aborts the rest of the file immediately.
* **Pup** (`crush --pup`): reads a closure serialized in Crush's own `pup` binary
  format from standard input, runs it, and writes its result back to standard output
  in the same format. This is an internal mode used by `sudo` and `$remote.exec` to
  run a closure in a different process, not something you'd invoke by hand.

### Exit status

Running a file exits `0` on success, `2` if the error that reached the top was a
[validation error](#checking-code-before-it-runs) (the code was rejected before it
ran), and `1` for any other uncaught error.
Call **`exit`** with a `status=<integer>` argument to set a specific status
explicitly -- this always wins over the automatic `0`/`1`, including when it happens
partway through the file. By default `exit` fails (refusing to exit) if other jobs are
still running; `exit --force` terminates them first instead. See [Background
jobs](#background-jobs) below.

### Loading more code: `source`

`source` runs one or more other files' contents into the *current* scope -- unlike
calling a closure, which always gets a fresh child scope, a `source`d file's top-level
variable declarations become visible to the caller afterward:

```shell script
# greet.crush contains: $greeting := "hello"

crush# source greet.crush
crush# $greeting
hello
```

`source`'s own return value is the value of the last statement actually run in the
file (or an earlier `return`, which also stops the rest of that file from running) --
sourcing more than one file in a single call still runs every file to completion, but
only the very last file's value this way becomes `source`'s own return value. `eval`
does the same thing for a string, binary blob, or stream of Crush code instead of a
file on disk.

### Checking code before it runs

Crush checks each unit of code -- a script file, a `source`d file, an `eval`d string, a
module file, or one line typed at the interactive prompt -- as a whole, after parsing
it and before running any of it. The check looks for mistakes that would otherwise
only show up once execution reached them: a command name that doesn't resolve to
anything (with suggestions for similarly-spelled ones), a variable declared with `:=`
that already exists in the local scope, a variable reassigned with `=` to a value of
a different type, an unknown named argument, an argument of the wrong type, the wrong
number of arguments, and a pipeline stage that can't accept what the previous stage
produces. It looks inside closure bodies too, whether or not they're ever called.

If anything is found, *nothing* in that unit runs -- not even the statements before
the mistake -- and every problem found is reported together, each with its own
location (the first 20 in full, then a count of the rest):

```shell script
crush# echo "never printed"; totally_bogus_one; totally_bogus_two
Found 2 errors:

 * line 1: Unknown command name `totally_bogus_one`
 * line 1: Unknown command name `totally_bogus_two`
```

The error's type is `ValidationError`, so a `catch` can tell "rejected before running"
apart from a runtime failure (useful around `eval` of generated code):
`try {eval $code} catch ValidationError {|$e| ...}`.

The check only ever rejects code it can prove wrong. Wherever the meaning of a name
can't be known ahead of time, it's left for runtime instead -- for example, anything
after a `source`, `eval`, `$var.use` or `@`/`@@` spread declaration in the same scope
(any of which can declare names the check can't see), the body of a `{...}` block
without a signature whose caller isn't known (its caller may pass any named
argument, each of which becomes a local variable), and a `where`/`each`/... body
whose input columns aren't known.

#### Early binding

When the check finds that a name refers to a builtin -- a member of a read-only
namespace like `$fs` or `$global`, or of a loaded module -- and nothing in the same
unit could shadow it, it binds that reference permanently. Code checked later as a
separate unit can declare a variable of the same name without changing what the
already-checked code calls:

```shell script
crush# $f := {|| files | count}
crush# $files := {|| "shadowed"}
crush# $f
21
crush# files
shadowed
```

A name is only bound this way when the check can be sure the builtin is what it
refers to: not when the same unit declares that name anywhere (even after the
reference), not after a `source`/`eval`/`$var.use`/spread declaration that could
shadow it, and not inside a block whose caller may pass it as a named argument. A
closure sent to another process (`sudo`, `$remote.exec`) looks its names up again
there.

## Commands and jobs

The structure of a Crush command is a space separated list. The first element of the
list is the command, the remaining elements are the arguments:

```shell script
echo 5
git commit message="This commit is amazing"
```

### Named and unnamed arguments

Arguments to commands can be passed named or unnamed, and it's often possible to use
one, the other, or a combination of both. The following three invocations are
equivalent:

```shell script
http uri="http://example.com" method=get
http "http://example.com" get
http "http://example.com" method=get
```

Argument mapping works as follows:

* First, all named arguments are assigned.
* Then, each unnamed argument is assigned to the first parameter that doesn't already
  have a value or a default value. (Note that this means that the only way to set an argument
  with a default value is using a named argument.)

A command can also declare that stray named or stray unnamed arguments (the ones left
over after normal assignment) should be collected into a dict or list instead of being
rejected -- see [`@`/`@@`](#the--and--operators) below. If there are stray arguments no
stray argument collector is configured for a given job, this is an argument error and
the command will exit with an error.

### Argument types

Argument declarations generally have a type. If you pass in a value of the wrong type,
the command will not run, and will instead exit with an error.

Example:

The `cd` builtin command changes the current working directory of the crush process 
to the specified directory. The signature of the `cd` builtin is:

    $fs.cd destination=one_of $string $glob $re

This signature means that the only argument `cd` accepts is `destination`, and the type of
`destination` must be one of three different types: `string`, `glob` and `re`.

Many arguments that take free-form text -- separators, prefixes and suffixes, padding,
regular expression and glob source text, time format strings, URLs, host names and
HTTP headers, prompts, error and warning messages, environment variable values,
user names and passwords -- are declared `one_of $string $binary` (or a list of
it). A binary value passed to such an argument is converted to a string, and its
bytes must be valid UTF-8. Anything
else is an error naming the argument (e.g. ``Argument `separator`: invalid utf-8
sequence of 1 bytes from index 0``), not a lossy conversion. So
`"a,b".split $("," | $bin.from | materialize)` works the same as passing a plain string.

Boolean arguments are very common, so Crush has a shorthand for them: Adding one or
two leading dashes to an argument name sets that boolean argument to true. So the
following invocations are all equivalent: `files --recursive`, `files -recursive`, and 
`files recursive=$true`.

#### Passing arguments from a list or dict

`@` and `@@` (introduced in full under [The `@` and `@@`
operators](#the--and--operators)) also work directly at a call site, spreading a
list's elements as unnamed arguments and a dict's entries as named arguments. This is
how to call a command whose arguments aren't known until runtime.

`files` takes both kinds of argument: an unnamed list of paths, and a long list of
named boolean flags controlling which columns to show. Both can come from a list/dict
instead of being written out individually, and combine freely with ordinary arguments
in the same call:

```shell script
$paths := $($list.of "src" "docs")
$flags := $($dict.of recursive=$true inode=$true)
files @ $paths @@ $flags permissions=$false
```

is exactly the same call as writing out:

```shell script
files "src" "docs" recursive=$true inode=$true permissions=$false
```

`@`/`@@` can appear anywhere in the argument list, any number of times, mixed freely
with ordinary named/unnamed arguments and with each other. Each instance of `@`/`@@` 
is simply expanded, in place, into the arguments it produces. If the same named 
argument ends up given more than once this way -- whether from two literal `name=value`
arguments, two spreads that both set the same key, or one of each -- there's no error:
whichever one comes *last* in the written call is the one that takes effect.

```shell script
# recursive ends up $false: the @@ spread comes after the literal recursive=$true, so
# it's the one that wins.
files . recursive=$true @@ $($dict.of recursive=$false)
```

`$csv.from`'s `columns` argument -- one named argument per column, mapping its name to
its type -- is a good example of arguments that are naturally built up as a dict rather
than known in advance, e.g. when the columns themselves come from another data source:

```shell script
$column_types := $($dict.of id=$integer name=$string age=$integer)
"1,Alice,30\n2,Bob,25\n" | $csv.from @@ $column_types
```

### Jobs and pipelines

Commands accept a single value as their input and produce a single value as their
output, in addition to their arguments. Commands can be chained together into a 
pipeline by using the `|` pipeline operator. The output of one command becomes the input
for the next command in a pipeline:

```shell script
# This pipeline has three steps, first, list all processes, then sort the list by CPU usage,
# finally truncate the list to ten elements.
$host.procs | sort cpu | head
```

Many commands consume and produce table streams as input and output. Table streams are
transmitted one row at a time, meaning that as soon as the first row of output is 
produced by one command, the next command can begin processing it. This means that
compute constrained pipelines are processed concurrently by at least as many CPU 
cores as there are pipeline steps.

The separation of concerns between arguments and input/output is that arguments
are meant to configure *how* data is processed, while the input is the data to 
process and the output is where the processed data ends up.

## Streams

### Stream-like values

Stream commands (`where`, `group`, `join`, `each`, ... -- see below) don't only accept
a real `table_input_stream`/`table_output_stream`/`table`; several other types are
**stream-like** and can be used with any command that expects a stream, each with its 
own fixed column shape:

| Value | Column(s) |
|---|---|
| `table_input_stream`/`table_output_stream`/`table` | its own declared columns |
| `list` | one `value` column holding each element |
| `dict` | `key` and `value` columns, one row per entry |
| `struct` | `name` and `value` columns, one row per field |
| `scope` | `name` and `value` columns, one row per variable in that scope |
| `glob` | one `value` column of `string`s, the matching paths -- the glob is expanded against the current directory, exactly like using it as a command's argument |

```shell script
crush# $($list.of 1 2 3) | where {gt $value 1} | each {echo $value}
2
3

crush# $($struct.of x=1 y=2) | each {echo $name $value}
x
1
y
2

crush# *.md | each {echo $value}
README.md
CLAUDE.md
```

Piping a value that isn't one of these (or a real table stream) into a stream command
is a type error. But a `list`'s one `value` column holds each element *as a whole*,
field structure and all -- a `list` of structs still only has the one `value` column,
never one column per field, even though each individual element happens to be a
struct with fields of its own. This is deliberate, not a missed case: unlike a `table`,
whose whole point is that every row shares one fixed, declared column schema, nothing
about a `list` guarantees its elements are even structs, let alone structs that all
have the *same* fields -- a single `list` can freely mix a `$struct.of x=1` with a
`$struct.of y=2 z=3`, so there's no set of per-field columns a `list` of structs could
promise in general. A plain `value` column holding the whole element, whatever it is,
is the only shape that always works.

A condition closure that refers to one of those inner fields by name (`{eq $x 2}`, say,
expecting an `x` column) doesn't error: that column genuinely doesn't exist on any row,
so the closure fails with "Unknown variable `x`" every time it runs, and `where`
quietly treats every failing row as a non-match rather than propagating the error --
the net effect looks exactly like "nothing matched". Reach into the element with
`$value.x` instead of `$x` to fix it, or use `select`, which errors loudly on an
unknown column name instead of silently filtering, if something isn't behaving as
expected and you suspect this is why.

### Processing streams

The point of having almost everything in Crush be a table stream is that crush can
provide you with a powerful toolbox of general purpose tools to manipulate streams.
Learning these tools once let you operate on any type of stream.

Some of the most commonly used stream commands are described below. Most stream 
manipulation commands in crush live in the `$stream` namespace. To list the full
contents of the `$stream` namespace, start crush and write `help $stream`. 
For help on an individual command, like `seq`, write `help $seq`.

#### `head`

Passes through a set number of rows from the start of the stream and truncates 
the rest. Defaults to showing ten rows.

```
# Show the first ten lines of README.md
$lines.from README.md | head
```

#### `tail`

Passes through a set number of rows from the end of the stream and skips the rest.
Defaults to showing ten rows.

```
# Show the last ten lines of README.md
$lines.from README.md | tail
```

#### `sort`

Sorts the stream on the specified column.

```
# Sort the files of the current working directory by size
files | sort size
```

#### `where`

Only passes through rows where a given condition holds true.

```
# Show all subdirectories of current directory
files | where {eq $type directory}
```

The where command evaluates a block of code once for each row of data.
Blocks are written using the [block syntax](#blocks-and-closures).
The example above uses the `eq` command to test for equality. There 
are other comparison commands, check `help $comp` for the full list.

#### `select`

Passes on some columns unchanged, and can add new ones computed from the others.

```
# Show only the file names, discarding every other column
files | select file
```

#### `group`

Groups rows that share the same value in one or more columns into a single output row
per group, aggregating the rest of each group's rows with the given command(s).

```
# Count how many files and how many directories are in the current directory
files | group type count={count}
```

#### `uniq`

Passes through only the first row for each distinct value of the specified column,
dropping every later row that repeats it.

```
# List one file of each type (file, directory, ...) found in the current directory
files | uniq type
```

#### `join`

Joins two streams together on a shared key column, producing one output row for every
matching pair.

```
# Join two small tables together on their shared id column
$fruit := $("1,apple\n2,pear\n" | $csv.from id=$integer name=$string)
$stock := $("1,5\n2,3\n" | $csv.from id=$integer count=$integer)
join id=$fruit id=$stock
```

#### `sample`

Reservoir-samples a fixed number of random rows out of the stream, without ever having
to read the whole thing into memory first.

```
# Pick one random file from the current directory
files | sample 1
```

#### Aggregation commands

Some commands operate on a stream and instead of producing a new stream, aggregate that
stream into a single value.

Commands like `count`, `sum`, `median`, `avg`, `min`, and `max` operate on a column of a stream 
and return a single value:

```shell
# Calculate the number of files in the current directory
files | count

# Calculate the file size of all files in the current directory
files | sum size

# Find the CPU usage of the process that has used the most CPU
$host.procs | max cpu

```

Another type of aggregation are the `$list.collect` and `$dict.collect` commands, that
collect all the values of a stream into either a list or a dict:

```shell
# Collect all the names of all the files in the current directory into a list
files | $list.collect

# Create a dict mapping from process id to command name for all currently running processes
$host.procs | $dict.collect pid name
```

Aggregation commands are often used together with the `group` command. When you create a new
column using a command in `group`, you often use this to aggregate values:

```shell
# Calculate accumulated CPU usage per-user
$host.procs | group user total_cpu_usage={sum cpu}

# Calculate median memory usage (resident set size) per-user
$host.procs |group user total_cpu_usage={median rss}
```

### Lazy stream evaluation

Assigning the output of a streaming command to a variable stores a `table_input_stream`,
not the data itself:

```shell script
crush# $all_the_files := $(files --recursive /)
```

The command finishes and control returns to the shell immediately. The `files` command 
will begin writing rows to its output buffer in the background, but because the buffer 
is bounded it will start blocking once it is full. If you read the value of the variable 
(for example by simply typing `$all_the_files`), you will drain the whole stream to the 
screen which will take a very long time. If you instead pipe it through 
`head 1` (i.e. `$all_the_files | head 1`), you will consume exactly one row. This command can
be repeated over and over  until the stream is empty, and every time you do so one new
line will be returned.

### Materialized data

A `table_input_stream` (or `binary_stream`) can only be traversed once - consuming it a
second time produces an empty stream. This is often what you want: it lets a pipeline work on
data sets larger than memory, and lets different stages of a pipeline run concurrently.
But sometimes you want to read the same data more than once. `materialize` converts a
value's transient (stream) components into their reusable equivalents (`table_input_stream`
into `table`, `binary_stream` into `binary`), recursively:

```shell script
crush# $f := $(files)
crush# $f
... (rows printed) ...
crush# $f
crush#                      # nothing -- already consumed

crush# $m := $(files | materialize)
crush# $m
... (rows printed) ...
crush# $m
... (same rows printed again) ...
```

Lists, dicts, tables, data structs and instances of classes are copied along the way. A
data struct's type is its values' types, so a materialized one's stream field is a table
field. An instance keeps its class, and an instance's fields can't change type: it is
copied only if each field's declared type still accepts its materialized value. A field
declared `$any` holding a stream holds a table afterwards, which `$any` accepts; a field
declared `$table_input_stream` can't hold a table, so materializing an instance with a
stream there is an error, listing every such field:

```
crush# $k := $(class {|$s: $table_input_stream|})
crush# $($k.new s=$(seq 3)) | materialize
Error: Can't materialize an instance of `$k`: an instance's fields can't change type, and these would: `s` (declared `table_input_stream`, would become `table value=$integer`)
```

A class or a mixin is never materialized: materializing a value that holds one anywhere
is an error that names where ("at `[1]`", say, for a list's second element). A list,
dict, struct or instance met more than once is copied once, so the copy keeps the sharing;
a value that contains itself can't be materialized.

## Command substitutions

To use the output of one command as an *argument* to another (rather than as its input),
put the command inside dollar-parentheses (`$()`):

```shell script
"Hello, {name}".format name=$($users.me.name)
```

If the substituted command produces a stream, the outer command runs concurrently with
it and may finish first. This example creates a table stream and assigns it to a
variable without consuming it -- the `files` command blocks once its output buffer fills,
since nothing is reading from it yet:

```shell script
$all_the_files := $(files --recursive /)
$all_the_files | head 1
```

## Flow control (`if`/`else`, `while`, `for`, `try`/`catch`, `and`, `or` and `match`)

Crush has several built-in commands that take one or more blocks of code (written as
`{...}`) and decide whether, how many times, or under what conditions to run them. Like
any other command, they all work in both command mode and expression mode -- the
examples below are written in command mode; see [Expression
mode](#expression-mode) for the (mostly cosmetic) differences.

### `if`/`else`

`if` takes a boolean condition and a block to run when it's true, with an optional
`else` clause -- the literal word `else`, not just any second block -- for when it's
false:

```shell script
$a := 15
if ($a > 10) {
    echo big
} else {
    echo small
}
```

With no `else` clause, a false condition simply makes `if` does nothing.

### `while`

`while` takes a condition block and a body block. Unlike `if`'s condition, `while`'s
condition is itself a block (not a plain boolean), because it's re-evaluated before
every lap:

```shell script
$i := 0
while {lt $i 5} {
    echo $i
    $i = ($i + 1)
}
```

The body is optional. Without one, the condition block is both the loop's test *and*
its work -- it keeps running for as long as it returns `$true`, so the loop's exit check
effectively happens at the end of each lap instead of the start:

```shell script
$i := 0
while {
    $i = ($i + 1)
    echo $("lap {}".format $i)
    ($i <= 3)
}
```

### `for`

`for` runs a block once per row of an input stream, binding each row to a name given as
`name=stream`:

```shell script
for i=$(seq 1 5) {
    echo $i
}
```

When the stream has more than one column, each row is bound as a struct instead of a
bare value, so its columns are reachable by name:

```shell script
for row=$("1,apple\n2,pear\n" | $csv.from id=$integer name=$string) {
    echo ("{}: {}".format($row.id, $row.name))
}
```

### `loop`

`loop` repeats its body forever, until stopped with `break`:

```shell script
$n := 0
loop {
    if ($n >= 3) {
        break
    }
    echo ("lap {}".format($n))
    $n = ($n + 1)
}
```

### `break` and `continue`

`break` stops the nearest enclosing loop (`while`, `for`, or `loop`) immediately;
`continue` skips the rest of the current lap and moves straight to the next one. Both
look outward through any nested `if`, `try`, or other non-loop block to find that
enclosing loop, so they work from arbitrarily deep inside one -- and calling either one
outside of any loop at all is an error:

```shell script
for i=$(seq 1 10) {
    if ($i mod 2 == 0) {
        continue
    }
    if ($i > 7) {
        break
    }
    echo $i
}
```

### `and`/`or`

`and` and `or` combine several conditions, short-circuiting as soon as the result is
known -- `and` stops at the first `$false`, `or` stops at the first `$true`, and neither
evaluates anything after that. Each argument can be a plain boolean or a block that
produces one, mixed freely:

```shell script
assert ($true and {1 == 1})    # every condition true -> true
assert ($false or {1 == 1})    # at least one condition true -> true
```

In expression mode, `and`/`or` are also available as infix operators of the same name:
`$a and $b`, `$a or $b`.

### `match`

`match` branches on a value against a sequence of typed arms -- see [Pattern
matching](#pattern-matching) below for the full syntax and semantics. A quick example:

```shell script
match $x {
    case 2 {echo "two"}
    is $string {echo "a string"}
    default {echo "something else"}
}
```

### `try`/`catch`

By default, a command that fails aborts the rest of the script -- there's no implicit
"print an error and keep going." `try`/`catch` runs a block and recovers from any error
it produces:

```shell script
try {
    $risky.command
} catch {
    |$error| echo ("Recovered: {}".format($error.message))
}
```

If `body` fails, execution of `body` stops at the failing statement, and `catch` (if
given) runs instead, receiving a struct describing the error as its argument: `message`
(the error text), `type` (the error's category -- see below), and `command` (the failing
command's name, as a string, when known -- empty otherwise). Either way, the error does
not propagate past `try` -- with no `catch` at all, `try` just recovers silently,
equivalent to an empty `catch`.

#### Conditional `catch` clauses

A `catch` can filter which errors it handles, and several can be chained onto one `try`
to handle different errors differently. Each `catch` after the first takes an optional
*filter* -- a string, glob, or regex, anything implementing `__is__` (the same mechanism
`like`/`=~`/`match`'s `is` arm use) -- matched against the error's `type`:

```shell script
try {
    $risky.command
} catch ^(Serde.*) {
    |$e| echo ("Serialization error: {}".format($e.message))
} catch Dns* {
    |$e| echo ("DNS error: {}".format($e.message))
} catch {
    |$e| echo ("Something else went wrong: {}".format($e.message))
}
```

Clauses are tried in order; the first whose filter matches (or that has no filter at
all) runs, and the rest are skipped. If no clause's filter matches, the error
propagates past `try` normally, exactly as if none of its clauses could ever have
applied to it.

#### Built-in error types

An error's `type` is normally a fixed name tied to whatever failed internally. These are
the ones you're most likely to see and filter `catch` on, grouped by what usually
triggers them:

**General**

| Type | Meaning |
|---|---|
| `GenericError` | A failure with no more specific category. |
| `InvalidArgument` | A command was called with arguments it can't accept. |
| `InvalidData` | A value was correctly typed but held a bad or unexpected value. |
| `AssertionError` | Raised by `assert` when its condition is false -- its own type, distinct from `InvalidArgument`, specifically so `catch` can filter on failed assertions alone. |
| `ExternalCommandError` | Raised by `cmd` when the external process it spawned exits with a nonzero status -- its own type so a `catch` can filter on a failed external command's exit code alone, without depending on message wording. Not raised when the process is instead killed by a signal (e.g. `SIGPIPE` from a downstream consumer like `head` closing early) -- that's normal, not a command failure. |
| `InvalidJump` | `break`, `continue`, or `return` was used somewhere it doesn't apply. |
| `Terminate` | Raised internally when `terminate` is sent to a job. Avoid filtering `catch` on this -- catching it defeats job control. |

**Parsing and conversion**

| Type | Meaning |
|---|---|
| `ParseError`, `LexicalError` | Crush's own parser or lexer rejected a piece of syntax. |
| `ParseIntError`, `ParseFloatError`, `ParseBoolError` | Converting a string to a number or boolean failed, e.g. via `convert`. |
| `ChronoParseError` | Parsing a date/time string failed. |
| `TryFromIntError`, `CharTryFromError` | A numeric or character conversion didn't fit its target type. |
| `OutOfRangeError` | A duration or similar value fell outside its representable range. |

**I/O and the system**

| Type | Meaning |
|---|---|
| `IOError` | Reading, writing, or otherwise touching the filesystem or a pipe failed. |
| `EOFError` | A stream ended before enough data was available. |
| `Utf8Error`, `FromUtf8Error` | Bytes read from somewhere weren't valid UTF-8. |
| `VarError` | Reading an environment variable failed. |
| `ByteUnitError` | Parsing a byte-size value (e.g. `"5MB"`) failed. |
| `MountpointsError` | Reading the system's mount table failed. |
| `BatteryError` | Reading battery information failed. |
| `NixError` | A POSIX system call failed (permissions, no such process, etc.). |
| `NotifyError` | Setting up or reading from a filesystem watch (`$fs.watch`) failed. |
| `ReadlineError` | The interactive line editor reported an error. |

**Serialization**

| Type | Meaning |
|---|---|
| `SerdeJsonError`, `SerdeTomlError`, `SerdeTomlSerError`, `SerdeYamlError` | Decoding or encoding JSON/TOML/YAML failed. |
| `SerializationError` | Crush's own internal (`pup`) serialization format failed. |
| `RegexError` | A regular expression was malformed. |
| `NumFormatError` | Formatting a number failed. |
| `FromHexError` | Decoding hex-encoded data failed. |

**Networking and remote execution**

| Type | Meaning |
|---|---|
| `ReqwestError` | An HTTP request failed. |
| `AddrParseError`, `InvalidUri`, `ToStrError` | Parsing a network address, URI, or header failed. |
| `DnsProtoError`, `DnsClientError`, `ResolveConfParseError` | A DNS lookup or its configuration failed. |
| `SSH2Error` | An SSH operation (`ssh:*`) failed. |
| `LoginsError` | Resolving user login/credential information failed. |
| `Netstat2Error` | Reading network connection/socket tables failed. |
| `GrpcError`, `TonicTransportError`, `ProstDecodeError`, `ProstDescriptorError` | A gRPC call or its message encoding failed. |
| `DbusError`, `Roxmltree` | A D-Bus call, or XML parsing related to one, failed. Linux only. |

**Internal**

| Type | Meaning |
|---|---|
| `SendError`, `RecvError`, `RecvTimeoutError`, `SelectTimeoutError`, `PoisonError` | Crush's own internal plumbing between pipeline stages broke down -- almost always because something downstream (e.g. `head`) stopped reading early, not a real failure. |

When in doubt about which type an error actually has, catch it without a filter and
print `$e.type` -- it's always the authoritative name to match against.

#### Custom errors with `throw`

There's no separate "exception object" hierarchy to catch by type -- there's just the
one struct shape described above. `type` is normally a fixed name tied to whatever
failed internally, but `throw` lets a script raise its own error with a custom
`type` instead, so a script or library can define and catch its own error categories:

```shell script
try {
    throw "NotFound" "no such user"
} catch NotFound {
    |$e| echo ("custom: {}".format($e.message))
}
```

Internally, a thrown error's `type` field holds exactly the string given to `throw` --
`"NotFound"` above -- not a fixed variant name the way every other error in the table
above has; that's what lets a script define an open-ended set of its own error
categories instead of being limited to the built-in ones.

**`assert`** is the simplest way to raise an error deliberately, e.g. inside a script or
a closure's own validation -- it raises `InvalidArgument`:

```shell script
crush# assert $false "custom failure message"
Error: custom failure message
```

`try`/`catch` also works directly in expression mode, with the exact same syntax:

```shell script
crush# ($x := (try { convert($integer, "notanumber") } catch {|$e| -1}))
crush# $x
-1
```

## Expression mode

Crush has a second syntax mode, entered with parentheses, for writing mathematical and
logical expressions with conventional infix operators and precedence:

```shell script
crush# (5 + 6)
11
crush# (1 + 2 * 3)
7
```

Comparisons use `>`, `<`, `<=`, `>=`, `==` and `!=`; comparing values of different types
is an error:

```shell script
crush# (4 > 5)
false
crush# (40.0 > 5)
Error: Values of type float and integer can't be compared with each other
```

Expression mode is a fully functional secondary syntax, not just a calculator: pipes
work, and so does calling commands -- but a call's arguments go inside parentheses after
the command name, unlike in command mode's space-separated form:

```shell script
# An entire pipeline written in expression mode
(files() | sort("file", reverse=true) | where({size < 1000}))

# A method call's argument needs its own parens too
("Hello, {}".format($name))
```

Every call needs its `()`, even one that takes no arguments at all -- expression mode is
modeled on C-style languages, where a bare name is a reference to a value, not an
invocation of it:

```shell script
crush# $items := $($list.of 1 2 3)
crush# ($items.len() > 0)
$true
crush# (($items.len) > 0)
Error: The two provided values of types command and integer could not be compared
```

Without `()`, `$items.len` is the method itself (a `command` value) rather than the
result of calling it -- the same distinction
[Assignment takes exactly one value](#assignment-takes-exactly-one-value) shows further
down for `$string.upper`.

### Syntactic sugar in expression mode

In regular command mode, `for`, `while`, `if`/`else`, `try`/`catch` and `match` are simple builtin commands.
If they were to work in the same way in expression mode, the syntax would become clumsy, with many unwanted parenthesis.
Instead, the language has added some syntactic sugar to make these work identically to how they work in command mode:

```
(

for $i=seq(5) {
  echo($i)
}

while condition_test() {
  ...
}

if $a > 10 { 
  "big"
} else { 
  "small" 
}

try {
    throw("DnsTimeout", "no response")
} catch ^(Serde) {
    |$e| "serde"
} catch $(Dns*) {
    |$e| "dns"
}

match $x {
    case 2 {"two"}
    any $seq(5, 10) {"between 5 and 10"}
    is $string {"a string"}
    default {"something else"}
}

class mixins=[$ordered] {
    |$major: $integer|
    cmp {|$o| $this.major - $o.major}
}
)
```

`class` and `mixin` (see [Creating custom types](#creating-custom-types)) are keywords in
the same way: their arguments are written without parentheses, positional and named
alike, followed by the block. A word directly after a `.` is never a keyword, so `$x.class`
and `$x.match` are ordinary member accesses, and `class=1` and `mixin=2` still work as
named arguments, as in `$struct.of(class=1)`. The other keywords can not currently be
used as named argument names in expression mode.

### Operators in expression mode

In expression mode, Crush provides operators for arithmetic, comparison, and a few other things that read
better as symbols than as commands. Grouped roughly by precedence, highest first:

| Operator                    | Example                                                          | Description                                                     |
|------------------------------|------------------------------------------------------------------|-------------------------------------------------------------------|
| `:=` `=`                    | `$foo := 7`                                                      | Declare a new variable, or reassign an existing one                |
| `and` `or`                  | `$a and $b`                                                      | Logical operators. Also work as ordinary commands: `or $a $b`      |
| `==` `!=` `>` `>=` `<` `<=` | `$foo > 5`                                                       | Compare two values                                                 |
| `=~` `!~`                   | `abbbbbc =~ ^(ab+c)`                                             | True/false if the left value matches the right-hand pattern        |
| `+` `-`                     | `1 + 1`, `-5`                                                    | Addition, subtraction, and unary negation                          |
| `*` `/`                     | `5 * 5`, `7 / 2`                                                 | Multiplication and division (truncating for two integers)          |
| `mod` `rem`                  | `-7 mod 2`, `-7 rem 2`                                           | Same precedence as `*`/`/`. `mod` is the least positive residue (always `>= 0`); `rem` is the ordinary, truncating remainder (`-7 mod 2` is `1`, `-7 rem 2` is `-1`) |
| `@` `@@`                    | see the separate section on these operators for more information | Argument/parameter list spreading                                  |

Many of these -- the arithmetic operators and unary negation, plus `x[key]` indexing
(see [Namespaces, members and methods](#namespaces-members-and-methods)) -- desugar to
a call to a correspondingly-named special method on the left (or only) operand, so a
custom type can overload them; see [Special methods](#special-methods) under [Crush
types](#crush-types) for the full mapping and which operators (comparisons, `!`,
`and`/`or`) can't be overloaded this way.

A `-` directly followed by a digit, where an operand may start, is the sign of a number
literal rather than an operator: `-5`, `-1.5` and `-3s` are literals, and so is the most
negative integer, `-170141183460469231731687303715884105728`, whose magnitude alone
wouldn't fit. Right after an operand, `-` subtracts, spaced or not: `$x-1`, `$x -1` and
`(1)-2` are all subtractions. Before anything else (`-$x`, `-(1)`), it's the unary
negation. In command mode, a bare `-5` is still a word (a flag), not a number; write
`(-5)`. Right after a bare word, though, `-` is still an operator, so where a value
follows a name -- a `case` arm in expression mode, or a class member such as `f -5` --
`-5` is 5 negated. That is the same value, except for the most negative integer, whose
magnitude doesn't fit: parenthesise it there,
`case (-170141183460469231731687303715884105728)`.

A member can't be accessed directly on a number literal, negative or not:
`-5.__neg__` could just as well mean `-(5.__neg__)` as `(-5).__neg__`, so it is an
error, as are `5.__add__ 3`, `1.5.is_nan` and `3s.seconds`. Parenthesise the literal
instead: `(-5).__neg__`, `(5).__add__ 3`, `(1h).seconds`. A word such as `5.txt` or
`10.0.0.1` is the same error, since it starts with a number literal; the error names the
whole word and says how to write each reading of it:

```
`5.txt` isn't valid: to access a member of a number, write `(5).txt`; to use it as a string or path, quote it as "5.txt"
```

### Evaluation order

Arguments and operands are evaluated left to right. In `$a + $b`, `$a` is evaluated
before `$b`; in a call with several arguments, each one -- named or unnamed -- is
evaluated in the order it's written, before the command itself runs. `:=`/`=`
evaluate their right-hand side before binding the name on the left.

### Globs in expression mode

Glob literals (e.g. `*.txt`) only parse in command mode -- expression mode has no glob
literal syntax at all, so `(x =~ *.txt)` fails to parse. This is because of the clash of the `*`
symbol as both the multiplication operator and a glob wildcard. To use a glob from within
expression mode, wrap it in a command substitution instead: `(x =~ $(*.txt))`. 

### List literals

`[...]` in a value position builds a list, with elements separated by commas -- this is
exactly equivalent to calling `$list.of` with the same elements as unnamed arguments:

```shell script
crush# ["a", "b", "c"]
[a, b, c]
crush# [1, [2, 3], 4]
[1, [2, 3], 4]
```

Unlike command mode's space-separated arguments, the commas are required -- `[1 2 3]`
doesn't parse. A trailing comma is allowed (`[1, 2, 3,]`), but there's no syntax for an
empty list literal: `[]` parses, but fails at run time with "Expected at least one
argument", the same error `$list.of` itself gives with no arguments. Build an empty
list from a list type with its element type instead, `$list($integer).new()` (or
`$list($any).new()` for one that can hold anything) -- see `help $list`.

A literal infers its element type from its elements: the type they all share, or `any`
if they differ (`[1, 2]` is a `list $integer`, `[1, 2.0]` a `list $any`). To give the
type yourself, call `.of` on a parametrized list type instead: the list then has exactly
that type, and every element must fit it, or it's an error naming the element:

```shell script
crush# typeof ($list($any).of(1, 2))
list $any
crush# $list($integer).of(1, "a")
Error: Element 1 doesn't fit the list: expected `integer`, got `string`.
```

`.repeat` and `.collect` work the same way: on `$list` the element type is the item's
(the column's) type, on a parametrized list type it's exactly that type, and every
element must fit it. So do `$dict.collect` and a parametrized dict type's `.collect`.

`$list` itself names no element type: it displays as `list`, and is not the same type as
`list $any` (`$list($any)`), though as a type to check against (a parameter's, a
variable's, `is`) both accept every list. Only a type can lack an element type -- every
list value has one -- so `$list.new()` is an error; `$list.of` (and a literal) is where
the bare type is useful.

A list displays as such a literal, and so does a dict (`{a: 1, "b c": 2.5}`, in a
struct field or with `convert $string`). Each element, and each dict key, is written
the way a struct field's value is (see the struct display rules under [Struct types and
`$struct.of`](#struct-types-and-structof)): as its `repr` when it has one -- a float
with its fractional part, a plain-word string bare and any other string quoted, a
negative number as `-5` -- and as it displays otherwise. A nested list or dict is
written bare, since it is already inside an expression (`[[1, 2], {a: 1}]` is itself a
valid literal), and a struct in `$()`:

```shell script
crush# convert $string $($list.of 1.0 "a b" c $($list.of 1 2))
[1.0, "a b", c, [1, 2]]
```

A string is written bare only when it is a plain word in expression mode too: `a-b` is
a subtraction there and `a~` doesn't lex as one word, so `$list.of "a-b" abc` displays
as `["a-b", abc]`, and a list or dict of numbers and strings pastes back (inside `()`)
as an equal one. A value with no literal (a time, binary data, a table) is still
written as it displays, so the text as a whole is for reading, not a promise.

A bracketed name list on the left of `:=`/`=` is unrelated syntax -- that's
[destructuring](#destructuring-assignment), not a list literal, even though it uses the
same brackets.

### Dict literals

`{key: value, ...}` builds a dict, equivalent to calling `$dict.of` with alternating
key/value arguments. As for a list literal, the key and value types are inferred (the
keys must all have one type); to give them, call `.of` on a parametrized dict type, as
in `$dict($string, $any).of(a, 1, b, 2)` or `$dict($string, $any).of(a=1, b=2)`. Like
`$list`, `$dict` names neither key nor value type and displays as `dict`, and
`$dict.new()` is an error; `$dict($string, $integer).new()` makes an empty dict.

A key can be a bareword, a quoted string, or any other single
value -- a `$variable`, a parenthesized sub-expression, a number, and so on -- that's
evaluated to produce the key's actual value; each value is a full expression:

```shell script
crush# {foo: "bar", "baz": 42}
key value
foo bar
baz 42
crush# $n := 2
crush# {($n + 1): "three"}
key value
  3 three
```

`{}` is still an empty closure, not an empty dict -- there's nothing in an empty pair
of braces to signal dict-ness with, so the ambiguity resolves the same way it always
has. This is the one case a dict literal can't produce, the same gap `[]` has for
lists.

## Destructuring assignment

A bracketed list of names on the left of `:=`/`=` splits a list, struct, or dict on the
right into one variable per name, positionally. Struct fields and dict entries are both
backed by an order-preserving map, so "positionally" means declaration order for a
struct and insertion order for a dict -- key order is never involved. The number of
names must exactly match the number of elements, or the assignment errors:

```shell script
crush# [$a $b] := $($list.of 1 2)
crush# $a
1
crush# $point := $($struct.of x=10 y=20)
crush# [$x $y] := $point
crush# $y
20

# = destructures into already-declared variables, exactly like plain = does for one
[$a $b] = $($list.of 3 4)
```

`:=` still requires that none of the names already exist in the local scope, and `=`
still requires that all of them do -- both exactly as for a single-target `:=`/`=`.

## Matching

Matching in Crush is built on one mechanism: any value can act as a *pattern*
by implementing an `__is__` method (and, for negation, `__is_not__`), which takes a
value to test and returns a bool. Strings, globs, regular expressions, and types all
implement it, and so can your own custom types -- see [Matching against a custom
class](#matching-against-a-custom-class) below. These
methods are named with dunders specifically because they're not meant to be called
directly; the interfaces below all just call them for you.

The **`like`** command checks a value against one or more patterns, returning true as
soon as one matches:

```shell script
crush# like "foo.txt" *.txt
true
crush# like "foo.txt" *.md
false
crush# like abbbbbc ^(ab+c)
true
```

A pattern can be a **glob** (shell-style wildcards `*` for any run of characters,
`?` for a single character, `**` to recurse into subdirectories; the type most shell
users already know from filename expansion), a **regular expression** (usual regex
syntax, constructed with `^(...)`), a plain **string** (exact match -- not a substring
search), or a **type** (checks the value's own type, e.g. `like 5 $integer`). Globs
aren't automatically expanded against the filesystem -- a glob is a value in its own
right, passed to whatever command receives it, which decides what to match it against.

A regex literal ends at the `)` that balances its opening `^(`, so parentheses inside
it nest: `^(a(bc)+)` is the pattern `a(bc)+`. A backslash escapes the character after
it, so an escaped parenthesis isn't counted: `^(\(x\))` matches the text `(x)`, and
`^(a\)b)` matches `a)b`. The pattern is kept verbatim, escapes included, and handed to
the regex engine as is. Every other character, `/` included, is ordinary. A parenthesis
inside a character class, like `[(]`, is still counted, so escape it there too (`[\(]`).

The regex syntax is that of Rust's `regex` crate, plus one escape: `\yHH` matches the
[raw byte](#raw-bytes) `HH` (`80`..`ff`), anywhere in the pattern, character classes
included, so `[\y80-\yff]` matches any raw byte and `.` matches one as a single
character. `\\y` is still a backslash followed by `y`, and `\xHH` keeps meaning the
Unicode character U+00HH. Any other `\y` (not followed by two hex digits `80`..`ff`) is
passed to the regex engine unchanged, which rejects it, except inside an `(?x)`
comment, where it is just text. The same goes for `$re.new`, whose string can also simply
hold the raw byte itself (`$re.new "a\yff"`, where the string literal already turned
`\yff` into the raw byte); that regex is equal to `^(a\yff)`, and a regex's `repr`
writes raw bytes as `\yHH` too, so it pastes back.

The value being tested against a glob, regex, or string pattern is a `string`, and a
path is one too: `like ./foo.txt *.txt` works the same as `like "./foo.txt" *.txt`.

A glob has no escapes of its own, but a glob literal takes the same escapes as any
other literal, `\yHH` included, and so does the string given to `$glob.new`: `?` and `*`
match a [raw byte](#raw-bytes) as one character, and `report\yff*` matches a name that
starts with `report` and the byte `ff`. Expanding a glob against the file system finds
names that aren't valid UTF-8 too.

In expression mode, a single pattern can be checked with the **`=~`**/**`!~`**
operators instead, which read more naturally there:

```shell script
crush# (abbbbbc =~ ^(ab+c))
true
crush# (abbbbbc !~ ^(zzz))
true
```

(`=~ y` and `!~ y` desugar to calling `y`'s own `__is__`/`__is_not__` method, which is
why the pattern goes on the right.)

### Matching against a custom class

Because `like`, `=~`/`!~`, and `match`'s `is` arm all just call `__is__`, any type can
be used as a pattern by implementing it:

```shell script
$even := $($struct.of __is__={|$needle| ($needle mod 2 == 0)})

like 4 $even   # true
like 5 $even   # false
```

### Pattern matching

The `match` command branches a value against a sequence of arms, useful when you'd
otherwise write a chain of `if`/`else if`:

```shell script
match $x {
    case 2 {echo "$x is 2"}
    any $(seq 5 10) {echo "$x is between 5 and 10"}
    is *.txt {echo "$x looks like a text file"}
    is $string {echo "$x is a string"}
    default {echo "I don't know what $x is"}
}
```

Each arm is tried in order; the first that matches runs and the rest are skipped:

* `case <value> {...}` matches if the subject equals `<value>`.
* `any <stream> {...}` matches if the subject equals any value produced by `<stream>`
  (e.g. a list or `$(seq 5 10)`).
* `is <pattern> {...}` matches if `<pattern>` (a type, glob, regex, or anything else
  with an `__is__` method) matches the subject -- the same mechanism `like` uses.
* `default {...}` always matches.

If nothing matches and there's no `default` arm, `match` fails with an error.

`match` also works in expression mode, with the exact same arm syntax as
above:

```shell script
crush# $describe := ({|$n| match $n {
    case 2 {"two"}
    is $string {"a string"}
    default {"something else"}
}})
crush# ($describe(2))
two
```

A match arm's value can be any expression, with no restrictions beyond what command
mode's arms already have.

## Crush types

Crush values are typed. Most commands operate on streams of tabular data, where each
cell can be any of these types:

* `list`, a mutable list of items, usually of one type,
* `dict`, a mutable mapping between a pair of types (not every type can be a key),
* `string`, `glob`, `re`, `binary` -- see `help $string` for how these four
  "sequence of stuff" types relate to and differ from each other,
* `bool`, `integer`, `float`,
* `struct`, a mapping from name to value, with a struct type that lists its fields
  (see [Creating custom types](#creating-custom-types)),
* `table`, essentially a list where every element is a struct with the same fields,
* `table_input_stream`/`table_output_stream`, like a table but can only be traversed
  once (see [Streams](#streams) below),
* `binary_stream`, like `binary` but can only be traversed once,
* `type`, and
* `command`, either a closure or a builtin.

`help $<type>` (e.g. `help $list`, `help $time`) documents each type's own creation syntax,
mutability, and related types in more depth than fits here.

### Paths

There is no file type: a path is a string. A path literal (`./x`, `/etc`, `~/x`,
`a.txt`, see [Literals](#literals)) gives a string, and so does everything that
produces a file name -- `files`' `file` column, a glob's expansion, `$fs.pwd`,
`which`, a user's `home`. Paths compare like any other strings, by their text, never
by the file they lead to: `/tmp` and `/tmp/` are different strings, as are two
different relative spellings of the same file. A file name that isn't valid UTF-8 is a
string holding raw bytes (see [Raw bytes](#raw-bytes)), so it survives intact.

Arguments that name a file are declared as taking a path and complete file names; they
take a string, and usually a glob or regex too (which match file names). The `$path`
namespace has the commands that work on a path, each taking the path as its first
argument:

| Command | Does |
|---------|------|
| `$path.join base part...` | appends each part in turn, with a `/` in between; an absolute part starts over (`$path.join /a /b` is `/b`) and an empty part adds a trailing `/`, exactly like Rust's `Path::join` |
| `$path.name path` | the last component, the file's own name (`$path.name /usr/bin/env` is `env`) |
| `$path.parent path` | everything but the last component (`$path.parent /usr/bin/env` is `/usr/bin`) |
| `$path.exists path` | whether anything exists at the path |
| `$path.read path` | the file's contents, as a `binary_stream` |
| `$path.write path` | writes the `binary_stream` piped into it to the file |

```shell script
crush# $config := $($path.join ~ .config crush)
crush# $path.exists $config
true
crush# $toml.from Cargo.toml | member package | member name
crush
```

`join`, `name` and `parent` only work on the text: nothing is looked up on disk.

The decoders (`$json.from`, `$lines.from`, `$csv.from`, ...) read their argument as
follows: a string is the path of a file to read (`$toml.from Cargo.toml`), a glob or
regex reads every file it matches, and a binary is the data itself. With no argument,
a decoder reads its input pipe, and there a string *is* the data itself (`"[1, 2]" |
$json.from`), as is a binary or a binary stream. To parse a string in a variable, pipe
it in, or pass it as a binary: `$json.from $(convert $binary $text)`. A file that
can't be read is an error naming it. Two arguments that send data rather than decode it take a
string as the data itself: a `$pty` session's `write` (`$t.write "ls\n"`) and `http`'s
`form`. Send a file through them with `$path.read`.

### Hashing and comparison

Not every type can be used as a `dict` key, as the field `uniq` dedups on, or ordered
with `<`/`<=`/`>`/`>=` (or as a `sort`-by column, which is the same check). Both
restrictions always agree with each other -- if a type can't be hashed, it can't be
ordered either, and vice versa:

```shell script
crush# $d := $($(dict $string $integer).new)
crush# $(dict $list $integer)
Error: Tried to create a `dict` subtype with the key type `list`, which is not hashable.
crush# ($d > 0)
Error: The two provided values of types dict $string $integer and integer could not be compared
```

`list`, `dict`, `command` (so a method reference like `$x.len`, before it's actually
called with `()`, is one too -- see below), `struct`, `scope`, `table`,
`table_input_stream`, `table_output_stream`, and `binary_input_stream` are excluded:
every type whose value is a mutable or by-reference container/handle rather than a
fixed, self-contained piece of data. Hashing or ordering one of these would either
have to go by reference identity (surprising -- two dicts with identical contents
would hash differently from each other) or by deep content (expensive, and unstable
across mutation for a genuinely mutable container like `dict`/`list` -- the same
reason Rust's own `HashMap`/`Vec` aren't `Hash` either). `string`/`glob`/`re`/
`binary` stay hashable and comparable, since those are immutable sequences, not
mutable containers. A `one_of(X, Y)` is hashable/comparable exactly when every member
type is.

None of this affects `==`/`!=`: equality is always defined, even for types that can't
be hashed or ordered (two dicts, or two tables, with identical contents are still
`==`). Only hashing and `<`/`<=`/`>`/`>=` are restricted.

A command value's own uncalled-method trap is worth calling out specifically, since it
doesn't look like a type error at the call site: `$x.len` (a string's length *method*,
referenced but not called) is a `command` value, not an integer -- `$x.len()` is what
actually calls it. `($x.len > 0)` compares that uncalled method against an integer and
errors for exactly the reason above (`command` isn't comparable); `($x.len() > 0)` is
almost certainly what was meant.

### Code for a value: `repr`

`repr` returns a value as code: text that, pasted back in, gives the identical value.
Where `echo` shows a value for reading, `repr` writes it for pasting, so it quotes and
escapes strings (except a plain word, which pastes back as itself bare), always gives a
float a fractional part (`1.0`, never `1`, which would read back as an integer), and
writes a type as the expression that builds it:

```shell script
crush# repr abc
abc
crush# repr "a b"
"a b"
crush# repr "a\"b"
"a\"b"
crush# repr 1.0
1.0
crush# repr $(list $integer)
$(list $integer)
```

A string is written bare when the lexer reads it, as a command's argument, as that one
plain word: not the empty string, a keyword, a number or duration (`"5"`, `"5s"`), a
flag (`"-x"`), a path (`"a.txt"`, `"/tmp"`, `"~"`), a glob (`"a*"`), or anything with a
`$`, a quote, a backslash, whitespace, a bracket or an operator in it. (`true` is a plain
word; the bool is `$true`.)

Strings, numbers, durations, bools, globs, regexes, types, and lists and dicts
of those have a representation. A list or dict is written as an expression in
parentheses, in the first of three forms that gives back the same type: a literal, when
the type a literal would infer from its elements is its own; for an empty one, its
type's `.new()`; and otherwise its type's `.of`, which gives exactly that type. Inside,
elements are written as in expression mode (`-5`, a nested list bare):

```shell script
crush# repr ([1, 2, 3])
([1, 2, 3])
crush# repr ({a: [1, -5], b: [2]})
({a: [1, -5], b: [2]})
crush# repr ($list($integer).new())
($list($integer).new())
crush# repr ($list($one_of($integer, $float)).of(2, 3))
($list($one_of($integer, $float)).of(2, 3))
crush# repr ($dict($string, $any).of(a, 1, b, 2))
($dict($string, $any).of(a, 1, b, 2))
```

A list or dict pastes back as a new one: if the same list is held in two places, the
code has two equal lists. A value that has no representation -- the empty value, a
time, a struct, table, stream, scope or command, or a list or dict holding one of
those, or holding itself -- makes `repr` fail, rather than return text that would read
back as something else:

```shell script
crush# repr $($struct.of a=1)
Error: A value of type `struct a=$integer` has no literal representation
```

### Parameterized types

Several types take a type parameter -- `list`'s element type, `dict`'s key and value
types, a table-shaped type's (`table`/`table_input_stream`/`table_output_stream`)
column schema, `struct`'s fields, and `one_of`'s set of allowed types. You get the parameterized version
by calling the type itself, the same `__call__` mechanism any other callable value
uses:

```shell script
crush# $t := $(list $string)
crush# $t
list $string
crush# $t.new
[]

crush# $(dict $string $integer)
dict $string $integer

crush# $(table_input_stream x=$integer y=$string)
table_input_stream x=$integer y=$string

crush# $(one_of $integer $float)
one_of $integer $float

crush# $(struct x=$float y=$float)
struct x=$float y=$float
```

`list`/`dict`/`one_of` take their type parameters as unnamed arguments (`one_of`
accepting any number of them, not just one or two); a table-shaped type or a `struct`
takes its columns or fields as named arguments, one `name=type` pair each. Either way, the result is
an ordinary `type` value -- usable as an argument to `.new`, in a closure parameter's
type annotation (accepting any one of `one_of`'s listed types, and rejecting anything
else with a clear error naming the type it got), or anywhere else a type is expected.

#### Compatibility

Types are checked by *compatibility*, not by exact match, and the check recurses through
`list`, `dict`, the table types and struct fields. This matters most for struct types,
which are structural: an expected struct type accepts any struct that has every field
the type lists, by name, with a compatible type. Extra fields are fine, and field order
never matters. Bare `$struct` lists no fields, so it accepts every struct:

```shell script
$f := {|$p: $($struct x=$float)| $p.x}
$f $($struct.of x=1.5 w=1)
# 1.5
$f $($struct.of x=1)
# Error: `f`: Wrong type for argument `p`: field `x`: expected `float`, got `integer`.
```

Two struct types are equal if they have the same fields, whatever their order. A
`list $($struct x=$float)` accepts structs that have more fields than just `x`.

*Testing* a value against a type (`=~`, `like`, `match`, `type.__is__`, `cast`) looks
at what a list or dict declaring no element type (`list $any`) holds right now, so
`$list.of` of differently shaped structs still passes for a list of a struct type they
all fit. *Holding* a value where a type is declared doesn't: a list or dict bound to a
closure parameter (positional or named, or collected by `@`/`@@`, and so an argument
to a class's `new`), stored as an element of a typed list or dict, in a table column,
in a declared field, through a struct type's `.of`, or by reassigning a variable must
itself declare compatible element (key, value) types. A `list $any` that holds only
integers isn't accepted by a `list $integer` parameter, nor pushed onto a `list
$($list $integer)`, since a string could be pushed onto it afterwards:

```shell script
$f := {|$l: $($list $integer)| $l}
$f $($($list $integer).of 1 2)
# [1, 2]
$f $($list.of 1 2)
# Error: `f`: Wrong type `list $integer` for argument `l`, expected `list $integer`.
```

### Creating custom types

#### Struct types and `$struct.of`

`$struct.of` creates a simple, immutable, ad-hoc struct:

```shell script
crush# $p := $($struct.of x=1 y=2)
crush# $p.x
1
```

A struct has a *struct type*, which lists its fields and their types. Calling `$struct`
with `name=type` arguments gives you the struct type with those fields, and its `.of`
checks that the values it is given match:

```shell script
crush# $point := $($struct x=$float y=$float)
crush# $point
struct x=$float y=$float
crush# $point.of 1.0 y=2.0
x: 1
y: 2
crush# $point.of x=1
Error: The field `x` must be of type float, but the value given was of type integer
```

Struct types are structural, as described under
[Compatibility](#compatibility). The same rules apply wherever Crush checks a type:
closure parameters, `$list.push`, reassignment, and the output of builtin commands,
which declare their fields (try `typeof $($host.memory)`).

In expression mode, the same thing reads `$struct(x=$float, y=$float)` and
`$point.of(1.0, y=2.0)`.

A struct displays (in a table cell, with `convert $string`, in a `.format`) as the
command that builds it. Each field value is written the way it would be written as an
argument: a value with a literal as that literal, bare (`1`, `1.0`, `"x y"`, `5s`,
`$integer`), and a negative number or duration as `-5`, `-1.5` or `-5s`, without the
parentheses its `repr` has (`(-5)`); a nested struct, which is itself a command, in `$()`; a list or a
dict, whose display is an expression-mode literal, in `()`; a command or closure bare.
A value with no literal (a time, binary data, a table, the empty value, `<empty>`) is
written as it displays anywhere else (`$empty` is the empty *type*, which has a
literal, so a field holding it is written `$empty`), and a struct, list or dict already
being displayed is `...`:

```shell script
crush# convert $string $($struct.of a=1 b="x y" c=$($struct.of d=2.0) l=$($(list $integer).of 1 2))
$struct.of a=1 b="x y" c=$($struct.of d=2.0) l=([1, 2])
```

This is for reading, not a promise that the text parses back to an equal value; that
is what `repr` is for, and a struct has no `repr`.

#### Classes

Use `class` to define a real type with methods. A class is declared from a closure
literal: its parameter list declares the *instance fields*, and every following
statement declares a *member*, a name followed by exactly one value:

```shell script
$point := $(class {
    |$x: $float $y: $float = 0.0|
    len {|| $math.sqrt ($this.x * $this.x + $this.y * $this.y)}
    __add__ {|$other: $self| $self.new x=($this.x + $other.x) y=($this.y + $other.y)}
    from_polar {|$r: $float $theta: $float| $self.new x=($r * $($math.cos $theta)) y=($r * $($math.sin $theta))}
    dimensions 2
})

$p := $($point.new 3.0 y=4.0)
$p.len
```

In expression mode, `class` is a keyword just like `match`, and takes the closure
literal without any parentheses:

```shell script
(
    $point := class {
        |$x: $float $y: $float = 0.0|
        len {|| $math.sqrt($this.x * $this.x + $this.y * $this.y)}
        dimensions 2
    }
    $p := $point.new(3.0, y=4.0)
    $p.len()
)
```

`new` creates an instance. It binds its arguments exactly like a closure call does: a
positional argument fills only a field *without* a default, and a field with a default
is set by name, so `$point.new 1.0 y=2.0` above, and `$point.new 1.0 2.0` is an error.
Once the fields are bound, `__init__` (if the class declares one) runs. It takes no
arguments, and can assign to the instance's fields through `$this`:

```shell script
$counter := $(class {
    |$start: $integer $doubled: $integer = 0|
    __init__ {|| $this.doubled = ($this.start * 2)}
})
$c := $($counter.new 4)
$c.doubled
```

Classes are frozen once created: you can neither add nor replace a member afterwards.
Instances can't gain members either, and assigning to an instance's declared field is
type checked:

```shell script
crush# $p.x = 5.0
crush# $p.x = "a"
Error: Can't set field `x`: expected `float`, got `string`.
crush# $p.z = 1.0
Error: Can't set `z`: it isn't a field of this instance's class, whose fields are `x`, `y`.
```

A member can not have the same name as an instance field.

A class (and a mixin) is named by the first variable it is declared to: `$point :=
$(class ...)` names it `point`, including a declaration inside a closure or a module,
and a destructuring one. Later aliases (`$p2 := $point`) and assignments to an existing
variable never rename it, so a class keeps the name it was created under wherever it
goes, even out of the closure that declared it. A class that isn't declared to a plain
name is anonymous: one held as a struct member (`$($struct.of cls=$(class ...))`) or
assigned to a member (`$b.c = $(class ...)`) never gets a name. The name survives `pup`. An instance
displays as the call that creates it, with its declared fields in order, and a class
or mixin as a reference to it:

```shell script
crush# convert $string $($point.new x=1.0 y=2.0)
$point.new x=1.0 y=2.0
crush# convert $string $point
$point
crush# convert $string $($(class {|$x: $float|}).new x=1.0)
<anonymous class>.new x=1.0
```

`$self` is available inside a class's members and means the class itself, so `__add__`
above takes and returns points. A class is also a type: a parameter declared `|$q: $point|` accepts
instances of `$point`. Used this way -- as a parameter's type, by `cast`, and as the
output of `new` -- a class stands for its instances: its members followed by its declared
fields. Since an instance has its class's members, a plain struct without them is
rejected, naming the first missing member. The class's own type, as `typeof $point`
shows it, is just its members: the class itself has no `x` or `y`.

A mixin used as a type stands for the instances of any class that includes it: its
members followed by the fields it contributes.

A class or mixin works wherever a type is expected, not only as a parameter's type:
`$(one_of $point $empty)`, `$(list $point)`, `$(dict $string $point)`,
`$($struct p=$point)`, a table's column types, `convert`. A plain data struct (from
`$struct.of`) does not: it is a value, not a type, and using it as one is an error --
`$(typeof $s)` gives its type.

A method's parameters can use `$self`, so a method can take an optional point:
`set_next {|$n: $(one_of $self $empty)| ...}`. A field's type can't (see below).

A class literal's block is a signature and member declarations only. A field's type
can't be the class being defined, as the field types are evaluated before the class
exists.

For the same reason, a method's parameter defaults can't use `$self`: they are
evaluated while the class (or mixin) is being created. Using `$self` in a default --
`|$f = $self.same|`, `|$t = $(typeof $self)|` -- is an error when the class is created.
A method's parameter *types* can use it (`|$o: $self|`), and so can its body.

`$self` is not a real scoped variable: it can only be used by writing `$self` in a
class's or mixin's members. Looking it up by name, `$var.get self`, is an error.

Every class also contains the members of the *root mixin*, `$types.root`: `new`,
`__setattr__`, `__getitem__` and `__setitem__`. They are part of the class's type, which
is why a plain data struct can never be passed as one. To accept anything with the
right shape, use a plain struct type, such as `$($struct x=$float len=$command)`.

The members of a class, as listed by `help` and by printing it, are the members of its
mixins (in mixin order), then its own, then the root mixin's. When two define the same
name, the class beats its mixins, which beat the root.

#### `$this`

Inside a method -- any closure invoked as `$instance.method(...)`, like `__init__`,
`len`, and `__add__` above -- `$this` is bound to the instance the method was called
on. A closure invoked any other way has no `$this` at all:

```shell script
crush# $f := {echo $this}
crush# $f
Error: Unknown variable `this`
```

Calling a method on the class itself, like `$point.from_polar` above, binds `$this` to
the class.

#### Binding a command to another `$this`: `bind`

`$command.bind $value` returns a copy of a command with `$this` bound to `$value`. This
is how an overriding method calls the version it overrides, and how a method can be
passed on as a callback for a different instance:

```shell script
$greeter := $(class {
    |$name: $string|
    greet {|$greeting: $string| "{}, {}".format $greeting $this.name}
})
$g := $($greeter.new "world")
$h := $($greeter.new "you")
$callback := $($g.greet.bind $h)
$callback "hello"
# hello, you
```

`.bind` on a command refers to the command itself, not to the command's output. This is
the one exception to member access automatically calling a command. To reach a
`bind` field of a command's own output, write `$($cmd).bind`.

#### Mixins

A *mixin* is a bundle of fields and members that any number of classes can include.
It is declared like a class, with `mixin`, and a class lists the mixins it includes
with `mixins=`:

```shell script
$ordered := $(mixin requires={|$cmp: $command|} {
    max {|$o: $self| if ($($this.cmp $o) >= 0) {$this} else {$o}}
})

$version := $(class mixins=$($list.of $ordered) {
    |$major: $integer $minor: $integer|
    cmp {|$o| (($this.major - $o.major) * 100 + ($this.minor - $o.minor))}
})

$v1 := $($version.new 1 2)
$v2 := $($version.new 1 4)
$m := $($v1.max $v2)
$m.minor
```

In expression mode, `mixin` is a keyword too, and arguments such as `requires=` and
`mixins=` are written without parentheses, before the block:

```shell script
(
    $ordered := mixin requires={|$cmp: $command|} {
        max {|$o: $self| if ($this.cmp($o) >= 0) {$this} else {$o}}
    }
    $version := class mixins=[$ordered] {
        |$major: $integer $minor: $integer|
        cmp {|$o| ($this.major - $o.major) * 100 + ($this.minor - $o.minor)}
    }
    $version.new(1, 2).max($version.new(1, 4)).minor
)
```

* `requires=` takes a closure literal with an empty body and no defaults, whose
  parameters name the members (with types) that a class including the mixin must have.
  A class that doesn't is rejected when it is created.
* A mixin's own fields come first in `new`'s parameter list, followed by the class's.
  A field redeclared by the class must be accepted by the earlier declaration.
* A mixin can include other mixins.
* Two mixins may not define the same member, unless the class defines it itself.
* A class that includes a mixin is also accepted wherever the mixin is used as a
  parameter type.
* A mixin can't be instantiated, and it is frozen like a class.
* A mixin's methods are recompiled for each class that includes it, so `$self` in
  `max` above is `$version` in `$version`, and the host's own type in every other host.
  Called directly on the mixin, `$ordered.max ...`, `$this` is the mixin and `$self` is
  the mixin's own type. A mixin member that isn't a method (a command taken from
  somewhere else, say) is copied into each class unchanged.

A class that overrides a mixin's method can still call the original through `bind`:

```shell script
$loud := $(class mixins=$($list.of $ordered) {
    |$n: $integer|
    cmp {|$o| ($this.n - $o.n)}
    max {|$o: $self| echo "comparing"; $($ordered.max.bind $this) $o}
})
$($($loud.new 1).max $($loud.new 2)).n
```

In expression mode that call reads `$ordered.max.bind($this)($o)`.

#### Casting with `cast`

`cast $value $type` checks that `$value` is of the type `$type` and returns it, or fails
with an error naming the first field or member that doesn't fit. The value is returned
as is, not copied. It works for any type, and is the way to assert that a value has the type you expect:

```shell script
crush# $q := $(cast $($struct.of x=1.0) $($struct x=$float))
crush# cast "a" $integer
Error: `cast`: the value isn't of the specified type: expected `integer`, got `string`.
crush# cast $($struct.of x=1.0) $point
Error: `cast`: the value isn't of the specified type: missing field `len`.
crush# cast 1 $($struct.of x=1.0)
Error: `cast`: `target`: Expected a type or a class, got a data struct. A data struct is a value, not a type; use `typeof` for its type.
```

In expression mode, `cast($p, $point)`.

#### Documenting a class

Four reserved member names -- plain strings, not methods -- feed `help`: `__short_help__`
is the one-line summary, `__long_help__` the longer description, `__signature__` the line
shown in place of the type's own (usually unhelpful, auto-generated) one, and
`__example__` example code shown under its own "Examples" heading. They are declared
like any other member:

```shell script
$documented := $(class {
    |$x: $float $y: $float|
    __short_help__ "A point in 2D space"
    __long_help__ "Uses floating point numbers to represent the x and y coordinates"
})
help $documented
```

This is the class-level counterpart to [documenting a
closure](#documenting-a-closure) -- a method defined with its own
`short_help`/parameter docs, the same way `len` or `__add__` could be, is documented
exactly like an ordinary closure.

### Special methods

A class or struct can customize how the rest of the language treats its instances by
defining a method with one of these reserved ("dunder") names, exactly like `__init__`
and `__add__` above:

| Method | Called for |
|---|---|
| `__init__` | `$some_class.new ...` -- runs after the arguments are bound to the new instance's fields; takes no arguments. |
| `__add__`, `__sub__`, `__mul__`, `__div__`, `__mod__`, `__rem__`, `__neg__` | `+`, `-`, `*`, `/`, `mod`, `rem`, unary `-x`. |
| `__getitem__`, `__setitem__` | `x[key]`, `x[key] = value`. |
| `__setattr__` | `x.attr = value`. |
| `__is__`, `__is_not__` | using the instance as a pattern -- `like`, `=~`/`!~`, and `match`'s `is` arm; see [Matching](#matching). |
| `__call__` | calling the instance itself as a command, `$instance(...)`/`$instance ...` -- the same mechanism [parameterized types](#parameterized-types) use to take a type argument. |

None of these are meant to be called directly -- they exist purely so the ordinary
syntax (`+`, `x[key]`, `x.attr = ...`, calling the instance, ...) has something to
dispatch to.

The `__add__` method of the `$point` example from [Creating custom
types](#creating-custom-types) makes `+` work directly on two points:

```shell script
$p := $($point.new x=1.0 y=2.0)
$q := $($point.new x=3.0 y=4.0)
$r := ($p + $q)
$r.x
4
```

`x[key] = value` is the write-side counterpart of `__getitem__`, calling
`__setitem__(key, value)`. Plain member assignment, `x.attr = value`, works the same
way, calling `__setattr__(attr, value)`. Every class gets a default `__setattr__` (and
`__setitem__`) from the root mixin, which assigns a *declared field* of the instance,
checking the value against the field's type, and rejects anything else. A list or dict
is checked by the element types it declares, not by what it holds right now: a `list
$any` that holds only integers can't be assigned to a `list $integer` field, since a
string could be pushed onto it afterwards. `new` checks its arguments the same way. A struct made
with `$struct.of` has no `__setattr__` at all, which is why it's immutable --
there's nothing for `x.attr = value` to call. Classes and mixins are frozen the same
way. A class can declare its own `__setattr__` member, which then takes the place of the
default, including for assignments inside its own `__init__`; it can still reach the
default through `$types.root.__setattr__.bind($this)`.

**Comparisons, `!`, and `and`/`or` are not overloadable.** `==`, `!=`, `<`, `<=`, `>`,
`>=`, and `!` always use Crush's own built-in comparison and negation, regardless of any
`__eq__`-, `__lt__`-, or similarly named method a type might define -- there's no such
method, and defining one has no effect:

```shell script
# Declaring `__eq__ {|$other| $true}` as a member of the class has no effect on == at all
($p == $q)
$false
```

`=~`/`!~` are the one exception that *is* overloadable, but through the `__is__`/
`__is_not__` methods described in [Matching](#matching), not a same-named dunder.

## Variables

`$name` reads the current value of a variable named `name`.

### Declaring a new variable (`:=`)

`:=` declares a variable in the *current* scope, giving it an initial value:

```shell script
crush# $x := "hello"
crush# $x
hello
```

Declaring a name that's already declared *in that same scope* is an error:

```shell script
crush# $x := 5
crush# $x := 6
Error: Tried to declare variable x, but it already exists
```

But `:=` inside a nested scope (a closure, or a block passed to `if`/`try`/etc.) never
collides with an outer variable of the same name -- it declares a fresh local variable
that *shadows* the outer one for the rest of that scope, leaving the outer variable
untouched:

```shell script
crush# $x := 1
crush# $f := {$x := 2; echo $x}
crush# $f
2
crush# $x
1
```

#### Reserved words

A handful of names can't be declared with `:=` (or `let`), in any scope, because Crush
reserves them for its own use:

`global`, `true`, `false`, `if`, `else`, `for`, `while`, `try`, `catch`, `match`,
`break`, `continue`, `help`, `loop`, `return`, `throw`

```shell script
crush# $if := 5
Error: Illegal operation: `if` is a reserved word and can't be used as a variable name.
```

### Assignment takes exactly one value

`:=` and `=` each take exactly one value on the right-hand side. A single token -- a
literal, a `$variable`, or a bare `$value.member` reference with no arguments of its
own -- is used directly, without being called:

```shell script
crush# $x := "hello"
crush# $y := $x
crush# $upper := $string.upper   # the method itself, as a value -- not called
crush# typeof $upper
command
```

A right-hand side that's itself a job -- anything with its own argument list, like a
`.format` call, or a control-flow construct such as `if`/`else` used as an expression --
is *not* automatically run and reduced to a single result first. Command mode just sees
a flat sequence of tokens, and `:=`/`=` only expect a name and one value, so the extra
tokens are rejected:

```shell script
crush# $x := "{}".format "hi"
Error: Stray arguments
```

Wrap the right-hand side in `$(...)` to run it as its own job and substitute the single
result:

```shell script
crush# $x := $("{}".format "hi")
crush# $x
hi

crush# $score := 95
crush# $level := $(if ($score > 90) {"A"} else {"B"})
crush# $level
A
```

### Reassigning a variable (`=`)

`=` looks for an *existing* variable, searching the current scope and then each
enclosing scope in turn, and replaces its value in whichever scope it's found in --
which means it can reach out and mutate a variable declared by an *outer* scope,
unlike `:=`:

```shell script
crush# $x := 1
crush# $f := {$x = 2}
crush# $f
crush# $x
2
```

Reassigning a name with no existing declaration anywhere in that chain is an error:

```shell script
crush# $y = 5
Error: Unknown variable y
```

**Reassignment can never change a variable's type.** A variable has the type it was
declared with: the type of the value given to `:=` (or to a `for` loop variable, or a
closure parameter without a type annotation), or a closure parameter's annotation. So
`{|$v| ...}` declares `$v` with the type of whatever it is called with, while
`{|$v: $any| ...}` declares it `$any`, which accepts any later reassignment. The
annotation of a `@` or `@@` parameter is the type of its elements; the variable itself
is declared as the list or dict it is bound to.
`=` checks the *type* of the new value against that declared type, and refuses the
assignment if it isn't compatible. It never looks at the new value itself, only at its
type, and never at the type of the value the variable holds now:

```shell script
crush# $x := 5
crush# $x = "hello"
Error: Type mismatch when reassigning variable x. Use `$var.unset "x"` to remove the old variable if you want to reassign it.
```

Compatible is not the same as identical; the rules are those of
[Compatibility](#compatibility). A data struct's type is given by its members, so a
struct can be replaced by any struct that has all the fields of the declared type, with
compatible types; extra fields are fine. A list's or dict's type is the
element types it declares, not what it holds, so a `list $integer` can't be replaced by
a `list $any`, even an empty one or one holding only integers. An instance's type is its
class's, so a variable holding an instance can be given another instance of the same
class, whatever its fields hold.

```shell script
$s := $($struct.of a=1 b=2)
$s = $($struct.of a=1 b=2 c=3)
# Fine, the new value has an extra field.
$s = $($struct.of a=1 b=2)
# Fine too: `$s` is still a `struct a=$integer b=$integer`.
$s = $($struct.of a="x" b=2)
# Error: Type mismatch when reassigning variable s.
$l := $($($list $integer).new)
$l = $($($list $any).new)
# Error: Type mismatch when reassigning variable l.
$f := {|$v: $(one_of $integer $string)| $v = "text"}
$f 1
# Fine: `$v` is declared a `one_of $integer $string`.
$g := {|$v: $any| $v = "text"; $v = $($list.of 1 2)}
$g 1
# Fine: `$v` is declared `$any`.
$h := {|$v $w| $v = $w}
$h 1 "text"
# Error: `$v` is declared an `integer`, the type of the value it was bound to.
```

The check is made before the code runs, by the static checker (see [Checking code
before it runs](#checking-code-before-it-runs)), wherever it knows both types: the
variable's from the value it was declared with -- a literal, a typed list or dict
(`$($($list $integer).new)`), an instance of a class declared in the same code
(`$($point.new ...)`), the output of a command that declares its output type -- and the
new value's the same way. A part of a type it can't know counts as "might fit" there,
so it only rejects a reassignment that can't succeed. Whatever it can't decide (a value
passed in as an untyped closure parameter, the output of a command whose type isn't
known) is checked when the assignment runs, by the same rule.

Both checks use the declared type, so they give the same answer. Walking a nested
structure with `$w = $w.a` is still rejected as soon as a nested struct doesn't fit the
type `$w` was declared with; hold the moving value in a `list $any` instead.
`$var.list` shows each variable's declared type.

### Dropping a variable

`$var.unset` removes a variable from its scope entirely, declared type and all. Among
other things, this is how you work around the type lock above, since `:=` is free to
declare a dropped name again with any type:

```shell script
crush# $x := 5
crush# $var.unset "x"
crush# $x := "hello"
crush# $x
hello
```

A variable name starting with `__` is reserved for Crush's own internal use, and a
handful of keywords (`global`, `true`, `false`, `if`, `else`, `for`, `while`, `try`,
`catch`, `match`, `break`, `continue`, `help`, `loop`, `return`, `throw`) can't be used
as a declared variable name at all.

### Importing scopes with `use` and `unuse`

Every name lookup -- a variable reference or a bare command name -- searches the
current scope, its ancestors, and any scope that's been **used** into that chain.
`$var.use` adds a scope to that search list, so its members no longer need their
namespace prefix; `$var.unuse` reverses it:

```shell script
crush# $var.use $math
crush# sqrt 2
1.4142135623730951
crush# $var.unuse $math
crush# sqrt 2
Error: Unknown command name `sqrt`
```

`unuse` recursively removes the given scope from the entire parent-scope chain, not
just the current one.

A handful of namespaces are used into the global scope from the start, which is why
most of the language's everyday vocabulary needs no namespace prefix at all:

| Namespace | Contents |
|---|---|
| `constants` | `$true`, `$false`, `$global` |
| `control` | Control flow and process control: `if`, `while`, `for`, `match`, `try`, `cmd`, `source`, `exit`, ... |
| `comp` | Comparison operators: `gt`, `lt`, `eq`, `not`, ... |
| `cond` | `and` and `or` |
| `types` | Crush's built-in types and type-related builtins |
| `stream` | Stream commands: `where`, `sort`, `group`, `join`, `uniq`, ... |
| `io` | I/O and serialization: `echo`, `readline`, `json`, `yaml`, `csv`, ... |
| `fs` | File system commands: `files`, `pwd`, `watch`, ... |

Every other namespace (`math`, `host`, `users`, `dns`, ...) must be referenced with its
full qualifier, or explicitly `use`d first.

### Introspecting scopes

`$var.list` returns every variable name currently in scope -- local, inherited from an
ancestor scope, or pulled in via `use` -- along with each one's declared type (see
[Reassigning a variable](#reassigning-a-variable-)), as a `name`/`type` stream:

```shell script
crush# $x := 5
crush# $var.list | where {eq $name "x"}
name type
x    integer
```

`$var.local` returns the current scope itself, as a `scope` value -- the same kind of
value `$var.use`/`$var.unuse` take, or that a closure captures when it's created.

## Specifying which command to run

The first word of a job names the command to run. Crush offers a few different ways to
write that name, each with its own resolution rule.

### Bare name

A bare name (no `$` sigil) is resolved the way a traditional shell would: Crush first
looks it up as an ordinary variable (searching the current scope, its ancestors, and
any `use`d scopes -- see [Variables](#variables) above), and if that search finds
nothing, falls back to looking for an external program of that name on `$PATH`:

```shell script
crush# pwd
/home/me
```

`pwd` isn't a Crush builtin -- the variable lookup fails, so Crush falls back to
running whatever `pwd` it finds on `$PATH`. If there is no builtin or external 
command with the given name, an error is raised.

### `$name`

An explicit `$` sigil asks for strict resolution with no shell-style fallback: if
`name` isn't bound to anything, Crush raises an error immediately, even if a program
with that exact name exists on `$PATH`:

```shell script
crush# $pwd
Error: Unknown variable `pwd`
```

Use this whenever you want to be sure you're calling a closure or a
builtin command rather than risk accidentally shelling out to some same-named
external program.

### Specifying a namespaced command

Adding a namespace qualifier narrows which scope the lookup starts in, but otherwise
follows the exact same strict rule as plain `$name`:

```shell script
crush# $math.sqrt 2
1.4142135623730951
```

The `$` is mandatory here, even though `.` is the member-access operator used
everywhere else in the language writing the same thing without it does *not* do
what you'd expect:

```shell script
crush# math.sqrt 2
Error: Unknown command math.sqrt
```

### Explicitly using an external command using `cmd`

The `cmd` builtin command executes an external command even
when a builtin of that same name exists and would otherwise take priority:

```shell script
crush# cmd echo hello
hello
```

This allows you to reach a same-named external program when a builtin would
otherwise shadow it. See [Calling external commands](#calling-external-commands) below
for how arguments get translated when calling out to a real program.

## Namespaces, members and methods

Crush relies heavily on namespaces to separate commands and avoid name clashes. Members
(namespace contents, struct/dict fields, and value methods) are all accessed with the
`.` operator. Since `.` is also an ordinary character in file names and numbers
(`backup.sh`, `3.14`), a `.` only ever starts a member chain immediately after
something a member can meaningfully follow -- a value, a closing bracket, or a quoted
literal -- never floating free the way it can inside a file name. A number literal
isn't one of them, since `1.5.is_nan` or `-5.__neg__` is hard to read: `5.__add__ 3` is
an error, and `(5).__add__ 3` works. See [Specifying which command to
run](#specifying-which-command-to-run) above for how this plays out
for namespace-qualified commands specifically.

`x[key]` is the other way to pull a piece out of a value -- indexing by position for a
`list`, by key for a `dict`, by row number for a `table`/`table`-shaped type, and so
on, each type deciding what `key` means for itself:

```shell script
crush# $($list.of "a" "b" "c")[0]
a
crush# $($dict.of "x" 1 "y" 2)["x"]
1
```

An out-of-range index is an error, not an empty/default result:

```shell script
crush# $($list.of "a" "b" "c")[10]
Error: Index out of bounds. Tried to get element 10 in a list with 3 elements.
```

`x[key] = value` writes through the same syntax; both directions are implemented by a
value's own `__getitem__`/`__setitem__` methods, and a custom type can support indexing
itself by defining them -- see [Special methods](#special-methods) under [Crush
types](#crush-types).

A few of the built-in namespaces:

* `crush`, runtime information about the current shell and how to reconfigure it,
* `users`, information about the users of this system,
* `fs`, the file system (`$fs.files`, `$fs.pwd`, `$fs.watch`, ...),
* `path`, taking paths apart and putting them together, and reading and writing the
  files they name (see [Paths](#paths)),
* `host`, information about the current host: hostname, CPU, memory, OS.

Most types have useful methods too. Strings, for instance, have `upper`:

```shell script
crush# "hello".upper
HELLO
```

Filesystem metadata comes from the `fs` namespace:

```shell script
crush# $fs.stat . | select is_dir file
is_dir file
true   .
```

## Blocks and closures

By wrapping a set of commands within braces (`{}`), you create a block of code that you can pass in as an argument to 
another command. Many commands, such as `if`, `where` and `$remote.exec` take a block of code as an argument:

```shell
if $true {echo "Yes!"}
```

You can also create a new command by assigning a
block of code to a variable name:

```shell script
# Create a new command
$greet := {echo "Greetings"}
# This will print Greetings
greet
```

Named arguments passed at invocation are added to
the block's local scope:

```shell script
# Create a new command
$greet_person := {echo "Greetings," $person_name}
# This will print Greetings, Philip
greet_person person_name="Philip"
```

The output value of the last command of a block becomes the output value
of the entire block.

```shell script
files | where {
  $full_user_info := $(users[$user])
  lte $($full_user_info.uid) 500
}
```

### Closures

A block with a list of allowed input parameters at the top is called a **closure**.
Closures add several features not found in regular blocks:

* parameter validation,
* collectors for extra named and unnamed arguments, and
* early termination of the block.

#### Closure parameter lists

To make a closure into a block, list the names of all expected parameters between
pipes (`|`) at the top of the block:

```shell script
# Create a closure that expects input parameters named a and b
$add := {|$a $b| ($a + $b)}
# Outputs 3
add 1 2
# Outputs 7
add a=3 b=4
```

A closure that expects no parameters looks like `{|| ...}`.

You can declare the expected type of a parameterer using the syntax `: $type`, and a 
default value using the syntax` = $value`. Both can be combined, in which case the 
type must come before the default value.

```shell script
# Create a closure that expects input parameters named a and b, both integers. b has a default value of 1.
$add := {|$a :$integer $b :$integer = 1| ($a + $b)}
# Outputs 6
add 5
# Outputs 7
add a=6
# Error, no argument supplied for a
add b=3
# Error, wrong type float for argument a
add 1.0
```

The type can be a simple value such as `$integer` or `$string`, or it can be a command substitution that returns a type,
such as `one_of $integer $float` (see [Parameterized types](#parameterized-types)). A class or mixin works as a type
too, and accepts its instances. Any other value, a plain data struct included, is an error: a data struct is a value,
not a type, so use `$(typeof $sample)` to require the type of `$sample`.

A struct type is checked structurally (see [Compatibility](#compatibility)), so a parameter
can require just the fields a closure uses:

```shell script
$f := {|$p: $($struct x=$float)| $p.x}
# Outputs 1.5, the extra field w is fine
f $($struct.of x=1.5 w=1)
# Error, missing field `x`
f $($struct.of w=1)
# Error, field `x` has the wrong type
f $($struct.of x=1)
```

**A parameter with a default can only be overridden by naming it, never positionally.**
`add 5` above works precisely because there's no second positional argument competing
for `$b`'s slot -- a second positional argument errors instead of filling it in, even
though it would happily do so for a parameter with no default:

```shell script
crush# add 1 2
Error: Stray unnamed argument.
crush# add a=1 b=2
3
```

A default must be a value the parameter's type accepts, just like an argument passed for it:
`{|$x: $integer = 1.5| $x}` is an error. Validation reports it before anything runs when the
default is a literal; any other default is checked when the closure is called without an
argument for it.

The default value of an argument is evaluated once, at the construction of the closure. This means that in this example,
every call to the closure adds a new element to the list `$l`.

```shell script
$push := {|$list = $($list.of 1)| $list.push 1; return $list}
# Returns a list with two elements
push 
# Returns a list with three elements
push 
# Returns a list with four elements
push 
```

The `@`/`@@` operators work in a closure's own parameter list, to collect stray arguments -- see
the section on [The `@` and `@@` operators](#the--and--operators).

##### Documenting a closure

A closure's parameter list can carry documentation too, and `help` renders it the same
way it renders a built-in command's. Two different things can go inside the `|...|`
list:

* A quoted string written directly after a parameter -- including after an `@ $name`
  or `@@ $name` collector -- documents that one parameter.
* A bare `key="..."` entry, written like a named argument but not attached to any one
  parameter, documents the closure as a whole. `short_help="..."` sets the one-line
  summary; one or more `long_help="..."` entries build the longer description.

```shell script
$greet := {
    |$name: $string "the name to greet"
     $greeting: $string = "Hello" "the greeting to use"
     @ $extra "any further unnamed arguments -- ignored"
     @@ $options "any further named arguments -- ignored"
     short_help="Greets a person by name"
     long_help="Prints a greeting message to standard output."
     long_help=""
     long_help="Consecutive long_help=\"...\" entries are joined into one flowing,"
     long_help="word-wrapped paragraph -- an empty long_help=\"\" starts a new one,"
     long_help="exactly like a built-in command's own repeated long = \"...\"."|
    echo ("{}, {}!".format($greeting, $name))
}
help $greet
```

which renders as:

```
greet $name: $string $greeting: $string = Hello @ $extra @@ $options

Greets a person by name

Prints a greeting message to standard output.

Consecutive long_help="..." entries are joined into one flowing, word-wrapped
paragraph -- an empty long_help="" starts a new one, exactly like a built-in
command's own repeated long = "...".

This command accepts the following arguments:

 * name       the name to greet
 * greeting   (Hello) the greeting to use
 * extra      any further unnamed arguments -- ignored
 * <any>=$any any further named arguments -- ignored
```

`@ $extra` is documented the same way a plain parameter is -- it has one fixed name of
its own, so showing it plainly isn't misleading. `@@ $options` instead renders as
`` `<any>=$any` ``, the same placeholder a built-in command's own dynamically-named
argument (e.g. `$csv.from`'s `columns`) uses -- `options=...` isn't how you'd actually
set it; any key not otherwise bound by another parameter is.

One or more `example="..."` entries add a syntax-highlighted "Examples" section after
the argument list, the same as a built-in command's own repeated `example = "..."`:

```shell script
$greet := {
    |$name: $string "the name to greet"
     example="greet \"World\""|
    echo ("Hello, {}!".format($name))
}
help $greet
```

```
greet $name: $string

This command accepts the following arguments:

 * name the name to greet

Examples
greet "World"
```

#### Closure early termination using the `return` command

Closures can return early with the `return` command, which unwinds the innermost closure 
currently being called, and however many blocks are being executed inside that closure.

```shell script
{
    ||
    if $(check_early_exit) {
        return $false
    }
    ...
    $true
}
```

The output value of a closure that ends through a call to `return` is the value passed 
in to `return`. If none was given, the output value is `$empty`. If a closure does not
have a return command, the output will be the output of the last command, just like in
a regular block.

### The `@` and `@@` operators

`@` spreads a list as a sequence of unnamed arguments, and `@@` spreads a dict as a
sequence of named arguments -- both at call sites and in a closure's own parameter list,
where they instead *collect* stray arguments:

```shell script
# @args collects every unnamed argument into a list; @@kwargs collects every named
# argument not otherwise bound in the parameter list into a dict.
$print_everything := {|@ $unnamed @@ $named| echo "Named" $named "Unnamed" $unnamed}
$print_everything 1 2 x=3 y=4

# The mirrored use, at a call site: spread a list/dict back out into arguments. This
# defines an `ls` that forwards whatever it's given to `files`, then selects one column.
$ls := {|@ $args @@ $kwargs| files @ $args @@ $kwargs | select file}
```

A collector in a closure's own parameter list can declare the type its collected
values must match, same `: $type` syntax as a regular parameter -- `@`'s type
constrains every collected unnamed argument, `@@`'s constrains every collected named
argument's *value* (its keys are always strings). An untyped collector still defaults
to `$any`, same as an untyped regular parameter:

```shell script
$sum_ints := {|@ $numbers: $integer| $numbers}
$sum_ints 1 2 3        # fine
$sum_ints 1 "two" 3    # error: wrong type `string` for unnamed argument `numbers`, expected `integer`
```

## Calling external commands

If no internal command of a given name exists, Crush looks for an external command and
runs it if found. External commands accept `$binary_output_stream` as input and provide
a `$binary_input_stream` as output.

Two shortcuts make external commands nicer to call:

* Named arguments become options: a single-character name becomes a single-hyphen
  option, a multi-character name becomes a GNU-style double-hyphen long option -- e.g.
  `git commit m="hello"` becomes `git commit -m "hello"`, and
  `git commit message="hello"` becomes `git commit --message "hello"`.
* A named argument with value `$true` becomes a flag with no value -- `git commit
  a=$true` becomes `git commit -a`.

A path written directly in command position runs as an external command too, without
needing to be found on `$PATH` first, e.g. `./configure` or `~/bin/some-script`. If
the path is a directory and no arguments are given, Crush will `cd` into it. This only
happens when the path is written literally in command position (or referenced through
a plain variable, e.g. `$f` where`$f := ./configure`) a file path that merely *results*
from evaluating something else in that position (member access like `$s.script`,
a dict/struct field read some other way) is never executed, so reading a value that
happens to hold a path can't accidentally run it as a subprocess.

## Background jobs

A job started with a trailing `&` runs in the background: control returns to the script
immediately, and the job's eventual result is registered for later retrieval instead of
being waited for.

```shell script
$job_id := $(sleep 2s &)
# ... do other work while it runs ...
fg $job_id
```

Only a *synchronous* failure to even start a backgrounded job (e.g. a bad argument)
surfaces immediately -- any error during its real work is deferred into the background
job registry and only reported once you `fg` it. A backgrounded job that fails and is
never `fg`'d has its failure go unreported.

`fg` waits for and returns a backgrounded job's result. `jobs` lists every
currently running job (including nested ones, like command substitutions running as
part of a larger job), with `id`/`parent`/`definition`/`type`/`status` columns.
`pause` and `bg` are a complementary pair: `pause` suspends a running job, and `bg`
resumes a paused job, letting it continue running in the background (as opposed to `&`,
which starts a job in the background from the moment it's created).

For two jobs that need to communicate directly -- one producing data the other consumes,
both running concurrently -- create a **pipe** by calling `.pipe` on a
[parameterized](#parameterized-types) `table_input_stream` type:

```shell script
# Create a pipe
$pipe := $($(table_input_stream value=$integer).pipe)
# Create a job that writes integers 1 through 999 to the pipe, backgrounded
$write_job_handle := $(seq 1 1000 | $pipe.write &)
# Create a second job that reads from the pipe and sums the integers, backgrounded
$sum_job_handle := $($pipe.read | sum &)
# Put the writer job in the foreground so it fully finishes before the pipe is closed
fg $write_job_handle
# Close the pipe so the reader can finish
$pipe.close
# Put the sum job in the foreground to get its result
fg $sum_job_handle
```

Always `fg` every writer job before calling `$pipe.close` -- a writer's own worker thread
isn't synchronized with `close`, so closing the pipe before a writer has actually run can
silently drop that writer's contribution.

### Job ids and parentage

Every job -- whether it's the whole command line you just typed, a `&`-backgrounded
pipeline, or a command substitution running as part of some other job's evaluation --
gets a numeric id, shown in `jobs`' `id` column and used to target a job with
`fg`/`bg`/`pause`/`resume`/`terminate`. A new job is always given the
smallest id not currently in use by any other running job, rather than an
ever-increasing counter -- the same small, consecutive, predictable numbering a
traditional shell's own job control uses. That means ids get reused constantly: as soon
as a job finishes, its id becomes available for the very next job that's created.

`jobs`' `parent` column records the job a given job is nested inside -- e.g. a
command substitution (`$(...)`) evaluated as part of another job's own execution, or a
closure/block's body being run as part of a job that dispatched it -- if any. This is
what lets `pause`/`resume`/`terminate` also affect every job nested
inside the one they're given, not just that job itself. Because ids get reused so
readily, a job's `parent` is only ever meaningful while that parent job is still alive:
the moment a job finishes and its id is freed for reuse, every other job that still
recorded it as their parent has that field cleared back to empty instead (it becomes
*orphaned*), rather than being left pointing at a now-meaningless, soon-to-be-recycled
number that some unrelated later job might happen to be given next.

### Suspending, resuming, and canceling jobs interactively

At an interactive prompt, `Ctrl-Z` pauses whatever job is currently running, the
command you just typed, or whichever of its nested jobs is currently doing the work. 
and immediately hands control back to the prompt:

```shell script
crush# sleep 30s
^Z
crush#
```

A job paused this way, just like one started in the background with `&`, can be put
back in the foreground with `fg`. Called with no job id, `fg` resumes the *most
recently* backgrounded or paused job:

```shell script
crush# fg
```

`fg` given an explicit job id -- as printed by `jobs`, or captured as a `$(... &)`
substitution's return value, puts that job in the foreground. If the job was paused,
it is unpaused. If it was previously running in the background, it is simply connected
to the terminal.

```shell script
crush# $job_id := $(sleep 30s &)
crush# fg $job_id
```

`Ctrl-C` cancels the job currently running at the prompt outright, rather than pausing
it, the interactive equivalent of calling `terminate` on it:

```shell script
crush# sleep 30s
^C
crush#
```

## Warnings

Some commands process many independent items (rows, hosts, files) and are designed to
report a per-item failure rather than aborting the whole command over one bad item.
Rather than just printing and moving on, they record the failure in a bounded warning
log:

```shell script
crush# $list.of 1 2 3 | each {assert ($value != 2) "value was 2"}
crush# $crush.warn.list
timestamp                 command message     file  location
2024-01-01 00:00:00 +0000 <block> value was 2 ...    ...
```

`each`, `where`, `group`, `files`, a class's `__init__`, and `$remote.pexec` (a failed
host produces no row, not an error) all report into this log instead of failing
outright. `$crush.warn.list` lists the most recent entries; `$crush.warn.limit.get`/
`.set` control how many are kept (100 by default) before the oldest is evicted. In
interactive mode, a warning is also printed immediately as it happens; in a script, the
only way to notice one happened is to check `$crush.warn.list` (or, for commands that
report per-item this way, to compare how much output you got against how much you
expected. See e.g. `$remote.pexec`'s own documentation).

## Environment variables

`$crush.env` gives read/write access to the process environment, indexed by name:

```shell script
crush# $crush.env["HOME"]
/home/me
crush# $crush.env["MY_VAR"] = "hello"
crush# $crush.env["MY_VAR"]
hello
```

Reading a name that isn't set is an error:

```shell script
crush# $crush.env["NO_SUCH_VAR"]
Error: environment variable not found
```

`$crush.env.unset` removes one or more variables, and `$crush.env.list` returns every
currently set variable as a `name`/`value` stream:

```shell script
crush# $crush.env.unset "MY_VAR" "OTHER_VAR"
crush# $crush.env.list | where {eq $name "PATH"} | select name value
name value
PATH /usr/bin:/bin
```

Environment variables set this way are visible to every external command Crush
spawns afterward, the same as if they'd been set before Crush itself started -- this is
the usual way to adjust `$PATH` or pass configuration down to a subprocess:

```shell script
crush# $crush.env["GREETING"] = "hi"
crush# cmd printenv GREETING
hi
```
