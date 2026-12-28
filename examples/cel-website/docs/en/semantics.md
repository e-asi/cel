# .cer semantic contract

The [language reference](语言参考.md) covers the syntax. This article describes source semantics and the boundaries shared by [execution backends](../architecture/执行器共同约束与后端契约.md).

## Source files and expressions

Source files are UTF-8. Put the optional module declaration, exports, and macro directives before types, constants, functions, and actors. The file loader can derive the module name from the filename. Export functions by name and arity and export types by name. Discovery and name-based linking are separate stages.

```cer
module example.
export [next/1, State].

enum State { Ready, Running(i64) }

next(value: State): State ->
    case value of
        State::Ready -> State::Running(1);
        State::Running(n) -> State::Running(n + 1)
    end.

main(): i64 ->
    case next(State::Ready) of
        State::Ready -> 0;
        State::Running(n) -> n
    end.
```

`cel run example.cer --json` returns `1`. An arrow body joins expressions with commas and returns its final value. Multi-clause declarations join alternatives with semicolons and end with a period. A block can use `begin ... end` or a supported brace form. Interactive periods also terminate Shell submissions.

### Operator precedence

From highest to lowest, use parentheses to override this grouping.

| Group | Operators |
| --- | --- |
| Postfix | Call, field, index, slice, `?` |
| Prefix | Unary `-`, `not`, `bnot`, `&`, `await` |
| Checked conversion | `as?` |
| Multiplicative | `*`, `/`, `%`, `band` |
| Additive | `+`, `-`, `bor`, `bxor`, `bsl`, `bsr` |
| Pipeline | `\|>` sends the value to the first argument |
| Ordering | `<`, `<=`, `>`, `>=` |
| Equality | `==`, `!=`, `=:=`, `=/=` |
| Short-circuit Boolean | `andalso`, then `orelse` |
| Coalescing | `??`, right-associative |
| Assignment | `=` and compound assignments, right-associative in the parser subject to assignment rules |

