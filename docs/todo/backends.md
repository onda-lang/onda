# Backend TODO

## Current contract

Onda owns one backend-neutral processor ABI, documented in
[`docs/processor-abi.md`](../processor-abi.md). MIR and the logical processor interface do not change
with the target:

- LLVM emits optimized relocatable objects for native and WebAssembly target triples. Onda does not
  bundle a linker; the application uses its normal platform toolchain and the processor descriptor.
- The browser-safe Binaryen backend emits a complete, self-contained core-Wasm module because the
  browser has no object-linking interface.
- `packages/onda_webaudio` is an optional host adapter, not part of the ABI or either backend.

Implemented browser path:

```text
source editor -> compiler worker -> MIR -> Binaryen O4 -> Wasm + descriptor
                                                        -> optional AudioWorklet adapter
```

The playground can export the reusable `.wasm` and integrity-checked `.onda.json` descriptor. It
does not need LLVM, a server-side compiler, `wasm-ld`, or JavaScript math callbacks.

## AOT confidence

The [raw-object C host](../../examples/native/raw_processor_object/README.md) already documents
linking and execution on Linux, macOS, and Windows, including the native math-library dependency.

- Extend cross-target object-emission checks into consumer link/run smoke coverage for ELF, COFF,
  and Mach-O, plus big-endian and eventually wasm64 targets supported by the configured LLVM build.
  Current tests already emit native math objects for Linux, macOS, and Windows targets and verify
  an actual relocatable wasm32 object with its `linking` section; foreign execution remains separate.
- Decide whether descriptor embedding is useful in addition to the sidecar. Sidecars remain the
  portable baseline because embedding differs by object format and final container.

## Processor ABI evolution

- Consider a future namespaced-symbol profile for linking several Onda processors into one artifact.
- Extend the existing compiler-free `onda_processor_abi` Rust schema with portable descriptor and
  artifact validation, and expose it to native C hosts where useful. Reuse the JavaScript package's
  validation contract rather than adding another schema or compiler dependency. The generated C
  API remains a separate higher-level embedding surface.
- Preserve the packed little-endian snapshot format across targets and add big-endian physical-layout
  round trips when such an LLVM runner is available in CI.

## Browser product

- Add mutable-buffer inspection and control-output display.
- Implement seamless or crossfaded hot swap with an explicit snapshot migration policy.
- Measure production first-load/transfer budgets and compression/cache behavior. Playground and
  compiler-worker bundles already use versioned, content-addressed asset directories; evaluate
  further splitting from measurements, including the large pinned Binaryen distribution.
- Add automated Chromium, Firefox, and Safari coverage for worklet registration, audible processing,
  snapshot/restore, autoplay behavior, and browsers that choose a different `AudioContext` sample
  rate.

## Optimization follow-ups

