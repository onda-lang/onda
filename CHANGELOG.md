# Changelog

All notable changes to Onda are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and Onda follows
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). 

## [0.9.5]

### Changed

- **Settled-parameter specialization (MIR and LLVM)**: Sample loops driven by parameter
  smoothers, ramps, and error-decay recurrences now branch onto a specialized fast path once
  parameters have settled, hoisting settled coefficient and trigonometric recalculations out
  of the inner sample loop while keeping sample-accurate behavior during transitions and
  preserving signed-zero semantics.
- **Wavefront SIMD for cascaded IIR filters**: Homogeneous chains of scalar stateful filter
  stages (such as multi-stage biquads and parametric EQs) are automatically vectorized across
  stages with diagonal wavefront SIMD and exact prologue/epilogue lane masking. Serial
  cross-stage and ring-buffer index vectorization that would otherwise introduce false
  loop-carried dependencies is scalarized cleanly.
- **Delay-line decoupling and chunked loop distribution**: Pure-history delay rings are
  linearized or read directly without copies when tap lags permit, and sample loops with
  mixed recursive and feed-forward stages are distributed into chunked stages behind
  lightweight runtime alias guards so feed-forward work vectorizes cleanly.
- **Phasor and recurrence optimizations**: Accelerate affine phasors and loop-invariant
  `frem` wrapping (including an exact Sterbenz `frem` fast path in strict mode), decouple
  monotone FTZ/DAZ decay recurrences, apply lookahead to first-order affine and integer LCG
  recurrences, and reassociate/factor eligible floating-point recurrences under default and
  fast math.
- **Proven float-to-integer casts and range clamps (LLVM and Wasm)**: Track outward-rounded
  floating-point value bounds across MIR (including read-only `init`-computed scratch state)
  and LLVM IR to emit direct hardware float-to-integer conversions instead of saturating
  checks whenever casts are proven in range, and fold constant `range_clamp` idioms on both
  native and WebAssembly backends.
- **Target-tuned native codegen, math fast paths, and state layout**:
  - Tune SIMD widths, wavefront widths, and loop cost heuristics to the target ISA (AVX-512,
    AVX2, SSE2, and ARM64 NEON/SVE) and avoid software `fmaf` calls on non-FMA targets.
  - Add branchless inline `f32` math kernels with shared `sin`/`cos` range reduction under
    `--fast-math`, direct `x * x` / `1 / x` lowering for `pow(x, 2)` and `pow(x, -1)` (and
    small integer power chains under `--fast-math`), and faster branchless hardware-FMA
    `tanhf` lowering.
  - Replace quadratic pairwise audio alias checks on wide-channel pointwise loops with an
    `O(inputs + outputs)` fast path and a cold fallback helper, and group hot scalar state
    ahead of cache-staggered large delay arrays in native state layout.

### Fixed

