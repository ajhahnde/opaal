# OPAAL source examples

Run the commands below from the repository root with OPAAL 1.14.0.
The [development guide](../DEVELOPMENT.md) covers the build and first run.
See the [language documentation](https://opaal-lang.org/docs/) for a full
reference.

## Language foundation

The [language foundation example](language-foundation.opaal) exercises value
conditionals, value-producing matches, typed tuples and indexed iteration.

Loops evaluate the iterable once. Indexed loops accept lists and ascending
ranges and count from zero, regardless of the first item or range start.
Tuple item patterns unpack the original list element and require matching
tuple arities. Each entry into an indexed or tuple-binding loop consumes an
evaluation step, even when its body is empty. Index and item bindings are
immutable and scoped to that iteration.

## Decimal numbers

Ordinary numeric literals construct independent decimal `Number` values. For
example, `0.1 + 0.2` evaluates to `0.3` and `5 / 2` evaluates to `2.5`. Number
supports 34 significant decimal digits and adjusted exponents from −6143
through 6144. Input must be exactly representable and numeric tokens are
limited to 4096 bytes. Arithmetic rounds to nearest with ties to even and
raises an error on overflow or underflow.

An explicit `Int` or `Float` destination selects compatible literal spellings
and preserves that family. An arithmetic expression with a statically known
numeric operand can also supply literal context. Stored values keep their
families. For `+`, `-`, `*`, `/`, and `%`, the result follows these rules.

| Operands in either order | Result type |
| --- | --- |
| `Int` and `Int` | `Int` |
| `Float` and `Float` or `Int` | `Float` |
| `Number` and `Number` or `Int` | `Number` |
| `Number` and `Float` | Requires an explicit conversion |

Int division floors its result. Decimal remainder uses the exact floored
quotient and rounds the remainder once. At extreme precision boundaries, the
rounded remainder can equal the divisor's magnitude. Use `@number(value)`, `@int(value)`, and
`@float(value)` to convert between numeric families. Converting Float to Number
rounds its binary value to 34 decimal digits. Converting Number to Int truncates
toward zero, and conversion to Float rounds to finite binary64, refusing overflow
and nonzero values that would round to zero. Equality and ordering
compare mathematical values exactly, including across families. List indices,
slice endpoints, range endpoints, and take/drop counts accept Int and exactly
integral Number values within the Int range. The eight functions in `std::math`
accept Number and return Number. Their existing concrete overloads remain
available.

JSON decodes every numeric token as an exact Number and encodes it in canonical
decimal notation. For example, `9007199254740993.0` is exactly
`9007199254740993`. Inputs with more than 34 significant digits after
normalization or adjusted exponents outside the supported range fail.
Typed TOML integers and floats retain their declared families.
Interpolation, command argument spread, and display use canonical Number text.
It uses ordinary notation for adjusted exponents −6 through 33, and scientific
notation with lowercase `e` elsewhere. Zero is rendered as `0`.

The [decimal arithmetic example](../tests/golden/source-formatting/number-annotations/arithmetic.opaal)
uses decimal results in functions, collections, and arithmetic. A project task
can accept and return Number using an exact text input such as `--input amount=0.1`.
The [decimal task example](../tests/golden/source-formatting/number-annotations/decimal-task.opaal)
returns three times the supplied amount. Projects using decimal semantics require
OPAAL 1.14.0 or later within the supported major version.
The [offline example](../tests/golden/source-formatting/number-annotations/project-tasks.opaal)
selects a Number result from a Bool input.
From the repository root on Linux x86_64, check both inputs with the supplied
manifest and tool lock.

```sh
opaal check --project tests/golden/source-formatting/number-annotations/opaal.toml --task summarize --environment ci --input full=true
opaal check --project tests/golden/source-formatting/number-annotations/opaal.toml --task summarize --environment ci --input full=false
```

On Linux AArch64 or macOS arm64, copy the example to a fresh directory and set
`platform` in `tools.toml` to `aarch64-unknown-linux-gnu` or
`aarch64-apple-darwin` respectively. Use the copy's manifest in the commands.
Editor hover shows the resolved annotation. Completion uses the existing
expression and name contexts.

## Inline closures for List map

Starting with OPAAL 1.11.0, inline `list::map` closures can infer their types. A
typed List supplies the closure parameter type. When the call still needs a
result type, the checker can derive it from a single value expression in
the inline closure.

```opaal
import std::list as list

let marks = list::map([1, 2], {|x| x + 1})
let counts: List[Int] = []
let empty_marks = list::map(counts, {|x| x + 1})
```

The bindings have type `List[Number]` and `List[Int]`, respectively. At the prompt, enter the import and
bindings in separate submissions and reuse `empty_marks` in a later map.
An empty input invokes the closure zero times.

For a bare `[]` or another input with insufficient element evidence, add a
type annotation or explicit map type arguments. Add `-> Type` when the body
does not establish a concrete result type. Bound and grouped closures use
the existing callback rules. The explicit form
`list::map([1, 2], {|x: Int| -> Int x + 1})` also works in OPAAL 1.10.0.

```sh
target/debug/opaal check tests/golden/source-formatting/list-map/inferred.opaal
target/debug/opaal tests/golden/source-formatting/list-map/inferred.opaal
target/debug/opaal tests/golden/source-formatting/list-map/typed-empty.opaal
```

## List comprehensions

List comprehensions require OPAAL 1.11.0 or later. Projects that distribute
comprehension source can declare `required_opaal = ">=1.11.0,<2.0.0"`.

```opaal
let counts = [0, 2, 0, 1]
let rows = [{index: i, findings: count} for i, count in counts if count > 0]
```

Write `[projection for binding in iterable]` or append `if filter` before
the closing bracket. The header accepts an item name, a tuple item pattern,
or a position name followed by a comma and either item form. Tuple patterns
can nest and use `_` to skip slots. A List or ascending Range supplies the
items. Positions are zero-based and keep their original values after filtering.

The iterable is evaluated once in the enclosing scope. The projection and
filter can read the immutable header bindings, including when a binder
shadows the iterable's name. The filter must produce Bool. Group conditional
chains explicitly, as in `if (count > 0 && count < 10)`. Each selected item
produces one result. The checker visits every operand, including a skipped
projection, and uses the expected List element type and the projection's
checked type to retain evidence for empty results.

The runtime meters each input visit and checks collection limits and
cancellation before publishing the List. Evaluation stops at the first
failure. Subexpressions use the caller's usual effect and error rules.
Multiline submissions continue until the brackets and operands are complete.
Formatting preserves clause comments. Definitions, references, and completion
use the original header and operand spans.

```sh
target/debug/opaal check tests/golden/source-formatting/list-comprehensions/report.opaal
target/debug/opaal tests/golden/source-formatting/list-comprehensions/report.opaal
target/debug/opaal tests/golden/source-formatting/list-comprehensions/negative.opaal
```

The [report](../tests/golden/source-formatting/list-comprehensions/report.opaal)
checks positions 1 and 3, their findings, and the empty report summary. The
[negative input](../tests/golden/source-formatting/list-comprehensions/negative.opaal)
raises an error at the first negative count.
The same policy exports a pure `verify` action used by the source-formatting
project qualification. Changes to its source require ordinary replanning
before accepted execution.

## List and String slices

Use `value[start:end]` with two explicit Int endpoints. The start is inclusive
and the end is exclusive. Both can equal the length, so `items[length:length]`
returns an empty List with the receiver's element type. Strings count Unicode
scalars, including combining marks and supplementary characters.

```opaal
let counts: List[Int] = [10, 20, 30]
let preview = counts[1:3]
let caption = "héllo"[1:3]
let empty = counts[3:3]
```

The evaluator runs the receiver, start, and end from left to right. Valid bounds
satisfy `0 <= start <= end <= length`. For a two-item List, `counts[1:3]` raises
`RUN001` at `3`. Use `counts[1:2]` to select the final item. The checker reports
known receiver and endpoint type errors at their respective expressions.

Run the [preview fixture](../tests/golden/source-formatting/list-string-slicing/preview.opaal)
with OPAAL 1.11.0 or later. Projects that distribute slice syntax can declare
`required_opaal = ">=1.11.0,<2.0.0"`.

## Module exports

Place `export` before a module-level `def`, `let`, `mut`, `action`, `type`,
or `enum` to expose that declaration. An inline binding pattern exports
every name it binds in pattern order, including a named rest binding. Use
`export { name }` to select individual names, explicitly re-export an
import, or keep source compatible with older OPAAL versions.

Run the [module exports example](module-exports/main.opaal):

```sh
target/debug/opaal check examples/module-exports/main.opaal
target/debug/opaal examples/module-exports/main.opaal
```

An inline declaration retains its original identity for imports, hover,
definition, and references. Both inline and grouped spellings are preserved
by the formatter. In a direct prompt cell, an inline declaration adds its
ordinary bindings to the session. An imported file exposes its declared API.
`export NAME = value` still assigns an environment variable.

### Export prefixes

Use `export { test_*, Item }` to mix exact names with source-local prefixes.
One trailing `*` selects every top-level declaration whose name starts with the
identifier, anywhere in the file. This includes destructured bindings, functions,
actions and type names; imported aliases/members, nested bindings, task aliases
and enum members are excluded. `check*` also matches `check` itself. Spaces/tabs
may precede the star; formatting binds it to the prefix. A newline, comment or
continuation cannot split the pair. Bare stars, globs and prefix imports are invalid.

Each prefix must match (`MOD005`). Selecting a name twice is `MOD006`, including
overlap with an inline declaration. The later selection is the primary range
and the first is secondary. Inline selections point to the original binder.
Exact imported names can still
be explicitly re-exported. Adding a matching declaration deliberately grows the
public API and invalidates existing source-bound project plans. File imports
resolve concrete original identities. Direct interactive exports remain inert
metadata and never retain a selector for later cells.

## Pure policy tests

Export ordinary non-generic zero-argument Bool functions whose names start with
`test_` using `export def` or a grouped selector such as `export { test_* }`.
List their signatures without initialization, or run them sequentially
in fresh module contexts:

```sh
target/debug/opaal test --list examples/image-check/policy-tests.opaal --format json
target/debug/opaal test examples/image-check/policy-tests.opaal
target/debug/opaal test examples/image-check/policy-tests.opaal --case test_negative_revision
```

Source checking and formatting use the ordinary language rules. Test admission
also requires proven-pure initializers and reachable calls; unresolved dynamic
calls refuse. Tests have no environment snapshot, process, filesystem, I/O or
random grant. A false Bool or uncaught ordinary Error fails a case and continues;
uncaught resource errors, refusal and infrastructure stop the suite. Caught
language Errors retain their existing semantics and consumed counters.
`opaal test --help` owns signature, view, budget and exit details.

## More examples

- [Saved numeric reports](numeric-report/report.opaal)
- [Docker image checks](image-check/README.md)
- [Repository checks with a controlled native tool](repository-check/README.md)
