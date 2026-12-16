# Quantinuum QIR Reference

Quantinuum Helios and beyond support [QIR](https://www.qir-alliance.org/)
[Adaptive Profile](https://github.com/qir-alliance/qir-spec/blob/2.1/specification/profiles/Adaptive_Profile.md)
and [Labeled Output Schema](https://github.com/qir-alliance/qir-spec/blob/2.1/specification/output_schemas/Labeled.md).

We document Quantinuum-specific QIS, runtime and platform functions here.

## QIR 1.0 and QIR 2.0 Pointer Forms

We accept both:

- QIR 1.0 typed pointers (for example, `%Qubit*`, `%Result*`)
- QIR 2.0 opaque pointers (`ptr`)

Function names and semantics are identical across versions; only pointer spelling changes.

Example equivalent declarations:

```llvm
; QIR 1.0
declare void @__quantum__qis__rz__body(double, %Qubit*)
declare void @__quantum__qis__mz__body(%Qubit*, %Result* writeonly)
declare i1 @__quantum__rt__read_result(%Result* readonly)
```

```llvm
; QIR 2.0
declare void @__quantum__qis__rz__body(double, ptr)
declare void @__quantum__qis__mz__body(ptr, ptr writeonly)
declare i1 @__quantum__rt__read_result(ptr readonly)
```

## Quantum Instruction Set

### Native Gate Set

```llvm
declare void @__quantum__qis__rxy__body(double, double, %Qubit*)
declare void @__quantum__qis__rz__body(double, %Qubit*)
declare void @__quantum__qis__rzz__body(double, %Qubit*, %Qubit*)

declare void @__quantum__qis__mz__body(%Qubit*, %Result* writeonly)
declare void @__quantum__qis__reset__body(%Qubit*)
```

### QIR de facto Gate Set

These gates are decomposed into native gates during compilation.

```llvm
declare void @__quantum__qis__ccx__body(%Qubit*, %Qubit*, %Qubit*)
declare void @__quantum__qis__cx__body(%Qubit*, %Qubit*)
declare void @__quantum__qis__cz__body(%Qubit*, %Qubit*)
declare void @__quantum__qis__h__body(%Qubit*)
declare void @__quantum__qis__rx__body(double, %Qubit*)
declare void @__quantum__qis__ry__body(double, %Qubit*)
declare void @__quantum__qis__s__body(%Qubit*)
declare void @__quantum__qis__s__adj(%Qubit*)
declare void @__quantum__qis__t__body(%Qubit*)
declare void @__quantum__qis__t__adj(%Qubit*)
declare void @__quantum__qis__x__body(%Qubit*)
declare void @__quantum__qis__y__body(%Qubit*)
declare void @__quantum__qis__z__body(%Qubit*)
declare void @__quantum__qis__mresetz__body(%Qubit*, %Result* writeonly)

; Synonym for __quantum__qis__mz__body
declare void @__quantum__qis__m__body(%Qubit*, %Result* writeonly)
; Synonym for __quantum__qis__cx__body
declare void @__quantum__qis__cnot__body(%Qubit*, %Qubit*)
```

#### Decompositions

We show decompositions to the native gate set in a concise syntax.

| QIR (prefixed by `__quantum__qis__`)   | Decomposition to QIR native gates  |
|----------------------------------------|------------------------------------|
| `ccx__body(%Qubit*, %Qubit*, %Qubit*)` | See [below](#toffoli-gate-ccx)     |
| `cx__body(%Qubit*, %Qubit*)`           | See [below](#controlled-x-gate-cx) |
| `cz__body(%Qubit*, %Qubit*)`           | See [below](#controlled-z-gate-cz) |
| `h__body(%Qubit* %q)`                  | `rxy(π/2, -π/2, %q); rz(π, %q)`    |
| `rx__body(double %theta, %Qubit* %q)`  | `rxy(%theta, 0, %q)`               |
| `ry__body(double %theta, %Qubit* %q)`  | `rxy(%theta, π/2, %q)`             |
| `s__body(%Qubit* %q)`                  | `rz(π/2, %q)`                      |
| `s__adj(%Qubit* %q)`                   | `rz(-π/2, %q)`                     |
| `t__body(%Qubit* %q)`                  | `rz(π/4, %q)`                      |
| `t__adj(%Qubit* %q)`                   | `rz(-π/4, %q)`                     |
| `x__body(%Qubit* %q)`                  | `rxy(π, 0, %q)`                    |
| `y__body(%Qubit* %q)`                  | `rxy(π, π/2, %q)`                  |
| `z__body(%Qubit* %q)`                  | `rz(π, %q)`                        |
| `mresetz__body(%Qubit* %q, %result)`   | `mz(%q, %result); reset(%q)`       |

##### Controlled Z gate (CZ)

`__quantum__qis__cz__body(%Qubit* %control, %Qubit* %target)` is decomposed to

```llvm
rzz(π/2, %control, %target);
rz(-π/2, %target);
rz(-π/2, %control);
```

##### Controlled X gate (CX)

`__quantum__qis__cx__body(%Qubit* %control, %Qubit* %target)` is decomposed to

```llvm
rxy(-π/2, π/2, %target);
rzz(π/2, %control, %target);
rz(-π/2, %control);
rxy(π/2, π, %target);
rz(-π/2, %target);
```

##### Toffoli gate (CCX)

`__quantum__qis__ccx__body(%Qubit* %control1, %Qubit* %control2, %Qubit* %target)` is decomposed to

```llvm
rxy(π, -π/2, %target);
rzz(π/2, %control2, %target);
rxy(π/4, π/2, %target);
rzz(π/2, %control1, %target);
rxy(π/4, 0, %target);
rzz(π/2, %control2, %target);
rxy(π/4, -π/2, %target);
rzz(π/2, %control1, %target);
rxy(π, π/4, %control1);
rxy(-3π/4, π, %target);
rzz(π/4, %control1, %control2);
rz(π, %target);
rxy(π, -π/4, %control1);
rz(-3π/4, %control2);
rz(π/4, %control1);
```

### Leaked Measurement

```llvm
declare i64 @__quantum__qis__mz_leaked__body(%Qubit*)
```

`__quantum__qis__mz_leaked__body(%Qubit*)` performs a Z-basis measurement and
returns an `i64` directly:

- `0` for `|0>`
- `1` for `|1>`
- `2` for leaked

Unlike `mz`, it does not consume a `%Result*` slot and can be paired directly
with `__quantum__rt__int_record_output`.

### Barrier Instructions

Fixed-arity barrier intrinsics for synchronization:

```llvm
declare void @__quantum__qis__barrier1__body(%Qubit*)
declare void @__quantum__qis__barrier2__body(%Qubit*, %Qubit*)
declare void @__quantum__qis__barrier3__body(%Qubit*, %Qubit*, %Qubit*)
; ... up to an implementation-defined maximum arity
```

where:

`@__quantum__qis__barrier<n>__body(...)` is a barrier over exactly the `n` qubits passed as arguments.

## Runtime Functions

See QIR [Adaptive Profile: §Runtime Functions](https://github.com/qir-alliance/qir-spec/blob/2.1/specification/profiles/Adaptive_Profile.md#runtime-functions)
and [Labeled Output Schema: §Output Recording Functions](https://github.com/qir-alliance/qir-spec/blob/2.1/specification/output_schemas/Labeled.md#output-recording-functions)
for more details.

```llvm
declare void @__quantum__rt__initialize(i8*)
declare i1 @__quantum__rt__read_result(%Result* readonly)

; Output Recording Functions
declare void @__quantum__rt__tuple_record_output(i64, i8*)
declare void @__quantum__rt__array_record_output(i64, i8*)
declare void @__quantum__rt__result_record_output(%Result*, i8*)
declare void @__quantum__rt__bool_record_output(i1, i8*)
declare void @__quantum__rt__int_record_output(i64, i8*)
declare void @__quantum__rt__double_record_output(double, i8*)
```

### Static Results

Static result IDs must be in `[0, required_num_results)`. Encode them as `inttoptr (i64 N to ptr)` or use `null` for zero.

With `arrays=true`, static result IDs may be loaded from arrays, extracted from aggregates, or selected using `select` or `phi`. Pass the result ID itself, not the address of the array element. Helpers may receive static result IDs without enabling arrays.

Initialize each result with a measurement or a classical write on every control-flow path leading to a read or output.

### Writable Results

The [Writable Measurement Results extension](https://github.com/qir-alliance/qir-spec/blob/b1dd5bef0c4e0a6b987c86e67291ca9848b2ae7c/specification/profiles/Adaptive_Profile.md#bullet-12-writable-measurement-results)
lets a program initialize or overwrite a result with a classical Boolean.
Include `!{i32 1, !"writable_results", i1 true}` in `!llvm.module.flags` to use
the following call. Omitting the flag or setting it to `i1 false` disables writes.

```llvm
declare void @__quantum__rt__write_result(i1 %value, ptr %result_id)
```

Pass the result ID or allocated handle as the second argument. For an array,
load the element first. Static ID bounds and the `arrays` and
`dynamic_result_management` requirements still apply.

Reads and outputs use the last value written or measured on the executed path.
Overwriting an unread measurement releases its future without waiting for it.
For example, [this conditional measurement](tests/data/writable_conditional.ll)
writes a default before the branch so the result is defined even when the
measurement is skipped.

### Dynamic Allocation and Arrays

`qir-qis` accepts the optional Adaptive Profile capability flags:

- `"dynamic_qubit_management"`
- `"dynamic_result_management"`
- `"arrays"`

See the [QIR arrays and dynamic allocation specification](https://github.com/qir-alliance/qir-spec/blob/2.1/specification/Memory_Management.md) for capability requirements and runtime semantics.

When enabled, the following QIR runtime APIs are accepted and lowered by the compiler:

```llvm
declare ptr @__quantum__rt__qubit_allocate(ptr %out_err)
declare void @__quantum__rt__qubit_release(ptr %qubit)
declare ptr @__quantum__rt__result_allocate(ptr %out_err)
declare void @__quantum__rt__result_release(ptr %result)

declare void @__quantum__rt__qubit_array_allocate(i64 %N, ptr %array, ptr %out_err)
declare void @__quantum__rt__qubit_array_release(i64 %N, ptr %array)
declare void @__quantum__rt__result_array_allocate(i64 %N, ptr %array, ptr %out_err)
declare void @__quantum__rt__result_array_release(i64 %N, ptr %array)
declare void @__quantum__rt__result_array_record_output(i64 %N, ptr %result_array, ptr %tag)
```

Result-array output supports static and dynamically allocated results. Dynamic result allocation is supported in successor blocks, branches, loops, and IR-defined helpers. Output recording and initialization calls are restricted to the entry point.

Support boundary:

- Only fixed-size classical array buffers are supported; pointer-returning helpers remain unsupported.
- Dynamic results and entries requiring more than 256 invocation-local result slots require downstream `heap_alloc(i64) -> ptr` (null on allocation failure) and `heap_free(ptr) -> void`. Input QIR cannot declare or define these reserved symbols.
- Null-tag scalar output uses `result_<ID>` for constant static IDs, `result_static` for computed static IDs, or `result_dynamic` for dynamic results.
- Result tags must resolve to private/internal constant `[N x i8]` global strings through zero-offset views. Label limits are 243 UTF-8 bytes for scalar results and 237 for result arrays.
- `__quantum__rt__result_array_record_output` currently requires an array length that fits in `i32` for the downstream `print_bool_arr(...)` ABI.

## Platform Utilities

These QIR functions provide additional runtime capabilities.

### Random Number Generation

```llvm
; Create a new random number generator using a `seed`.
declare void @___random_seed(i64 %seed)
; Generate a random 32-bit signed integer.
declare i32 @___random_int()
; Generate a random floating point value in the range [0,1).
declare double @___random_float()
; Generate a random 32-bit integer in the range [0, `bound`).
declare i32 @___random_int_bounded(i32 %bound)
; Advance or backtrack the RNG state by `delta` steps
declare void @___random_advance(i64 %delta)
```

### Current Shot

```llvm
declare i64 @___get_current_shot()
```