- Infer buffer parameters accurately for runtime-only `def` helpers referencing top-level
  `buffers:` (such as passing a top-level buffer into a `when` delegate handler), while
  keeping ordinary `def` helpers lexically isolated (#21).
- Preserve lexical buffer-resource environments for nested buffered processors inside wrapper
  processors across type checking and MIR lowering, including `when` handlers and dynamic
  `outs[i]` loops (#22).
- Track processor `event` and local helper mutations during reference permission inference
  across struct methods, free helpers, aliased parameters, and indexed processor arrays (#23).
- Preserve `--system-libs` search paths, library kinds, frameworks, verbatim shared libraries,
  and `--libnames` order when linking static LLVM, and initialize the exact supported AOT
  target set (`X86`, `AArch64`, `ARM`, `WebAssembly`, plus the host target) intersected with
  `llvm-config --targets-built` (#24).

## [0.9.4]

### Added

- Static `latency <expr>` declarations on top-level programs and processors, expressing
  processing delay in host samples (`0..=4294967295`) using compile-time integer expressions
  with constants, `config const`, namespace arguments, `const def` calls, generic type
  parameters, `HOST_SR`, `SR`, and `BLOCK_SIZE`.
- Read-only `<instance>.latency` composition on init-bound processor instances, processor
  arrays (`bank.latency`, `bank[i].latency`), and nested scalar chains (`outer.inner.latency`),
  resolving at each instance's effective sample clock—including oversampling inherited from
  callers—for parent `latency` declarations, delayed `graph` edges (`in1 >>[conv.latency] out2`),
  array dimensions, event/delegate/function signatures, and executable expressions.
- `std::convolution::BlockConvolver` declares `latency HopSize / i32(SR / HOST_SR)`.
- Host and tooling latency metadata: `onda_program_latency_samples(program)` in the C API,
  `JitProgram::latency_samples()` and `Instance::latency_samples()` in Rust,
  `interface.latency_samples` in MIR, `metadata.latency_samples` in native AOT and WebAssembly
  processor descriptors, `onda compile --meta` reporting, and LSP completion/hover/definition/symbol
  support.

## [0.9.3]

### Added

- `onda fmt <file>` formats Onda source in place. Use `--check` to check formatting without writing.
- Configurable exponential curves for ramps and envelope stages. A negative curve moves
  early, zero is linear, and a positive curve moves late.
- `std::env::Decay` generates additive exponential tails from impulses. Its
  `decay_60db_s` control sets the time for the tail to drop by 60 dB.
- `std::delay::Allpass` for diffusion and `reset(value)` on `LagUD` and `Slew`.

### Changed

- Enable reassociation, multiply-add contraction, and ignoring signed zero by default in
  the LLVM compiler, including embedded use. Use `--strict-math` for strict arithmetic or
  `--fast-math` for the full set of relaxations. C hosts select these modes with `math_mode`.
- Envelope stages complete at their specified durations, regardless of amplitude or curve.
  `DecayEnv` reaches zero and emits `finished()` after `decay_s`. Each stage captures
  its duration and curve when it starts. Note-off starts release from the current level.
- Generic smoothers, envelopes, dynamics, biquads and reverb now run their sample
  arithmetic and store signal history in the selected precision. Use `f64` for
  fine control tracking, very low biquad cutoffs or especially long decay times.
- Smoothed gains start at the requested level and smooth later changes in linear
  amplitude, including when the target is expressed in decibels with `SmoothedDb`.
- A delay crossfade uses the duration in effect when it starts, then follows the
  latest requested tap.
- Sample-player speed, pitch-shifter transposition and window length, and Schroeder
  reverb decay can change at sample rate while preserving playback position, phase,
  and the reverb tail.
- Ranged standard-library controls include units such as Hz, seconds, and samples.
- Rework the feedback delay matrix examples and lower the default levels of many examples.
  Effect examples share an audition sequence with `auto_play` and `bang()` controls.
- Spectral Freeze preserves the pitch of held notes and takes the next available frame
  on live recapture.
- The browser playground opens with the Saw Filter Saturator example.
- Speed up eligible processor banks on Wasm while preserving
  the order of floating-point sums.
- The Wasm backend uses Binaryen 132 to honor MIR inline hints for generated
  processor calls and shared task resume functions.

### Fixed

- Level and pitch conversions accept integer inputs without truncating fractional results.
- The DC blocker keeps the same decay time across sample rates, including with oversampling.
- Quitting Onda Run on macOS stops its playback process.

### Removed

- The Fast Math indicator in the run status bar.
- The Deep-space Drone example.

### Migration notes

- `Ramp.time_s` is now `duration_s`. For `Lag`, `Smoothed`, and `SmoothedDb`,
  use `lag_s` in place of `time_s`. One lag time constant covers about 63% of a step.
  `time_coefficient` is now `lag_coefficient` and returns `f64`.
- `LagUD` uses `rise_lag_s` and `fall_lag_s`. Dynamics processors use
  `attack_lag_s` and `release_lag_s` where applicable. Envelope stage names such
  as `attack_s` and `release_s` still describe finite durations.
- `Smooth` and `Delay` use `lag_s` in place of `transition_s`.
  `Crossfade` and `CrossfadeDelay` use `fade_s`.
- Schroeder reverb uses `decay_60db_s` in place of `room_size`.
  `DecayEnv.end_level` and `std::env::decay_coefficient` have been removed.
- `std::sample::Player<Precision, Sample>` takes playback precision first and clip
  element type second. Both default to `f32`. Use `Player<f64, f32>` for long
  `f32` recordings or `Player<f64, f64>` for double-precision clips and playback.
  Both produce `f64` outputs, which callers can explicitly cast to `f32`.
- Use `phase_offset_rad` on `Sine` and `KSine`, `WeightedSum` in place of
  `ConstantSum`, and `position_samples` as the sample player’s named `seek` argument.
- Raw processor hosts must keep parameter and state storage separate from each other
  and from all other memory accessed by a call, including audio and external-buffer
  tables and samples. See the [raw processor ABI](docs/processor-abi.md#storage-and-initialization).

## [0.9.2]

### Added

- Support `--const name=value` in `onda run`, `onda run play`, `onda run render`,
  `onda bench`, and `onda daemon diagnose`. Command-line values override project defaults,
  which override source defaults; run-window overrides persist across reloads and restarts.
- Support `--set` and `--buffer` in the run window, boolean `--set` values, and
  explicit buffer clearing with `--buffer name=` in run and benchmark commands.

### Changed

- Reject duplicate names in command-line constant, parameter, and buffer overrides.

### Fixed

- Clear run-window launch overrides when unloading or replacing the open program.
- Save As captures effective constants and current buffer bindings, including CLI
  selections and acknowledged UI replacements or clears. Source defaults retain
  their normal lazy evaluation.

## [0.9.1]

### Changed

- Use a toggle for Fast Math in the run settings popup, matching the source picker
  and other boolean controls.

### Fixed

- Show the Settings icon directly in narrow run headers when it is the only action,
  instead of placing it in an overflow menu.
- Keep scope strokes at two logical UI pixels across display scales, with consistent
  antialiasing.
- Hide the website header when scrolling down on mobile and reveal it when scrolling up,
  while keeping it visible near the top, with the menu open, or during keyboard focus.

## [0.9.0]

### Added

- Native Linux ARM64 release packages, including the CLI and C SDK libraries.
- Declare `proc Main` as the program entry: Onda creates one instance per host instance
  and exposes its public controls, inputs, outputs, buffers, events, and delegates.
- Input attributes `ramp` and `lag` provide linear and exponential smoothing for scalar
  and fixed-array floating-point inputs, including processor inputs.
- Pass references to nested processors, processor arrays, and slices through helper functions
  while preserving their state, bound buffers, and delegate subscriptions, including references
  selected by conditional branches.
- Call events on dynamically selected processor-array elements.
- `onda bench` for benchmarking native Onda processing, with block timings, throughput,
  estimated realtime DSP CPU use, and optional JSON output.
- Fieldless nominal enums with dense `i32` ordinals, explicit ordinal conversions, and support
  in state, functions, arrays, slices, and nested event/delegate payloads. External enum values
  are clamped to the member range.
- Automatic dropdowns for enum parameters and event fields, with inferred display labels,
  optional member label overrides, and exported enum metadata for native and WebAssembly hosts.
- Enum completion, hover, navigation, constructor signature help, highlighting, document symbols,
  and source formatting in the language server.
- Explicit enum constant annotations and enum `config const` scalars/arrays, with `i32` host
  overrides and choice metadata in native and browser configuration inspection.
- One GPU-accelerated run UI for standalone Onda, VS Code, the VST3 plugin, and
  both browser editors. It includes parameters, input controls, buffers, typed
  events, logs, scope/meters, MIDI, and run settings.
- Shared clipboard/IME editing, mobile text input, multi-touch piano gestures,
  and bundled fonts with script fallbacks.
- A native UI library and header in release SDKs for custom hosts; see the
  [UI host API](docs/ui-api.md).

### Changed

- Onda-authored code is now licensed under Apache-2.0 starting with 0.9.0, including
  the compiler, standard library, runtime, browser packages, and editor/plugin integrations.
  Third-party components retain their respective licenses.
- Linux release packages use a Debian 12 build baseline with glibc 2.36 and
  PipeWire 0.3.65; Windows release packages use the Visual Studio 2022 toolchain.
- Large nested processor arrays compile without the previous aggregate-size limit or generating
  a separate implementation for every element, making larger voice banks practical.
- Faster native processor-bank processing, with roughly 4–5× speedups in measured 16- and
  128-voice benchmarks; see the [benchmark report](scripts/bench/results/2026-11-02-processor-final.md).
- Web Audio reports numeric execution and validation failures through an independent shared status
  ring and constructs errors on the main thread. A bounded request window and control wakeups
  avoid polling delays between commands; transport failure
  rejects pending work. Wasm traps silence and invalidate the processor until recovery, and rejected
  parameter arrays preserve existing values and smoothing targets.

- Hosted instances derive configuration from the program and use one constructor with an optional
  allocator followed by explicit initialization. Runtime execution returns generated `u32` statuses
  or allocation-free `RuntimeError` values; compiler diagnostics retain their existing format.
- Hosts own thread floating-point policy through an optional explicit helper. Full-block execution
  bypasses segment validation, and binding calls validate and update descriptor tables immediately.
- C metadata uses borrowed descriptors, including cached enum JSON and recursive message schemas.
  Batch decoding uses cursors; redundant property getters, indexed occurrence helpers and empty
  browser `createDefaultImports` helpers have been removed.
- One allocation-free payload-layout query serves events and delegates, reporting packed offsets
  and workspace sizes for nested arrays and slices so native hosts can share Onda's layout rules.

- Buffer `.len()` returns the total element count across channels; `.samples()` returns the
  per-channel length. `std::data::Data.samples()` replaces `.frames()`, and buffer UI metadata
  and sample-player positions use sample terminology. Buffer collection `.len()` still counts buffers.
- Standard-library filter modes, ramp shapes, envelope stages, and FFT window selections use
  enums. Examples use the new types, including dropdowns for Benjolin's filter and output selectors.
- MIR schema version 9 includes enum metadata and explicit per-channel buffer sample queries.
  Processor descriptor version 7 carries enum metadata; the executable processor ABI remains version 7.
- Run views retain control layouts, section folds, scrolling, and schema-matched
  event arguments. Hidden views suspend drawing and visualization capture.

### Fixed

- Refresh language-server diagnostics when external dependencies introduced by unsaved
  editor changes are modified.
- Evaluate processor input-smoothing durations, ranges, and defaults at the processor's
  declared sample rate, including oversampling.
- Restore run controls and buffers before initialization, including when authored defaults would
  fail a runtime safety check. Paused startup and metadata queries no longer execute `init`;
  playback, offline rendering, and benchmarks apply `--set` overrides before initialization.
- Respect declared primitive input/output types in native run hosts, including mixed arrays,
  instead of binding every port as `f32`. Convert samples at the host audio boundary.
- Use saturating integer audio-input conversion in native and Web Audio hosts, including
  infinities and NaN, instead of wrapping or failing on non-finite values.
- Preserve negative zero in JSON event payloads, metadata defaults, delegate responses,
  and VS Code event edits and saved view state.
- Preserve processor block-hook and callback ordering through aliases, branches, and helper calls,
  including when hosts process a block in multiple segments.
- Complete block hooks for locally owned processor arrays declared inside conditional branches,
  including nested arrays.
- Keep processor buffer references current after restoring snapshots and rebinding host buffers.
- Evaluate processor selection indices only once, preserving side effects when selecting a receiver.
- Preserve source evaluation order around named processor parameter updates, including assignment
  selectors, print arguments, loop bounds, and earlier helper calls and state reads.
- Preserve declared scalar types in indexed processor-parameter reads, compound writes, and
  helper returns, including exact `i64` arithmetic in nested processor arrays.
- Run parameter update hooks once per write, and after initialization during construction and
  builtin `init(...)`, including nested processor arrays.
- Preserve parameter ranges, private access checks, and update hooks through borrowed processor
  aliases, and support tuple-output calls through branch-selected aliases.
- Initialize private parameters in every processor-array element and keep task activation independent
  when mixing constant and dynamic array indices.
- Direct buffer-reference aliases retain their buffer identity and metadata queries.
- Keep virtual MIDI input and pending failures attached to their original processor during
  recompilation and playback restarts.
- Touch scrolling continues through the run view before reaching the surrounding browser page.

### Removed

- Individual floating-point CLI flags; use `--fast-math` to enable all arithmetic relaxations.
- Previous egui, native webview, and DOM-rendered run interfaces and their backend
  selection options.
- Run UI accessibility integration.

## [0.8.40]

### Fixed

- Correct npm package from previous release.

## [0.8.39]

### Added

- Faster native DSP math through automatic SLEEF vectorization on supported x64 and
  ARM64 targets, including power-of-two `pow` expressions.
- Independent native floating-point permissions through `--fp-reassociate`, `--fp-contract`,
  and `--fp-no-signed-zeros`.
- `std::levels::Pan3db<T>` for equal-power mono-to-stereo panning, with gains cached until
  the pan position changes.

### Changed

- Reduce compilation time and memory use for large programs, especially those with many
  state variables, array accesses, or loops.
- Speed up native array and slice kernels, FFTs, voice rendering, and in-place audio processing
  through better bounds elimination and automatic vectorization.
- Speed up WebAssembly array and slice processing and parameter-controlled sample loops.
- Avoid redundant coefficient calculations in `std::filter::OnePole` and `std::env::DecayEnv`
  when their parameters are unchanged.
- Reduce memory use for real FFTs and offline WAV rendering.
- Improve sample-player position precision for long buffers; `play` and `seek` now accept
  f64 frame positions independently of the sample type.

### Fixed

- Preserve exact i64 parameter values in run controls, CLI settings, and daemon requests.
- Preserve project compile-constant defaults when editing, sharing, and exporting in the
  browser playground.
- Prevent lost control requests during socket timeouts and missing print/delegate output
  during long Web Audio sessions. Report AudioWorklet failures to pending API requests.
- Correct `std::math::sign` for signed integer minima and infinities.
- Preserve scalar assignment behavior when destructuring tuples into state and processor
  parameters, including numeric precision, integer ranges, and parameter hooks.
- Fix compilation of generic processor constructors nested in expressions and generic
  struct-array constructors.

## [0.8.38]

### Fixed

- Fix `onda run --webview` startup on Windows showing only the background color instead
  of the run panel by initializing host scripts before page scripts.
- Honor forced themes such as `onda run --theme dark` in egui on macOS, preserving the
  requested theme across system theme reports.

## [0.8.37]

### Fixed

- Fix CI Clippy failures by boxing source manifests in loader and run-build errors,
  keeping error values small while preserving diagnostics and source discovery data.
  Remove an unnecessary path clone in a watcher test.

## [0.8.36]

### Added

- `run_sources` and `run_metadata` requests in `onda daemon stdio` for editor dependency
  discovery and metadata inspection without an audio device or replacing an active run.
- `onda run play --report-sources`, used with `--control-json`, to report preliminary and
  compiled dependency graphs, including unresolved imports, project manifests, and assets.
  Successful and failed build reports retain hashes of the exact file contents consumed,
  allowing editor hosts to detect changes before their filesystem watches are installed.

### Changed

- Check paths without complete native watcher coverage once per second, reusing validated
  file metadata to avoid rereading unchanged sources and assets during fallback polling.

### Fixed

- Keep native `onda run` reloads working after ancestor directories are replaced or missing
  dependency directories are created. Validate source and asset contents after attaching
  replacement watches so edits during the handoff cannot leave a stale build active.

## [0.8.35]

### Fixed

- Keep the shared run view's scroll position stable when adjusting parameter knobs or
  toggles by retaining unchanged buffer cards and waveform canvases. Commit buffer card
  replacements together before measuring waveforms when buffer bindings change.
- Update parameter values independently of other sections in browser and native webview
  hosts, preserving focused numeric drafts and active control gestures.

## [0.8.34]

### Changed

- Fit buffer waveform gutters to the widest displayed amplitude label in egui and the
  shared webview, with 5 px outer padding and a 5 px gap before the waveform.

## [0.8.33]

### Added

- Load or replace buffers by dropping a single WAV or `.ondabuffer` file onto a buffer card
  in `onda run` with egui or native webviews and in the browser editor playground.
  The target card highlights during the drag, including drags from Wayland applications
  into the native egui window through XWayland. Repeated native reports of the same
  file keep the highlight visible instead of being mistaken for multiple files.

## [0.8.32]

### Removed

- Remove the unused buffer-embedding checkbox, associated host state, and command from the
  shared run view.
- Remove stale `supportsBufferEmbedding` and `supportsReset` capability fields and obsolete
  test references from the Onda plugin host.

## [0.8.31]

### Added

- A Fast Math checkbox beside sample rate and block size in the unloaded `onda run` view,
  initialized from `--fast-math`. Native hosts can hide the control, and embedded hosts can
  opt in through the shared webview.
- Show `Fast Math` beside sample rate and block size in loaded run headers when enabled.

### Changed

- Enlarge boolean checkboxes to 24 px and center them beneath parameter and input-control
  headings and within event fields in egui and the shared webview. Remove redundant On/Off
  labels while preserving accessible names, keyboard interaction, and read-only controls.
- Use Onda's light and dark theme colors for both checked and unchecked webview checkboxes.

### Fixed

- Display and accept dot decimals in web number fields independently of regional settings,
  including macOS WebKit. Preserve arrow-key stepping and reject invalid numeric drafts.
- Commit arrow-key number edits on Enter or blur so MIDI octave changes release held notes
  and refresh the keyboard. Keep the committed octave and held-note highlights through host
  updates while editing; Escape cancels without changing the committed value.
- Preserve host-provided parameter and input-control values and defaults in web controls,
  including exact `i64` values and values outside editing ranges. Apply range and step
  constraints only to user edits.
- Initialize shared webviews when embedded hosts lack the Popover API and leave unused device
  controls hidden.
- Center the unloaded webview across the full content area without reserving space for the
  loaded patch's scrollbar, including on Windows. Keep native browser scrollbar behavior.
- Center Sliders/Knobs button labels in narrow webviews.
- Keep the standalone browser playground's font-size field themed while editing and accept
  only decimal integer font sizes.
- Correct the playground's Share documentation: compile settings and selected buffer files
  stay local rather than being included in shared URLs.

## [0.8.30]

### Added

- An optional Input Controls section in the shared web and egui views, with independent
  Sliders/Knobs, Smooth, and Reset controls. Hosts supply the editable input
  metadata and values; stock Onda hosts leave the section hidden. External
  inputs can be marked read-only without adding an audio/control distinction
  to the language.

## [0.8.29]

### Fixed

- Avoid unsupported ResizeObserver options in WebKit so the shared run view initializes
  fully and redraws the scope and buffer waveforms when resized.

## [0.8.28]

### Changed

- Keep parameter knobs and the virtual MIDI piano out of Tab navigation in egui, webview,
  and the browser playground, and skip web sliders so Tab advances between number fields.
  Remove knob focus highlights and keep keyboard parameter editing in the number fields.

### Fixed

- Commit web number drafts when clicking or touching a knob or piano key, leaving computer
  MIDI notes and octave shortcuts available after the interaction.
- Keep web piano pointer capture on its container so notes release even when committing an
  octave edit removes the pressed key.
- Use Onda's theme for web form focus outlines, text selection, and checkbox fills, including
  in VS Code webviews. Keep native form controls aligned with the selected light or dark theme.

## [0.8.27]

### Changed

- Use a consistent 72-by-44 Play/Stop button in native, webview, and browser run headers.
- Keep browser sample rate, block size, and editor font settings on one row as screens narrow,
  scaling their controls and omitting unit suffixes below 400 px.
- Lower the browser playground's minimum editor font size to 6 px, including on touch screens.
- Compact the shared webview and browser Params header so its title, reset button, smoothing,
  and Sliders/Knobs controls stay on one row in narrow and zoomed views. Keep the title at its
  standard size and shrink controls only after using the available row width.

### Fixed

- Remove the outer knob highlight during and after mouse or touch interaction while preserving
  visible keyboard focus.
- Overlay the homepage's Open in playground button on the code example on narrow screens
  without reserving a separate row, scaling the code font so the first import stays readable.
- Keep Play and Stop keyboard-shortcut hints visible on narrow playground screens, wrapping
  their labels above the keys only when horizontal space runs out.
- Truncate source text in narrow browser headers before moving the branding to another row,
  preserving the Play/Stop button size.
- Match native website controls to the selected theme so select values stay readable in WebKit.

## [0.8.26]

### Added

- Playback shortcuts in egui, webview, and the browser playground: Ctrl/Command+S or
  Ctrl/Command+Enter plays, and Ctrl/Command+. stops and releases held virtual MIDI notes.

### Changed

- Compact run headers across egui, webview, and the browser playground, with the version centered
  below the logo, the filename and status aligned to the left, and a single labeled Play/Stop
  button. Device selection and Refresh move into a Devices popover; Save as project and Unload
  have direct icon buttons with accessible names and tooltips.
- Both native run hosts default to 720 × 840 logical units. Shared panel spacing, flat fills,
  and a 160-unit scope let eight knobs fit in two rows with the docked MIDI keyboard visible.
  Narrow views wrap header controls and parameter settings without overflowing.
- Keep the scope and MIDI keyboard visible while a source is loaded, including when stopped.
  Stopping leaves only the scope's gray zero-reference lines and keeps the content viewport stable.
- Let the final content gutter scroll into view at the end instead of keeping an extra strip
  above the docked MIDI keyboard; its border separates the dock.
- Use matching compact number fields for MIDI octave and velocity, replacing the velocity slider.
  Params and Events use circular-arrow reset icons; section headings and disclosure arrows stay
  vertically centered, and parameter names and types share a baseline.
- Keep two compact knob columns in narrow native and web views, and place both reset icons beside
  their section headings.
- Share playground workspace and responsive-control styling between the website and standalone
  example, with a quieter outer run-pane frame.
- Simplify buffer waveform previews: show exact minimum and maximum values on hover, omit leading
  plus signs from positive axis labels, and retain the zero reference without outer guide lines.
- Move egui's loaded run layout, header, transport, and device controls into a dedicated
  `run_view` module with layout and interaction regression coverage.

### Fixed

- Ignore in-flight scope captures after playback stops so stale samples cannot restore the waveform.
- Preserve Play/Stop keyboard focus across playback state updates and header wrapping, and return
  focus to Devices when its popover closes with Escape. Device popovers stay within narrow windows.
- Preserve egui Devices, Save, and Unload focus when the header wraps, and center the painted
  Play/Stop icon and label together.
- Keep egui section keyboard focus in visual order and MIDI labels beside their fields when wrapping.
- Let native Devices popovers scroll in short windows and match their selector and Refresh heights.
- Keep stopped MIDI keyboards clickable across hosts without delivering events to paused processors.
- Suppress unmatched virtual MIDI note-offs when a stopped or disconnected hold is released after
  playback resumes. Sparse headers measure their source details before wrapping, and high-zoom
  utility actions wrap inside the header gutters.
- Rasterize egui logos at their displayed pixel size when unloading or changing display scale.
- Keep the homepage example's playground button within its code panel on narrow screens.

## [0.8.25]

### Fixed

- Limit the webview and browser playground scrollbar to the content above the virtual MIDI
  keyboard, matching egui.

## [0.8.24]

### Added

- `--skip-build` in the standalone browser playground's shell build script to refresh UI assets
  using an existing compiler build that matches the package version.

### Changed

- The virtual MIDI keyboard defaults to full velocity (`1.0`) in egui, webview, and the web playground.
- `onda run play` and `onda run render` accept fractional seconds with `--dur` or `-d`.
  Offline rendering rounds the duration to the nearest audio frame.
- Unified draggable number controls across egui, webview, and the browser playground for parameters,
  event arguments and array elements, MIDI octave and velocity, and smoothing. Drag horizontally,
  hold Shift for fine adjustment, click or Tab to type, and double-click to reset. The browser
  editor's font-size setting uses the same interaction.
- Ranged parameter numbers and MIDI velocity cover their full range in 375 horizontal pixels;
  knobs cover their normalized range in 250 vertical pixels. Parameter-number drags follow the
  declared logarithmic scale or curve across egui, webview, and the web playground, matching the
  knob's mapping while typed values remain in plain units. MIDI octave uses 10 horizontal pixels
  per octave; editor font size uses 4 horizontal pixels per 1 px adjustment.
- Shift makes knob drags ten times finer in egui, webview, and the web playground, including
  when toggled during a drag. Float parameter and event editors start with up to five decimal places,
  with scientific notation for tiny or very large values; unchanged drafts retain full precision.
- Smoothing keeps a fixed control width, edits whole milliseconds, and resets to the exact initial
  host setting, including fractional durations.

### Removed

- The redundant `onda compile --ir` alias; use `onda compile --emit llvm-ir`.

### Fixed

- Keep egui number text vertically aligned when entering or leaving editing, and show a single
  tooltip for each number control.
- Preserve accumulated drag precision and exact endpoints for very small or overflowing floating-point
  ranges, reverse immediately at bounds, and keep `i64` event values exact beyond float precision.
- Keep number drafts with their parameter or array element during grid reflow, and discard stale
  interactions when controls disappear or change type or range.
- Cancel parameter typing without rounding the underlying value, commit browser keyboard edits
  on Enter or blur, and discard outgoing number drags when selecting another program.
- Start browser number drags from the latest host value after a held press, and discard egui
  event-number drafts and drags when hot reload changes the argument schema.
- Stage the shared number widget and required processor ABI modules in the standalone browser
  playground, and bundle its compiler worker in both shell and PowerShell builds.

## [0.8.22]

### Added

- Live **Smooth** duration control in the Params header of `onda run` egui, webview, and the web
  playground. It defaults to 30 ms; 0 disables smoothing and settles active targets immediately.
  Continuous float changes from UI controls and automation share the setting. Native sessions
  retain it across reloads and unloads; the playground also remembers it in browser storage.
- `--param-smoothing-ms` for `onda run`, `onda run play`, and `onda run render`, plus the
  `setParamSmoothing` run-control command (seconds) and Web Audio
  `setParamSmoothingSeconds(seconds)` method for live changes without recompilation or DSP reset.

### Fixed

- Keep smoothing edits when the playground stops or replaces a processor before its reply arrives.
- Show rejected smoothing durations in the loaded egui and webview run views.

## [0.8.21]

### Added

- `std::smoothing::Ramp<T>` provides exact-duration linear and cubic S-curve transitions in seconds,
  with independent retargeting from the current output and an immediate `reset(value)` event.

### Changed

- Native run hosts, the browser playground, and the WebAssembly compiler now share a default
  block size of 512 frames. Explicit block-size selections remain available.
- Parameter smoothing belongs to the host. `onda run` and the browser playground use 30 ms
  block-level linear ramps for continuous float controls, with exact completion and immediate
  startup, reset, and restart. Discrete controls and durations at most one block update directly.
- Parameter domains restore positional `min, max, scale, unit, step` fields.
- The Web Audio adapter provides optional host-owned smoothing through paramSmoothingSeconds, disabled by default.
  The browser playground explicitly enables 30 ms smoothing.

### Removed

- Removed `smooth` parameter metadata, compiler smoothing options, and generated parameter ramp
  state.

## [0.8.20]

### Added

- Floating-point top-level parameters and parameter arrays support `smooth = seconds`
  for compiled block-rate linear ramps, reaching the target at the first block
  boundary at or after the requested duration. Compiler APIs default to no smoothing;
  `onda run` (including `play` and `render`) and the website editor use 20 ms unless
  the source specifies a value. `smooth = 0` disables smoothing.
- Compiler APIs accept a default smoothing duration through
  `default_param_smoothing_seconds` in native options and
  `defaultParamSmoothingSeconds` in JavaScript options. Explicit source metadata
  takes precedence, including `smooth = 0`.
- Native and browser compiler APIs expose the Onda version, which is also
  displayed in the native hosts and website editor.
- Added `std::pitch::ratio_from_semitones` and `std::pitch::semitones_from_ratio`
  for converting between semitone intervals and frequency ratios.

### Changed

- Parameter domains accept positional `min, max, smooth, scale` fields;
  `curve`, `unit`, and `step` are named-only. `{max}` remains a shorthand.
- Native run hosts use compiled linear parameter ramps with a defined completion
  time in place of their previous host-side smoothing.
- Const arrays evaluate on demand, so importing a library no longer runs
  unused array generators. Scalar const declarations remain eager. Known
  array lengths are available without evaluating elements, unused array defaults
  remain unevaluated, and arrays used only for compile-time calculations are
  omitted from the compiled program. Configuration inspection evaluates selected values.
- Const declarations and const defs are limited to root and namespace scope.
  Unused declarations receive static name, type, and shape checks without
  executing array generators. Const defs share ordinary expression and
  binding rules with runtime code.
- Runtime scalar expressions composed entirely of constants and literals,
  including explicit casts and builtins, evaluate at compile time and embed
  their results. Evaluation preserves numeric widths and integer wrapping.
  Integer division and modulo by zero report compile-time errors even in
  branches guarded by runtime conditions. Unused const-array payloads remain
  unevaluated.
- `std::osc::Sine` and `KSine` use a shared 8,192-point interpolated wavetable
  generated only when needed. Both are now non-generic, with `f32` parameters
  and outputs, wrapping 32-bit phase accumulators, and precomputed increments.
  Their accuracy is limited by the table, interpolation, and phase resolution;
  use `sin()` for direct mathematical sine evaluation.
- `Phasor` and standard oscillators output their current state before advancing,
  making initialization and reset consistent across audio and control rates.
- Optimized standard-library FFT processing with radix-4 stages and specialized
  real-input transforms, and reduced repeated calculations in the compressor,
  dual-window pitch shifter, and pitch and level conversion helpers.

### Removed

- Removed `std::pitch::LN_2_OVER_12`, `std::pitch::INV_LN_2_OVER_12`, and
  `std::levels::DB_TO_GAIN_SCALE`. Use the pitch and level conversion functions.

### Fixed

- Const evaluation preserves numeric types, integer wrapping, `f32` precision,
  and exact `i64` comparisons consistently with runtime arithmetic.
- Const references, defaults, and array dimensions resolve in their lexical
  scope and compile context, including specialized namespaces and oversampling.
- Const-def locals support inferred array literals, copies, slices, and
  array-returning calls through the ordinary array initializer checks.
- Semantic highlighting recognizes both keywords in `const def` declarations.

## [0.8.19]

### Fixed

- Balanced section-divider spacing across the homepage and documentation, kept the homepage's
  playground link clear of the code example on narrow screens, and prevented playground status and
  shortcut hints from overflowing small viewports.
- The browser playground editor now stops scrolling near the final source line, with a small amount
  of bottom padding instead of an extra viewport of empty space.
- Collapsed sections in the shared web run view now stay at header height when the viewport has
  spare space, including in the browser playground and native webview.

## [0.8.18]

### Changed

- Refined the Linux, macOS, and Windows application icons with balanced transparent padding. Static
  release icons now use the canonical dark artwork, Linux installs scalable and raster variants,
  native run hosts use dedicated theme-matched app-icon assets, macOS uses native 1024-pixel
  masters, and Windows executables include refreshed size-specific icon resources.
- The website header, homepage, and favicon now use the full-size circular Onda brand mark, while
  social previews use dedicated landscape artwork and complete Open Graph metadata.

## [0.8.17]

### Fixed

- The browser playground's piano now keeps its black keys aligned with the white keys at narrow
  mobile widths.
- The website header now keeps the theme and navigation buttons aligned to the right on mobile.

## [0.8.16]

### Changed

- The browser editor now defaults to 1024-frame compile blocks and recompiles and restarts the
  current project when its sample rate or block size changes. Rapid setting changes discard stale
  in-flight compilations and apply the latest selection.
- `onda run` and `onda run play` now default to 512-frame blocks.
- Expanded native LLVM and optimized/unoptimized WebAssembly differential coverage across the
  complete strict scalar operation, cast, and math-intrinsic surfaces; deterministic i32 and i64
  stress cases; range edges; control flow; aggregate and slice mutation; parameter arrays;
  snapshots; events; delegates; prints; runtime failures; and delay ring-buffer wrapping.

### Fixed

- Fixed optimized WebAssembly i32 and i64 range wrapping below the lower bound, including
  singleton, power-of-two, almost-full, and full-domain ranges. Circular delay indices now remain
  continuous instead of introducing clicks that the delay feedback path could repeat and amplify.
- Preserved exact i64 and non-finite floating-point parameter defaults in the WebAssembly parity
  and benchmark runners instead of rounding integers or parsing IEEE bit patterns as JSON.

## [0.8.15]

### Fixed

- The browser playground's language server now resolves imported project files from open editor
  documents, removing the unsupported-platform error shown on imports such as the wavefolder example.
- Go to Definition on imports now opens playground files and embedded standard-library modules.
  Relative import paths containing `.` or `..` resolve to the correct editor document.

## [0.8.14]

### Fixed

- The shared web run view now scrolls the document instead of a nested panel, fixing misplaced
  scope graphics and missing controls when embedded editors reopen at a saved scroll position on
  macOS. The MIDI keyboard remains pinned to the bottom of the viewport.
- Buttons no longer flash the initial dark palette while the run view loads in a light theme.

## [0.8.13]

### Fixed

- The shared web run view now signals embedding hosts after the latest host state and restored
  scroll position have painted, waiting for deferred event controls when available, so hosts
  can keep a loading overlay visible until the view is ready. The native and browser hosts reset
  and hide their view until it is ready.

## [0.8.12]

### Added

- Added opt-in view-state snapshots to the shared web run view. Embedding hosts can now restore
  scroll position, keyboard octave and velocity, expanded sections, and event values and drafts
  when recreating the editor.

## [0.8.11]

### Changed

- Lowered the Apple Silicon CLI and C SDK release deployment target from macOS
  15.0 to 11.0.

## [0.8.10]

### Added

- Added Z/X shortcuts to move the computer MIDI keyboard down or up an octave in the egui run
  host, native webview, and online editor preview. Changing octaves releases held virtual notes.

## [0.8.9]

### Changed

- Improved the shared web scope at fractional display scales by sizing its canvas to device pixels,
  aligning trace strokes to physical pixels, and redrawing when its layout changes.
- Reduced silent-scope rendering work in the web and egui run views to one line per channel.

## [0.8.8]

### Changed

- Aligned the egui MIDI keyboard's octave and velocity controls to the right, keeping the panel
  compact when the window is narrow or resized. The shared web run view now uses its standard,
  wider slider for MIDI velocity.
- Simplified the browser playground editor's gutters, removed the separate diagnostic marker
  gutter, and softened line-number color while retaining inline diagnostics.
- Reduced padding and line spacing in website code examples and documentation blocks.

## [0.8.7]

### Added

- Defined the hosted C operation error codes for invalid arguments, failed validation, rejected
  parameter writes, and explicit runtime-storage allocation failure. Query functions retain their
  individually documented sentinel conventions.
- Added native and hosted C raw, plain, and normalized setters for individual fixed-array parameter
  elements.
- Added explicit Web Audio plain and normalized setters for individual scalar or fixed-array
  parameter elements.
- Added `decodeDelegateBatch` for validated one-call decoding of a complete WebAssembly delegate
  batch.

### Changed

- Renamed checked native initialization and event dispatch entry points, and their hosted C
  equivalents, to use the same explicit `*_checked` / `*_unchecked` convention as processing.

### Fixed

- Checked process, initialization, and snapshot-restore C APIs now preserve positive generated
  runtime failure statuses instead of collapsing them into the same negative result as
  pre-execution validation errors. Native runtime and codegen APIs now provide paired checked and
  status-preserving forms for initialization, processing, snapshot restoration, and both packed
  and tensor-view event dispatch.
- Native runtime and codegen, Binaryen, and source-to-Wasm package roots now expose the processor
  initialization modes and segmented-process flags alongside all processor execution statuses. The
  Binaryen artifact subpath exposes the complete processor-ABI TypeScript surface that its
  JavaScript entry already provided.
- Native Rust initialization uses the shared typed processor init mode throughout, and segmented
  process flags use one `PROCESSOR_*` naming family across Rust crates.
- Web Audio event dispatch now matches native dispatch by treating unknown nonnegative numeric
  indices as successful no-ops while continuing to reject unknown names and negative indices.
- Snapshot restore now suppresses its internal initialization output consistently in native and
  Web Audio hosts.
- Hosted parameter-scale values now match the raw processor ABI, distinguish any valid parameter
  without a numeric control domain from an invalid query, and expose a ranged numeric array's shared
  element scale consistently with the other control-domain queries.
- Hosted step-count queries and hosted/raw delegate and print batch access now distinguish invalid
  or malformed input from an absent step, absent indexed occurrence, or normal end of iteration.
- Rust runtime delegate and print batch access now makes the same distinction with fallible
  iterators and `Result<Option<_>>` indexed lookup.
- JavaScript processor-ABI batch readers now validate capacity, storage bounds, record counts, and
  the complete packed record layout before returning a result descriptor.
- Web Audio generated failures now use `OndaExecutionError`, preserving the operation and raw
  execution status for programmatic handling. Init and event operations reject with it, while
  render-time failures are delivered through `onExecutionError`. The initialized factory installs that
  status-bearing control path before requesting full initialization and resolves only on success;
  the package root re-exports the matching execution-status constants.
- API documentation now reflects that initialization can publish prints but cannot publish
  delegates.

## [0.8.6]

### Added

- Added synchronous native SoA event tensor views for zero-copy host dispatch. The hosted C API
  exposes flat schema-derived tensor metadata plus checked and trusted entry points; native
  processor objects advertise trusted `onda_event_views_N` symbols. JavaScript payload plans expose
  the same flat metadata, while WebAssembly event dispatch remains packed and checked.

### Changed

- Advanced the processor ABI to version 7. Event entry points now reset caller-owned execution
  output before payload preflight, so rejected input returns empty batches while leaving processor
  state untouched.

## [0.8.5]

### Changed

- The browser playground now compiles and starts the loaded patch as soon as the compiler is ready,
  including after importing a project. Cmd/Ctrl+S now applies the current source through the same
  compile-and-run path as Cmd/Ctrl+Enter.

### Fixed

- Run metadata and structured event JSON now retain declaration order across parameters, buffers,
  events, arguments, and nested struct fields in the egui, native webview, and browser hosts.
- Recompiling after reordering or otherwise changing a structured event payload now invalidates
  preserved values and JSON drafts instead of retaining the previous payload shape and field order.
- Structured event JSON editors in the shared web run view now use its monospace font stack and no
  longer show the browser-native focus outline.

## [0.8.4]

### Added

- Added first-class value semantics for nominal structs and fixed primitive or struct arrays.
  Constructors and runtime helpers can return independent aggregate values; typed declarations
  create owned storage; assignment to existing aggregates copies contents without redirecting
  aliases; and nested structs, tuples, fixed arrays, defaults, and ranged integer fields share the
  same canonical layout.
- Added typed primitive and struct slices with captured bounds and inferred read/write permission.
  Fixed declarations can copy proven exact-length slices, overlapping copy and fill operations are
  deterministic, and helper permissions follow aliases, branch joins, and transitive calls.
- Added persistent aggregate storage and reconstructible views across top-level and processor init,
  segmented block execution, snapshots, nested processor arrays, and suspended tasks. Snapshot data
  contains no process-local slice pointers, and retained-view metadata remains independent of the
  backing array length.
- Added structured event and delegate payloads containing nominal structs, scalar tuples, fixed
  arrays, and runtime-length struct slices. Recursive schemas preserve nested defaults and integer
  domains across MIR, native and Wasm code generation, Rust and C hosts, JavaScript, Web Audio,
  daemon transport, and the native run views.
- Added collapsible structured-event JSON arguments to the egui, native webview, and browser run
  editors, with fold state and in-progress JSON drafts preserved across host refreshes.
- Added the musical Aurora Pad and Orbital FM soundscapes. Aurora Pad combines a processor-array
  oscillator bank with returned coefficient structs and independent stereo filter memory; Orbital
  FM atomically installs and publishes a nested live-editable synthesis patch.
- Added value-returning complex arithmetic and polar construction, structured biquad coefficient
  design and installation, structured complex FFT overloads, and reusable real-transform storage to
  the standard library.
- Added typed ranged struct fields without a redundant zero initializer, for example
  `index: i32 {Capacity, wrap}`.

### Changed

- Advanced the MIR schema to version 7 and the processor artifact and ABI formats to version 6.
  Raw event exports now receive an explicit payload/workspace descriptor; both backends preflight
  the complete packed input before mutating handler state or execution output and leave instances
  usable after rejected input.
- Centralized structured storage, result-reference, invocation-scratch, tensor-layout, payload
  preparation, and host-codec planning. Fixed extents remain compact tensor axes, grouped copies
  validate overlap before writing, and native realtime dispatch performs no payload allocation.
- Web Audio now encodes structured values before transferring payload bytes to the worklet. Native
  Rust and C hosts reuse prepared encoders and can reserve larger dynamic-payload workspace outside
  realtime execution.

### Fixed

- Fixed nested aggregate traversal and node layouts, including field separation, fixed-array axes,
  ranged stores, result storage, and branch-selected aliases, without compilation memory growing
  with the number of struct-array elements.
- Fixed flattened nested processor arrays losing aggregate permissions or selecting incorrect
  storage after processor lowering.
- Fixed graph reads from proc-array scalar and fixed-array outputs stepping a node again instead of
  reading its cached result, including output fan-out and indexed array slots.
- Fixed the Binaryen backend rejecting scalar locals viewed through slices and kept ordinary,
  reference, result, and slice access to address-taken locals coherent.
- Fixed source formatting dropping user-authored top-level functions and emitting invalid explicit
  loop-step syntax. Oversized numeric literals now produce syntax diagnostics.
- Fixed JavaScript payload planning when schema names overlap object prototype properties.
- Fixed artifact validation accepting contradictory recursive and flattened event defaults, while
  comparing equivalent floating-point spellings according to their encoded scalar semantics.
- Fixed JavaScript accepting hexadecimal, exponential, fractional, empty, or whitespace-padded
  `i32` payload defaults that the Rust payload implementation rejects.

### Migration notes

- Serialized-MIR consumers must accept schema version 7. Raw processor hosts must accept artifact
  and ABI version 6, supply the event input descriptor and aligned workspace, and handle input
  rejection separately from generated execution failure. Raw and hosted payload encoders must use
  the recursive schema's packed little-endian structure-of-arrays layout rather than target-native
  flattened parameter assumptions. Checked hosted C event dispatch now reports malformed input or
  insufficient workspace as `ONDA_EXECUTION_INPUT_REJECTED` (`2`), not as a legacy negative API
  error.

## [0.8.3]

### Added

- Added grouped controls for fixed parameter arrays in native and browser run hosts, including
  all primitive types, per-element ranges and stepping, broadcast/list defaults, indexed writes,
  and reset support. Added a voice-bank example with independent frequency offsets.

- Added `onda_init_unchecked` for prepared-instance resets that return generated failure codes
  without allocating diagnostics, while preserving pinned-state and full-reset semantics.
- Added `onda_project_image_with_buffer_overrides` to checkpoint host buffer overrides while
  preserving project sources, compile-time constants, and unchanged assets.

### Fixed

- Fixed `processor` parsing as an alias for `proc`, including generic declarations and `processor Main`.

- Replaced recursive expression traversal in compiler passes with shared iterative traversal
  to prevent stack overflows when compiling long operator chains.
- Moved native `onda run` buffer file loading, decoding, validation, waveform preparation, and
  retired storage cleanup to a background worker shared by the egui and webview hosts.
  Controls remain responsive during loading, and later binds or clears supersede pending loads.
- Gave Windows SDK archives the same top-level package layout as Unix archives and
  added a CMake consumer check against the extracted Windows archive.
- Pinned native macOS releases to macOS 15.0 and verify the deployment target of
  the CLI and every object in the C SDK before packaging.

## [0.8.2]

### Added

- Added a display-only mode for the shared musical keyboard so external hosts can visualize held
  MIDI notes without accepting pointer or computer-keyboard input.

### Fixed

- Fixed device refresh in native run hosts to include the current MIDI input devices alongside
  audio input and output devices.

## [0.8.1]

### Added

- Added first-class `plugin_midi` support to `onda run` across the egui, native webview,
  and online playground hosts. Canonical MIDI and host-context events are validated
  against shared signatures and omitted from user events; MIDI events work in standalone
  hosts while DAW-only host context remains inactive.
- Added physical MIDI input discovery and selection on Linux, macOS, and Windows,
  including `--midi-input-device` for windowed and headless realtime playback. The
  online playground uses Web MIDI with device hot-plug support.
- Added a musical keyboard at the bottom of the run view when a canonical `note_on`
  event is present. It supports pointer and touch input, octave and velocity controls,
  and uses the computer keyboard as the default MIDI input.
- Added the MIDI instrument and live-input effect examples from `onda-plugin` to the
  repository and online example catalog.

### Changed

- Centralized the canonical MIDI and host-context event signatures used by the LSP and
  runtime hosts in `onda_host_protocol`.
- Restyled the musical keyboard for dark and light themes and made it a full-width,
  fixed bottom surface in the webview. Browser keyboard input works across the page but
  is suppressed while editing code or typing in other controls.

### Fixed

- Prevented stuck virtual notes when focus is lost, the page is hidden or unloaded,
  playback stops, MIDI inputs change, or controllers disconnect and reconnect.
- Ignored malformed Web MIDI packets and prevented editor keystrokes from triggering
  musical notes.

## [0.8.0]

### Added

- Added typed `delegate` declarations and synchronous `when` subscriptions for sparse outbound
  application occurrences. Top-level delegates can be collected through independent, bounded,
  caller-owned batches in the Rust runtime, hosted C API, raw native/Wasm processor ABI, daemon,
  control protocol, and Web Audio adapter without callbacks or allocation in generated execution.
- Added the compiler-known `print(...)` statement for ordered host-facing diagnostics with exact
  `f32`, `f64`, `i32`, `i64`, and `bool` values, optional static labels, lexical source metadata,
  bounded caller-owned delivery, and canonical ready-to-write text formatting across Rust, C,
  JavaScript, the CLI, Web Audio, and the native run views.
- Added explicitly typed executable-root `config const` declarations for immutable host-selected
  compile-time variants. Overrides flow through ordinary constant evaluation, shapes,
  specialization, assertions, and generated code, with support in the Rust compiler API, native
  CLI (`--const` and `--list-consts`), C inspection and compile requests, and browser source,
  workspace, and project-image inspection and compilation.
- Added `constants` mappings to `.ondaproject` manifests and immutable project images. Project
  values act as compile defaults across native, run, and browser paths, while explicit host or CLI
  inputs take precedence.
- Added statically allocated cooperative `task` declarations at the top level and inside procs.
  Tasks use `yield` to suspend, `await` to advance from block-pre control flow, and
  `task_name.reset()` to restart in constant time, allowing preparation such as convolution-kernel
  or lookup-table construction to be spread across logical blocks without allocation or worker
  threads. Each proc instance owns its continuations; task state participates in snapshots and
  observes the existing segmented and zero-frame block schedule.
- Added `pin` for persistent roots declared directly by `init`. Preserve-pinned initialization
  reruns ordinary declaration initializers while retaining pinned roots and task continuations;
  full initialization initializes the complete state image. Proc builtin `init(...)` events now
  accept `full: bool = false`, with `full = true` selecting full initialization.
- Added explicit `i32` and `i64` induction types with `for i: TYPE in ...`; unannotated loops
  continue to use `i32`.
- Added finite `i32` and `i64` storage domains to struct fields. Constructor arguments and field
  assignments now apply the declared clamp or wrap policy, while flattened state and struct
  reference parameters retain the invariant for index-range proofs and bounds-check elimination.
  Integer range facts now also propagate to a fixed point through statically resolved value and
  read-only-reference parameters and scalar returns; writable references remain conservative.
  Standard-library data indexing, delay lines, and real-FFT cursors use these contracts directly.
- Added bare `return` to non-value-returning runtime `def` bodies for early exit. Bare and
  value-bearing returns cannot be mixed, and `const def` remains value-returning.
- Added allocation-only and initialized instance-construction variants to the Rust runtime, C API,
  and Web Audio adapter, plus explicit preserve-pinned and full initialization operations. This
  allows parameters and bindings to be configured before authored initialization runs.
- Added incremental impulse-loading support to `std::convolution::ZeroLatencyConvolver` through
  `begin_impulse` and `set_impulse_window`, together with `stage_window_count`,
  `impulse_window_count`, and `impulse_window_end` helpers. The Embedded Room project now uses a
  task to distribute impulse transformation over a configurable loading interval.
- Added `std/dynamics` with linked stereo compressor, limiter, gate, peak-follower, and RMS-follower
  processors, plus `std/sample` with a typed multichannel buffer player and synchronous completion
  and loop delegates. Expanded `std/delay` with integer, linear, cubic, smoothly transitioning, and
  feedback delay-line processors, and added start, release, reset, and completion surfaces to the
  standard envelopes.
- Added formatter, completion, navigation, document-symbol, validation, and semantic-highlighting
  support for tasks, pinned state, private proc parameters, and explicitly typed loop induction.
- Added bare tuple destructuring targets such as `left, right = pair()`, with `_` entries for
  discarding unneeded tuple or processor outputs without creating bindings.
- Added `.bound()` on individual buffers and selected fixed-collection entries. It is available in
  init, block, sample, event, task, and runtime `def` code and remains accurate when buffers are
  forwarded through functions and processors.

### Changed

- Standardized host lifecycle semantics: C opaque handles use `destroy`, caller-allocated values
  with Onda-owned members use `dispose`, reusable caller storage uses `reset`, and `free` is reserved
  for allocator callbacks. Caller-buffer print formatting is now allocation-free, while compiler
  disposal and Web Audio processor closing are idempotent and terminal.
- Renamed the proc-parameter access modifier from `pin` to `private`, reserving `pin` for persistent
  init state.
- Instance creation is now allocation-only by default and no longer executes authored `init` code
  or keeps a duplicate post-init state image. Stateful operations require successful full
  initialization; the initialized convenience constructors preserve the previous ready-to-process
  workflow.
- Replaced reset-to-a-captured-image behavior with in-place initialization. Preserve-pinned mode
  retains prepared state and suspended tasks, while full mode reinitializes every authored and
  compiler-owned state root. Both successful paths avoid allocation.
- Generated init, event, task, and process failures now invalidate the live instance. Subsequent
  stateful operations are rejected, and audio hosts remain silent, until full initialization or
  snapshot restoration succeeds.
- Portable snapshots now include compiler-owned task continuations. Processor state metadata adds
  an `authored` flag so hosts can serialize those entries while omitting them from authored-state
  reflection; the snapshot format remains version 1.
- Advanced the MIR schema to version 6, the processor artifact descriptor to format version 5, and
  the processor ABI to version 5. Raw init, process, and event exports now accept a singular,
  nullable `ExecutionOutput` containing independently nullable delegate and print batches; init
  also takes the named preserve-pinned or full mode.
- Advanced the project-image format to version 2 to preserve project constant bindings.
- Reworked convolution state so prepared impulse data survives preserve-pinned initialization while
  signal history and processing counters are reinitialized.
- Updated CPAL to 0.18.2, picking up PipeWire xrun reporting, non-blocking real-time promotion,
  rtkit burst-limit handling, device naming and routing fixes, and corrected stream start and
  24-bit format behavior. The `onda_cpal` test and doctest harnesses are enabled again because the
  previous `libspa-sys` binding failure no longer reproduces with this dependency set.

### Fixed

- Fixed source-level processor validation selecting overloaded functions or struct methods by
  declaration order instead of resolving the typed call shape, including calls distinguished by
  buffer dimensionality or arity.
- Fixed tuple destructuring of multi-output processor calls, including nested processors, indexed
  processor arrays, and processor-array parameters. The selected processor and any dynamic index
  are now evaluated exactly once before its outputs are bound in declaration order.
- Fixed generated processor event functions losing their instance's buffer bindings. Direct,
  nested, and dynamically indexed event calls now forward the current buffers so handlers can read,
  write, and query them after host rebinding.
- Fixed standard-library oscillators failing to propagate parent parameter updates to nested
  oscillators, negative phasor increments wrapping incorrectly, zero-delay and wrapped delay-line
  behavior, repeated envelope completion, and first-use FFT state depending on runtime-prepared
  twiddle tables.
- Fixed `std::sample::Player` treating the neutral unbound-buffer fallback as a one-frame looping
  clip and emitting `looped` on every sample. Starting an unbound player now stops once and emits
  `finished`.

### Migration notes

- Replace `pin` on proc parameters with `private`. Use `pin` only for persistent value bindings
  declared directly by `init`. The new builtin proc-init argument also reserves `full` as a proc
  parameter name.
- Rust callers that need an immediately usable instance should replace `create_instance` with
  `create_instance_initialized` (and likewise for the allocator-backed variant), or call
  `init(&mut instance, InitMode::Full)` after configuring the allocation-only instance. Replace
  `reset_instance_state` with `init`, and handle the `Result` now returned by
  `Instance::snapshot_state_bytes()`.
- C callers should use `onda_instance_create_initialized` for the previous construction behavior,
  or call `onda_init_checked(instance, ONDA_INIT_FULL)` after `onda_instance_create`. Replace
  `onda_reset_instance_state` with the appropriate `onda_init_checked` mode.
- Web Audio callers should use `createOndaAudioProcessorInitialized` for the previous construction
  behavior, or call `processor.init(ONDA_INIT_FULL)` after `createOndaAudioProcessor`. Replace
  `processor.reset()` with `processor.init(ONDA_INIT_PRESERVE_PINNED)` or
  `processor.init(ONDA_INIT_FULL)` according to the desired state-retention policy.
- Raw processor hosts must accept ABI version 5 and artifact format version 5, pass an explicit init
  mode and optional `ExecutionOutput`, and honor the fail-closed instance lifecycle. Serialized-MIR
  consumers must accept schema version 6; descriptor consumers should use the state `authored`
  field when exposing reflection and the source/log-site tables when decoding prints.

## [0.7.5]

### Added

- Added count, half-open, and inclusive storage ranges for `i32` and `i64` locals and state, with
  automatic `clamp` or Euclidean `wrap` normalization on initialization and every assignment.
  Ranges remain ordinary integers in memory while supplying invariants that the compiler can use
  to remove indexing work.
- Added `+=`, `-=`, `*=`, `/=`, and `%=` compound assignment for mutable scalar bindings, including
  the same single storage normalization applied by direct assignment to ranged integers.
- Added explicit `read_unsafe` and `write_unsafe` operations, in free-call and receiver forms, for
  unchecked access to primitive arrays, slices, ports, dynamic interface views, buffers, and buffer
  collections. `read_unsafe` also supports reference selection from struct and processor arrays.
- Added MIR integer-range invariants, exact inclusive `range_wrap` semantics, and a shared bounds
  proof pass that turns clamped or checked fixed-size accesses into trusted unchecked accesses when
  the complete index interval is proven valid.
- Added fixed-point MIR pruning of unused internal function parameters and forwarding arguments.
  Parameters whose argument preparation can fail remain in the function ABI so optimization
  preserves checked and dynamic-slice bounds behavior.
- Added LSP completion, validation, and semantic highlighting for integer binding ranges and their
  `clamp` and `wrap` modes, plus contextual completion, hover, and signature help for unchecked
  `read_unsafe` / `write_unsafe` access.

### Changed

- Ordinary indexing now clamps every coordinate independently for nonempty arrays, ports, buffers,
  slices, struct arrays, and processor arrays. Empty dynamic-slice element access still reports a
  runtime safety failure. Proven in-range accesses compile without the normalization.
- Advanced the MIR schema to version 5 and the processor artifact and ABI formats to version 4.
  Processor metadata can now describe ranged scalar integer state, and snapshot restoration
  normalizes those values before generated code may rely on their invariants. The packed snapshot
  format remains version 1.
- Reworked the time-domain convolver's active-tap and ring-write state to use integer storage ranges,
  removing its manual clamp and wrap branches.
- Project compilation now inspects file-backed buffer shape metadata without decoding or hashing
  sample payloads. Native run sessions can install validated initial buffer bindings while building
  the prepared instance; full payload validation still occurs when each asset is loaded for use.

### Migration notes

- Code that intentionally supplies out-of-range coordinates to ordinary indexing now observes the
  nearest valid element instead of a runtime bounds failure. Use `read_unsafe` or `write_unsafe` only
  when the coordinate is independently proven valid; violating their contract is memory-unsafe.
- Raw processor ABI hosts must accept format version 4 metadata and normalize ranged integer state
  after restoring snapshot bytes as described by each state's `integer_range` entry.

## [0.7.4]

### Fixed

- Fixed web parameter-knob range arcs ending away from their indicators and bleeding accent color
  into the inactive side of the range.

## [0.7.3]

### Added

- Runtime `def` parameters without type annotations can now specialize to each call site's scalar
  type, including `bool`. Unsized processor-array parameters likewise specialize to the supplied
  array capacity.
- Locals created in every continuing branch of an `if` are now available afterward. Compatible
  numeric types are widened automatically, while arrays and other aggregates must retain one
  compatible shape.
- Added `std::osc::KSine<T>`, a block-rate sine oscillator with frequency, amplitude, phase offset,
  and phase-reset controls.
- Added `set_offset` events to `std::convolution` block and zero-latency convolvers for
  deterministic scheduling when required.

### Changed

- Reworked `std::convolution` to spread long-impulse FFT work across each hop, use progressively
  larger zero-latency stages, reduce spectrum storage, and make the direct convolution loop use
  contiguous history reads.
- Refreshed the bundled patches to use boolean controls, block-rate modulation where appropriate,
  and the improved type inference, and clarified how browser users open complete `.ondaproject`
  workspaces from ZIP files.

### Fixed

- Fixed generic calls and overloads losing argument types through reassignments, control-flow
  joins, aliases, tuple and struct fields, array and buffer views, omitted defaults, and nested
  calls. Fixed-size array contracts now retain and validate their element type and length.
- Fixed negative literals and unary negation to preserve `i32`, `i64`, `f32`, and `f64` types and
  precision, including inside generic code.
- Fixed long zero-latency convolution impulses becoming misaligned across stage boundaries or after
  reset.
- Fixed browser builds attempting native filesystem safety checks for in-memory module paths.
- Fixed parameter-knob indicators rendering and rotating inconsistently in the shared run view.
- Fixed generated standard-library documentation exposing internal namespaces.

## [0.7.2]

### Added

- Added separate `plugin_midi_*` and `plugin_host_*` LSP completion families for the canonical
  plugin MIDI and DAW host-context event declarations.
- Added an implementation-status and product-contract guide for the separate live-linked OndaSynth
  and OndaFX VST3 plugins.
- Made `onda_compile_file` the generic native filesystem entry point for `.onda`, `.on`, and
  `.ondaproject`; project inputs resolve their entries internally and retain inline and file-backed
  buffers as program defaults, so C hosts no longer need to materialize project bytes themselves.
  Added `onda_source_manifest_watch_count` and `onda_source_manifest_watch_path` for a deduplicated
  watch projection returned on success and failure, covering the selected input, resolved and
  unresolved sources, project manifest, entry, and file-backed assets.
- Added `std/reverb` with a stereo Schroeder reverb and `std/pitch_shift` with a dual-window pitch
  shifter, plus a resonator filter, reusable decay-envelope coefficient and trigger event,
  oscillator phase reset events, and a sine phase-offset parameter.
- Added direct real, imaginary, power, magnitude, phase, and packed-spectrum access to
  `std::fft::RealFFT`, including bulk packed-spectrum output.

### Changed

- Reworked the checked-in examples into outcome-oriented `basic`, `buffers`, `effects`, `feedback`,
  `instruments`, `soundscapes`, and `spectral` collections, with self-playing musical patches and
  reusable processors. Added self-contained Wavetable Garden, Score-driven Resonator, and Embedded
  Room `.ondaproject` showcases, and refreshed the website, playground, and AOT sample player for
  the new corpus.
- Native run hosts now share one controller-owned filesystem watcher, perform path-targeted source
  validation, reuse parser-captured source bytes, and avoid rereading unchanged sources or hashing
  unrelated project assets. The egui and webview frontends poll at 20 Hz only while loaded and sleep
  while unloaded; egui also reapplies its theme only when it changes.
- Filesystem project compilation now analyzes and generates code before decoding external assets,
  directly owns decoded program defaults, and avoids constructing or hashing a temporary portable
  project image.
- Native filesystem-backed entries, imports, includes, project manifests, project entries, assets,
  run inputs, and LSP file URIs now reject symbolic-link traversal. Virtual sources and immutable
  project images remain unaffected.
- LSP invalidation is now dependency-aware and preserves unrelated parse, completion, and semantic
  token caches while remaining driven by editor and watched-file notifications.
- Real FFT analysis and synthesis now use a half-size complex transform, avoid redundant packed
  spectrum storage, and suppress incomplete initial overlap-add output.
- Native benchmark JSON now reports cold-block maximum latency and steady-state block median, p99,
  and maximum latency, and supplies deterministic silence to scalar `f32` inputs.

### Fixed

- Fixed native live reload missing changes after watcher creation or partial-coverage failures,
  during compilation or watcher recreation, after temporarily invalid parses, while project entries
  or assets are missing, and after atomic file replacement on macOS.
- Fixed LSP dependency edits leaving affected diagnostics stale, and replayed diagnostic-worker
  results from their exact source snapshots so thread-local source-location identities cannot cross
  threads.
- Fixed generic-call monomorphization inside index expressions, slice coordinates, and array
  constructor sizes and initializers.
- Fixed nested processor lowering for generated helper functions, nested method paths, proc-array
  state lengths, buffer methods, and events that update their own pinned parameters without exposing
  those parameters to external user code.
- Fixed identifiers beginning with `const`, such as `constructed`, being parsed as constant
  declarations.

### Migration notes

- Replace symbolic links in native filesystem-backed source and project paths with regular files
  and directories, or use virtual sources or an immutable project image when indirection is needed.
- Replace direct `RealFFT.packed` field access with `packed_value`, the direct spectrum accessors, or
  `store_real_packed`; FFT sizes must now be powers of two greater than one.
- Update scripts and links that reference the previous checked-in example directories to the new
  `basic`, `buffers`, `effects`, `feedback`, `instruments`, `projects`, `soundscapes`, and `spectral`
  paths.

## [0.7.1]

### Added

- Added `onda_diag_dispose`; every non-null string returned in an `onda_diag_t` is now owned by
  Onda and remains valid until the diagnostic is disposed.

### Fixed

- Corrected LLVM ORC ownership transfers during native JIT compilation, including cleanup on
  optimization, verification, builder, and module-addition error paths.
- Released diagnostic strings when callers dispose them or omit the diagnostic output, preventing
  repeated compilation and project-operation failures from accumulating memory.

## [0.7.0]

### Added

- Added host-neutral editable `.ondaproject` files and immutable project images with exact source graphs,
  content-addressed typed buffer assets, version-1 project-image and `.ondabuffer` serialization,
  integrity fingerprints, and filesystem-free materialization plans. The CLI, native run GUIs,
  browser playground, C API, and WebAssembly compiler now share the same project model.
- Added `onda project` for creating an empty project or packaging an existing source with optional
  `--buffer name=path` bindings, plus project open/save workflows in the egui and webview hosts and
  ZIP import/export in the browser playground.
- Added fixed buffer resource arrays such as `f32 {88}`, with clamped constant-time
  selection, contiguous host descriptors, logical group metadata, nullable project bindings,
  first-class selected slots, and exact compile-time subspans for forwarding collections to procs.

### Changed

- Renamed exact in-memory source compilation to `onda_compile_source_graph` in C and
  `compileWorkspace` in `@onda-lang/wasm-compiler`, reserving “project” for portable project images.
- Buffer types now use `buffer<T>` (for example `buffer<f32[2]>`) instead of `buffer[T]`, and
  multichannel sample/slice access now uses one `[channel, frame-or-range]` coordinate pair instead
  of chained channel indexing. Buffer parameters with dynamic channels accept mono and exact-channel
  declarations, while exact-channel parameters reject dynamic-channel declarations.
- Unbound buffers now process through neutral one-frame descriptors: reads return zero, writes are
  discarded, exact channel declarations are retained, and dynamic channel declarations report one
  channel. Source-level unsafe buffer operations were removed in favor of uniformly clamped
  indexing; unchecked access remains compiler-internal MIR only.
- Advanced the MIR schema to version 4 and the processor artifact and ABI formats to version 3 for
  buffer-array references and nullable buffer pointer entries with processor-owned neutral storage.

### Fixed

- Restored `onda_buffer_may_write` and processor-descriptor `may_write` metadata to report
  call-transitive writes reachable from init, process, or event entry points. Declared buffer access
  capability remains available separately as `access`.

## [0.6.0]

### Added

- Extended top-level parameter ranges into host-control domains with linear and logarithmic scales,
  SuperCollider-style curves, display units, and discrete steps. Positional and named domain fields
  are supported, and the LSP provides validation, completion, hover, and semantic-token coverage for
  the new syntax.
- Added shared plain/normalized parameter conversion, clamping, and snapping across the Rust
  runtime, C API and processor ABI header, processor descriptors, JavaScript packages, Web Audio
  adapter, and native and browser run views.
- Added source manifests to filesystem and in-memory compilation. Successful and failed compilations
  report their resolved non-stdlib sources and unresolved candidates, allowing hosts to maintain
  complete project-wide watches while source trees are temporarily invalid.
- Added `Onda::Static` and `Onda::Shared` CMake package targets for source checkouts and extracted
  release SDKs, including their platform-specific link requirements and static-library symbol
  hiding.
- Added support for safely sharing compiled JIT programs between threads and moving exclusively
  owned runtime instances between threads, with explicit custom-allocator lifetime and concurrency
  contracts.
- Added an LSP snippet that declares the complete VST3 MIDI event surface.

### Changed

- The standalone run hosts now watch the entry file and every transitive user import and include,
  including unresolved paths that may subsequently be created. Reloads use complete source
  snapshots and ignore stale subprocess messages.
- Ranged top-level parameters are clamped once at each `init`, event, and logical process-block
  boundary. Ranged processor parameters are clamped on every write. Floating NaNs map to the range
  minimum and infinities clamp to an endpoint.
- Native processor `init`, event, and process entry points now return an execution status. Generated
  bounds, division, and conversion failures return `RUNTIME_SAFETY_FAILURE` instead of invoking
  `llvm.trap`; native and web hosts stop processing a failed instance until it is reset.
- Reset now restores parameter defaults as well as reinitializing processor state and clearing
  transient run-view state.
- `@onda-lang/wasm-compiler` source and project compilation now return the artifact together with
  the ordered contributing source paths. Compilation errors also expose resolved and unresolved
  source paths.
- Advanced the MIR schema from version 1 to 3 and the processor artifact and ABI formats from
  version 1 to 2 for parameter-control metadata and fallible execution entry points.
- Renamed the packaged Windows application launcher from `Onda Run.exe` to `Onda.exe`.
- Reserved identifiers beginning with `__onda_` for compiler-generated symbols.

### Fixed

- Fixed dynamically indexed ranged input and parameter reads bypassing their entry-point clamps.
- Fixed range lowering when user declarations shadowed compiler-generated clamp names.
- Fixed host-control validation for named bounds in arbitrary order, exact integer and floating-point
  step grids, wide logarithmic ranges, and curved controls.
- Fixed LSP completion parsing around incomplete parameter domains and internal completion sentinels.
- Fixed project reloads after dependency errors, unresolved dependency creation, rapid edits during
  compilation, and stale child-process responses.

### Migration notes

- Update `@onda-lang/wasm-compiler` callers to read `artifact` and `sourceFiles` from the compilation
  result instead of treating the result itself as the artifact.
- Pass an `onda_source_manifest_t**` before the diagnostic argument to `onda_compile_file`, or pass
  null when the source manifest is not needed. Destroy returned manifests with
  `onda_source_manifest_destroy`.
- Rebuild serialized MIR and processor artifacts. Consumers must accept MIR schema version 3 and
  processor artifact/ABI version 2; version-1 artifacts are not compatible with this release.
- Update raw native processor hosts for `onda_init`, `onda_process`, and `onda_event_N` returning
  `i32`. Zero is success; after a nonzero execution result, discard the instance or reset its state
  and call `onda_init` again.
- Rename user identifiers beginning with `__onda_`.
- Hosts that implement reset themselves should restore parameter defaults in addition to
  reinitializing processor state.

## [0.5.4]

### Added

- Added native file pickers and support for launching `onda run` without a
  source path.
- Added application icons and desktop launchers for Linux, macOS, and Windows.
- Added settings controls for audio block size and persisted view preferences.
- Added structured array values to runtime events and their native and web
  visualizations.
- Added playground editor tests covering indentation and selection behavior.

### Changed

- Reworked the egui and webview applications with improved file lifecycle,
  playback controls, parameter editing, buffer views, scopes, and event
  displays.
- Unified browser and native run-view behavior, including settings and shared
  event rendering.
- Improved the web playground's editor, live-run lifecycle, sharing flow, and
  responsive layout.
- Updated release packaging with platform-specific launchers, installers,
  metadata, and asset validation.
- Refreshed the website, documentation, and sample-player example for the new
  run workflow.

### Fixed

- Cleaned up playback restarts and buffer metadata refreshes when recompiling
  or switching source files.
- Improved application shutdown and unload handling across desktop and browser
  views.

## [0.5.3]

### Added

- Added `--buffer name=path` to `onda run play` and `onda run render` for binding declared buffers
  to WAV files from the command line.

### Fixed

- Fixed LLVM/Binaryen parity verification after native run hosts stopped creating implicit buffer
  bindings; the verifier now explicitly binds identical zero-filled buffers for both backends.

## [0.5.2]

### Added

- Added LSP member completion for built-in buffer methods and `std::lookup` buffer extensions.

### Changed

- Native and browser run hosts now require every declared buffer to be bound to a valid WAV file
  before processing starts. Buffer loads and clears update processing state only after the host
  accepts them, and processing resumes automatically once all requested bindings are ready.

### Fixed

- Fixed browser file-picker cleanup after selecting or cancelling a buffer file.
- Fixed the webview scope panel remaining visible while processing is stopped.
- Improved native run-host status and error reporting for rejected control commands and unexpected
  audio-process exits.

## [0.5.1]

### Fixed

- Made zero-sample-rate runtime buffer bindings explicitly unbind their slots, and required every
  bound buffer to have a non-null pointer, positive dimensions, and a finite positive sample rate.
  This also removes redundant empty-range checks from generated external-buffer accesses.

## [0.5.0]

### Added

- Added `onda_mir`, a typed, structured, backend-neutral intermediate representation for complete
  executable Onda programs. MIR includes explicit storage and resource tables, source locations,
  structured control flow, definite-assignment and bounds validation, effect and integer-range
  analyses, canonical formatting, and backend-neutral optimization passes.
- Added versioned MIR JSON and MessagePack transports. `onda compile` can emit readable MIR with
  `--emit mir`, versioned JSON with `--emit mir-json`, and compact MessagePack with
  `--emit mir-messagepack`.
- Added a Binaryen-based MIR backend that emits complete WebAssembly processor modules in browsers
  and Node.js without LLVM or a Wasm linker. It supports Onda's current language surface, events,
  external buffers, slices, processor arrays, oversampling, segmented processing, snapshots, SIMD
  slice operations, and strict floating-point behavior.
- Added an embedded, reproducible WebAssembly math kernel for transcendental functions and correctly
  rounded fused multiply-add. Generated modules link only the helpers they use and have no host math
  imports.
- Added `onda_compiler_web`, a filesystem-free Rust/Wasm frontend that compiles source strings and
  in-memory projects, with the standard library embedded in the compiler.
- Added four publishable npm packages:
  - `@onda-lang/wasm-compiler` provides the source-to-WebAssembly product API, browser-worker mode,
    structured diagnostics, browser LSP support, artifact helpers, and the `onda-wasm` CLI.
  - `@onda-lang/binaryen-web` provides the low-level MIR-to-WebAssembly backend.
  - `@onda-lang/processor-abi` validates processor descriptors, module exports, snapshots, and
    integrity-associated artifact pairs without loading a compiler.
  - `@onda-lang/webaudio` hosts compiled processor artifacts in an `AudioWorklet` and exposes typed
    parameter, event, buffer, control-output, reset, and snapshot operations.
- Added the versioned generic Onda processor ABI and descriptor schemas for native objects and
  WebAssembly modules. The ABI defines portable interface metadata, packed event payloads, segmented
  processing flags, persistent snapshots, and host-owned storage.
- Added `include/onda_processor_abi.h` and a complete native example that links and calls an emitted
  processor object without linking `libonda` or embedding the compiler.
- Added a browser playground with compilation in a worker, language-server features, example
  projects, microphone and buffer support, shareable source links, and reusable run views.
- Added a compiler-free, precompiled WebAssembly sample-player example using the generic artifact
  format and Web Audio adapter.
- Added differential LLVM/Binaryen rendering tests, strict numeric and FMA oracles, a full source
  corpus compiler test, reusable package-consumer tests, and backend benchmarks.
- Added a dedicated `onda_lsp` crate so the native CLI and browser compiler use the same
  transport-neutral language server.
- Added a project website, getting-started guide, example cookbook, compiler architecture guide,
  MIR reference, processor ABI reference, and automated website/playground publishing.
- Added synchronized Cargo/npm/wire-format version tooling and release automation for native
  archives, checksums, portable npm tarballs, and npm trusted publishing.

### Changed

- Rebuilt the LLVM JIT and AOT backend as a consumer of validated, optimized MIR. LLVM and Binaryen
  now share one semantic lowering pipeline rather than independently recovering language behavior
  from the typed frontend program.
- Made backend entry points consume `ValidatedProgram` or `OptimizedProgram` capabilities. Ordinary
  MIR deserialization rejects unchecked accesses; the trusted producer boundary is explicit and
  retains its proof through optimization and serialization.
- Added backend-neutral constant propagation, algebraic simplification, branch and dead-code
  cleanup, common-subexpression elimination, scalar state promotion, and redundant-zero-store
  elimination before target lowering.
- Standardized strict numerical semantics across LLVM and WebAssembly, including wrapping integer
  arithmetic, masked shifts, saturating float-to-int conversion, ordered comparisons, signed-zero
  `min`/`max`, division overflow, non-finite constants, and fused multiply-add. Relaxed floating-point
  rewrites remain opt-in through `fast_math`.
- Changed numeric literals and pure compile-time numeric expressions to remain contextual until a
  concrete `f32`, `f64`, `i32`, or `i64` boundary is known. Runtime operations execute directly at
  the selected width instead of silently using wider intermediates.
- Runtime value-returning functions must now return on every reachable path, and runtime call graphs
  must be acyclic so realtime work remains statically bounded.
- Expanded the reserved-keyword set to cover control-flow, module, declaration, modifier, and boolean
  syntax. In particular, `in` is reserved for `for` ranges and can no longer be used as an identifier.
- Reworked processor snapshots into a deterministic, packed persistent-state format shared by native
  and WebAssembly targets. Compiler scratch storage and control-output mirrors are omitted and reset
  after restoration.
- Reworked process entry points around explicit `(start_frame, frames, flags)` segments. Hosts can
  submit arbitrary render-quantum sizes, including zero-frame boundary calls, without changing Onda's
  compile-block scheduling semantics.
- Tightened host binding validation for element alignment, non-overlap, required buffers,
  sample-rate compatibility, event payload capacity, and processor descriptor/module consistency.
- Moved reusable formatting and language-server behavior out of the CLI and into `onda_lsp`.
- Reorganized examples into foundations, processors and graphs, standard library, buffers, FFT and
  convolution, larger patches, native embedding, and web integration groups.
- Updated `std::math::clamp` and `std::math::lerp` to use explicit generic scalar signatures.
- Enabled one-time x86 FTZ/DAZ configuration through the backend-independent realtime support crate.

### Removed

- Removed the legacy direct semantics-to-LLVM lowering pipeline and its duplicated backend-specific
  language lowering, storage modeling, scheduling, and specialization code.
- Removed the raw complete-program MIR compatibility API. Production frontend consumers now receive
  an `OptimizedProgram` that preserves validation and optimization guarantees.
- Removed `std/export_math`; WebAssembly targets now implement the ordinary Onda math intrinsics with
  the embedded strict math kernel.
- Removed the original sine-only WebAssembly worklet demo in favor of the reusable compiler,
  processor ABI, Web Audio adapter, playground, and precompiled sample-player examples.

### Fixed

- Fixed cross-backend differences around signed zero, NaNs, integer overflow and division, casts,
  comparisons, strict FMA, transcendental functions, snapshots, events, slices, external buffers,
  processor arrays, and oversampling.
- Fixed block-boundary scheduling when Web Audio render quanta are smaller or larger than the Onda
  compile block.
- Fixed browser playground run controls, ownership cleanup, compile caching, tab ordering, shared
  links, microphone teardown, and native webview integration.
- Fixed in-memory project path confinement so browser imports and includes cannot escape the virtual
  project root.

### Migration notes

- Rust compiler integrations should analyze source, call
  `onda_semantics::lower_program_to_optimized_mir`, and pass the resulting `OptimizedProgram` to a
  MIR backend. Direct typed-program-to-LLVM APIs no longer exist.
- Native object hosts should use `include/onda_processor_abi.h` and the emitted processor descriptor.
  Hosts embedding the compiler continue to use `include/onda.h`, but snapshot sizes and state offsets
  now describe the packed persistent snapshot rather than the complete runtime allocation.
- Browser and Node.js applications starting from Onda source should use
  `@onda-lang/wasm-compiler`. Use `@onda-lang/binaryen-web` only when the application already owns
  trusted, current-schema Onda MIR.
- Replace imports of `std/export_math` with ordinary math intrinsics or `std/math` helpers.
- Rename identifiers that now collide with reserved keywords, especially `in`.
- Update scripts and documentation that refer to the old flat `examples/` paths.

[0.9.5]: https://github.com/onda-lang/onda/compare/0.9.4...0.9.5
[0.9.4]: https://github.com/onda-lang/onda/compare/0.9.3...0.9.4
[0.9.3]: https://github.com/onda-lang/onda/compare/0.9.2...0.9.3
[0.9.2]: https://github.com/onda-lang/onda/compare/0.9.1...0.9.2
[0.9.1]: https://github.com/onda-lang/onda/compare/0.9.0...0.9.1
[0.9.0]: https://github.com/onda-lang/onda/compare/0.8.40...0.9.0
[0.8.40]: https://github.com/onda-lang/onda/compare/0.8.39...0.8.40
[0.8.39]: https://github.com/onda-lang/onda/compare/0.8.38...0.8.39
[0.8.38]: https://github.com/onda-lang/onda/compare/0.8.37...0.8.38
[0.8.37]: https://github.com/onda-lang/onda/compare/0.8.36...0.8.37
[0.8.36]: https://github.com/onda-lang/onda/compare/0.8.35...0.8.36
[0.8.35]: https://github.com/onda-lang/onda/compare/0.8.34...0.8.35
[0.8.34]: https://github.com/onda-lang/onda/compare/0.8.33...0.8.34
[0.8.33]: https://github.com/onda-lang/onda/compare/0.8.32...0.8.33
[0.8.32]: https://github.com/onda-lang/onda/compare/0.8.31...0.8.32
[0.8.31]: https://github.com/onda-lang/onda/compare/0.8.30...0.8.31
[0.8.30]: https://github.com/onda-lang/onda/compare/0.8.29...0.8.30
[0.8.29]: https://github.com/onda-lang/onda/compare/0.8.28...0.8.29
[0.8.28]: https://github.com/onda-lang/onda/compare/0.8.27...0.8.28
[0.8.27]: https://github.com/onda-lang/onda/compare/0.8.26...0.8.27
[0.8.26]: https://github.com/onda-lang/onda/compare/0.8.25...0.8.26
[0.8.25]: https://github.com/onda-lang/onda/compare/0.8.24...0.8.25
[0.8.24]: https://github.com/onda-lang/onda/compare/0.8.22...0.8.24
[0.8.22]: https://github.com/onda-lang/onda/compare/0.8.21...0.8.22
[0.8.21]: https://github.com/onda-lang/onda/compare/0.8.20...0.8.21
[0.8.20]: https://github.com/onda-lang/onda/compare/0.8.19...0.8.20
[0.8.19]: https://github.com/onda-lang/onda/compare/0.8.18...0.8.19
[0.8.18]: https://github.com/onda-lang/onda/compare/0.8.17...0.8.18
[0.8.17]: https://github.com/onda-lang/onda/compare/0.8.16...0.8.17
[0.8.16]: https://github.com/onda-lang/onda/compare/0.8.15...0.8.16
[0.8.15]: https://github.com/onda-lang/onda/compare/0.8.14...0.8.15
[0.8.14]: https://github.com/onda-lang/onda/compare/0.8.13...0.8.14
[0.8.13]: https://github.com/onda-lang/onda/compare/0.8.12...0.8.13
[0.8.12]: https://github.com/onda-lang/onda/compare/0.8.11...0.8.12
[0.8.11]: https://github.com/onda-lang/onda/compare/0.8.10...0.8.11
[0.8.10]: https://github.com/onda-lang/onda/compare/0.8.9...0.8.10
[0.8.9]: https://github.com/onda-lang/onda/compare/0.8.8...0.8.9
[0.8.8]: https://github.com/onda-lang/onda/compare/0.8.7...0.8.8
[0.8.7]: https://github.com/onda-lang/onda/compare/0.8.6...0.8.7
[0.8.6]: https://github.com/onda-lang/onda/compare/0.8.5...0.8.6
[0.8.5]: https://github.com/onda-lang/onda/compare/0.8.4...0.8.5
[0.8.4]: https://github.com/onda-lang/onda/compare/0.8.3...0.8.4
[0.8.3]: https://github.com/onda-lang/onda/compare/0.8.2...0.8.3
[0.8.2]: https://github.com/onda-lang/onda/compare/0.8.1...0.8.2
[0.8.1]: https://github.com/onda-lang/onda/compare/0.8.0...0.8.1
[0.8.0]: https://github.com/onda-lang/onda/compare/0.7.5...0.8.0
[0.7.5]: https://github.com/onda-lang/onda/compare/0.7.4...0.7.5
[0.7.4]: https://github.com/onda-lang/onda/compare/0.7.3...0.7.4
[0.7.3]: https://github.com/onda-lang/onda/compare/0.7.2...0.7.3
[0.7.2]: https://github.com/onda-lang/onda/compare/0.7.1...0.7.2
[0.7.1]: https://github.com/onda-lang/onda/compare/0.7.0...0.7.1
[0.7.0]: https://github.com/onda-lang/onda/compare/0.6.0...0.7.0
[0.6.0]: https://github.com/onda-lang/onda/compare/0.5.4...0.6.0
[0.5.4]: https://github.com/onda-lang/onda/compare/0.5.3...0.5.4
[0.5.3]: https://github.com/onda-lang/onda/compare/0.5.2...0.5.3
[0.5.2]: https://github.com/onda-lang/onda/compare/0.5.1...0.5.2
[0.5.1]: https://github.com/onda-lang/onda/compare/0.5.0...0.5.1
[0.5.0]: https://github.com/onda-lang/onda/compare/0.4.4...0.5.0
