---
title: MIR reference
description: Onda's backend-neutral executable representation, validation, optimization, and backend contract.
permalink: /docs/mir/
section: reference
eyebrow: Compiler reference
---

# Onda MIR

Onda MIR is the backend-neutral executable representation shared by native LLVM codegen and
WebAssembly codegen. It is a core compiler boundary, not a Web-specific translation format.
For the crate map and optimization ownership, see
[compiler architecture](architecture.md#compilation-pipeline).

The production pipeline is:

```text
source
  -> parser AST
  -> semantic analysis and source-level rewrites
  -> fully specialized TypedProgram
  -> MIR construction and backend-neutral validation
  -> MIR canonicalization and optimization
  -> backend legalization
  -> MIR-native LLVM JIT/AOT or Binaryen/WebAssembly lowering
```

## Boundary

MIR begins after all source-language decisions have been made. A valid MIR program has:

- no namespaces, imports, generics, overload sets, graphs, or proc surface syntax
- no implicit declarations or implicit storage classes
- no name-based symbol resolution
- no named/default argument binding
- no unresolved numeric literal types or implicit casts
- no backend-recognized sentinel calls
- explicit left-to-right evaluation order and side effects
- explicit bounds behavior for every indexed operation
- explicit init, process, and event entry points
- symbolic host resources rather than native pointers or WebAssembly offsets

The `interface.latency_samples` field carries the entry program’s declared processing delay
in host samples as a `u32`. Both backends expose this value in processor metadata.

Debug names remain in MIR for dumps and diagnostics, but IDs determine identity.

MIR does not contain LLVM types, LLVM intrinsics, WebAssembly opcodes, ABI pointer widths, target
alignment, or linker policy. Those belong below the MIR boundary.

Source literals and contextual constants have already specialized before MIR construction. Every
MIR scalar operation therefore has one concrete width. With strict codegen, each operation rounds
at that width. An explicit cast changes the width, and explicit `fma` rounds once. Backend
floating-point options can permit changes to evaluation order, rounding, and signed zero. See the
[LLVM and Binaryen policies](architecture.md#optimization-boundaries).

Integer `add`, `subtract`, and `multiply` wrap at their declared width. Shift counts are masked to
that width. Signed division and remainder fail on zero. `MIN / -1` wraps to `MIN`, and `MIN % -1`
is zero. In strict arithmetic, floating-point equality is ordered, `!=` is true for NaN, and
relational comparisons are false for NaN. Float-to-integer casts saturate to the destination range
and convert NaN to zero.

## Form

Onda MIR is typed, structured, non-SSA, and in administrative normal form.

"Structured" means control flow remains nested `if` and `loop` regions. This maps directly to
WebAssembly and preserves the structure already guaranteed by the Onda language. LLVM lowering can
emit ordinary blocks and allocas; LLVM's promotion passes recover SSA form.

"Administrative normal form" means complex expressions are linearized into typed locals. Calls and
other side effects are statements, not nested expression nodes. This makes source evaluation order
part of MIR rather than a backend convention.

Source `&&` and `||` are lowered to structured control flow before MIR. They are not ordinary binary
operations because their right-hand sides are conditionally evaluated.

For example, source shaped like:

```onda
out1 = f(x) + g(y)
```

is conceptually represented as:

```text
%0 = call f(x)
%1 = call g(y)
%2 = add %0, %1
output.store out1, frame, %2
```

This is deliberately not SSA. Existing mutable locals and state remain explicit places, and later
passes may promote or fold them without changing the semantic contract.

## Program model

`onda_mir::Program` owns deterministic vectors of:

- source files and source spans
- logical types and nominal struct layouts
- the host-facing input/output/parameter/buffer/event interface
- persistent state and instance scratch state
- immutable constant data
- functions
- init and process entry points

MIR schema version 9 carries a recursive message schema alongside flattened event/delegate
parameters. One scalar or primitive tensor represents each leaf, independent of array extent.
Struct slices retain one explicit logical `i32` length followed by read-only leaf slices; fixed
shapes remain checked contracts. Both backends use the compiler-free ABI payload planner for
host layout, preparation, and publication. The processor ABI is version 7.

Enum values lower to ordinary `i32` executable types. Parameters, control outputs, and scalar leaves of recursive
message schemas retain optional `enumeration` metadata with the qualified type name and ordered
member names/labels. Validation checks that enum storage, bounds, and members agree. Enum state
scalars and arrays retain the derived integer invariant so snapshot restoration preserves validity.

Events name their handler function directly. Functions have one of four capability roles: init,
process, event, or user function. Each function also carries backend-neutral origin and inline
attributes. Top-level source defs and their specializations use `auto`. Authored proc-local defs use
`prefer`, which requests `alwaysinline` on LLVM and leaves the decision to Binaryen's cost model.
Lowering requests `always` for generated processor entry and dispatch functions, including event
bodies, delegate dispatchers, and synchronous `when` handlers. Only shared top-level task resume
functions request `never`. Reset inlines the program-counter store.
Backends use these attributes for direct calls. Host event entry points and delegate publication
retain their processor ABI.

Types are logical. An array has an element type and length, but MIR does not decide its byte offset.
A buffer has an element type, channel constraint, and access mode, but MIR does not represent its
host pointer. This keeps the program valid for both 32-bit WebAssembly and native targets.

State is split into three persistence classes:

- `Snapshot`: persistent state that participates in snapshot and restore, including compiler-owned
  entries whose explicit MIR provenance marks them non-authored
- `InstanceScratch`: compiler-managed caches and transient per-instance data
- `ControlMirror`: dedicated physical storage named by exactly one control-output descriptor

Snapshot state can be marked `pinned`, which keeps its live value across default initialization.
Compiler-generated task continuation frames are pinned snapshot state, so suspension state survives
default initialization and remains portable through snapshot/restore without requiring a public
task value in MIR.

Host buffer bindings should remain symbolic resources or instance scratch, not become persistent
pointer-sized state. This removes host pointer width from the portable state contract.

Fresh instances receive zeroed state storage before the MIR `init` entry first runs. Both later
initialization modes execute against the existing image. Full initialization runs declaration
initializers for every slot; default initialization skips guarded pinned declarations so those slots
survive unless init explicitly changes them. Dynamic and nonzero initialization remains explicit in
`init`. Full initialization preclears non-pinned storage, while pinned storage is initialized
entirely by MIR. The optimizer guards zero-before-write initialization of non-pinned state so it
runs only in default mode; the same writes would be redundant after that preclear. Explicit writes
to pinned state remain active in both modes. A
control output identifies its mirror with a `StateId`;
names are diagnostic and never participate in storage resolution. Control-mirror places are readable
but not directly writable. Only `ControlOutputStore` in the process entry may mutate them, preventing
init, event, or user functions from bypassing the host-visible control-output operation.

Snapshots use a packed little-endian logical layout containing only `Snapshot` slots, in
deterministic MIR state order, with no target ABI padding. Control-output mirrors and
`InstanceScratch` slots are omitted. Restore performs full initialization in place and then overlays
the packed persistent slots, so transient caches cannot leak across restore and the snapshot
contract is independent of a backend's native alignment and byte-order choices.

Every state slot carries an explicit `authored` flag from semantic lowering; backends preserve it
rather than interpreting state names. Reflection can therefore omit compiler-owned task entries
without weakening the physical snapshot contract or hiding similarly named user state.

AOT sidecar snapshots serialize each scalar element independently in little-endian byte
order: floats use their IEEE-754 bits, signed integers use two's-complement bits, and booleans are
one byte containing `0` or `1`. The persistent-state manifest records the element size, packed
snapshot offset, target-layout physical offset, and byte size of every included segment. An AOT
host performs full initialization before decoding and overlaying the manifest's persistent
segments. The processor descriptor carries this manifest and the explicit `little_endian` /
`post_init_physical_state_image` contract.

## Operations

Scalar calculations use explicit unary, binary, comparison, cast, and intrinsic rvalues. Memory and
host interaction use explicit operations:

- loads and stores through typed places
- input and current-frame audio-output loads, plus audio/control output stores
- interface-buffer and function-buffer-reference load/store and metadata queries; `buffer_samples`
  and `buffer_param_samples` report per-channel lengths, and scalar multiplication by the channel
  count implements source-level buffer `.len()`
- immutable constant-data loads
- checked slice construction, indexed load/store, length, fill, and defined overlap handling
- direct calls with already-bound arguments
- structured `if`, `loop`, `break`, `continue`, and return

Indexed operations carry `Clamp`, `Checked`, or `Unchecked` bounds behavior. A backend never infers
safety semantics from a function name. Runtime and raw-processor ABI validation guarantee that
every bound external buffer has positive dimensions, so backends implement external-buffer Clamp
without a redundant empty-range branch. Empty slices remain valid values, but indexed access to one
fails because there is no element to clamp to.

`normalize_index` applies those rules to a scalar index and a runtime logical length. Aggregate
views use it before constructing their flattened leaf windows.

`make_slice` applies its bounds mode to the complete `(start, len)` range. Clamp normalizes the start
to `0..=source_len`, negative lengths to zero, and the length to the remaining range. `Checked`
rejects an invalid component. Unchecked requires the producer to prove the complete range. Empty
slices are valid, including a one-past-end empty view, but every indexed operation on an empty
slice fails because there is no element to clamp to.

A scalar place can supply a singleton slice. This lets branch-selected aggregate scalar fields
retain storage identity using the same descriptor operations as array fields.

`SliceElement` is only a scalar-reference argument. Fixed-array subreferences use `ArrayWindow` for
a fixed-array place or `SliceWindow` for a slice descriptor. The required window length comes from
the callee parameter. `SliceWindow` additionally requires unit stride; checked modes fail rather
than reinterpret a non-contiguous descriptor.
Source struct helpers use scalar references and slice descriptors for tensor leaves, so their
fixed-array fields can remain strided. A fixed source shape becomes an explicit fixed-length view
at helper entry. Bounds proofs use that stable descriptor length without treating its mutable
contents as invariant. Owned fixed-data result references still use caller-provided fixed storage.

Slice copy is memmove-safe for contiguous or equal-stride overlap. Overlapping unequal-stride views
fail deterministically; MIR does not imply an unrepresented realtime scratch allocation.
`SliceCopy` contains an ordered `copies` list of destination/source descriptor pairs. All overlap
checks required by the group's `preflight` mode complete before its first write. A trusted producer
may use `proven_unnecessary` only when every pair is disjoint or has equal source and destination
strides; backends then omit those checks. Each pair copies the fitting prefix in list order and
preserves the destination tail. This gives structured copies one failure boundary across their
canonical leaves. Cross-pair snapshot semantics require the producer to prove that different leaves
cannot alias or to capture their contents before the group.

Math intrinsics express Onda semantics, not a target implementation. LLVM may map an intrinsic to
LLVM IR or libm; WebAssembly may map it to a native instruction or an Onda-supplied math function.
The compiler-generated `range_clamp(value, min, max)` intrinsic evaluates its three operands once,
preserves their scalar type, clamps to the inclusive bounds, and maps a floating NaN to `min`.
`range_wrap(value, min, max)` is the corresponding integer-only operation. It computes exact
inclusive modular normalization for `i32` and `i64`, including the complete signed domain, without
overflow in an intermediate operation.
In particular, `fma` requires one correctly rounded product-plus-add operation: a backend must not
replace it with separately rounded multiply and add instructions. Because core WebAssembly has no
scalar FMA or transcendental instructions, the Binaryen backend links the required pure-Wasm
helper closure into the generated module and then optimizes the combined program. This is target
legalization below MIR: it introduces no host import and does not weaken f32/f64 semantics.

## Scheduling

The MIR producer, rather than each backend, owns Onda scheduling semantics:

- block-pre, sample, and block-post ordering
- process invocation and block-boundary behavior
- logical frame iteration
- top-level and proc oversampling
- proc-array active-slot block hooks
- event execution order
- parameter clamping and update hooks

The process MIR therefore describes the canonical process loop. Backends translate that loop; they
do not independently recreate it from `TypedProgram` regions. The current schema's process entry has
exactly three ordered `i32` value parameters: `(start_frame, frames, flags)`. BEGIN gates block-pre,
END gates block-post, and the sample loop runs local frames `[0, frames)`. `process_frame(offset)`
is the only operation that can produce an audio-I/O frame. It fails unless `0 <= offset < frames`,
then yields `start_frame + offset` against full-block base pointers. Structured dataflow validation
requires a reaching `process_frame` definition to dominate every audio load/store frame use and
rejects any path on which that local is unassigned or overwritten.

Each base-rate sample is also an explicit output transaction: all audio outputs begin as zero-valued
locals, sample code mutates those locals, and MIR commits every output exactly once at the end of the
sample. This preserves unwritten-output semantics while exposing a register/SSA-friendly store
frontier to LLVM, Binaryen, and future backends.

The ABI validates `0 <= start_frame <= block_size`, `0 <= frames <= block_size - start_frame`, and
rejects flag bits other than BEGIN and END. The flags are independent scheduling events: they do not
imply particular positions, and the ABI maintains no continuity cursor. Zero-frame calls are valid,
including at `start_frame = block_size`; their gated block hooks still run. A host may submit a full
block in one call or preserve state across any legal segmentation. The reference AudioWorklet keeps
a host-side compile-block cursor and emits BEGIN/END only at the boundaries it schedules, allowing
Web Audio render quanta to differ from `CompileConfig::block_size`.

This is essential for numerical equivalence between LLVM and WebAssembly.

## Validation

Every MIR program is validated before optimization and after every backend-neutral pass pipeline.
The validator checks
schema/config validity, ID integrity, entry-point roles, call/result arity and types, argument
passing modes and types, assignment and store types, resource references, source references,
one-to-one init/process/event ownership, canonical entry signatures, function-kind resource
capabilities, canonical checked audio frames, return arity and types, boolean branch conditions,
integer indices, writable places, projection validity, resource access modes, intrinsic domains and
arity, structured loop control, reachable fallthrough from result-bearing functions, structured
definite assignment, process-frame dominance, finite ordered numeric interface ranges containing
their defaults, name uniqueness within each host interface kind (buffers and buffer arrays
share one binding namespace), explicit one-to-one control mirrors, complete checked
slice/window contracts, fixed-array and aggregate signed-i32 size limits, recursive aggregate
rejection, function local resource limits, constant-data element-count and
logical-byte-size limits, and acyclic realtime call graphs.

`ValidatedProgram` retains proof of these backend-neutral invariants. It does not promise that a
particular backend implements every valid capability; target legalization remains a separate,
explicit check. `OptimizedProgram` additionally proves that the shared MIR cleanup pipeline reached
its fixed point. Raw `Program` entry points must validate and optimize before delegating to backend
codegen.

Unchecked bounds, exact float-to-integer cast proofs (`Cast.exact_int`), and declared
integer-range invariants are producer proofs, not assertions a serialized program may make about
itself. The safe `validate`, `validate_owned`, `from_json`, and `from_messagepack` entry points
reject every reachable `BoundsMode::Unchecked` operation, every `Cast` with `exact_int: true`, and
every untrusted integer-range invariant. Ordinary source indexing is clamped. The semantic lowerer
and shared optimizer may use the explicit trusted-producer constructors for accesses and casts
proven safe from compiler-owned range and float-bound facts. The trusted contract also requires each integer invariant to contain
every observable value, including caller-supplied parameters and externally restored state, because
backends may consume it as a hard optimization assumption. Source `read_unsafe` and `write_unsafe`
deliberately establish the same trusted boundary from an explicit programmer contract. That
provenance is retained by `ValidatedProgram` and revalidated without being downgraded after every
shared pass. Raw LLVM and Binaryen APIs therefore cannot accidentally turn claims in untrusted MIR
into memory unsafety; a trusted backend boundary must be named at the call site and document the
producer whose proof it accepts.

Invalid MIR is always a compiler bug and must be reported as an internal diagnostic with source
context where possible.

## Backend-neutral passes

### Scalar cleanup and state promotion

MIR stays structured and non-SSA while a shared pass pipeline performs cleanup useful to every
backend. The pipeline propagates constants and immutable local copies through structured control
flow, merges identical branch facts, folds target-independent scalar operations and exact simple
intrinsics, applies integer-safe algebraic identities, performs local value numbering for pure
scalar expressions, simplifies constant branches, removes unreachable block tails, deletes unused
non-failing pure temporaries, removes proven redundant all-bits-zero writes from the straight-line
prefix of pre-zeroed `init` state, and compacts local IDs. Floating-point identities are not applied
under the strict profile: NaNs, signed zero, and signaling behavior make transformations such as
`x - x -> 0` invalid.

The process pass may cache a small working set of scalar state slots in locals, loading once per
segment and committing writable values once at the end. The portable budget is deliberately capped
at eight scalars so a large process loop does not acquire a PHI web or Wasm spills that a target's
register-pressure model would reject. Control mirrors, projected aggregates, and slots whose
transitive callees also access the same state directly remain in memory to preserve alias
coherence. Reference calls keep their aliasing semantics; a backend that cannot take the address of
a register local must legalize that case explicitly.

Loop-written locals and locals passed by read-write reference invalidate propagation facts. Memory
and descriptor loads remain outside common-subexpression elimination until provenance proves their
source. The zero-store analysis stops conservatively across calls, structured control flow, or
unknown aliases. Unused internal function parameters and their call arguments are removed to a
fixed point across forwarding chains. A parameter remains when preparing its argument can fail at
any call site: this preserves checked fixed-range addressing and checked or clamped dynamic-slice
addressing even when the callee never reads the resulting reference. `canonicalize` performs one
validated structural round. `optimize` runs its trusted monotonic cleanup to a fixed point,
validates the completed pipeline once, and returns `PassStats` with an opaque `OptimizedProgram`.
Portable MIR retains fused rendering and reduction loops; profitable scheduling is selected
separately by each backend.

### Backend-selected loop scheduling

The explicit `schedule_vector_loops` MIR pass peels distinguished first iterations and separates
independent rendering from an ordered sum.
LLVM requests this pass at its shared JIT/IR/object emission boundary, enabling vector math without
changing the portable MIR supplied by the caller. Binaryen keeps the fused schedule because its
current scalar array-math lowering does not offset the extra traversal and loads. The pass borrows
unchanged programs; changed programs are revalidated and their effects, ranges and storage origins
are rebuilt. Both transformations are idempotent.

Distribution requires a nonempty fixed forward loop of at least 32 iterations, expensive
pointwise math, and a reduction term that is either already stored to an owned array at the current
index or materializable into a small local scratch array (`32..=256` iterations). The second
traversal reads that array and adds in the original order without enabling floating-point
reassociation. Calls, failures, cross-index writes, unresolved aliases, and reduction-dependent
rendering retain the original schedule. The size threshold avoids small loops where the additional
traversal outweighs vector math.

Peeling requires a nonempty fixed forward loop of at least 32 iterations with an unchanged,
unescaped induction variable and no early exits or nested loops in its body. Equality/inequality
predicates on the initial index are found directly or through value arguments to inlineable
helpers. Those summaries select candidates; they do not establish memory independence. The
peeled iteration preserves each original operation, including checked failures and synchronous
callbacks, followed by the original increment and remaining loop. Within the remainder, the
counted-loop proof establishes that the induction variable never equals its initial value. Direct
`==` / `!=` comparisons with that value fold to false / true, including local copies proven equal
to the current induction variable on every incoming path. Locals exposed through views or references
anywhere in the function supply no such proof, including aliases created before the loop. Neither do
overwritten copies, call results, or values carried from a previous iteration. Helper summaries
never authorize these folds. The peeled iteration keeps its original comparisons; folding changes
neither effect order nor checked operations.

No exclusivity or reassociation assumptions are added. LLVM determines whether inlining and
constant propagation expose a vectorizable remainder. `PassStats::peeled_loops` reports the number
of transformed loops; `folded_rvalues` also counts the proven remainder comparisons.

### Effects, ranges, and bounds proofs

`analysis.rs` exposes call-transitive logical effect summaries, per-interface-buffer reachable-write
effects, and conservative integer ranges. Buffer-write effects trace direct stores, buffer
parameters, slice aliases, calls, and all init/process/event roots; they are distinct from the
buffer's declared read-only/read-write access capability. General effects distinguish state,
interface parameters, audio I/O, external buffers, constant data, event payloads, indirect
descriptors, and per-reference reads/writes without encoding a target ABI. Range facts include the
segmented-process contract, interface declarations, constants, ranged `i32`/`i64` parameters,
locals and state, and operations that cannot overflow. A ranged storage declaration is represented
as an optional inclusive `integer_range` invariant while retaining its ordinary physical
type. On a fixed integer array, the invariant applies to every element. Source `[begin, end)` domains lower this invariant to `begin..=end - 1`. State promotion and
call lowering preserve those facts. A whole-program fixed point joins every statically resolved
call site, propagating proven facts through value and read-only-reference parameters and back
through scalar results, including forwarding chains. Any unknown call site makes the corresponding
inferred parameter unknown. Read-write references retain only declared storage invariants after a
call, and unresolved recursive arguments likewise prevent unsafe specialization. The shared
bounds-proof pass changes
`Clamp` or `Checked` to trusted `Unchecked` only when the complete analyzed index interval fits a
fixed array, fixed interface array, constant-data array, projection, fixed array window, or fixed
buffer-collection selector. Compiler-generated dispatch over fixed interface, struct, and processor
surfaces uses the same canonical integer range normalization; the pass removes that normalization
when the selector interval already fits. Bounds proofs run after structural cleanup in each fixed-point
round, allowing removed branches, unreachable assignments, and newly exposed constants to tighten
the ranges used by the next proof.
The interval and path-sensitive proofs share one traversal of fixed arrays, state projections,
constant tables, interface arrays, fixed windows, collection selectors and dynamic slices.
Short-circuit boolean joins preserve the implications of conjunctions and disjunctions. Guarded
`i32` loops with an otherwise unmodified unit-step counter preserve their initial lower bound:
the exclusive comparison prevents the increment from wrapping. Other loops remain conservative.
Slice proofs retain relations to lengths, including affine expressions such as
`length - 1 - index` and `index + offset`. Every expanded intermediate must fit its signed type on
the current path; wrapping expressions remain opaque. Division, signed remainder, masked bits,
and shifts also contribute conservative interval facts. Integer `min` and `max` preserve a bound
from either operand even when the other has no narrower range than its integer type.
Ordering proofs reuse each immutable value's unconditional bounds instead of duplicating them
as path constraints for every ranged load or constant assignment. Only tighter copy-specific
refinements enter the current path's constraints, preserving scope without accumulating unrelated
load history.
`analysis/float_bounds.rs` complements integer ranges with outward-rounded IEEE-754 floating-point
interval and non-NaN analysis (accounting for FTZ/DAZ subnormal flushing and read-only `init`
scratch state), feeding `passes/bounds_proofs/float_casts.rs` to prove integer ranges through
saturating float-to-integer casts and narrow clamped index chains.
`passes/settled_loop.rs` versions the top-level sample loop when a closed transition cone of
loop-carried control/smoother states reaches a fixed point, emitting a signed-zero-safe entry
guard so the settled fast path hoists invariant control math out of the inner sample loop while
falling back to the original loop during transitions. Portable MIR owns source-level fixed-point
cones shared by both Binaryen and LLVM; LLVM lowering tags the resulting fallback branch
(`onda.settled_fallback`) so the LLVM-side `settled_loop` pass avoids re-versioning it and focuses
on post-inlining/SROA state promotion, fast-math error-decay snapping, and IR-exposed smoothers.
Source `for` variables default to `i32` and may explicitly select `i32` or `i64`. Constant loops use
the selected induction width and a compile-time-computed final iteration, so every increment is
proven not to overflow without adding a checked-arithmetic branch. Dynamic loops also retain the
selected width directly: lowering does not insert a hidden widened counter, a per-iteration
truncation, or overflow checks. As with ordinary integer arithmetic, source code is responsible for
choosing bounds and a step that progress to termination without overflowing. The body receives an
immutable copy at the selected width after the loop guard. Constant loops attach their exact body
interval to that copy as a producer-proved range fact; this performs no runtime clamping and lets
the shared bounds-proof pass cover arrays, interface surfaces, data-struct arrays, and processor
arrays uniformly.
Failure effects distinguish checked fixed-range access from clamped access, which is non-failing for
nonempty fixed arrays, ports, constant data, and validated external buffers. Clamped dynamic-slice
element access may still fail on an empty slice, and slice windows may fail their dynamic shape
requirement. Integer division and remainder can fail when the divisor may be zero; a known nonzero
divisor is non-failing, including the language's wrapping signed-minimum / -1 case. Floating division
and remainder follow IEEE semantics. These analyses are backend inputs: they let LLVM attach memory and range attributes
today and give future Wasm/native passes one shared place for alias, failure, and vectorization
legality. Aggregate read-write references remain conservative when converted to descriptors, so
LLVM never receives a `readonly` promise that descriptor provenance has not proved.

### Storage origins and pointwise loops

`memory.rs` joins slice and reference storage origins across definitions, branches, and every call
site. Unknown origins stay conservative; two views of one state object share its identity. Constant
contiguous windows retain alternative offsets and extents in logical top-level elements, including
through forwarding and returns. A shared helper can receive several views of the same object while
retaining a common length. Every consumer checks all alternatives; differing lengths never become
an exact length. Each object retains at most 16 alternatives to bound analysis storage and
fixed-point convergence; exceeding that analysis budget discards ranges while retaining identity.
Nested aggregate projections remain conservative. When exact ranges are unavailable, origins can
still retain a proven power-of-two divisor of their element offsets. The proof follows immutable
integer definitions and joins every origin and call site; wrapping arithmetic preserves only
guaranteed low bits. Clamped windows also include the clamp endpoint in this proof. This fact
describes alignment only and never proves that two views are disjoint.
LLVM uses identities for scoped alias metadata and converts exact offsets, or their common divisor,
to reference alignment using its own physical layout. Affirmative state alias scopes require exclusively
owned-state origins; a union that also includes non-state storage retains only safe
`noalias` facts. Native metadata shares domains between proven disjoint groups of accessed
origins, refining overlapping groups until every disjoint pair is covered. Distinct state
objects use O(n log n) metadata operands, with no per-object full complement lists. Unknown
origins remain unannotated. An offset view never inherits stronger alignment than its actual
address supports. MIR uses known descriptor lengths to fold `SliceLen`, prove element bounds,
and remove redundant slice construction checks. Fixed-array windows additionally require a proven
contiguous payload of sufficient size before their shape/stride check is removed. Mutable payloads
do not invalidate descriptor shape; writable descriptor references do. The analysis is derived
from MIR during cleanup and recomputed at the optimization boundary, rather than serialized as a
second source of truth.

`slice_lengths.rs` separately joins upper bounds on descriptor lengths through definitions,
value parameters, subslices and returns. Fixed arrays, constant data and literal window lengths
bound these facts; external lengths and descriptor references remain conservative. Payload
mutation does not change a slice descriptor's length. Integer-range analysis uses these caps for
`SliceLen`, so portable bounds proofs and backend cost decisions consume the same information.

`loops/independent.rs` proves memory independence for bounded counted loops over owned scalar arrays.
The limit can be constant or have a whole-function `i32` upper bound. With a nonnegative constant
start and an otherwise unmodified unit-step counter, the proof covers every possible iteration
below that bound without counter overflow. Negative and zero trip counts do no work.
It follows affine addresses through bounded straight-line helper expansion without rewriting or
inlining MIR. Potentially overlapping accesses involving a write must have disjoint full index
ranges, disjoint stride residue classes, or the same nonconstant affine expression. The residue
proof uses the greatest common divisor of the strides, covering interleaved channels whose overall
ranges overlap. Array references and slice descriptors with known contiguous shapes can include
several state regions; accesses include their
offsets in the backing object before dependence checks. Intersecting origin sets retain their
possible aliasing. Every arithmetic intermediate must fit
its integer type. Scalar borrows, unknown origins, recursion, unsupported control flow and
analysis-budget exhaustion reject the proof. Scalar recurrences retain their ordinary semantics;
memory independence does not authorize floating-point reassociation. LLVM represents successful
proofs with access groups that remain valid when inlining or debug information replaces loop IDs.
`LoopAnalysis` shares structural facts and descriptor origins across the loops of one immutable
function. Symbolic execution uses a fresh sparse overlay for each loop and helper call, preserving
the same legality checks and proof budgets without rescanning unrelated function state.

These passes do not replace LLVM or Binaryen optimization. They keep portable MIR deterministic,
remove producer artifacts before backend legalization, and prevent basic code quality from depending
on one backend's optimizer.

LLVM codegen carries MIR facts into function, parameter, and call-site attributes: memory-free or
read-only functions, reference read/write direction, no-capture/non-null/dereferenceable pointers,
non-throwing/non-allocating behavior, constant ranges for process and ranged value arguments,
TBAA/scoped alias metadata separating state, descriptors, and host audio I/O (while allowing
in-place audio aliasing), and `!range` metadata on direct loads from ranged locals, parameters,
interface parameters, and state. At O2/O3 it runs a multi-stage target-aware pipeline: Stage 1
scalar O3 cleanup, DSP IR passes (constant-state promotion, settled-loop versioning, loop
distribution, invariant `frem` hoisting, affine phasor elimination, and ring/delay decoupling),
Stage 3 full O3 with LLVM loop and SLP vectorization, target-aware SLEEF vector math linking, and
post-O3 bounded `fptosi` lowering, wavefront cascade vectorization, and recurrence-height
minimization. Shared pointwise audio legality checks
use transitive effects to admit scalar value-only helpers with no memory effects, failure paths,
or unproved termination; loop-written results must be defined before use. These checks
permit native loop versioning for disjoint or exactly equal audio bindings; pairs involving a write
are checked before entering a loop annotated with iteration independence. Partial overlaps retain
the original processing path, and zero-frame calls need not access audio tables. The output-transaction
form and alias metadata expose independent work to the backend, while another backend remains free
to choose the best target strategy for the same operations.

## Production construction boundary

`onda_semantics::lower_program_to_optimized_mir` lowers a fully specialized `TypedProgram`, validates
it, runs the shared fixed-point cleanup, and returns the opaque `OptimizedProgram` consumed by
production codegen. Construction happens in a fresh program, so an unsupported residual produces
errors rather than a partial artifact. The boundary is available from the CLI:

```bash
onda compile examples/basic/sine.onda --emit mir
onda compile examples/basic/sine.onda --emit mir-json --output sine.mir.json
onda compile examples/basic/sine.onda --emit mir-messagepack --output sine.mir.msgpack
```

The lowering owns:

- deterministic scalar and fixed primitive-array input, audio output, control output, parameter,
  range/default, and state IDs
- persistent scalar, scalarized tuple, and fixed primitive-array state with `init` assignments
- immutable primitive constant arrays with typed, bounds-explicit loads
- symbolic external buffers with clamping/non-clamping reads and writes plus length/channel/sample-rate metadata
- logical buffer-reference function parameters, including forwarding, metadata, mutation, and slicing
- fixed processor buffer collections lowered to one value-mode `BufferSpan` containing the six
  parallel descriptor-table bases; subspans adjust those bases in constant space and
  `BufferParamRef` selection performs constant-time table lookups without copying sample storage
- heterogeneous interface-buffer selections lowered to a value-mode `BufferMap`: the same six
  current descriptor-table bases plus an immutable map of symbolic `BufferId`s. Each used window
  validates its element, channel and access contract independently of unrelated interface entries.
  Parameter forwarding and subviews borrow the map without gathering descriptors; selecting an
  entry resolves the current host tables, so rebinding remains visible. Maps and descriptor handles
  cannot enter persistent state or portable snapshots. Uniform bindings retain ordinary `Buffer`
  arguments, and contiguous collections retain `BufferSpan` without a map lookup.
- ephemeral typed buffer and collection values constructed by `MakeBuffer` and joined in local
  variables. These borrow existing descriptors; they allocate no descriptor tables or sample
  storage. A finite choice of unrelated parameter buffers or contiguous spans uses balanced
  branches to select one descriptor. Effect analysis preserves all possible logical origins.
  Descriptor assignments target unprojected locals; reference parameters permit payload writes
  according to the buffer's access mode, but cannot replace the caller's descriptor.
  Initialization aliases reconstruct descriptors from logical bindings after restore rather
  than saving host pointers.
- scalar, fixed primitive-array, and dynamic primitive-slice event interfaces with direct handler IDs
- top-level parameter/input clamp rewrites already produced by semantic analysis
- BEGIN-gated block-pre, a guarded `0..frames` sample loop with checked `process_frame` audio
  addressing, transactional output locals, and END-gated block-post
- direct calls from runtime sections into the reachable user-function closure
- exact propagation of the semantic analysis sample rate and block size
- resolved scalar value parameters, scalar/no-result functions, and scalar locals
- fixed primitive local arrays with clamping/non-clamping indexing, mutation, length, and slicing
- primitive slice aliases and function parameters with inferred read-only/read-write access
- negative/clamped slice bounds, indexed slice access, fill, defined-overlap copy, and buffer slices
- tuple returns as ordered MIR multi-values, including forwarding calls
- tuple parameters, returns, and locals as ordered scalar components, with destructuring and constant indexing resolved
- data-struct state flattened into backend-neutral scalar, tuple-component, and fixed-array storage
- data-struct parameters and methods as ordered scalar/fixed-array references, including nested struct forwarding
- fixed data returns through caller-owned result references, runtime struct construction, independent
  typed copies, content replacement, and branch-selected local aggregate views
- arrays of data structs as structure-of-arrays storage, including constructor lists, broadcast construction,
  direct indexed field access, retained element aliases, and structure-of-slices function parameters
- scalar slice-element references plus checked contiguous fixed-array windows into flattened storage
- direct indexed data-struct and processor-array elements as typed call operands, with the index
  evaluated and clamped once before resolved structure-of-arrays references are emitted
- recursive processor-array shapes, including fixed paths, indexed selectors, retained aliases,
  fixed-array defaults, and `.len`, with nested dispatch resolved before backend lowering
- direct specialized calls with positional, named, and default arguments normalized to parameter order
- explicit casts, arithmetic, bitwise operations, comparisons, and math intrinsics
- short-circuit `&&` and `||` lowered to structured `if`
- `if`, `while`, directional/inclusive `for`, `break`, `continue`, and value returns
- deterministic function specialization by sample-rate/block-size context for contextual `SR`/`BS`
- source spans and deterministic structural type interning

Semantic analysis retains each function's resolved scalar-local table, including declarations that
only occur inside nested control flow. It also records whether a function produces a value and
proves that every reachable path in such a function returns; no-result functions therefore do not
acquire a synthetic `f32` MIR result, and neither backend supplies an implicit fallthrough value.

The complete-program API supports ordinary generated processor functions, recursive processor
arrays, direct indexed processor instances, and canonical top-level and per-processor oversampling.
Oversampling expands to fixed MIR arrays, structured substep loops, explicit persistent sinc-filter
taps, interpolation, and decimation; backends do not infer DSP scheduling from semantic metadata.
The source DSP body is represented once regardless of the oversampling factor. Sinc stages with
only one or two iterations retain constant-index small kernels for scalar replacement, while larger
stage traversals use structured strided loops so high factors do not clone the filter graph.
Nested processor arrays use the canonical aggregate field tensors, including enclosing array axes.
One indexed receiver borrows scalar elements and fixed-size tensor windows; homogeneous calls
share an implementation rather than selecting among one callee per instance. The physical ABI
has one reference per live field, independent of array capacity. Field-level effects, storage
identities and parameter pruning therefore use the same MIR analyses as ordinary aggregates.
Aggregate width and function parameter count have no additional arbitrary cap; checked storage
sizes, aggregate complexity and function local limits still apply.
Binaryen legalizes signatures above the engine's positional-parameter limit with a private
argument frame. Calls preserve component types and reference addresses without requiring
inlining; the acyclic call graph permits each callee to reuse its frame without allocation.
Borrowed views carry root storage, captured coordinates, lifecycle identity, bound resources and
enclosing callback environments through helper calls. Joins retain symbolic root and resource
selections with initialized tags on every path. Inherited constructor recipes resolve against
captured enclosing frames at use sites; legalization then emits ordinary references, direct calls
and explicit control flow. Writable views
preserve overlapping origins and do not establish exclusivity.
User functions accept resolved scalar, scalar-tuple, primitive-slice, buffer-reference,
data-struct, and data-struct-array parameters. Explicit generic scalar contracts are specialized in
semantics, as are context-independent inferred `f64` calls; an unresolved scalar specialization
fails explicitly instead of being guessed by MIR.

Fixed data results use `result_reference` parameters in canonical leaf order. Each parameter names
caller-owned scalar or fixed-array storage that the producer completely initializes on every
successful return; it need not contain an initialized input value. This is a trusted producer
contract, rejected by ordinary validation. It grants no exclusivity or `noalias` assumption.
Calls retain independent result storage before replacing a possibly overlapping destination.

Fixed invocation arrays and scalar backing needed by retained local descriptors use explicit
`InstanceScratch` slots. Acyclic calls allow a separate prepared frame for each function, with
distinct caller slots for simultaneously live results. This conservative plan introduces no
callback allocations or runtime-sized stack frames. It does not yet reuse dead storage across
call sites. Scalar replacement and ordinary MIR cleanup can remove unobservable operations.

Top-level block-carried data instead occupies `Snapshot` slots. A continuation segment reconstructs
its slice descriptors from retained storage roots, captured coordinates, and branch choices;
authored initializers and selector expressions execute only in block-pre. Coordinates restored
from snapshots are checked before address formation, and logical struct-slice lengths are derived
from the restored leaf tensors. Neither persistent state nor snapshots contain native slice
pointers. External-memory views cannot survive a process boundary.

Persistent init selections use the same storage planner. Their scalar coordinates and temporary
backing participate in initialization and snapshots; each runtime entry reconstructs descriptors
against the current instance. Proc helpers and task continuations share symbolic selection
planning before MIR lowering. Proc backing belongs to each instance, while task backing and
coordinates use continuation fields. Ordinary data initialization and replacement also initialize
those fields; there is no separate task aggregate-copy implementation. View metadata depends on
leaf shape, not array extent.

Tuples have no target ABI layout in MIR. A source parameter or return `(f32, i32)` becomes two
ordered function parameter or result types. A direct call supplies or names two scalar values. This
maps to ordinary WebAssembly parameters and multi-value results directly; LLVM lowering may use an
aggregate or an ABI-specific convention without changing MIR.

## Determinism and compatibility

MIR uses indexed vectors and numeric IDs so construction and dumps are deterministic. Hash maps may
be used while building MIR, but their iteration order must not define emitted IDs.

MIR JSON and named-field MessagePack carry the same versioned machine-readable schema for non-Rust
backends. JSON is the inspectable interchange and diagnostic form; MessagePack is the compact
production transport used by the browser compiler and Binaryen backend. It avoids a second schema
and is substantially smaller without making backend code depend on Rust layouts.
Consumers must reject unknown `schema_version` values. Compatible additions retain the version;
incompatible serialized changes increment it. The current schema includes explicit control-mirror IDs and
persistence, checked slice construction, safe scalar/array reference windows, and serialized
function origin/inline hints. It uses canonical decimal-string encoding for `i64` and exact
hexadecimal IEEE bit patterns for non-finite `f32`/`f64`. These encodings avoid JavaScript number
corruption and JSON's lack of NaN/infinity literals. The safe JSON and MessagePack decoders return
`ValidatedProgram` and reject unchecked producer claims. Optimized-program serializers and the
unsafe trusted decoders make the compiler-owned boundary explicit. `onda compile --emit mir-json`
prints or writes JSON; `--emit mir-messagepack` requires `--output`.

Optimized transports can include a sparse top-level `ordered_reductions` array.
The zero-based `loop_ordinal` selects a loop in the process function in preorder,
visiting the then branch before the else branch. Each entry records the induction
and accumulator locals, the inclusive index bounds, the reduction term, and
the addition's unique result local. The assignment to
that local marks the end of the independent updates. The annotation also
identifies the exit-condition local so a backend can restore the scalar loop's
final values. Rust decoders ignore these derived facts.
Every scalar local read by an update or by the reduction term must be invariant,
be the induction variable, or have a definition earlier in that iteration. The
producer also proves memory independence under the processor ABI's disjoint
state and audio storage contract. Binaryen selects supported lane operations and preserves
the scalar addition order.

`onda_mir::format_program` remains the stable human-readable inspection format used by `--emit mir`.
The formatter and both serialized transports have round-trip coverage.

## Production backend status

The MIR migration has landed. The public JIT API has a single path: it lowers the specialized
program to optimized validated MIR and then uses the MIR-native LLVM ORC implementation. Targeted
LLVM IR and object emission use the same MIR lowering. Runtime and AOT metadata are derived from the
MIR interface together with the physical offsets selected by codegen, so `TypedProgram` is no
longer a semantic side channel for production JIT, object, state-layout, or host-interface data.
The AOT processor descriptor includes the packed persistent-state segment manifest needed to implement
snapshot/restore without confusing packed offsets with the target's physical state layout.
It also records the resolved LLVM pointer width, byte order, data layout, pointer model, and
relocatable-object integration profile. The logical entry points are specified once in
[the processor ABI](https://onda-lang.org/docs/processor-api/); target triples select the platform representation rather than
creating a separate Wasm ABI.

The former direct `TypedProgram`/frontend-AST-to-LLVM implementation has been removed. Native JIT,
LLVM IR, object emission, runtime metadata, and AOT metadata all consume the same validated MIR
contract, leaving no parallel LLVM semantics or layout pipeline to drift from the other backends.

## Browser backend

The browser path is current end to end. `onda_compiler_web` compiles one in-memory source or a
virtual multi-file project, resolves the embedded standard library, and returns optimized,
validated MIR in the current schema as compact MessagePack for production or JSON for inspection, with
structured diagnostics. `packages/onda_binaryen_web` accepts either transport and lowers it with
Binaryen.js to an executable DSP Wasm module plus host metadata. Its deliberately named
`compileTrustedMir` entry accepts only output carrying the complete `onda_mir` producer proof; the
JavaScript backend does not pretend that rejecting unchecked bounds alone validates arbitrary MIR.

`packages/onda_wasm_compiler` is the product-facing composition of these layers. It initializes the
embedded frontend Wasm, checks the producer/backend schema versions, keeps the trusted transition
inside the package, and exposes asynchronous source/project APIs, a browser worker, and the
`onda-wasm` build-time CLI. The low-level packages remain independently testable backend boundaries.

The current-schema backend consumes explicit control-mirror state, checked `make_slice`, fixed-array
and slice reference windows, and serialized function attributes. It covers scalar and fixed-array
storage, tuples and multi-value returns, primitive and data-struct slices, recursive structured
event/delegate messages, buffers, flattened data structs, recursive processor arrays, structured
control flow, constant data, oversampling, and segmented audio. Address-taken scalar locals are
legalized through per-function scratch slots around reference calls, so shared state promotion
remains portable. Contiguous slice fill uses WebAssembly
SIMD with a scalar tail, while same-representation contiguous slice copy uses bulk-memory
`memory.copy` and therefore retains memmove overlap semantics. Strided cases keep the scalar,
direction-aware implementation. Binaryen validates and optimizes the emitted module.

Binaryen defaults to O4, strict arithmetic, and SIMD. The backend translates MIR `always`
and `never` into Binaryen function annotations. At O2 and above or shrink level 2, the
standard inliner consumes them and uses its cost model for `auto`, `prefer`, and linked math routines.
When a module contains `always`, the backend also runs the inliner before Binaryen merges identical
definitions, while each call still has its own callee. If a size or iteration limit leaves identical
callees to merge, the shared definition favors `never` first and heuristic inlining second.
Lower optimization levels run an inlining pass only for `always` callees. These may contain
loops and remain subject to Binaryen's combined-function size and iteration limits. If inlining
produces deeply nested operands, the Wasm backend flattens the affected function into local
assignments before recursive optimizations and emission.
Disabling optimization skips inlining. `allowInliningFunctionsWithLoops` tunes the normal
cost model, and `fastMath` enables relaxed arithmetic. The compiler restores Binaryen's
process-global settings after each build.
O4's more expensive IR flattening improved three of the four affinity-pinned backend workloads and
left the fourth effectively unchanged; the browser pays that extra compilation cost once per
artifact. StackIR generation remains disabled because it did not improve the complete workload
matrix.

The source-driven workflows exercise current compiler MessagePack output rather than hand-authored
legacy MIR:
`npm test` runs backend and AudioWorklet fixtures, `npm run test:onda` runs the real-source slice,
LLVM/Binaryen render parity, and the internal-Wasm FMA oracle, and `npm run test:parity` runs the
differential render subset. The differential suite covers full and segmented blocks, zero-frame
hooks, events, numeric edge rules, the complete f32/f64 math surface, packed snapshots/restores,
buffers, slices, processor arrays, and oversampling.
`npm run test:corpus` discovers the positive backend fixtures and requires each source to produce
current-schema MIR and valid Binaryen WebAssembly. The source-driven
commands intentionally require the native Rust/LLVM Onda build; the backend fixtures and embedded
compiler asset build do not. The checked-in compiler playground performs Rust semantic compilation
and Binaryen O4 optimization in a module worker and can export the complete Wasm module with its
integrity-checked descriptor. The separate AOT sample-player example performs both compiler stages
before deployment and ships only that descriptor, module, Web Audio adapter, and audio asset. Both
use `packages/onda_webaudio` for AudioWorklet playback.

## Realtime floating-point environment

Hosts own the floating-point policy of each execution thread; native runtime calls never change it
implicitly. The optional helper `onda_realtime::configure_current_thread_audio_fp_mode` enables
denormals-are-zero and flush-to-zero on x86, or flush-to-zero on ARM64. Call it on each thread that
will execute Onda when that policy is desired; repeated calls reapply it.
Decaying feedback and oversampling filters otherwise enter the subnormal range and can suffer large,
core-dependent stalls even when their generated LLVM is otherwise optimal. Stock native playback,
offline rendering, daemon rendering, and benchmark hosts explicitly select this policy.
MIR still defines strict-width arithmetic; those hosts deliberately treat inaudible subnormal tails
as zero.

Core WebAssembly still has no scalar fused multiply-add instruction. The backend therefore links a
strict software FMA from its internal pure-Wasm math kernel. It matches one-rounding f32/f64 FMA
semantics without a JavaScript import or allocation, but native LLVM can still select hardware FMA;
dense per-sample FMA may therefore remain a browser performance limitation rather than a semantic
mismatch. The reproducible development comparison and its measurement caveats are recorded in
[the benchmark guide](https://github.com/onda-lang/onda/blob/main/scripts/bench/README.md#compare-backend-compilation-and-runtime).

## Backend invariants

- Production LLVM JIT/AOT and browser WebAssembly codegen consume the same optimized MIR
  contract.
- Native and WebAssembly differential renders remain a required regression gate as the language and
  MIR evolve.
- `--emit mir` remains deterministic and useful for debugging compiler behavior; current-schema JSON and
  MessagePack remain checked, versioned views of the same backend interchange form.
- Adding a backend must not require reimplementing Onda language semantics or scheduling.
