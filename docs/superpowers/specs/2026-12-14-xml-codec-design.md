# `$xml.from` / `$xml.to` codec — design (draft)

Status: **draft, undecided**. Open questions are marked **[OPEN]**.

## Goal

An XML codec pair in `src/builtins/io/`, alongside json/yaml/toml/csv. `$xml.from`
parses XML into plain Crush values. `$xml.to` takes the same shape back and writes it
as a `binary_stream`, like every other codec's `.to`. Round trips should be lossless
for everything the parser keeps.

## Data model

An element is a struct:

```
{name: "a",
 attributes: {"href": "https://..."},      # dict $string $string, document order
 children: ["click ", {name: "b", ...}]}   # list $(one_of $string $struct)
```

- Text is a plain string. Strings and elements mix freely in `children`, because XML
  has mixed content.
- `attributes` is an ordinary `dict`. Crush dicts keep insertion order, so attribute
  order survives a round trip.
- Names are kept as written (`svg:rect`), and `xmlns`/`xmlns:*` are ordinary
  attributes. This is lossless and needs no namespace machinery. A resolved
  `namespace` field could be added later without breaking anything.

**[OPEN] Telling node kinds apart.** Once comments, processing instructions or CDATA
can appear in `children`, a struct can be more than one kind of node:

- (a) By shape: `{comment: "..."}`, `{target, data}`. Compact, but hard to test for
  in Crush.
- (b) A `type` field on every non-text node: `{type: "element", name, ...}`,
  `{type: "comment", text}`, `{type: "pi", target, data}`. Text stays a plain string.
  Easy to filter. *(Current lean.)*

## Document level

**[OPEN]** What `$xml.from` returns:

- (a) Always a document struct:
  ```
  {declaration: {version, encoding, standalone},   # empty if absent
   doctype: {...},                                 # empty if absent; see DTDs
   prolog: [...],                                  # comments/PIs before the root
   root: {name, attributes, children},
   epilog: [...]}                                  # comments/PIs after the root
  ```
  This is one shape to learn, and nothing is lost. *(Current lean.)*
- (b) The root element by default, and the document struct only with
  `document=true`. Shorter for the common case, but there are two shapes.

`$xml.to` accepts a document struct, or a bare element that it wraps in a minimal
document.

## Optional content

| Option (`$xml.from`)  | Default | Effect                                                     |
|-----------------------|---------|------------------------------------------------------------|
| `preserve_whitespace` | false   | Keep text nodes that are only whitespace. `xml:space="preserve"` always keeps them. |
| `comments`            | false   | Keep comments (and processing instructions? **[OPEN]**).   |
| `cdata`               | false   | Keep CDATA as its own node instead of merging it into the text. |

`$xml.to`: `indent` (default false), to pretty-print. Otherwise children are written
exactly as given.

## DTDs

DTDs are preserved as data. The codec never acts on them beyond expanding internal
entities.

- **Never fetch anything**: no external DTDs and no external entities. This rules out
  XXE (external entity attacks that read local files or make network requests) and
  network access. It matters for a shell that also runs setuid native commands and
  remote closures.
- **Keep the DOCTYPE as raw text**:
  `doctype: {name, public_id, system_id, internal_subset}`, where `internal_subset`
  is the raw string. `$xml.to` writes it back exactly.
- **Entities**:
  - The predefined entities and numeric character references always expand.
  - General entities defined in the internal subset also expand, with hard limits on
    expansion size and depth (to stop "billion laughs" style blow-ups).
  - A reference to an undefined or external entity is an error.
- **No validation**, and no defaulted attributes filled in from the DTD (filling them
  in would break round trips). Validation, including XSD, could later be its own
  command.

## Encoding

On input, detect the BOM and the declared encoding, and convert to UTF-8. Output is
always UTF-8, with the declaration written to match.

## Implementation notes

- `quick-xml` is the likely crate. It reads and writes, it streams, and it hands back
  the DOCTYPE as raw text. Internal-subset entity expansion is ours to write, with our
  own limits. (`roxmltree` is already in `Cargo.lock`, but it only reads.)

## Later, not v1

- Streaming large record-style files, e.g. `$xml.from records="row"`, which would
  emit each matching element as a value in a stream. The element struct shape should
  be fixed now, so a streamed element looks identical to one inside a tree.
- Helpers for getting around a tree (children by name, text of a subtree). Write real
  scripts against v1 first.
- Resolving namespaces.
- Validation (DTD or XSD) as a separate command.