- Keep Onda source scalar and select SIMD inside backends. Consume shared alignment, range, and
  dependence facts from [compiler analyses](compiler.md#dsp-loop-proofs-and-diagnostics).
- Measure processor callback-loop SIMD as the
  [shared MIR effect/dependence proofs](compiler.md#dsp-scheduling-and-processor-array-performance)
  improve. Native scheduling already peels distinguished first iterations and folds proven
  first-index comparisons in their remainders; LLVM still decides whether the remaining work can
  vectorize. Use the 16/128/1,024/16,384-slot cases from the
  [final processor-storage report](../../scripts/bench/results/2026-11-02-processor-final.md#mir-alignment-and-larger-capacity-stress),
  inspecting LLVM remarks, aligned accesses, scalar tails, register pressure and callback latency.
  Preserve callback and reduction order, retain safe scalar execution when proofs are insufficient,
  and require repeated generated-code runtime gains with native/Wasm output parity.
- Improve native vectorization decisions for small strided kernels. The current f32 FFT's fused
  8-point base stage lowers to extensive shuffles and register spills; evaluate vectorization
  direction, width, interleaving, and register pressure with measured code quality rather than
  assuming wider vectors are faster. Keep target-specific cost decisions in the LLVM backend.
- Use MIR's ordered-reduction proof to find candidates for late LLVM SLP. Evaluate outlining the
  eligible loop during lowering, running function-scoped SLP after unrolling, and inlining the
  helper back. Preserve the source-order sum. Compare against standard O3 on different bank sizes
  and precisions, a direct convolver, and a processor that combines a bank with convolution.
- Refine the Wasm profitability check for ordered state-bank reductions. Extend measurements to
  alternating branches and additional architectures. Compare across bank sizes and amounts of work,
  accounting for casts, shuffles, lane extraction, and scalar tails. The cheap `f64` index-cast
  loop ran slower with Wasm SIMD in Node and faster in Chrome and Firefox. Preserve the measured
  smoother and filter-bank gains and the source-order sum when tuning SIMD selection. See the
  [same-MIR Wasm measurements](../../scripts/bench/README.md#ordered-state-bank-simd).
- Extend Binaryen SIMD to independent contiguous and mirrored-range array kernels beyond the
  fixed state banks covered by the ordered-reduction proof. Preserve numerical and memory
  semantics with scalar handling where required.
- Continue isolated real-spectrum reconstruction measurements now that shared MIR proofs enable
  vectorization of mirrored bin pairs. Check shuffle/spill costs and wider target coverage against
  complete-transform comparisons in the [benchmark results folder](../../scripts/bench/results/).
- Continue the affinity-pinned LLVM/Binaryen matrix as MIR passes and backend versions change.
- Measure guard overhead on short partially overlapping audio calls. Use the existing
  short-copy comparisons in the [benchmark results folder](../../scripts/bench/results/)
  as target-cost regression coverage.
- Extend [native vector math](#native-vector-math) only with isolated generated-code and runtime
  evidence. Evaluate failure-path layout separately with the same measurement discipline.
- Evaluate targeted MIR analyses only when they expose reusable facts that a backend cannot
  reliably recover; avoid encoding target-specific vector widths or loop policies in MIR.
- Re-evaluate WebAssembly relaxed SIMD and future native core-Wasm math/FMA proposals when broadly
  deployable. Current strict transcendental and FMA helpers are internal and correct but naturally
  slower than native hardware/library paths in dense math workloads.
- Keep backend pass policies evidence-driven. LLVM uses its standard O3 pipeline and Binaryen uses
  O4; global loop-inlining and StackIR experiments remain off because the complete workload matrix
  showed regressions.

## Wasm math

- Explore the pinned SLEEF release's documented Wasm path through its SSE2 inlinable headers and
  Emscripten. Start with f32x4/f64x2 transcendental kernels and explicit per-function accuracy
  contracts; extend proven independent loops to call vector helpers with scalar tails. Compare
  complete DSP workloads, compilation cost and artifact size with the current internal `libm`
  kernel across browser engines.
- Validate large arguments, NaNs, infinities, signed zero and subnormals independently. SLEEF FMA
  and remainder have different contracts from Onda's builtins, and relaxed SIMD multiply-add may
  round twice; none is a strict drop-in replacement. Keep math inside self-contained Wasm modules.

## Floating-point contraction

- Extend measurements of the native default, which combines contraction with reassociation and
  ignoring signed zero, to ARM64 and other x64 CPUs. Include complete convolution and feedback
  examples, long-running threshold decisions, and snapshot replay. Compare against
  `--strict-math` and distinguish tolerance-based agreement from bitwise equality.

## Native vector math

The [bundled SLEEF kernels](../../crates/onda_codegen_llvm/math-kernel/README.md) already cover
Onda's current transcendental builtins. Fixed-width vector `exp2` introduced by LLVM is also
resolved after application optimization. Further candidates, in priority order:

- Investigate optimizer-created `exp10` first: LLVM 21 can rewrite `pow(10, x)` to `llvm.exp10`
  when the destination advertises the corresponding library function. Check generated IR across
  supported targets, then extend late resolution if these calls lose vectorization or become
  scalar library calls. SLEEF already provides vector `exp10`; this does not require a new Onda
  builtin. See [LLVM's rewrite](https://github.com/llvm/llvm-project/blob/llvmorg-21.1.2/llvm/lib/Transforms/Utils/SimplifyLibCalls.cpp#L2179-L2192)
  and [SLEEF 3.9.0's vector functions](https://github.com/shibatch/sleef/blob/906ca7512ee483296780a81a21b9ca715d40dfe1/docs/x86.xhtml#pow).
- Benchmark fusion of `sin(x)` and `cos(x)` for the same vector argument, using SLEEF's
  [two-result `sincos_u35` family](https://github.com/shibatch/sleef/blob/906ca7512ee483296780a81a21b9ca715d40dfe1/docs/x86.xhtml#trig). Oscillator and
  complex/FFT kernels are useful fixtures. This needs a backend-local multi-result helper path;
  the current [generated mapping](../../crates/onda_codegen_llvm/src/vector_math_spec.rs) describes
  only single-result unary/binary functions. Verify numerical differences, register pressure,
  and scalar tails before choosing fusion.
- Consider explicit `exp2`, `log2`, `log10`, `expm1`, `log1p`, `hypot`, and `cbrt` operations when
  DSP workloads justify them; inverse trig/hyperbolic functions and `sinpi`/`cospi` are additional
  options. These exist in [SLEEF 3.9.0](https://github.com/shibatch/sleef/blob/906ca7512ee483296780a81a21b9ca715d40dfe1/docs/purec.xhtml) but are absent from the current
  [MIR intrinsic surface](../../crates/onda_mir/src/ir.rs). Adding them requires a language/MIR
  decision and scalar/Binaryen behavior as well as native vector mappings. Do not silently replace
  existing compound expressions when rounding, overflow, underflow, or domain behavior differs.
- Enable the bundled `advsimd` SLEEF bitcode kernels on Windows ARM64 (`aarch64-pc-windows-msvc`).
  [`vector_math::Library::for_target`](../../crates/onda_codegen_llvm/src/orc_backend/mir_native/vector_math.rs)
  currently limits `windows-msvc` to `x86_64-` to match the CI-tested native matrix; relax that
  guard once `aarch64-pc-windows-msvc` cross-compilation and execution coverage verifies `advsimd`
  lowering, private `fastcc` calls, and MSVC scalar `libm` tails against the MPFR reference suite.
- Preserve direct LLVM lowering for `sqrt`, `abs`, rounding, min/max, and FMA unless a measured
  target-specific gap warrants a library helper; these already use
  [LLVM intrinsics](../../crates/onda_codegen_llvm/src/orc_backend/mir_native/function_emitter.rs).

For each extension, select the accuracy family explicitly, retain the helpers' protected numerical
policy and freestanding linkage, and cover f32/f64, supported ISA widths, exceptional inputs,
scalar tails, and standalone objects. Measure runtime and code size before expanding the bundle.

## Other backends

- A single-file C++ header backend remains a possible portability/export feature. It should consume
  validated MIR, preserve the processor ABI semantics, allocate no memory in the audio callback,
  and participate in the same differential render suite.
