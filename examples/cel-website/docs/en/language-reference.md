# .cer Language Reference

Cel programs use typed functions, pattern matching, explicit ownership, and actors with private state. This reference covers the language syntax and points to complete examples for each area. The [semantic contract](语义契约.md) defines evaluation and ownership rules, and the [backend contract](../architecture/执行器共同约束与后端契约.md) lists the supported execution profiles.

## Syntax overview and recommended style

| Construct | Example |
| --- | --- |
| Named function | `double(n: i64): i64 -> n * 2.` |
| Qualified call | `math:clamp(108, 0, 100)` |
| Generic type | `Option<i64>` or `Result<Binary, String>` |
| Match | `case value of Some(n) -> n; None -> 0 end` |
| Record update | `Point { x: 42, ..old }` |
| Pipeline | `value \|> transform() \|> finalize()` |
| Early failure | `result?` |
| Closure | `fn (x: i64): i64 -> x * 2 end` |
| Handler request | `request(worker, Worker::Double(21))` |

### Syntax index and examples

- [Modules and entry points](#source-files-modules-and-entry-points) and [literals and operators](#literals-bindings-and-operators)
- [Control flow and patterns](#branches-and-loops), [types and collections](#types-and-collections), and [functions and traits](#functions-generics-and-traits)
- [Ownership](#ownership-and-error-propagation), [suspension](#suspension-and-system-io), and [actors](#actors-messages-and-replies)

Save complete programs as UTF-8 `.cer` files and run them with `cel run FILE.cer --json`. Expressions and fragments can be evaluated in [Shell](../guide/Shell.md). Actor and I/O examples need the corresponding managed runtime.

## Source files, modules, and entry points

```cer
module example.
export [double/1].

double(n: i64): i64 ->
    n * 2.

main(): i64 ->
    double(21).
```

Save the file as `example.cer`. The entry returns `42`. The module declaration is optional for a standalone file. In a project, arrange files by their module names and specify the entry module in `cel.config`. Use `import` for explicit dependencies and exported qualified calls such as `peer:double(21)` or `domain::math::double(21)`. The `/1` suffix denotes one explicit argument. Type exports use the type name. Use `cel check DIR` to validate the whole project.

## Literals, bindings, and operators

Integers support decimal and prefixed bases such as `0b1010` and `0xCAFE`. Context can choose the integer type. `true` and `false` are Boolean literals. Double quotes delimit strings, single quotes delimit atoms, `c'λ'` is a character, and `<<1, 2>>` is a binary. First assignment introduces a binding. Updating it keeps its type. Write `total: i64 = 0` to specify its type.

Arithmetic uses compatible widths and signs. `band`, `bor`, `bxor`, `bnot`, `bsl`, and `bsr` operate on integers. `andalso` and `orelse` short-circuit. Ordinary equality requires compatible types. Strict comparisons `=:=` and `=/=` consider type as well as value. See the [precedence table](语义契约.md#operator-precedence).

### Punctuation, expression blocks, and pipelines

In an arrow body, inside branch bodies, and inside `while`, `for`, and `defer { ... }` blocks, separate sequential statements with commas—omitting any trailing punctuation before `}`. End top-level arrow declarations with a period. Semicolons separate parallel clauses or branches in multi-clause functions, `if`, `case`, `receive`, and `maybe ... else`, and are never placed after the final branch before `end` or `after` (even after `return`, `break`, or `continue`). A parenthesized expression block such as `(x = 21, x * 2)` yields its last value and keeps new bindings local. `value |> f(arg)` is equivalent to `f(value, arg)`. Chains associate left to right, including calls with no extra arguments written as `f()`.

### Checked conversion, optional chaining, and propagation

```cer
to_byte(n: i64): Option<u8> ->
    n as? u8.

byte_or_zero(n: i64): u8 ->
    to_byte(n) ?? 0.

main(): bool ->
    byte_or_zero(42) == 42 andalso byte_or_zero(300) == 0.
```

`as?` tests integer conversion and returns `None` out of range. Optional chaining `?.` propagates absence through an access. `??` evaluates the fallback only for `None`. Postfix `?` unwraps `Some` or `Ok` and returns early for `None` or `Err` from a compatible function or handler.

### String literals

Strings store UTF-8. Escapes include `\n`, `\t`, `\0`, `\"`, and `\\`. Interpolate a value with `${expression}`, as in `"Hello, ${name}"`. Use the string or binary API's documented length units for byte offsets, code points, and slices.

## Macros

```cer
-define(answer, 42).
-define(trace(value), {??value, value}).

main(): {i64, {String, i64}} ->
    {?answer, ?trace(20 + 22)}.
```

A top-level `-define(...).` makes a macro available from the declaration onward. Parameterized forms resolve by arity. Substitution preserves the argument's grouping. If the body references an argument twice, the resulting expression can evaluate it twice. `??parameter` stringifies the argument's source tokens, excluding comments. Prefix `?NAME` expands a macro, while postfix `value?` propagates an error.

### System macros

| Form | Result |
| --- | --- |
| `?LINE` | Source line of the expansion, starting at 1 |
| `?FUNC_NAME`, `?FUNC_ARITY` | Name and arity of the enclosing named function or handler |
| `?MODULE`, `?MODULE_STRING` | Module name as an atom or string |
| `?FILE` | Source filename, or `<stdin>` or `<eval>` |
| `?CASE`, `?IF` | Pattern or conditional expansion, including short-circuit behavior for `?IF` |

### Macro scope and cross-module macros

Declarations are local unless exported. Export a constant macro as `?MAX_RETRY` or a parameterized macro as `?LOG/1`. Expand from another module with `?common:MAX_RETRY` or `?common:LOG("ok")`.

### Conditional compilation

`-ifdef(NAME).` selects a branch when the macro name is defined. `-ifndef(NAME).` selects one when absent. Blocks can nest, with an optional `-else.` and a required `-endif.`. Definition presence counts even for a replacement value of `false`. The entire file is lexed, while only selected branches are parsed, expanded, linked, and checked. See the [macro example](../../examples/macros/main.cer).

## Branches and loops

### if and case

`if condition -> yes; _ -> no end` selects a branch by condition. `case input of pattern -> expression; _ -> fallback end` evaluates its input once and tries patterns in source order. The chosen branch supplies the expression's result. Branch types must agree in a value position.

### when guards

Attach `when condition` after a pattern. A guard reads the bindings of that pattern and runs after it matches. A false guard continues dispatch.

```cer
main(): i64 ->
    case [20, 22] of
        [a, b] when a > 0 -> a + b;
        _ -> 0
    end.
```

Use an unguarded fallback or enough unguarded patterns to cover all values.

### Pattern alternatives and whole-value binding

Use `1 | 2 | 3` to share a branch among patterns. All alternatives must introduce the same names with the same types. Use `user @ User { id, .. }` to retain the whole value while inspecting a field.

### Integer range patterns

Use `0..=5` for an inclusive interval. Use `0..5` to leave out the upper bound. Match the input's integer type. Bounds in a pattern are static, unlike an ordinary comparison. A range can also appear inside a subpattern, for example `Some(1..=5)`.

### Bracket sequence patterns

`[]` is empty. `[a, b]` requires length two. `[head | tail]` matches a nonempty sequence. Arrays and slices bind a `Slice<T>` remainder, vectors a `Vec<T>`, and linked lists a `List<T>`. A fixed length can help prove coverage. Nested patterns and repeated names refine the match.

### Linked list literals and patterns

Write `[20, 22]` in a `List<i64>` context, use `[head | tail]` to prepend, and match the same form to split a nonempty list. Immutable lists share their tails, and indexed traversal costs time proportional to the distance from the head. Use a vector when you need indexed updates.

### Composite patterns and repeated bindings

Tuple, struct, map, sequence, and variant patterns can nest. Map key requirements use `:=`, for example `#{'items' := [a, a]}`. Both positions named `a` must compare equal. An absent key or unequal repeated value makes the pattern fail. See the [composite patterns example](../../examples/data-structures/composite_patterns.cer).

### String, character, and binary patterns

`"ready"` matches the full string and `c'λ'` matches a scalar. Binary segments support arbitrary `1..=64`-bit integer bitfields within 8-bit byte-aligned boundaries (including sub-byte fields such as `<<fin:1, rsv:3, op:4>>` and `24/40/48/56`-bit integers), signedness (`unsigned`/`signed`), endianness (`big`/`little`/`native`), 32/64-bit IEEE-754 `float`, `/utf8`, `/utf16`, `/utf32`, and fixed or dynamic `:n/binary` sub-binaries. A final `rest/binary` captures the remainder, and any earlier unsigned bitfield or UTF scalar binding can size a later `/binary` segment.

```cer
main(): u64 ->
    frame = <<0xCAFE:16/big, 2:16/big, 10, 20>>,
    case frame of
        <<0xCAFE:16/big, n:16/big, body:n/binary>> -> len(body);
        _ -> 0
    end.
```

Short input and invalid UTF-8 can fail a match. See [binary segment tests](../../tests/stdlib/binary_segments_test.cer) for exact widths and forms.

### Variant payload patterns

Patterns can inspect payloads in `Some(pattern)`, `Ok(pattern)`, `Err(pattern)`, and `Type::Variant(pattern)`. For example, `Some({a, b})` destructures a tuple and `Ok(Point { x })` binds a record field. Use `None` or a payload-free variant by name. Several clauses can inspect the same tag, with an unguarded fallback for remaining payloads.

### Pattern binding and assignment

`{a, b} = {b, a}` evaluates the right side once, checks the whole pattern, and then updates bindings. An unsuccessful ordinary destructure raises a runtime error. The explicit form `Some(n) = value else return 0 end` exits from the failure arm before reaching later bindings. A failure arm can return, break, or continue in a valid control scope.

### Blocks, loops, and early returns

Use `while cond { stmt1, stmt2 }` for a condition-driven loop, `for x in items { stmt1, stmt2 }` for iteration, and `begin ... end` for a traditional semicolon block. Inside `while`, `for`, and `defer { ... }` blocks, separate statements with commas and omit any trailing separator before `}`. `return` exits the function or handler, `break` exits the loop, and `continue` advances it (without a trailing semicolon before `end`, as in `if done -> break end`). New block bindings are local.

### Dynamic strides, reverse loops, and failed bindings

Use `for n in start..=stop by step { ... }` with a signed stride for ascending or descending iteration. A stride pointing away from the bound yields zero iterations. A zero stride raises an error. `continue` still advances the loop. A failed binding arm reads the previous environment, so it can return an existing default.

### maybe conditional matching chains

```cer
value_or_zero(input: Option<i64>): i64 ->
    maybe
        Some(n) ?= input,
        n
    else
        None -> 0
    end.
```

Each `Pattern ?= Expr` extends the local chain on success. On failure it skips later steps and handles the unmatched value with `else`, or yields that value if no `else` is present. Success and failure must have one result type. Postfix `?` instead returns at the enclosing function or handler boundary.

## Types and collections

Use `[T; N]` for fixed arrays, `Slice<T>` for views, `Vec<T>` for growable indexed values, `List<T>` for linked sequences, and `Map<K, V>` for keyed values. Tuples use `{a, b}`. A map literal uses `#{key => value}`. Distinguish Type-directed `[]` from explicit `vec:new()` or `list:new()` when element inference needs context.

### Large structs, tuples, and fixed-array budgets

Inline dimensions and nested fields contribute to the value's layout limit. Native stack allocations have a separate per-function budget. Prefer a managed container or an explicit heap value for large or recursive structures. See [value layout limits](语义契约.md#value-layout-and-resource-budgets).

### Nine comprehension combinations

| Generator | Vector output | Map output | Binary output |
| --- | --- | --- | --- |
| Sequence | `[x \|\| x <- xs]` | `#{x => x \|\| x <- xs}` | `<<x \|\| x <- xs>>` |
| Map | `[v \|\| k := v <- m]` | `#{k => v \|\| k := v <- m}` | `<<v \|\| k := v <- m>>` |
| Binary | `[b \|\| <<b>> <= bin]` | `#{b => b \|\| <<b>> <= bin}` | `<<b \|\| <<b>> <= bin>>` |

The outer delimiters choose the result type. Binary generators accept either single bytes (`<<b>> <= bin`) or arbitrary byte-aligned multi-segment patterns (`<<tag:4, n:12/big, body:n/binary>> <= bin`, stopping cleanly when trailing bytes are shorter than one frame), and binary comprehension heads likewise support arbitrary byte-aligned bitfield and UTF segments (`<<lo:4, hi:4 || <<hi:4, lo:4>> <= raw>>`). A single pure, copyable generator without a filter can allow the compiler to optimize `len` of its result to the input length.

### Dynamic terms

`term` and `Term` represent dynamically shaped pure data in typed programs. The `term` module builds and inspects atoms, integers, binary data, tuples, lists, and maps. Use `term:term_to_binary` and `term:binary_to_term` for the supported [UCT encoding](Term二进制格式.md). Keep a typed struct or enum when a program knows its data schema ahead of time.

### Type aliases

Use `type Name = Underlying.` to name a type expression. Alias resolution uses the underlying type. Struct and enum declarations establish nominal identities.

### Integer widths

Signed and unsigned integers support 8, 16, 32, and 64 bits. Choose the smallest type whose range matches the contract and use explicit checked conversion when moving between widths. Bitwise operations respect the operand width and sign.

### Characters

Use `c'a'` or `c'λ'` for a Unicode scalar. `String` represents a sequence encoded in UTF-8 and `Binary` an uninterpreted byte sequence. Match a character with a character literal.

### Floating-point numbers

Use `f32` or `f64` with explicit context when precision matters. Exponent notation is supported. Values follow their IEEE-754 widths and operations. Use library functions for floating-point math and check the value type of a comparison or conversion.

### Constants and tuples

Declare a typed constant as `const LIMIT: u64 = 42.`. A tuple combines values by position and is written with braces. Tuple patterns bind the individual members. A named struct is better suited to data that needs named fields.

### Atoms

Atoms are interned names written with single quotes, such as `'ready'`. They work as tags, names, and matching keys. Dynamic interning uses a process-wide capacity, configured with `--max-atoms`. Use strings for unbounded text.

### Struct declaration, construction, and update

```cer
struct Point { x: i64, y: i64 }

main(): i64 ->
    old = Point { x: 20, y: 22 },
    moved = Point { x: 21, ..old },
    moved.x + moved.y.
```

Construction must initialize required fields. The update form builds a value from its base and replacements, respecting ownership. Match a subset of fields with an appropriate rest pattern.

### Generic enums and nominal specialization

`enum Lookup<T> { Missing, Found(T) }` can represent lookup outcomes. Construct or match `Lookup::Found(value)` in the required type context. `Lookup<i64>` and `Lookup<String>` specialize different nominal types.

### Recursive heap types

An explicitly recursive type can refer to `Heap<T>` rather than nesting its full value inline. Use `heap_new` to store a value and `heap_unbox` at the typed managed boundary. Heap handles follow runtime domain and layout rules.

## Functions, generics, and traits

Declare `name(args): Return -> body.`. Overloads can differ in arity. Multi-clause functions try source-ordered patterns. A generic declaration such as `identity<T>(value: T): T -> value.` specializes from concrete use. Traits support compile-time dispatch with declared methods and type constraints.

### Partial application, explicit captures, and pipelines

```cer
add(a: i64, b: i64): i64 -> a + b.

main(): i64 ->
    plus_two: Fn<i64, i64> = fn_ref(add, 2),
    40 |> plus_two().
```

`fn_ref(add, 2)` binds a leading argument. `fn (x: i64): i64 -> x * 2 end` is an anonymous function. Captures are explicit and by value, for example `fn[prefix: String = clone(label)](s: String): String -> "${prefix}${s}" end`. Clone an owned value when its outer scope also needs it.

### Advanced traits, defaults, and associated types

Define associated types with `type Item: Bound`, compose bounds with `A + B`, and inherit a supertrait with `trait Child: Parent { ... }`. Implementations can use default methods. A `where C: Decode<Item = Record>` constraint fixes the associated type at compile time. Dispatch is static.

### Inherent methods

An `impl Point { get(self): i64 -> self.x. }` block declares inherent methods. The receiver's nominal type and visible definitions determine method resolution. A call such as `point.get()` uses the receiver rules of that signature.

### Named and default arguments

Declare default parameters in a signature, such as `add(x: i64, y: i64 = 2): i64 -> x + y.`. Call `add(40)` or use a named value such as `add(40, y => 2)`. Evaluate arguments from left to right before arranging them in parameter order. Positionals precede named arguments. Resolution prefers a full arity match before a single candidate completed by defaults. Defaults belong to the declaring module and cannot capture caller locals or other parameters.

### Multi-clause and default argument examples

```cer
read(Some(n): Option<i64>): i64 -> n;
read(None: Option<i64>): i64 -> 0.

add(x: i64, y: i64 = 2): i64 -> x + y.

main(): i64 ->
    add(read(Some(40))).
```

The result is `42`. Use unguarded coverage for each required constructor and resolve arity and named arguments before executing the selected clause.

### try / catch / after exceptions and defer cleanup

Cel unifies **Erlang 4-part `try ... [of ...] [catch ...] [after ...] end`** and **lexical `defer`** into a single zero-registration-overhead static landing model.

#### 1. Four-part `try` syntax and static rules

`try Exprs [of Pat [when Guard] -> Body; ...] [catch Class:Reason[:Stack] [when Guard] -> Handler; ...] [after Cleanup] end` requires at least one of `catch` or `after`. Every `catch` clause must specify an explicit class pattern `ClassPat:ReasonPat[:StackVar]` (`'error' | 'exit' | 'throw'`, with optional `:StackVar` binding a `String` stacktrace on demand) or the sole bare wildcard shorthand `catch _ -> ...` (bare non-wildcard `catch 'badarith' ->` is rejected with `E_PARSE`). Bindings introduced inside `try` never leak; `of` mismatches (`'error':'try_clause'`) and faults inside `of` skip sibling `catch` straight to sibling `after`; faults inside `catch` skip remaining sibling `catch` arms and run sibling `after`.

#### 2. The `exception` module and throwing primitives

`exception:throw(reason: atom)` (or `throw(reason)`) raises `'throw':reason` (normalizing to `'error':'nocatch'` if uncaught at top level); `exception:raise(class: atom, reason: atom)` (or `raise(class, reason)`) raises `'error' | 'exit' | 'throw'`; `exception:stacktrace(): String` returns the formatted call stack.

#### 3. `defer` forms, right-to-left folding, and escape ban

`defer expr`, `defer { stmt1, stmt2 }`, and `defer begin stmt1, stmt2 end` fold right-to-left into nested `try ... after ... end`, running in strict LIFO order across normal returns (return value evaluated first), `return`, `?`, loop `break`/`continue`, and catchable runtime faults. `after` and `defer` bodies forbid escaping `return`, `?`, or outer-loop `break`/`continue`.

#### 4. Catchable local faults vs. untrappable system terminations

Arithmetic (`'error':'badarith'`), bounds (`'error':'bounds'`), pattern mismatch (`'badmatch'` / `'try_clause'` / `'case_clause'`), `assert`, `'badarg'`, `'system_limit'` (after unwinding `>= 1` call frame), `throw`/`raise`, and single-arg `process:exit_self(reason)` (`'exit':reason`) are catchable and run `after`/`defer`. External `process:exit(pid, 'kill')` (including 2-arg `exit(self(), 'kill')`) and `--memory-bytes` / `--timeout-ms` / `--output-bytes` aborts cannot be intercepted by `.cer` `catch`/`after`/`defer`. See the [effects contract](语义契约.md#evaluation-order-effects-and-suspension).

## Ownership and error propagation

Copyable values can be reused. A consuming operation moves an owned value. Use `clone(value)` where two owners need independent logical values. A read-only synchronous function can borrow, while a suspending function moves an owned argument into its frame. Propagate a matching `Option` or `Result` with postfix `?` or match it explicitly.

### Iteration and ownership modifiers

Iteration can copy elements that are copyable, borrow from a collection, or consume its elements, depending on the source and iteration form. A consumed value cannot be used again through its old binding. Review parameter and collection contracts when combining iteration with moves or suspension. See [cross-boundary ownership](语义契约.md#ownership-and-cross-boundary-values).

## Suspension and system I/O

A call to a timer, I/O operation, or actor wait can suspend. The compiler infers this effect through ordinary functions, handlers, branches, and function values. Actor initialization is limited to checked safe expressions. Use public modules such as `timer`, `fs`, `tcp`, `json`, and `term` for application code. The [primitive reference](../runtime-api/system-primitives.md) records the compiler-facing contracts behind those modules.

## Actors, messages, and replies

An actor declares instance state and typed message handlers. Use `spawn` for a typed actor reference, `send` for one-way dispatch, `call` to wait for a result, and `request` to obtain a `Ref` for later receipt. A normal turn commits its candidate state, including a normal business error value. A cancelled or faulted turn discards uncommitted state.

### Reply patterns and guards

`receive ref of pattern when condition -> value; _ -> fallback after timeout_ms -> on_timeout end` selects the reply by identity, then checks the payload. Guards run after their corresponding patterns match. A receive timeout leaves the caller free to await a late reply or invoke `cancel_request`. See [selective receive](Ref与选择性接收.md).

### Generic actors, selectors, and waiting for several replies

Instantiate a generic actor at a concrete type, then use its typed selector to establish the payload shape. `receive ref, Worker::Double of ... end` explicitly selects a handler when the compiler cannot infer it. `select(refs, timeout_ms)` or `wait_any(refs, timeout_ms)` returns a ready index so the program can perform the matching receive. `select(left(), right())` also supports selecting the first result of supported computations.

### Actor state versions and migration

`actor Counter version 2` declares the target version. Place `reserved` at the old slot for a removed field when preparing versions independently, and keep later member positions stable. A `code_change(1, old)` clause reads the old version and returns `Ok(State { ... })` or `Err(reason)`. A failed migration keeps the old state. Follow the [release workflow](../deployment/hot-update.md) for runtime switching.

### Actor dot calls and lifecycle

```cer
actor Counter {
    state { total: i64 = 0 }

    Add(n: i64) ->
        state.total += n.

    Get(): i64 -> state.total.
}

main(): i64 ->
    counter = spawn(Counter),
    send counter.Add(42),
    total = call counter.Get(),
    stop(counter, Counter),
    total.
```

`send counter.Add(42)` uses the same selector as `send(counter, Counter::Add(42))`. The call and request forms resolve through the actor type. Keep lifecycle operations inside a managed execution profile and use the [actor guide](../services/actor.md) for supervision.

### Common syntax errors and restrictions

Put the return type before the arrow. End a named function with a period. Give a pipeline stage a call shape even when it has no additional arguments. Use a compatible surrounding return type for `?`. Move or clone owned values according to the target signature. Use an explicit selector when a ref's origin is unavailable. Actor operations and general I/O require an eligible managed entry.

#### Explicit non-goals and idiomatic alternatives

General mutable borrows (`&mut T`), owned elements inside fixed-size arrays (`[String; N]`), const generics, and arbitrary compile-time function evaluation (`const fn`) are intentionally omitted to keep ownership and compilation predictable; use Actor state or ETS tables, `Vec<T>` / tuples / structs, `Slice<T>` / `Binary`, and `persistent_term` instead.

### Formal grammar (EBNF)

Run `cel grammar --ebnf`, `cel grammar --json`, or `cel grammar --textmate` to export the canonical EBNF productions (including `try_expr`, `catch_clause`, `after_clause`, and `defer_stmt`) and editor grammars synced directly with `celc-lexer`.

### Format source files

```sh
cel fmt example.cer
cel fmt example.cer --check
```

The first command prints formatted source. Check mode returns a nonzero status if the file differs. The formatter preserves comments, literals, and lexical boundaries.