`as?` returns `None` when an integer is outside the target range. `?.` propagates optional access and can be followed by `??`. Postfix `?` can exit early at the current function or handler boundary. See [checked conversion and propagation](语言参考.md#checked-conversion-optional-chaining-and-propagation).

## Bindings, types, and patterns

- A first assignment creates a binding if no visible binding exists. Later writes preserve its type. Evaluate the right side before binding the name. Block locals leave scope at the end of the block.
- Annotations, parameters, and return types supply literal context. Empty collections, `None`, and generic calls sometimes need annotations. Integers keep their checked width and sign.
- A bracket literal uses fixed-array inference without list context. `[head \| tail]` explicitly constructs a list. Arrays use zero-based indices and half-open slices. Tuples have positions. Structs and enums have nominal identity and can be specialized by concrete type arguments.
- Check clauses, `case`, and `receive` top to bottom. Evaluate the subject once. A successful pattern introduces bindings for its guard. Guard failure allows the next clause. Required unguarded coverage or an explicit fallback completes the match.
- `String` is UTF-8, `Binary` is bytes, and `char` is a Unicode scalar. Binary segments support arbitrary `1..=64`-bit integer bitfields within 8-bit byte-aligned boundaries (`signed`/`unsigned`, `big`/`little`/`native`), 32/64-bit floats, UTF-8/UTF-16/UTF-32 scalars, and fixed or dynamic sub-binary slices.
- Generics and traits are statically specialized. Associated type bounds and equality constraints participate in resolution. Recursive values can use `Heap<T>`. `fn_ref` and explicitly capturing closures yield typed `Fn` values. Named and default arguments resolve to the target parameter list.

## Ownership and cross-boundary values

Copyable values can be reused. Owned strings, binaries, collections, and aggregates move into consuming positions. Use `clone(value)` to retain an independent logical value. Read-only synchronous functions and built-ins can infer read borrows. A suspending function moves owned arguments into its frame. Moving a field prevents reading the containing value through another path that includes it.

Messages carry logical typed values. Wire exchange uses a schema and a codec, while handles stay within their owning domain. See [actor data ownership](Actor数据所有权与回收.md).

## Evaluation order, effects, and suspension

Evaluate function arguments, aggregate components, and effectful subexpressions in source order. A map evaluates each key before its value. Short-circuit operators skip their right side when appropriate. Nested writes evaluate the target index once and reject conflicting access to the same root.

| Operation | Effect |
| --- | --- |
| `Some(x)?` or `Ok(x)?` | Continue with the payload. |
| `None?` or `Err(e)?` | Return from the current function or handler with a compatible family and error type. |
| I/O, timer, or reply wait | Infer suspension through the call chain, including branches, comprehensions, and function values. Keep live values and resume location. |
| Business `Err` from a handler | Finish normally and follow normal state commit rules. |
| `try ... of ... catch ... after ... end` and `defer` | Full Erlang 4-part `try` semantics with `defer` normalized to nested `try ... after`: normal return, `return`, `?`, loop `break`/`continue`, and all catchable local faults (`'badarith'`, `'bounds'`, `'badmatch'`, `'try_clause'`, `'case_clause'`, `'assert'`, `'badarg'`, `'system_limit'` after unwinding `>= 1` frame, `throw`, `raise`, single-arg `process:exit_self`) run `after`/`defer` in strict LIFO order; uncaught faults discard the Actor turn's uncommitted state (`'throw'` normalizes to `'error':'nocatch'`). |
| Untrappable kill and hard quota aborts | External `process:exit(pid, 'kill')` (including 2-arg `process:exit(self(), 'kill')`) and `--memory-bytes` / `--timeout-ms` / `--output-bytes` aborts bypass `.cer` `catch`/`after`/`defer`, closing managed kernel resources directly. |

Actor initialization uses the permitted safe effects. General suspension, I/O, and opaque indirect calls are restricted there.

## Value layout and resource budgets

`--memory-bytes`, `--max-depth`, `--timeout-ms`, and `--output-bytes` govern managed execution. Layout and encoding have independent limits. Relevant execution errors include `E_MEMORY`, `E_DEPTH`, `E_DEADLINE`, `E_OUTPUT`, and `E_CANCELLED`.

| Setting | Default |
| --- | --- |
| `CEL_MAX_INLINE_BYTES` | 1 MiB |
| `CEL_MAX_NATIVE_STACK_BYTES` | 256 KiB of explicit LLVM stack objects per function |
| `CEL_MAX_HEAP_BYTES`, `CEL_MAX_CONTAINER_ITEMS` | Implementation limits |
| `CEL_MAX_TYPE_DEPTH`, `CEL_MAX_SPECIALIZATIONS` | 256 and 16384 |
| `CEL_MAX_WIRE_BYTES`, `CEL_MAX_WIRE_DESCRIPTOR_BYTES` | 64 MiB and 4 MiB |
| `CEL_MAX_WIRE_NODES` | Default AST node budget |
| `CEL_MAX_CODEC_BYTES` | 64 MiB for applicable codecs |

The layout configuration is fixed on first use. Rust hosts can set it before initialization. Protocol lengths and caller-supplied limits also apply. See [CLI runtime options](../guide/cli.md#common-runtime-options) and the [layout implementation](../../src/celc-parser/src/value_limits.rs).

### Per-call memory model (arena cumulative allocation)

Within a single synchronous VM invocation, managed heap buffers grow inside the invocation arena bounded by `--memory-bytes`, while stackless C1M Actor turns reclaim transient per-turn allocations via watermark compaction at suspension points.

### Complexity comparison with Erlang equivalents

`Binary` slicing (`binary_slice` and `rest/binary`), `clone(bin)`, and exclusive tail appends are O(1) or amortized O(1); `Vec<T>` indexing is O(1); `List<T>` prepending `[h | t]` is O(1) while length/indexing is O(N).
