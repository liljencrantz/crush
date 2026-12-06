# Configuring Crush

## The Crush configuration file

When run in interactive mode, Crush executes up to two config files on startup, in
this order:

1. `/etc/config.crush`, a system-wide config file, if it exists.
2. `$XDG_CONFIG_HOME/crush/config.crush`, or `~/.config/crush/config.crush` if that
   variable isn't set, if it exists.

Both are optional, and you can put any commands you want to run before startup in
either one. Since the user file runs second, anything it sets (the prompt, syntax
highlighting colors, etc.) overrides what the system file set up. Config files are
only read in interactive mode — running `crush somefile.crush` does not read either
one.

## Modules

A `*.crush` file found in either of these directories becomes a single importable
command, available under `$global`:

1. `/etc/crush/modules`, for modules installed system-wide.
2. `$XDG_CONFIG_HOME/crush/modules`, or `~/.config/crush/modules` if that variable
   isn't set, for the current user's own.

A module file's entire content must be exactly one closure literal, written bare —
nothing else, not even a name to assign it to. That closure becomes the command
itself. For example, a file named `fnorp.crush` containing:

```shell script
{|$name| echo $("Hello, {}!".format $name)}
```

becomes available, in every Crush session (interactive or not), as:

```shell script
crush# $global.fnorp "world"
Hello, world!
```

