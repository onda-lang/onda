# Onda compiler architecture

This guide describes the architecture of `onda` and where each piece of the project lives.
For language syntax and semantics, see the [language guide](https://onda-lang.org/docs/language/).
For build, CLI usage, and editor integrations, see [Getting started](https://onda-lang.org/docs/getting-started/).
The [MIR reference](mir.md) specifies the executable compiler boundary;
the [benchmark guide](https://github.com/onda-lang/onda/blob/main/scripts/bench/README.md) owns
measurement procedures and dated results.

## Workspace layout

`onda` is a Cargo workspace. The crates live under `crates/`:

| Crate | Role |
| --- | --- |
| `onda_frontend` | Parser, AST, diagnostics. PEG grammar (`grammar.pest`) driving an iterative parser. |
| `onda_project` | Host-neutral project manifests and immutable images, portable source relocation, and typed buffer assets. |
| `onda_semantics` | Semantic analysis and lowering rewrites: typing, overload resolution, generic specialization, proc/graph lowering, name resolution. |
| `onda_mir` | Backend-neutral typed executable IR: logical types, explicit storage/resources, structured control flow, proof-aware validation, optimization, and JSON/MessagePack transport. |
| `onda_codegen_llvm` | LLVM lowering and ORC JIT backend, plus AOT IR/object emission and metadata extraction. |
| `onda_processor_abi` | Compiler-free shared processor descriptor schema and ABI version constants. |
| `onda_compiler_web` | Filesystem-free browser compiler: in-memory source/projects plus embedded stdlib to validated current-schema MIR MessagePack or JSON. |
| `onda_realtime` | Backend-independent realtime thread policy, including explicit x86 FTZ/DAZ and ARM64 FZ setup. |
| `onda_host_protocol` | Canonical host-owned MIDI and transport event catalog shared by native tooling and browser hosts. |
| `onda_runtime` | Runtime instance model and processing APIs (process / segment / reset). |
| `onda_api` | C ABI surface exposed through `include/onda.h`. |
| `onda_cpal` | Minimal CPAL/PipeWire backend: device discovery, RT callbacks, sample conversion, and SPSC transport. |
| `onda_daemon` | Stateful session engine: in-memory analysis overlays and live run sessions. |
| `onda_run` | Shared run controller / real-time playback transport used by the CLI and run hosts. |
| `onda_scope` | Bounded min/max scope envelopes, display budgets, and a shared compact binary codec. |
| `onda_lsp` | JSON-RPC language server: diagnostics, completion, navigation, semantic tokens, and AST pretty-printing. |
| `onda_cli` | `onda` binary: argument parsing and `compile`/`bench`/`run`/`daemon`/`lsp` command dispatch. |
| `onda_ui` | Host-independent Rust/wgpu run screen, interaction, text, shaders, Wasm canvas, and optional C interface. |
| `onda_gpu` | Native winit adapter for the shared run screen, used by `onda run`. |
| `onda_examples` | Example `.onda` programs and `.ondaproject` showcases surfaced through `examples/`. |

Non-crate directories of note:

- `stdlib/` — built-in `std/...` modules imported by Onda source.
- `include/` — public C header `onda.h`.
- `targets/` — checked-in AOT codegen presets for `onda compile --target-spec`.
- `packages/onda_binaryen_web/` — Binaryen.js MIR-to-Wasm backend, with its compiler split into
  validation/layout, general lowering, and slice/metadata layers under `src/compiler/`; also owns
  the reproducible embedded no-std math kernel and browser runtime helpers.
- `packages/onda_processor_abi/` — small compiler-free JavaScript contract for processor descriptor
  validation, Wasm export validation, integrity-associated artifact files, and shared TypeScript types.
- `packages/onda_wasm_compiler/` — product-facing browser/Node source-to-Wasm package, worker API,
  typed diagnostics, packed artifact helpers, and `onda-wasm` CLI. Release builds stage the Rust
  frontend Wasm and Binaryen backend inside this package.
- `packages/onda_webaudio/` — optional metadata-driven Web Audio adapter for complete wasm32
  processor artifacts; it is not part of the processor ABI or code generator.
- `deps/llvm-bootstrap` — git submodule used to bootstrap LLVM from source.
- `deps/sleef` — pinned upstream vector math sources; see `deps/SLEEF.md` for provenance and ABI.
- `scripts/` — LLVM bootstrap and env-selection helpers; `scripts/bench/` provides bounded DSP
  benchmarks, MIR replay, and IR/SIMD inspection.
- `docs/`, `examples/`, `assets/`, `ui/`, `sc/` — supporting material.

## Compilation pipeline

Both backends consume the same validated, optimized MIR. This keeps language semantics, processor
scheduling, and reusable proofs in one place while allowing target-specific code generation.

| Layer | Responsibility |
| --- | --- |
| Frontend and semantics | Parse and type source, resolve generics and overloads, lower processors/graphs/tasks, and make execution order and storage explicit. |
| MIR | Validate the executable contract, simplify portable operations, and derive effects, ranges, storage origins, and loop legality. |
| Native LLVM | Select physical layout and target features, emit proven attributes, run target-aware O3, select SIMD, and link used vector-math helpers. JIT and AOT share this path. |
| Binaryen | Legalize structured MIR into complete Wasm modules, lower eligible sample loops to SIMD, and optimize with its own target policy. |
| Runtime and hosts | Prepare storage and bindings, schedule segments/events, and collect output outside generated DSP. |

## Module map

### `onda_frontend` (`crates/onda_frontend/src`)
- `lib.rs` — public AST types and diagnostic context.
- `ast.rs` — AST node definitions.
- `ast_traversal.rs` — exhaustive whole-program and whole-block expression/statement traversals shared across semantic passes.
- `source_locations.rs` — transferable source locations sharing immutable file/trace contexts.
  Locations own their context through `Arc`; they remain valid after their program is dropped or
  moved to another thread. No thread-local source registry or bounded context IDs are used.
- `expr_traversal.rs` — shared iterative expression walking, pruned rewrites, postorder
  rewrites, and result folding. Semantic passes use heap-backed traversal for long
  operator chains instead of growing the thread stack; MIR folds eager operators
  in evaluation order while retaining dedicated control-flow lowering for short-circuit expressions.
- `diagnostics.rs` — diagnostic construction.
- `parser.rs`, `parser/` — parser entry plus submodules:
  - `parser/block_parsing.rs`, `parser/expr_stmt.rs` — block and expression/statement parsing.
  - `parser/preprocess.rs` — source preprocessing.
  - `parser/formatting.rs` — source-preserving formatting for `onda fmt`. It shares the compiler's
    indentation preprocessing and item parsing. Grammar spans guide reflow, and the syntax
    comparison allows equivalent parentheses around an entire condition.
  - `parser/loading_support.rs`, `parser/module_loading.rs`, `parser/module_loading/namespaces.rs` — `import` / `include` / namespace resolution, authoritative non-stdlib source manifests with exact documents and resolved/unresolved dependency edges, symlink-free native filesystem loading, and filesystem-free replay of captured source graphs.
  - `parser/type_helpers.rs` — type-syntax helpers.
  - `parser/tests.rs` — parser tests.
- `grammar.pest` — the PEG grammar.

### `onda_project` (`crates/onda_project/src`)
- `manifest.rs` — editable `.ondaproject` parsing, validation, symlink-free contained filesystem
  resolution, recovery watch paths for missing entries/assets, inline typed buffers, and bounded
  buffer-shape inspection without decoding file-backed samples.
- `buffer.rs` — canonical `.ondabuffer` transport for every primitive buffer type plus the WAV
  adapter, including header-only metadata inspection; payload integrity is validated when an asset
  is loaded for use.
- `capture.rs` — portable source-path assignment and syntax-aware graph relocation from an exact frontend manifest.
- `image.rs` — immutable content-addressed source-and-buffer checkpoints with bounded stable serialization.
- `materialize.rs` — filesystem-free export and empty `onda project` materialization plans.

### `onda_semantics` (`crates/onda_semantics/src`)
- `lib.rs` — public types and orchestration wiring; re-exports `pipeline::analyze`.
- `pipeline.rs`, `pipeline/` — top-level analysis orchestration, with focused modules for
  pre-analysis preparation (`preparation`), nominal qualification and generic struct specialization
  (`nominal_specialization`), static latency resolution and `<instance>.latency` composition
  (`latency`), function monomorphization (`def_monomorphization`), function body typing
  (`def_body_typing`), final `TypedProgram` assembly (`program_assembly`), compile-time evaluation,
  const rewriting, integer-range normalization, namespace flattening, and post-analysis validation.
  `const_artifacts` checks and records scalar values, array descriptors, and const-def
  signatures in declaration order. Scalar const initializers evaluate when registered;
  named const arrays retain their initializer until a value is needed. This is array
  payload laziness, independent of future module or declaration loading on demand.
  Configuration arrays follow the same rule; configuration inspection explicitly
  demands their values when constructing host descriptors.
  `declaration_metadata` normalizes dimensions, storage domains, layouts, and required
  defaults using ordinary declaration options. A required scalar initializer, dimension,
  namespace argument, or shape proof can therefore demand an array. Length queries use
  descriptors without demanding elements. Tuple selectors retain their checked index,
  and closed runtime slice bounds retain the options used for their shape proofs.
  Runtime values and direct const-def calls otherwise use their executable owner's
  effective sample rate and block size; host-rate aliases remain fixed.
  `const_validation` and `const_declaration_types` use the ordinary expression, binding,
  and array checkers to report name, call, type, and known shape errors without running
  array initializers or const-def bodies. Generic and slice-dependent checks complete
  with concrete argument metadata. `const_call_validation` caches checked local types,
  shapes, and failures by argument metadata; evaluation consumes those checked types.
  Const declarations are restricted to root and namespace scope. Const defs bypass
  runtime monomorphization; ordinary functions specialize by argument types and shapes.
  Scalar const metadata separates evaluation width from contextual typing. Untyped numeric
  consts evaluate in `i64`/`f64` and materialize as untyped literals; annotations, casts, and
  concrete array elements preserve their types. Overloads and monomorphization share
  `numeric_constraints`, which considers concrete operands before contextual defaults.
  After contextual adaptation, arithmetic, comparisons, numeric builtins, generic
  inference, and branch joins share the numeric promotion rule in `expr_typing`.
  A concrete `i64` combined with a floating operand promotes to `f64`.
  Binary operands, builtin arguments, and scalar generic constraints also share
  one contextual operand adapter; a floating literal retains its family beside
  an integer peer. Pure builtin results retain full literal precision until use,
  independently of the builtin's default concrete result type.
  Assignment checks recognize closed compile-time expressions from lexical metadata without
  demanding array payloads. These expressions may convert at typed destinations; scalar
  lowering evaluates their concrete arithmetic before checking and converting the result.
  Overload resolution and monomorphization share one lexical statement walker and
  specialization fixed point. Defaults use that same solver in their declaration's
  lexical environment; dependent call metadata defers specialization rather than
  recursively traversing default dependencies.
  `const_resolver` owns shared declaration nodes and caches each array payload or failure
  once per concrete declaration and namespace specialization. Concrete array defaults
  in const and runtime callables use the same catalog, including literal initializers,
  with a separate cache for each used compile context. Cached initializer values retain
  their owned-copy semantics through ordinary array constructors; references retain
  their access permissions. Repeated metadata normalization reuses these handles.
  Each declaration captures only direct lexical references; callees own their environments.
  Registration never copies transitive dependency closures, and metadata never depends on
  whether a value is cached. Namespace flattening shares the same nodes and caches while
  keeping declaration catalogs separate from lexical visibility. Later declarations cannot
  enter a captured initializer, function body, or default scope.
  `const_interpreter` uses one heap continuation stack for expressions, declarations,
  calls, and loops. A read suspends its consumer, evaluates the initializer, and resumes
  without a dependency pre-walk or replay. Array bindings retain a declaration and slice
  range through forwarding, arguments, aliases, copies, and length queries. Element reads
  and writes demand the payload. Local aliases share a storage handle; explicit copies and
  fixed-array returns capture independent values through copy-on-write payloads. Const
  checking reuses runtime source resolution and transitive parameter permission analysis. Long
  dependency and metadata chains also release their storage without recursive destruction.
  `array_semantics` owns partial shape matching and initializer classification for static
  checks, const execution, and MIR lowering. Unknown source metadata defers a required
  check; array replacement checks the destination's concrete shape before mutation.
  Defaults use ordinary argument permission checks after transitive writes are known,
  and processor event arguments use the ordinary call checker.
  Const-def branches and logical operands evaluate only executed dependencies. Ordinary
  runtime statements retain the compiler's existing control-flow and checking behavior;
  this feature adds no early branch pruning or deferred body admission.
  `const_scalar` shares concrete scalar operations with MIR constant folding, including
  integer wrapping, exact wide comparisons, float rounding, NaNs, and signed zero.
  Scalar evaluation and MIR lowering defer literal operands until a destination or concrete
  peer selects their arithmetic width. A bottom-up metadata pass records purity and natural
  types; deferred operands borrow the AST and emit no wider intermediates. Explicit casts keep
  their argument's own context, and integer-only literal subtrees use full `i64` precision in
  floating contexts.
  Materialized calls, array elements, and length queries retain their checked numeric types.
  Static slice lengths use the same i32 bound conversion and normalization as runtime views.
  Closed slice bounds are materialized in the checked layout context; dynamic bounds
  retain runtime evaluation.
  Runtime array and slice length queries stay in MIR; const evaluation consults only
  its own array bindings and declaration catalog. Checked function assignments retain
  scalar storage types and tuple component types on the statement before materialization,
  so specialization and cloning require no metadata keyed by diagnostic locations.
  `runtime_materialization` selects the ordinary syntactic call graph before substituting
  constants in roots and selected functions. Its late worklist preserves runtime sample-rate
  and block-size variants through helpers and defaults without changing their checked types
  or layouts. Unused function bodies do not demand array values. Additional variants clone
  a body only when needed; the final variant moves it, and metadata and payloads stay shared.
  `runtime_defaults` expands omitted arguments before call selection. Nested runtime defaults
  use shared parameterless helpers to keep the call graph linear in source size; execution is
  never memoized. Processor hooks retain ordinary ownership, ordering, and activation guards.
  `compile_context` centralizes runtime call-context inheritance; MIR consumes the selected
  variants without rediscovering contexts. Exported message defaults are required metadata.
  MIR registers immutable array data only at its first actual load or view. Folded element
  reads and metadata queries emit no data. Aliases share a data ID by payload identity without
  hashing or copying contents. Shapes are checked per declaration; payload element types are
  checked once per shared payload and expected type. Typed programs retain only payloads
  referenced by materialized runtime code; aliases and clones share their immutable storage.
  Read-only arguments backed by cached immutable values borrow their data directly;
  mutable arguments copy into independent storage. Copies from mutable sources retain
  their snapshot semantics before later arguments execute.
  Const scopes borrow signatures from declaration nodes, and signature copies share default
  expression trees until specialization requires a rewrite.
- Analysis cores:
  - `expr_validation.rs`, `expr_typing.rs`, `expr_analysis/` — expression validation, typing, and environment construction.
  - `stmt_analysis/` — shared executable-flow statement analysis for defs, methods, events,
    block/sample bodies, and lowered task/proc bodies; init-specific state/resource construction;
    plus shared alias and indexed-binding helpers. Scope policies express the few legal-context
    differences without duplicating typing, assignment, or control-flow semantics.
  - `index_access.rs` — canonical source indexing access modes and unsafe receiver-call rewriting.
  - `port_coercion.rs` — port and parameter coercion.
  - `input_smoothing.rs` — validates input `ramp`/`lag` attributes and lowers positive
    durations to ordinary specialized stdlib instances, with default-value resets and
    sample-entry caches. Zero durations create no instances or state. Proc lowering
    refreshes input value parameters before each step; top-level MIR lowering installs
    the generated caches over the read-only input surface, including dynamic array reads.
  - `enum_support.rs` — enum display metadata and shared ordinal/storage domains. Enum identities remain
    nominal scalar types through checking and specialization; executable MIR uses `i32`.
  - `pipeline/namespace_flattening/{enums,type_rewriting}.rs` — enum registration, member constants, and
    named type resolution across namespaces, aliases, templates, and executable declarations.
  - `declaration_coercion.rs` — struct field, param, and buffer coercion.
  - `namespacing.rs` — namespace, `use`, and qualified-path resolution.
  - `io_state_helpers.rs` — input/output/state surface helpers.
  - `executable_owner_analysis.rs` — executable-scope owner scoping.
  - `builtins.rs` — builtin functions and compile-time constants.
  - `array_structs.rs` — array/struct helpers.
  - `decl_symbols.rs` — declaration symbol tables.
- `def`/generic machinery:
  - `def_semantics/` — thin `def` adapters over shared executable-flow analysis, `inference/`
    (call + return), `monomorphization`, and `overloads`. `call_types/scopes` owns their shared
    lexical traversal, branch joins, loop bindings, and termination rules.
  - `generic_specialization.rs`, `generic_specialization/proc_specialization.rs` — generic owner specialization.
- Processor lowering:
  - `task_lowering.rs` — owner-local task validation and lowering through a typed CFG, backwards
    live-across-yield analysis, fixed continuation-frame construction, resumable state-machine
    generation, and structured `await`/`reset` expansion. Proc tasks and top-level tasks share the
    same preparation path. Both use one generated resume helper per task. Top-level resume helpers request `never`
    in MIR so their callers share the state machine. Reset inlines a store to the program counter.
    The next start initializes the frame.
  - `processor_lowering.rs`, `processor_lowering/` — proc desugaring, `nested_proc_lowering`, `nested_paths`, `proc_local_defs`, `shape_helpers`, `generated_blocks`, `generic_proc_rewrite`, `global_proc_rewrite`.
    `declarations` shares normalized ports, parameters and buffers across nominal and physical
    shape planning, child-surface checks, nested call signatures and delegate validation. Whole
    input defaults remain available alongside expanded slots, and buffer metadata uses the
    ordinary typed buffer declaration. It also owns shared processor init-scope setup.
    `logical_types` describes source processor fields before
    physical flattening. `view_catalog`
    registers declared projections, generated operations and ordered resource captures;
    `storage_projections` supplies exact typed storage plans to `proc_storage`. Uniform arrays
    retain one declaration and constructor binding, with counted initialization and lifecycle loops.
    `projection_callbacks` composes enclosing callback handlers, and `projection_resources` shares
    the ordered capture plan between signatures and calls.
    `resource_recipes` interns root selection recipes independently of buffer identities. Helpers
    forward the base collections and resolve selectors in the declaration's scope at the selected
    operation, sharing the same recipe path as inherited child resources. Calls in these recipes
    use ordinary dependency selection and compile-context materialization.
    MIR `processor_resource_recipes` discovers an operation's inherited dependencies before
    preparing each owner frame once in declaration order, preserving shared binding identity
    and selector effects inside the selected branch.
    `mir_lowering/processor_elements` keeps explicit owned-array element sources as deferred
    resource environments. Selecting a copied row uses the same ordered recipe planner;
    copying its storage does not evaluate selectors or copy host descriptor pointers.
    Deferred expressions participate in the ordinary overload and monomorphization fixed point
    in their declaration scope. Dependency selection uses the shared recipe lookup for root and
    inherited bindings, so selector helpers retain each operation's compile context.
  - `processor_views.rs` — complete processor shapes and capture recipes used by call inference,
    specialization and MIR. Shapes contain declared projections and resource layouts; physical root
    instances and captured coordinates are values. Specialization and compile-context materialization
    retain the required shared owner adapters without constructing fake source calls.
    Materialized storage views are registered by function and binding after source checking,
    so later projection checks preserve owner access without inferring it from generated names.
    Lexical resource captures record the owner declaration ordinal and actual parameter at signature
    generation, including task resume helpers. Lowering consumes that metadata without recovering
    ownership from parameter names; lexical bindings retain their normal shadowing rules.
  - `processor_lowering/graph_lowering/` — graph inference/planning/emission/resolution/rewriting/surface/topology/validation/orchestration.
- `processor_lowering/entry_adapter.rs` — automatic construction and host-interface
  projection of an ordinary `Main` proc. Delegate exports are prepared before
  delegate lowering; other bindings use resolved proc shapes. Parameter refresh
  is scheduled before automatic block-pre hooks. Host controls stay separate
  from mutable proc state. The adapter emits ordinary construction, positional
  input calls, and stores; proc lowering owns execution rules, including input
  clamping and oversampling. Generated entry ownership preserves authored-state
  metadata. `TypedProgram::interface_name` supplies authored names to native
  project validation, CLI metadata, and MIR descriptors while executable module
  bindings retain their own scope. MIR and backends see the ordinary lowered
  program.
- `proc_call_rewrite.rs`, `proc_call_rewrite/call_arguments.rs`, `proc_call_support.rs`,
  `proc_resolution.rs`, `proc_state_rewrite.rs` — proc call lowering, named-argument and call-surface
  expansion, aliasing, and state symbol rewriting.
  Assignments retain whether their processor parameter semantics have been lowered. Constructor
  and builtin-init stores defer hooks to post-init; stores with scheduled hooks remain raw through
  owner rewriting, cloning, and specialization. Lexical projection lowering handles only pending
  writes, sharing the ordinary range and access checks without duplicating hook execution.
- `internal_names.rs` — internal symbol naming.
- `mir_lowering.rs` — transactional semantic-to-MIR lowering; owns executable storage/resources,
  events, functions, aggregate/reference shapes, recursive processor arrays, oversampling, and the
  canonical segmented process schedule.
  Checked tuple destinations use scalar assignment semantics after capturing their RHS once;
  numeric context, range normalization and processor parameter hooks are preserved.
  - `mir_lowering/{lowerer_core,scheduling,control_flow,expressions,calls,aggregates,slices,values}.rs`
    — focused construction domains kept behind one lowering transaction.
  - `mir_lowering/{data,data_slices,references,reference_joins,storage,retained_storage}.rs` — canonical data
    construction/copying, nominal slices, scalar/tensor reference arguments, branch-selected
    references, prepared fixed scratch, and pointer-free block selection reconstruction. Fixed
    scalar arrays of at most 256 bytes preferentially remain local within a conservative 64 KiB
    maximum across each active call path; overflow uses lifetime-reused instance scratch.
    Struct helper tensors use strided slice descriptors;
    fixed-data returns use caller-owned result storage.
  - `mir_lowering/param_arrays.rs` — clamped snapshots of ranged parameter arrays: process
    snapshots persist across segments, init/event snapshots are invocation-local, and helpers
    receive read-only references to the calling boundary’s snapshot. Logical host array
    metadata is preserved. `param_arrays/reads.rs` follows slice origins and transitive helper
    reads so unused arrays and length-only views do not allocate snapshots.
  - `mir_lowering/audio_outputs.rs` — per-sample audio-output cache initialization and single ordered
    commit, kept separate as the optimization-facing output transaction boundary.
  - `mir_lowering/processor_lifecycle.rs` — lifecycle-slot references reconstructed from captured
    processor roots and coordinates, including activation through selected-instance helper calls
    and block-boundary completion when a borrowed child's parent is not stepped. Scalar children
    share a single activation slot across their direct, borrowed, and enclosing parent hooks.
    A selected post operation completes active descendants before entering its owner's post body
    or task guard, including descendants borrowed through an inactive intermediate owner.
    Scalar root hooks use the existing BEGIN/END scheduler; dependency propagation follows
    forwarding and aliases back to owning storage, without adding activation checks to sample calls.
    Retained owned processor copies carry their resource environments separately from their new
    storage roots and participate in the same boundary scheduling as constructor-owned roots.
    Local cleanup initializes captured coordinates and choice tags to neutral values at entry;
    declaration guards still keep untaken resource recipes and physical references unevaluated.
  - `mir_lowering/tests.rs` — complete-program lowering regression coverage.

### `onda_mir` (`crates/onda_mir/src`)
- `lib.rs` — public MIR surface and schema version.
- `ids.rs` — deterministic typed IDs for program entities and resources.
- `types.rs` — target-independent scalar, aggregate, slice, and buffer types.
- `ir.rs` — program/interface/state/function model and executable operations.
- `call_graph.rs` — iterative call-graph traversal and dependency worklists.
- `analysis.rs` — backend-neutral call-transitive effects, reference access direction, and integer
  range facts.
  `analysis/resource_aliases` retains collection windows as a symbolic graph and translates
  demanded slot intervals through it, preserving precise resource identity without per-slot
  provenance expansion for dynamic windows.
- `local_references.rs` — shared MIR traversal for local reads, storage references, and reindexing.
- `memory.rs` — storage origins across slice definitions, reference arguments, and returns.
- `loops.rs`, `loops/facts.rs` — counted-loop recognition and reusable per-function facts for
  pointwise audio, memory independence and native loop-cost queries.
- `format.rs` — deterministic human-readable dumps for diagnostics and golden tests.
- `validate.rs` — structural/type validation and explicit trusted-producer provenance for unchecked
  bounds and proven-safe slice-copy overlap.
- `passes.rs`, `passes/{bounds_proofs,cse,state_promotion,settled_loop,loop_distribution,loop_peeling}.rs` — backend-neutral
  canonicalization, integer/float-range-based bounds and exact-cast proofs, conservative scalar
  CSE, bounded alias-safe scalar-state promotion, portable settled-loop versioning, dead-value/parameter
  cleanup, and backend-selected loop distribution and first-iteration peeling with proven
  remainder-predicate folding.
- `json.rs`, `messagepack.rs` — inspectable and compact transports over the same versioned schema.
- The production contract is documented in the [MIR reference](mir.md).

### `onda_codegen_llvm` (`crates/onda_codegen_llvm/src`)
- `lib.rs` — public JIT/AOT API. The sole `TypedProgram` JIT path lowers to validated MIR before
  native codegen; direct MIR entry points accept `onda_mir::Program` without a frontend side channel.
- `mir_metadata.rs` — runtime descriptors derived from MIR plus the exact physical offsets selected
  by native codegen.
- `runtime_metadata.rs` — shared runtime descriptor types and accessors populated exclusively from
  MIR-native metadata lowering.
- `runtime_validation.rs` — runtime binding validation.
- `target_config.rs` — target triple / CPU / features / reloc / code-model / opt-level config.
- `primitives.rs` — LLVM primitive helpers.
- `aot_artifact.rs` — AOT object metadata/sidecar model, populated from MIR-native layout and
  interface descriptors.
- `orc_backend.rs`, `orc_backend/` — ORC backend assembly and lowering:
  - `mir_native.rs`, `mir_native/{function_emitter,jit_runtime,pipeline}.rs` — production
    validated-MIR-to-LLVM lowering, function-body emission, ORC JIT, targeted LLVM IR/object
    emission, ABI layout, native process/event handles, and multi-stage DSP IR optimization
    (`settled_loop`, `delay_decouple`, `loop_distribute`, `cascade_wavefront`, `phasor_opt`,
    `recurrence_reassoc`, `inline_math`, `bounded_fptosi`, and `target_tuning`). Portable MIR
    `settled_loop` handles source-level fixed-point cones for both Binaryen and LLVM, while LLVM's
    `settled_loop` skips MIR-tagged `onda.settled_fallback` branches and covers post-inlining/SROA
    state promotion and fast-math error-decay snapping.
  - `jit_utils.rs`, `llvm_helpers.rs` — target-machine, pass-pipeline, ORC, and LLVM initialization
    support shared by MIR JIT and AOT emission. `build/llvm_link.rs`, `build.rs`, and
    `native/target.cpp` share a single supported AOT target list (`X86`, `AArch64`, `ARM`,
    `WebAssembly`, plus the native host target) intersected with `llvm-config --targets-built` so
    static LLVM builds link and initialize the exact same target set.

### `onda_compiler_web` (`crates/onda_compiler_web/src`)
- `lib.rs` — browser-safe source-to-MIR front half. The Wasm exports compile one source or a virtual
  multi-file workspace or immutable project image entirely in memory, resolve `std/...` from the
  embedded standard library, return structured JSON diagnostics and exact source graphs, and expose
  host-neutral project image, materialization, typed-buffer, format-version, and MIR-schema APIs.
  The native test API uses the same path.

### `onda_realtime` (`crates/onda_realtime/src`)
- `lib.rs` — allocation-free, idempotent audio floating-point setup for executing host threads.

### `onda_host_protocol` (`crates/onda_host_protocol`)

- `events.json` — single canonical MIDI and host-context event catalog consumed by browser hosts and
  generated into Rust constants for runtime validation and language-server completion.
- `src/lib.rs` — catalog types plus exact name, type, and parameter-order matching.

### `onda_processor_abi`

- `crates/onda_processor_abi/src/lib.rs` — serializable/deserializable processor descriptor owned
  outside every compiler/backend crate.
- `crates/onda_processor_abi/src/payload.rs`, `payload/` — compiler-free recursive message schemas,
  canonical tensor planning, checked wire preparation, and reusable host encoders/decoders shared
  by native and WebAssembly integrations.

### `onda_runtime` (`crates/onda_runtime/src`)
- `lib.rs` — instance lifecycle, canonical status-returning execution, snapshots and output batches.
- `bindings.rs` — eager binding validation and pointer-table updates; process readiness checks.
- `parameters.rs` — exact parameter writes, numeric controls and held control-output reads.
- `tests/` and integration tests — lifecycle, binding, allocation/deallocation and execution parity.

### `onda_api` (`crates/onda_api/src`)
- `lib.rs`, `metadata.rs` — C ABI surface (single-source, direct filesystem source/project input,
  exact in-memory source-graph, and project-image compilation; complete filesystem watch
  projections; program-owned filesystem project defaults without an intermediate portable image;
  host-neutral project capture/load/serialization/materialization and typed buffer assets; source
  snapshot metadata and syntax-aware reference rewriting; create/process/destroy; bind/set;
  metadata queries; event trigger; state snapshot/restore).

- `value_info.rs` — immutable program-owned value, buffer and message records with cached enum JSON.
- `payload_layout.rs` — borrowed message plans and tensor descriptors plus allocation-free C layout
  queries from logical lengths or packed bytes, sharing the processor ABI's checked traversal for
  both events and delegates.
- `source_info.rs` — borrowed source graph, project buffer and materialization records.

### `onda_cpal` (`crates/onda_cpal/src`)
- `lib.rs` — CPAL 0.18/PipeWire device discovery and stream setup, allocation-free input/output callbacks, FP-mode setup, and lock-free SPSC sample transport.

### `onda_daemon` (`crates/onda_daemon/src`)
- `lib.rs` — session manager and transport entry points.
- Analysis sessions and document overlays are re-exported from `onda_semantics::AnalysisSession`.
- `run_session.rs` — live JIT instance lifecycle, validated initial and replacement buffer binding,
  param updates, and `render_block`.
  Prepared runs expose metadata and accept validated controls and buffer bindings without executing
  authored initialization. `restart` initializes with the complete restored state; processing and
  events reject uninitialized instances. Playback with `--start-paused` and daemon metadata queries
  use this preparation path. Running buffer replacements continue to rebuild and initialize.
  `run_session/audio_ports` owns naturally aligned storage of each declared primitive type and
  allocation-free conversion to/from the host's interleaved `f32` audio stream. Integer inputs
  use saturating truncation and boolean inputs use nonzero comparison; events retain their
  independent schema-driven payload encoding and precision.
  `prepare_processing` provides exclusively borrowed prepared processor calls without host
  rendering or output collection for benchmarking.
  `PreparedRunBuffer` owns validated samples and precomputed waveform data; replacement
  returns retired instance/storage ownership for reclamation outside the render producer.
- `run_session/param_smoothing.rs` — host-owned linear ramps for continuous float controls.
  Prepared indexed entries and a preallocated active list avoid descriptor searches and allocation
  during block updates. Targets remain available to the UI and restart separately from rendered
  values. Hosts can change the duration live; zero settles active targets and disables ramps,
  while positive changes restart active ramps from their published values. Ramp storage is
  prepared even when initially disabled so enabling it needs no render-time allocation.
  The compiler and processor snapshots contain no parameter smoothing state.

### `onda_run` (`crates/onda_run/src`)
- `child_session.rs` — playback child lifetime, readiness messages, and bounded UTF-8 diagnostics.
- `controller_startup.rs` — native child restoration barrier. Children start paused; validated
  control and buffer acknowledgements complete before `play` initializes and processes. Failed
  restoration terminates preparation so retrying restores the complete state again.
- `controller_project.rs` — Save As captures effective compile constants and current buffer
  bindings, including CLI selections and later UI replacements or clears.
- `control_client.rs` — controller-side JSON control connection and requests.
- `playback/control_reader.rs` — byte framing that retains partial requests across socket timeouts.
- `param_value_json.rs` — lossless scalar control transport, including decimal strings for `i64`.
- `event_value_json.rs` — recursive event/delegate JSON transport, preserving exact `i64`
  strings and special floating-point values, including negative zero.
- `lib.rs` — run controller wiring real-time audio to a daemon run session, with one revisioned raw
  filesystem watcher for the entry, transitive non-stdlib sources, project manifest/entry/assets,
  unresolved recovery paths, path-targeted snapshot validation, and disk fallback for partial
  watcher coverage. Recovery uses shared non-recursive ancestor subscriptions, including paths
  whose parent directories do not exist yet. Degraded paths are checked once per second;
  metadata validated against a content check avoids rereading unchanged files during fallback.
  Native invalidations always validate contents, regardless of metadata. Reattached and newly
  reachable watch roots receive a content check after registration, so edits during the handoff
  invalidate the compiled snapshot before the controller acknowledges the change.
- `source_graph.rs` — frontend dependency discovery for editor reloads, sharing native Run’s
  source manifest and project recovery paths, including incomplete graphs. Graphs carry SHA-256
  hashes of captured documents and project files so editors can validate the discovery-to-watch
  gap. Daemon `run_sources` resolves open-document overlays for language clients; overlay paths
  remain watchable without claiming their in-memory contents are disk hashes.
  Playback and metadata replies, including failed builds, report the exact
  compiled source manifest and hashes of the manifest/asset bytes actually loaded. The frontend
  retains rejected UTF-8 bytes and failed reads so failure fingerprints never reread restored files.
  Playback reports these
  graphs only with `--report-sources`, which editor hosts opt into alongside `--control-json`;
  native Run owns its watcher and skips this work.
  Project recovery paths and manifest fingerprints come from one read, including invalid manifests.
  Metadata errors carry their graph in `result.sources`; playback failures emit a `sources` event
  before exiting, including failures while resolving project manifests, constants, and assets.
  Resolution retains fingerprints before parsing or decoding can fail; unavailable paths have
  null hashes, while paths rejected before reading remain watchable without a content hash.
  Failed graphs retain previous dependencies until a complete graph replaces them.
- `playback.rs` — preallocated render producer and optional `--control-json` TCP control server; delegates the device callbacks and SPSC transport to `onda_cpal`.
  The listener polls for connections, but accepted client sockets explicitly use blocking
  reads with a bounded timeout. This prevents platforms that inherit nonblocking listener
  flags from spinning on idle control connections, including while playback is paused.
  Input/output queues are allocated after compilation, using the program's channel counts
  because channel mapping happens at the device callback. Their capacity is measured in
  complete program-channel frames; many-output patches retain the same render-ahead budget.
  Events use bounded reusable storage, inline MIDI payloads, and borrowed iterator dispatch.
  `playback/output_worker.rs` transfers a fixed pool of packed output buffers to a consumer that
  decodes delegates and formats prints. Saturation drops output with explicit occurrence counters;
  the producer neither blocks waiting for a packet nor decodes discarded output.
- `playback/buffer_worker.rs` — bounded background file loading, decoding, validation,
  waveform preparation, and retired-storage reclamation. Per-buffer revisions reject
  loads superseded by a later bind or clear. Control clients remain responsive during
  loading; the render producer commits prepared storage between blocks. Replacement
  rebuilds and initializes an already running instance at commit, since init may access other
  writable buffers. File contents are owned snapshots after loading; later path changes
  cannot invalidate their memory, and project asset watching retains its reload policy.

### `onda_lsp` (`crates/onda_lsp/src`)
- `lib.rs` — public LSP entry point used by `onda lsp`.
- `server.rs` — JSON-RPC transport, document and watched-file notification state, dependency-aware
  cache invalidation, snapshot-based diagnostic workers, request dispatch, and integration tests;
  parsed worker results transfer directly into the main-thread cache;
  the server does not own an OS filesystem watcher.
- `server/diagnostics.rs`, `server/completion.rs`, `server/navigation.rs` — diagnostics, contextual
  completion, hover, signature help, and definition handling.
- `server/param_domain.rs` — parameter-domain and integer-binding-range completion/token contexts.
- `server/language_intrinsics.rs`, `server/unsafe_index.rs` — shared compiler-known statement and
  unchecked-intrinsic signatures/documentation used across completion and navigation.
- `server/namespace_resolution.rs`, `server/position.rs`, `server/path_utils.rs` — namespace, source-position, and path support.
- `server/semantic_tokens/{mod,ast_index,source_fallback,tests}.rs` — semantic-token indexing, incomplete-source fallback, and tests.
- `formatting.rs` — AST pretty-printing for graph inspection, documentation, and editor details.

### `onda_cli` (`crates/onda_cli/src`)
- `main.rs`, `main_tests.rs` — binary entry and integration tests.
- `args.rs` — CLI argument parsing.
- `compile_cmd.rs` — `onda compile` (check / IR / obj / `--dump-graph` / cross-target).
- `bench_cmd.rs` — `onda bench`: repeated prepared native processor calls with untimed setup/warmup,
  shared project/buffer/parameter handling, and text or JSON timing reports.
- `run_cmd.rs` — `onda run` / `run play` / `run render` dispatch.
- `daemon_stdio.rs` — `onda daemon stdio` JSON transport.
- `diag_print.rs` — terminal diagnostic rendering.

### Shared GPU run screen (`crates/onda_ui`, `crates/onda_gpu`, `crates/onda_scope`, `ui/gpu`)

All run hosts use `onda_ui`; hosts retain audio, compilation, files, clipboard,
persistence, and event-loop ownership. The [UI host API](ui-api.md) defines the
embedding contract. [GPU UI development](../ui/gpu/README.md) owns build, staging,
and validation instructions.

| Module | Responsibility |
| --- | --- |
| `onda_ui::RunUi` | Screen state, host messages/commands, and coordination of editing, interaction, and presentation. |
| `onda_ui::{interaction, editing}` | Pointer/touch ownership, focus, menus, MIDI notes, drafts, selection, and composition. |
| `onda_ui::{layout, panels, controls, scrollbar}` | Visible scene construction, cached structural layout, and viewport geometry. |
| `onda_ui::scheduling` | Advance timed state without drawing and combine internal deadlines into one optional host wakeup. |
| `onda_ui::FramePacer` | Optional host-owned cadence arithmetic, shared by Rust, C, and Wasm hosts. Caller-supplied rate and timestamps; no timers, retry policy, or render enforcement. |
| `onda_ui::Renderer` | Instanced WGSL shapes, cached glyphon text, scope traces, and meter buffers; accepts a host-owned wgpu device. |
| `onda_ui::{surface, ffi, web}` | Surface presentation and optional C/Wasm adapters. |
| `onda_gpu` | Standalone winit window/input and `onda_run::RunController` adapter. |
| `onda_scope` | Bounded peak capture, min/max envelopes, and the shared OSQ1 codec. |
| `ui/gpu` | Browser canvas scheduling, native textarea input, and host bridges. |

Scene and shaped-text revisions are independent of waveform and meter data.
Visible rows are culled and clipped; structural control/event layout survives
value, hover, and scroll updates. Name indexes keep control value patches and
event preservation linear. Numeric domain conversion comes from
`onda_mir::ParamDomain`. Primary
fonts are bundled; script fallbacks load only when visible text needs them.

Interaction owners release notes and end host gestures before source/schema
replacement or suspension. A settled scene resolves hidden drafts: valid text
commits, invalid or unfinished composition cancels, and focus is released. Hosts
drain commands and refresh native text state after rendering as well as input.
Asynchronous metadata uses the API's schema-readiness barrier; saved event values
require matching ordered argument names, shapes, and defaults.

Capture follows meter and waveform visibility independently and stops for hidden
views. Stock hosts target one 30 Hz visualization stream with a 1,024-frame
waveform window. Meter-only capture uses per-channel peak atomics and skips the
waveform ring. Envelopes retain extrema in two-physical-pixel buckets, capped at
512 columns and 64 channels; identical data retains its revision.

Standalone and VS Code request bounded scope envelopes over the playback socket.
Request identity prevents late replies from replacing newer capture/session
state. Plugin snapshots cross the C boundary as floats and use the shared reducer.
Browser editors use an AudioWorklet peak clock and attach per-channel analysers
only while a waveform is visible; reusable OSQ1 bytes cross the iframe/Wasm
boundary without JSON sample arrays.

The UI's `update()` advances timed state/layout without drawing; hosts drain
commands and draw changed revisions. `wake_deadline()` combines internal timed
work, and C/Wasm expose it as a relative millisecond delay. A wakeup may publish
commands without changing pixels. Hosts choose their own frame cadence and
coalesce input/state redraws independently of audio/data polling. Stock hosts
explicitly choose 60 Hz through `FramePacer`. Native hosts prefer mailbox
presentation through `PresentMode::MailboxOrFifo`; browser hosts use FIFO. Both are
tear-free and use a maximum frame latency hint of two to allow CPU/GPU overlap.
Surface capabilities and the resolved mode are exposed;
unsupported explicit modes fail without changing the existing configuration.
The native window sleeps until worker events, UI deadlines, capture deadlines,
or source-watch maintenance require work. Browser frames coalesce pending values,
visualization, and backing-store resize with `requestAnimationFrame`. Hosts suspend
drawing when hidden. Color conversion follows the render target's color space.

Host-provided `inputControls` use the same scalar editors as `params`, with
independent layouts, smoothing, and Reset. Hosts decide which inputs belong in
that bank and mark externally routed inputs read-only. Stock standalone and
browser hosts leave it empty; the plugin supplies its control-input mappings.

## Practical navigation entrypoints

- Language/front-end behavior: `onda_frontend/src/parser/*`, `onda_semantics/src/lib.rs`.
- Host-selected compile constants: the loader retains root `config const` declarations, immutable
  `onda_semantics::CompileInputs` are applied before namespace/shape preprocessing, and all native,
  C, CLI, virtual-project, project-image, and browser entry points converge on that semantic path.
- Proc lowering path: `processor_lowering.rs` → `processor_lowering/*` → `proc_call_rewrite.rs`.
- Graph lowering path: `processor_lowering/graph_lowering.rs` → `graph_lowering/*` (inspect via `onda compile --dump-graph`).
- Production native lowering: `onda_semantics::lower_program_to_optimized_mir` →
  `orc_backend/mir_native.rs` → `mir_metadata.rs` / `aot_artifact.rs`.
- Browser path: `onda_compiler_web` → MIR MessagePack →
  `packages/onda_binaryen_web` → DSP Wasm + host metadata →
  `packages/onda_processor_abi` validation → shared `ui/playground` runtime →
  `examples/web/onda_wasm_playground` or website `/playground/` host.
- Packaged browser/Node compiler: `packages/onda_wasm_compiler` composes those first two boundaries,
  verifies their schema handshake, and exposes source/project-to-artifact APIs without exposing the
  trusted MIR transition to ordinary consumers.
- AOT browser deployment: native compiler-only MIR helper →
  `packages/onda_binaryen_web` at build time → complete Wasm artifact →
  `examples/web/onda_wasm_aot_sample_player`.
- Runtime API usage: `onda_runtime/src/lib.rs`.
- C ABI surface: `onda_api/src/lib.rs`, `include/onda.h`.
- Analysis sessions: `onda_semantics/src/analysis_session.rs`; run sessions: `onda_daemon/src/run_session.rs`.
- Real-time playback: `onda_run/src/{lib,playback}.rs`.
- LSP: `onda_cli/src/main.rs` dispatches to `onda_lsp/src/lib.rs` → `server.rs` / `server/*`.

## Runtime and codegen architecture

- ORC JIT is the native execution backend. Public `TypedProgram` JIT entry points unconditionally
  route through semantic-to-MIR lowering and the production MIR-native ORC implementation; `onda
  compile` emits target-aware LLVM IR or objects through the same MIR lowering. There is no direct
  `TypedProgram`/frontend-AST LLVM backend.
- Native JIT metadata and AOT sidecar metadata come from validated MIR plus codegen's selected byte
  offsets. Parameter, state, audio/control I/O, buffer, input-event, delegate, print-site, source,
  export, and target information
  therefore cannot drift from the executable layout through a separate `TypedProgram` walk. The
  processor descriptor also maps each packed snapshot segment to its physical state offset,
  records the little-endian scalar encoding and post-init restore base, and declares the
  resolved target pointer model plus artifact integration profile.
- `onda compile <file> --emit mir` exposes deterministic MIR for inspection, while `--emit mir-json`
  emits inspectable current-schema interchange and `--emit mir-messagepack` emits the compact production
  transport. In a browser, `onda_compiler_web` produces the same MessagePack directly from in-memory
  source and embedded `std/...` modules.
  `packages/onda_binaryen_web` consumes the current schema, including explicit control mirrors, checked slice
  construction, reference windows, and function attributes, and returns DSP Wasm plus physical
  state, snapshot, interface, input-event, delegate, print-site, source, buffer, and import metadata.
- The [processor ABI](https://onda-lang.org/docs/processor-api/) defines the shared logical processor contract. LLVM emits
  relocatable objects for native and WebAssembly targets and leaves linking to the application;
  Binaryen emits a complete core-Wasm module because browsers expose no linker. Target triples
  select LLVM's platform ABI and object representation without changing the logical Onda ABI.
- Multi-stage target-aware LLVM optimization pipeline (`default<O3>` with host/target settings)
  augmented with targeted DSP LLVM IR passes: constant-state promotion and settled-loop versioning,
  loop distribution / invariant `frem` hoisting / affine phasor elimination, ring/delay-line
  decoupling, target-aware SLEEF vector math linking, and post-O3 bounded `fptosi`, wavefront
  cascade vectorization, and recurrence-height minimization. Strict IEEE-754 operations are
  preserved whenever `--fast-math` / `reassoc` is not authorized. Backend-neutral MIR handles
  structured-control-flow settled-loop versioning, scratch-buffer loop distribution, and
  authoritative float-bound / exact-integer-cast proofs (`Cast.exact_int`) shared by both LLVM and
  Binaryen; LLVM IR passes handle post-inlining / post-SROA scalarized recurrences, hardware SIMD
  chunking, and target-specific vector math lowering.
- Hosts own thread floating-point policy. The optional explicit helper establishes x86 FTZ/DAZ or ARM64 FZ on each
  call; runtime execution never changes the host policy implicitly.
- Compile-time block size per program/instance; no callback-time allocations for compiler-managed DSP state (all setup happens during instance creation/init).
- Runtime init, events, and processing use prepared buffer descriptor tables; omitted slots are
  prepared as neutral descriptors rather than blocking execution. Binding validates and updates affected slots immediately,
  without implicitly rerunning init.
  Buffer-write metadata conservatively joins writes reachable from init, process, and exported
  events, including generated proc-init paths. Segment variants exist for hosts that split a logical
  block around sample-accurate events:
  - `process_checked_segment(instance, start_frame, frames, flags)`
  - `prepare_process(instance)` / `process_unchecked_segment(...)`
  - readiness checks initialization and required audio bindings; buffer references resolve directly
    through those tables, so rebinding cannot leave pointer-bearing derived state stale.
  - native codegen snapshots each used direct buffer descriptor field once at process/event entry,
    exposes the validated primitive alignment on accesses, and marks external-buffer memory as
    disjoint from audio outputs. Dynamic buffer-collection selection remains table-driven. This
    keeps rebinding between calls while allowing loop-invariant descriptor reuse and SIMD.
  - segment variants keep full-block base pointers and JIT-loop local frames `[0, frames)`, addressing bound I/O at `start_frame + local_frame`.
  - flags `ONDA_PROCESS_BEGIN_BLOCK` / `ONDA_PROCESS_END_BLOCK` drive block hooks only; they do not imply an implicit runtime cursor.
- The MIR schema defines the `(start_frame, frames, flags)` process signature and checked
  `process_frame` audio addressing. The native wrapper validates segment bounds
  and the flag mask; zero-frame segments are legal. The Binaryen wrapper and reference
  AudioWorklet implement the same scheduling contract. The worklet maintains the host-side
  compile-block cursor needed when Web Audio callback sizes differ from the compiled block size.
- Entry-point behavior: omitted buffers use neutral prepared descriptors; each top-level ranged
  parameter used by an entry point is hoisted and clamped once at the start of init, each event, or
  each logical process block; top-level ranged inputs are clamped once per sample; ranged proc
  parameters are clamped once when stored and are not reclamped when read. Floating NaN maps to the
  range minimum at these generated clamp boundaries. Host-triggered events run synchronously via
  index dispatch. Events and delegates use one recursive message schema: wire data is packed
  little-endian in parameter and depth-first field order, with one contiguous tensor per primitive
  leaf; a runtime slice contributes one `i32` logical length followed by its leaf tensors. Event
  entry points preflight the complete wire payload into aligned workspace before handler execution.
  Source delegates lower to direct synchronous subscription calls. Top-level
  delegate publication and authored printing remain explicit observable MIR effects as
  `PublishDelegate` and `PublishLog`. Init, process, and input-event entries accept one optional
  `ExecutionOutput` containing independent caller-owned delegate and print batches. Init and process
  entries reset supplied counters and one shared output sequence on entry; an event entry does the
  same before input preflight, so rejected input returns empty batches. Entries
  append complete packed records without allocation. Hosts merge the two batches by sequence before
  delivery. Generated failure
  clears incomplete delegates while retaining diagnostic print records. Native and Binaryen
  backends share the same logical layouts. Web Audio transports raw print records out of the audio
  callback and formats on the main side; daemon, CLI, and run hosts likewise decode bounded batches
  outside generated execution. Run UIs deliver prints and subscribed delegates in call-local source
  order. See the [host output guide](https://github.com/onda-lang/onda/blob/main/docs/host-output.md) for collection and
  decoding examples.

### Optimization boundaries

LLVM is the primary performance target. Prefer shared MIR proofs and simplifications; retain a
clear native gain when its Wasm cost is modest and measured. Generated code size has no independent
budget: accept growth from inlining, unrolling, specialization or vectorization whenever it improves
measured runtime performance. Assess instruction-cache effects, register spills and audio callback
latency through runtime measurements. Vector widths, inlining, instruction selection, and
register-pressure decisions belong to backend cost models. Keep numerical permissions explicit
and validate results as well as elapsed time.

The [MIR pass contract](mir.md#backend-neutral-passes) describes legality
and invalidation in detail. The main opportunities exposed to backends are:

- Ordinary source indexing clamps each coordinate independently for every nonempty indexable
  surface. Integer storage ranges preserve `i32`/`i64` interval facts through MIR, and the shared
  whole-program analysis carries them through statically resolved read-only call boundaries and
  scalar returns. The shared bounds-proof pass removes clamping or checks when the complete
  coordinate interval is known to fit. Path-sensitive integer comparisons also prove fixed-array,
  state-array and dynamic slice accesses, including loops bounded by the minimum of several slice
  lengths. Compound boolean guards retain their branch facts, and guarded unit-step loops retain
  a proven lower bound without assuming wrapping arithmetic is monotonic. These proofs
  track value identities through copies, writes, branches, and loops; escaped local storage
  remains conservative. Affine derived indices are expanded only when every intermediate is
  proved not to wrap. Affine queries visit their definitions and current branch constraints,
  without scanning unrelated expression history. The resulting unchecked MIR operations benefit every backend.
  Slice descriptor length caps propagate through definitions, subslices, value arguments and
  returns; payload writes do not invalidate a descriptor's length. Unknown external lengths and
  mutable descriptor references remain conservative.
  Explicit `read_unsafe` / `write_unsafe` calls instead
  establish a programmer-owned unchecked boundary and are memory-unsafe when any coordinate is
  invalid.
- MIR common-subexpression elimination reuses pure scalar expressions whose operands and saved
  results remain stable. Memory and descriptor operations stay outside this pass; backend
  optimizers handle load/store forwarding using their own alias analysis.
- After bounds checks are resolved, MIR lowers power-of-two integer wraps to source-width masks.
  The masked offset preserves the original signed interval in subsequent range analysis.
- MIR optimization propagates proven integer argument constants and removes unreachable functions,
  unused internal parameters, and forwarding arguments to a fixed point after semantic validation.
  Call-graph worklists propagate effects and integer ranges to affected functions. `OptimizedProgram`
  retains final analysis facts for backend consumption; mutations require a new optimization boundary.
  It retains a parameter when any call site uses fallible argument preparation, preserving checked
  fixed-range and dynamic-slice addressing even when the callee does not read the reference.
- MIR storage origins preserve owned-object identities and possible contiguous element ranges through
  views and calls, including different views passed to the same helper. MIR folds common descriptor
  lengths and removes proven slice construction and window checks. Native lowering computes
  reference alignment from exact element offsets or a proven common power-of-two offset divisor;
  dynamic aligned windows retain that proof even when their exact ranges are unknown. Alignment
  never implies disjointness; overlapping views keep the same identity.
  LLVM alias scopes share proven disjoint groups of accessed origins, avoiding a full complement
  list per state object. Overlapping unions refine those groups without discarding disjointness
  facts; mixed origins receive only negative alias facts. Pointwise audio proofs allow a native
  guarded vector path when every pair involving a write is disjoint or exactly equal, with
  partial overlap using the original loop.
  Transitive MIR effects preserve that proof through memory-free scalar value-only helpers that
  cannot fail or loop indefinitely; LLVM retains responsibility for inlining and vectorization.
- Bounded counted array and known-shape slice loops have a shared MIR dependence proof, including affine forward and
  mirrored indices and straight-line helper calls. Every pair involving a write must use separate
  owned objects, disjoint index ranges or stride residue classes, or the same injective index
  expression. Array references may join several owned state regions across call sites; comparisons
  include each region's offset in its backing object. Every possible view undergoes the same
  dependence checks. Runtime loop limits use their proven upper bound to cover all possible iterations;
  negative or zero counts remain empty. Unknown references,
  wrapping address arithmetic, unsupported control flow and hidden dependencies reject the proof.
  LLVM access groups carry it through inlining without relaxing floating-point order. A separate
  native cost policy keeps short floating-point copies scalar on AVX2 targets without AVX-512;
  larger loops and arithmetic kernels retain LLVM's ordinary vectorization decisions.
  Loop queries share one immutable per-function summary and lazily collected descriptor origins;
  each dependence proof tracks only the locals it uses, including inside helpers.
- Portable MIR preserves fused rendering and reduction loops. LLVM selects the shared MIR
  distribution pass at JIT/IR/object emission: large fixed loops with independent expensive math
  and an already-materialized result may split rendering from an ordered sum. The transform
  preserves addition order and introduces no scratch arrays. Calls, failures, unresolved aliases,
  and coupled reductions prevent distribution. Unchanged programs are borrowed; changed programs
  are revalidated with fresh analysis facts. Binaryen retains the fused schedule while its array
  math remains scalar, avoiding the cost of an extra traversal without vector-math gains.
- Native scheduling also separates the first iteration of large fixed counted loops when an
  equality/inequality predicate distinguishes that iteration. Shared MIR summaries follow value
  arguments through helpers, without relying on processor names, array capacities or reference
  exclusivity. Peeling copies the original operations and increment in order, retaining failures,
  aliases and synchronous effects; modified/escaped induction variables and early exits reject it.
  The summaries guide profitability only. The counted-loop proof also folds equality/inequality
  comparisons against the initial index within the remainder, following local copies only while
  every incoming path preserves their identity. Function-wide escape facts exclude locals exposed
  through views or references, including aliases created before a loop. Writes and call results
  invalidate other copy facts; no loop-carried copy is assumed. The first iteration retains its original
  comparisons. LLVM's ordinary inlining and dependence analysis decide whether the remaining loop
  can vectorize. Binaryen keeps the original schedule.
- The standard library keeps selected coefficient derivations at their update rate. `OnePole`
  and `Pan3db` cache results only while their source parameters remain equal, with
  explicit validity state for initialization and recomputation at each changed assignment.
  NaNs recompute because they do not compare equal. These are processor-owned caches, not a
  compiler-wide promise to skip user parameter hooks; events, segments, and snapshots retain
  their ordinary semantics.
- LLVM codegen enables reassociation, contraction and ignoring signed zero by default across
  JIT and AOT entry points, including embedded use. Use `--strict-math` for strict arithmetic or
  `--fast-math` for the full set of LLVM relaxations. Binaryen defaults to strict arithmetic and
  exposes one fast-math switch covering its full set of relaxations.
  Vector math is automatic: Linux/macOS x64 and ARM64, and Windows
  x64 MSVC, use SLEEF VFABI mappings selected from resolved LLVM CPU features. After application
  optimization, the backend resolves newly introduced fixed-width vector `exp2` intrinsics using
  the same legal target variants, links only the used ISA/precision bitcode, internalizes helpers with
  a private register calling convention, and discards unused functions. SLEEF keeps its own strict
  arithmetic policy even under application fast math. Both JIT code and AOT objects contain the
  implementations, including cross-target objects; there is no separate SLEEF library or flag.
  Scalar tails use platform libm, whose addresses are registered explicitly for ORC.
  IR inspection includes source line tables for LLVM remarks; JIT and object emission omit them.
- Native state arrays of at least 256 bytes start at 64-byte boundaries, avoiding split SIMD
  accesses after irregular array lengths. Owned state allocations and clones preserve that
  alignment, including with host allocators; LLVM entry-point attributes expose the guarantee
  through derived pointers and slices. Portable snapshots contain only logical elements.
- Binaryen vectorizes proven independent straight-line f32/f64 sample loops with scalar tails.
  Runtime guards admit disjoint or exactly in-place audio buffers; partial overlap uses scalar code.
  Invariant reads include state and interface controls, whose MIR place base is `param`.
  A separate SIMD path uses the shared MIR counted-loop and dependence proofs carried in
  optimized MIR to handle fixed-size state banks with independent element updates and an
  ordered floating-point sum. It can inline straight-line calls and pack f32, f64, or mixed-precision
  operations. It updates four elements at a time and adds their results in source order. A partial
  final group runs the scalar loop. Banks below 16 iterations stay scalar when
  the alternate branch runs a loop without an ordered-reduction proof. Unsupported shapes keep the scalar
  implementation. The processor ABI guarantees that instance state is disjoint
  from host audio storage.

  The pass is enabled by default. Standard-library smoother and filter banks ran faster
  across Node, Chrome, and Firefox. The cost of a cheap `f64` index-cast loop varied by
  runtime. See the [ordered state-bank SIMD measurements](../scripts/bench/README.md#ordered-state-bank-simd).

  Outside initialization, Binaryen can prepare fixed instance-state addresses at function entry.
  If address caching or SIMD would exceed the Wasm local limit, it lowers the function again
  with inline addresses and scalar loops. Dynamic indices and state reads stay at their use sites.
  After inlining, the Wasm backend can compute field addresses at their guarded loads and
  stores when at least twelve eligible pointers are live across the same loop decision.
  Only functions with a loop containing enough address definitions and a two-sided branch
  enter SSA preparation and cleanup for this optimization. Smaller groups and branches
  testing a just-assigned literal keep their shared addresses. Each base and index must stay stable through its uses.
  Fields derived from the same entry snapshot can share a base plus an i32 displacement.
  Memory operations and bounds checks keep their evaluation order.

## Browser build and verification

- `npm run build --workspace @onda-lang/wasm-compiler` builds the Rust frontend and JavaScript glue
  with `wasm-pack --release`, then runs the npm-pinned Binaryen `wasm-opt -O4` over the frontend
  module. The internal `--no-opt` flag prevents wasm-pack from downloading and running a different
  optimizer release. The build also uses `cargo-about` 0.9.2 to generate complete Rust dependency
  license text from the locked cross-platform dependency graph. `dist/build.json` records the
  optimizer policy and size reduction, and package tests verify that the optimized bytes are the
  ones shipped. Generated DSP modules use their
  independent Binaryen O4 compilation policy and are not redundantly post-optimized.
- `npm run test:web` tests the ABI, Binaryen, Web Audio, and compiler workspaces.
  `npm run test:pack --workspace @onda-lang/wasm-compiler` packs and installs all four public
  tarballs in an empty project, then compiles a smoke source through the published package layout.
- The top-level `[workspace.package].version` is the single authored product version.
  `scripts/sync-package-versions.mjs` updates workspace-owned `Cargo.lock` entries, discovers all
  `@onda-lang/*` packages, and updates their npm manifests plus the root workspace lockfile.
  Compiler builds, CI, and release packaging invoke it automatically; the JavaScript runtime
  version module is generated.
- Tag releases publish the four npm packages in dependency order with OIDC trusted publishing and
  provenance; no registry token is stored in GitHub. Each package's npm settings must authorize
  `onda-lang/onda` and `.github/workflows/release.yml` as its trusted publisher before relying on
  the tag job; newly reserved package names may need a one-time registry-owner bootstrap first.
- `npm run build:website` builds the compiler/GPU bundles and versioned, content-addressed
  website assets, regenerates `docs/stdlib.md`, and packages the example catalog with its
  source dependencies. `website/stage.sh` verifies the staged assets and product version.
  The [playground example](../examples/web/onda_wasm_playground/README.md) and
  [AOT sample player](../examples/web/onda_wasm_aot_sample_player/README.md) own their
  standalone build/serve instructions.
- From `packages/onda_binaryen_web`, `npm test` runs backend/worklet fixtures, `npm run test:onda` runs
  real Onda source plus LLVM/Binaryen parity and the internal-Wasm FMA oracle, and `npm run test:parity`
  selects the differential renderer. `npm run test:corpus` continuously compiles the positive
  backend fixtures through source -> MIR MessagePack -> Binaryen -> valid Wasm. After building the
  browser compiler, `npm run check:examples` compiles every generated example-catalog project and
  every materialized `.ondaproject` showcase through the browser frontend and Binaryen backend.
  The backend-fixture command requires a working native Rust/LLVM Onda build; the example verifier
  and browser asset build do not.
- `npm run bench` runs the reproducible native LLVM versus Binaryen/Wasm comparison documented in
  the [benchmark guide](https://github.com/onda-lang/onda/blob/main/scripts/bench/README.md#compare-backend-compilation-and-runtime). It is a development benchmark, not a
  universal browser-performance claim.
- The browser build is static after staging and requires no CLI, LLVM, or server-side compiler.
  Compiler and Binaryen work run in a module worker; `packages/onda_webaudio` registers and hosts the
  processor worklet. The Web Audio adapter precompiles processor modules outside the rendering
  thread, caches typed linear-memory views, bulk-copies full-block f32 audio, and locks host
  linear-memory allocation after construction; dynamic event storage is bounded and preallocated.
  Numeric execution statuses use a separate bounded shared ring; the main-thread adapter bounds
  in-flight control requests and constructs public errors. Without `Atomics.waitAsync`, control
  replies wake the adapter through the port while render failures are polled. Status overflow closes
  the adapter and rejects pending work; unexpected execution failures silence the worklet until
  full init/restore recovery.
  Browsers without shared memory use numeric port replies, which can incur cloning allocations.
  Software math helpers stay inside generated Wasm. The playground compiles against the
  actual `AudioContext` sample rate; the adapter rejects mismatched AOT artifacts.
  [Playground integration](../ui/playground/README.md) owns browser lifecycle and capture
  invariants; [GPU UI verification](../ui/gpu/README.md#verification) owns Chrome staging
  and tests. User workflows and hosting limitations belong to the example guide.

## LLVM dependency strategy

- `deps/sleef` is a git submodule pinned to SLEEF 3.9.0. Generated LLVM 21 bitcode in
  `crates/onda_codegen_llvm/math-kernel` ships with the compiler; regular Cargo builds need neither
  initialized SLEEF sources nor a SLEEF build. `scripts/build-native-math-kernel.py` regenerates
  the kernels from unmodified upstream sources and records tool versions and SHA-256 hashes.

- `deps/llvm-bootstrap` is a git submodule; local developer builds bootstrap LLVM from source on all platforms.
- Source-bootstrap wrappers download `llvm-project` source and install into:
  - static install: `.deps/llvm-src/21.1.2-static`
  - shared install: `.deps/llvm-src/21.1.2-shared`
- Default source-bootstrap target set is `X86;AArch64;WebAssembly`.
- CI-oriented prebuilt bootstrap: `scripts/bootstrap-llvm.ps1` / `scripts/bootstrap-llvm.sh` (when `CI` is set) downloads release assets from `onda-lang/llvm-bootstrap` into `.deps/llvm/21.1.2`.
- LLVM env-selection scripts: `scripts/use-llvm-env.ps1` / `scripts/use-llvm-env.sh` (source the bash one). Flavors: `auto`, `prebuilt`, `source-static`, `source-shared`, `source`.
- `llvm-sys` line is `211.x` (compatible with LLVM 21.1.x C API). The ORC path is implemented through `llvm-sys`.

Structured host messages share `onda_processor_abi::payload`, a compiler-free recursive schema and
SoA tensor planner. Semantic aggregate layouts, MIR validation, native input preparation, and host
value codecs use its canonical leaf order. The browser ABI package mirrors that contract, and
backend parity tests exercise the same structured messages. Generated event entry points preflight
all input before writing aligned workspace; synchronous internal forwarding borrows existing data.
Logical host encoding/decoding and workspace provisioning happen outside realtime execution.
Typed nominal structs retain only their directly declared fields; semantic passes recursively walk
those references when they need leaf paths rather than storing duplicated dotted descendants.
Processor arrays follow the same layout at top level and inside other processors: each primitive
field is one tensor whose axes include the enclosing array dimensions. Selecting an instance
captures its coordinate once and borrows the corresponding scalar elements or history windows.
Scalar read inference uses the declared field type for both source indexed selections and
generated column projections, preserving that type through compound assignments and helpers.
Shared child wrappers take the owner view and coordinates, so homogeneous runtime calls do not
dispatch across every instance. The physical helper ABI remains one reference per live field,
independent of array capacity; MIR retains per-field effects and backend parameter pruning.
Processor slices retain their runtime length and a captured row offset alongside the complete
view environment. Nested slices add offsets, and selecting a row rebases its lifecycle, resource
and callback coordinates once. Owned copies rebase storage and lifecycle coordinates to zero while
retaining a separate source-row offset for indexed resources. Identity resource-forwarding frames
and explicit element selections are collapsed across successive owned copies. Their symbolic joins
capture coordinates without evaluating resource recipes. Function- and sample-local copies activate
on first use and complete before return or the end of a loop iteration; forwarding borrows that same
lifecycle. Untaken declarations do not evaluate cleanup captures. Init- and block-retained copies
keep their segmented block lifecycle. Operation dependencies use the ordinary lexical
call-typing walker for boundaries and helper bodies, retaining both activation and completion hooks
through runtime aliases, branch joins and bindings carried from block pre into sample.
Scalar root hook requirements reuse the recursion check's callee-before-caller order,
visiting each helper body once regardless of declaration order.
Read-only parameter inference revisits only callers affected by changed callee permissions.
The declaration and operation catalogs use indexed lookup with immutable definition keys;
resource recipe rewrites do not invalidate those indexes.
Borrowed scalar children and arrays share this logical view model, while scalar children may
remain physically flattened. A view carries root storage, captured coordinates, lifecycle identity,
resources and enclosing callback environments. Joins retain a flat set of distinct alternatives,
one remapped selector and private binding metadata for captured local roots. Repeated joins reuse
those alternatives rather than expanding nested selection trees. Calls and lifecycle completion share
the selected-environment dispatch, reconstructing owners and resources inside the matching branch
from persistent, parameter, or owned local storage. Writable
references remain overlapping capabilities, with no exclusivity promise. MIR legalization uses
ordinary references and direct calls, preserving live-field pruning and alignment facts.
Heterogeneous bound buffers can still require resource selection. Their selection reuses the
captured coordinate and resolves the current host binding rather than persisting native pointers.
MIR `BufferMap` collections represent non-contiguous interface selections with an immutable table
of symbolic resource identities. LLVM and Binaryen borrow that map alongside the current descriptor
tables; forwarding and subviews copy a constant-size handle, and selection performs an indexed
lookup without gathering descriptor tables. Ordinary buffers and contiguous `BufferSpan`
collections retain their existing direct representation. Resource effects follow each mapped slot
through calls and subviews, including repeated entries and unrelated interleaved interface types.
When constructor bindings come from unrelated owner parameters, the view forwards those existing
buffer or contiguous-span descriptors. A balanced branch selects one typed local descriptor before
the child call. This finite choice needs no descriptor table construction during processing.
Descriptor locals remain ephemeral: retained initialization aliases save selector values and
reconstruct descriptors from current logical bindings after restore.