A directory of module files becomes a namespace named after the directory, with each
file inside it becoming one of that namespace's own commands:
`modules/greeter/hello.crush` becomes `$global.greeter.hello`. The same nesting works
at every level of a module directory tree. (See `docs/extending-crush.md` for the
full picture of writing modules alongside Crush's other two ways to add commands.)

Unlike config files, modules load lazily: Crush lists both directories' contents at
startup (so a module's name shows up immediately in `help $global` and tab
completion) but doesn't read a module file's actual contents until the first time it's
actually called. The one exception is a file sitting directly at a module root with no
enclosing directory — having no namespace of its own to defer loading through, it's
compiled eagerly, at startup, instead.

Anything other than that one bare closure definition — a variable declaration, an
ordinary command call, a second closure, a closure assigned to a name — is rejected,
since the file's only job is to define the one command it's named after; nothing else
at its top level is ever seen by whoever calls it. A module that fails to parse, or
whose closure fails to compile, is left unavailable: the error is printed once, as a
warning (also kept in `$crush.warn.list`), the first time the module is touched.

If the same module path exists in both directories, the user's own takes precedence,
the same as with the two config files above. If a module command's path collides with
an existing builtin (e.g. a file named `fs.crush`), the builtin always wins — the
module is simply never reachable under that name — and Crush logs a warning (see
`$crush.warn.list`) the first time it notices. When a module *directory*'s name
collides with an existing builtin namespace instead, the two are merged child by
child: only the specific names that actually collide are dropped (each with its own
warning), and every other discovered command or sub-namespace is still added
normally.

## Crush state

The namespace `crush` contains all the Crush state, including all the aspects of Crush that
can be configured.

### Configuring the Crush prompt

To configure the Crush prompt, call the `$crush.prompt.set` command, and pass in a closure that
returns a string, for example:

```shell script
$crush.prompt.set {"{user}@{host} {wd}# ".format wd=(pwd) user=($user.me.name) host=($host.name) }
```

If you want your Crush prompt to be colorful, the `term` namespace contains useful
constants containing ANSI color codes for altering the look of your prompt.
A slightly more colorful version of the above prompt would be:

```shell script
$crush.prompt.set {
    "{green}{user}{normal}@{host} {green}{wd}{normal}# ".format wd=$(pwd) \
        user=$($user.me.name) host=$($host.name) \
        green=$($term.green) normal=$($term.normal)
}
```

### Configuring the Crush title message

To configure the Crush prompt, call the `$crush.title.set` command, and pass in a closure that
returns a string, for example:

```shell script
$crush.title.set {
      "{user}@{host} {wd}".format wd=(pwd) user=($user.me.name) host=($host.name) 
}
```

### Configuring syntax highlighting

The dict `$crush.highlight` allows you to customize the syntax highlighting of
Crush code in the interactive Crush prompt. Assign ANSI color codes
to the various token types of Crush to make your terminal more closely
resemble a Christmas tree:

| Name              | Description                                               |
|-------------------|-------------------------------------------------------------|
| `command`         | Commands                                                   |
| `comment`         | Comments                                                   |
| `error`           | Error messages                                             |
| `file_literal`    | File literals, like `'Cargo.toml'`                         |
| `glob_literal`    | Glob literals like `*.txt`                                 |
| `identifier`      | Variables and members, like `$global`                      |
| `keyword`         | Reserved words like `continue` and `break`                 |
| `numeric_literal` | Integer and floating point literals, such as `6`           |
| `operator`        | All the different Crush operators, such as `neg` and `+`   |
| `regex_literal`   | Regex literal like `^(a*)`                                 |
| `string_literal`  | String literals, like `"Burrow"`                            |
| `warning`         | Warning messages                                            |

The `term` namespace contains useful constants containing ANSI color codes.
A configuration example:

```shell script
$crush.highlight[file_literal] = $($term.cyan)
$crush.highlight[string_literal] = $($term.yellow)
$crush.highlight[numeric_literal] = $($term.magenta)
```

### Locale

The `$crush.locale` namespace contains three methods:

- `$crush.locale.list` lists all locales supported by your operating system,
- `$crush.locale.set` updates the current locale, and
- `$crush.locale.get` returns the current locale.

The locale currently affects Crush in two ways:

- It controls the grouping pattern used when printing large integers — where the
  digits get split up. The separator itself is always `_`, never whatever character
  the locale would normally use, so the output stays safe to paste back in as a
  literal.
- If no temperature unit has been set explicitly (there is currently no command to
  do this — see "Not yet configurable" below), it picks a default based on your
  locale's country: the US and a handful of other Fahrenheit-using countries get
  Fahrenheit, every other recognized country gets Celsius, and an unset or
  unrecognized locale falls back to Kelvin.

### Byte unit formatting

The `$crush.byte_unit` namespace controls how table columns containing byte sizes
(e.g. file sizes) are displayed:

- `$crush.byte_unit.list` lists the available units: `binary` (powers of 1024, e.g.
  `KiB`/`MiB`), `decimal` (powers of 1000, e.g. `kB`/`MB`), and `raw` (a plain
  grouped integer, with no unit suffix).
- `$crush.byte_unit.set` changes the current unit. The default is `binary`.
- `$crush.byte_unit.get` returns the current unit.

```shell script
$crush.byte_unit.set decimal
```

### Warnings

Commands that continue past a partial failure instead of aborting (e.g. one bad row
out of a stream — see `each`/`where`/`group`/`files`) report it as a warning via
`$crush.warn.new`; `$crush.warn.list` lists the most recent ones.

`$crush.warn.limit` controls how many are kept before the oldest is evicted:

- `$crush.warn.limit.set` changes the limit. The default is 100.
- `$crush.warn.limit.get` returns the current limit.

`$crush.warn.print` controls whether a warning is also printed to the screen
immediately as it happens, in interactive mode (it's always recorded in
`$crush.warn.list` either way):

- `$crush.warn.print.set` changes it. The default is `true`.
- `$crush.warn.print.get` returns the current setting.

```shell script
# Keep recording warnings, but stop printing them as they happen.
$crush.warn.print.set $false
```

### Environment variables

The `$crush.env` namespace reads and writes the process's own OS environment
variables — the same environment external commands (and Crush itself, e.g. for
`PATH` lookups) see:

```shell script
$crush.env["MY_VAR"] = "some value"
echo $($crush.env["MY_VAR"])
$crush.env.unset "MY_VAR"
$crush.env.list
```

### Not yet configurable

A few display-formatting knobs exist internally — the number of digits used when
printing a float, a percentage, or a temperature, and the temperature unit itself
(Celsius/Fahrenheit/Kelvin, see "Locale" above) — but as of this writing there is no
command wired up to change them. They're fixed at their defaults: 4 digits for
floats, 2 for percentages, 1 for temperatures.
