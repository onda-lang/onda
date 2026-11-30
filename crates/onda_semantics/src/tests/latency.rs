use super::*;

#[test]
fn latency_resolves_constants_namespaces_generics_and_compile_inputs() {
    let source = r#"
config const Hop: i32 = 64
const Windows: i32[2] = [8, 16]
const def frames(n: i32) -> i32:
  return n * 2

namespace bank<N = 8>:
  proc Stage<T>:
    latency i32(T(frames(N))) + Windows[1]
    ins<T> 1
    outs<T> 1
    sample:
      out1 = in1

proc Main:
  init:
    a = bank<4>::Stage<f32>()
    b = bank<10>::Stage<f32>()
  latency a.latency + b.latency + frames(Hop) + i32(HOST_SR / 1000)
  sample:
    out1 = a(b(in1))
"#;
    let mut inputs = CompileInputs::default();
    inputs
        .constants
        .insert("Hop".into(), ConstValue::Scalar(TypedConstValue::I32(128)));
    let typed = analyze_with_options_and_inputs(
        parse_program(source).unwrap(),
        AnalysisOptions {
            sample_rate: 96_000.0,
            block_size: 512,
        },
        &inputs,
    )
    .unwrap();
    // a = 24, b = 36, frames(128) = 256, 96000/1000 = 96 -> 412
    assert_eq!(typed.latency_samples, 412);
    assert_eq!(
        lower_program_to_validated_mir(&typed)
            .unwrap()
            .interface
            .latency_samples,
        412
    );
}

#[test]
fn latency_defaults_to_zero_and_respects_entry_and_inherited_clocks() {
    assert_eq!(analyze_source("sample { out1 = in1 }").latency_samples, 0);

    // Child latency is not implicitly added unless composed by the parent.
    let explicit = analyze_source(
        "proc Child { latency 40\nsample { out1 = in1 } }\ninit { c = Child() }\nsample { out1 = c(in1) }",
    );
    assert_eq!(explicit.latency_samples, 0);

    for (expr, expected) in [
        ("0", 0),
        ("4294967295", u32::MAX),
        ("128 / i32(SR / HOST_SR)", 32),
        ("i32(SR / 1000)", 192),
        ("BLOCK_SIZE / 2", 256),
    ] {
        for source in [
            format!("latency {expr}\nsample 4 {{ out1 = in1 }}"),
            format!("proc Main {{ latency {expr}\nsample 4 {{ out1 = in1 }} }}"),
        ] {
            assert_eq!(
                analyze_source(&source).latency_samples,
                expected,
                "{source}"
            );
        }
    }

    // Nested sample block inside `block:` also sets entry clock.
    let block_sample =
        analyze_source("latency 128 / i32(SR / HOST_SR)\nblock { sample 4 { out1 = in1 } }");
    assert_eq!(block_sample.latency_samples, 32);
}

#[test]
fn instance_latency_composes_across_procs_arrays_chains_and_oversampling() {
    // Direct composition, parallel max, chained nesting, and inherited oversampling.
    let source = r#"
proc Delay:
  latency 128 / i32(SR / HOST_SR)
  sample:
    out1 = in1

proc Plain:
  sample:
    out1 = in1

proc Wrapper:
  init:
    d = Delay()
    p = Plain()
  latency d.latency + p.latency + 4
  sample:
    out1 = d(p(in1))

proc Fast:
  init:
    d = Delay()
  latency d.latency
  sample 4:
    out1 = d(in1)

proc Main:
  init:
    w = Wrapper()
    f = Fast()
    bank: Delay[4]
  latency max(w.latency, f.latency) + bank.latency + bank[0].latency + w.d.latency
  sample:
    out1 = w(in1) + f(in1) + bank[0](in1)
"#;
    // At 1x: w.latency = 128 + 0 + 4 = 132, f.latency = 32, bank.latency = 128,
    // bank[0].latency = 128, w.d.latency = 128 -> max(132, 32) + 128 + 128 + 128 = 516
    assert_eq!(analyze_source(source).latency_samples, 516);

    // Same Wrapper inherited into a 4x Main: Delay inherits 4x -> 32, Wrapper -> 36.
    let oversampled_main = r#"
proc Delay:
  latency 128 / i32(SR / HOST_SR)
  sample:
    out1 = in1

proc Wrapper:
  init:
    d = Delay()
  latency d.latency + 4
  sample:
    out1 = d(in1)

proc Main:
  init:
    w = Wrapper()
  latency w.latency
  sample 4:
    out1 = w(in1)
"#;
    assert_eq!(analyze_source(oversampled_main).latency_samples, 36);
}

#[test]
fn instance_latency_works_in_graph_delays_and_init_array_sizes() {
    let graph_source = r#"
proc Stage:
  latency 64
  ins 1
  outs 1
  graph:
    in1 >>[64] out1

init:
  stage = Stage()
  ring: f32[stage.latency]
  ring2: f32[stage.latency + 1]
latency stage.latency
graph:
  in1 >> stage.in1
  stage.out1 >> out1
  in1 >>[stage.latency] out2
"#;
    let typed = analyze_source(graph_source);
    assert_eq!(typed.latency_samples, 64);

    // Graph inspection (`--dump-graph`) resolves `stage.latency` in delay edges too.
    let inspected = lower_graphs_for_inspection_with_options(
        parse_program(graph_source).unwrap(),
        AnalysisOptions::default(),
    )
    .unwrap();
    assert!(inspected.block(BlockKind::Sample).is_some());
}

#[test]
fn latency_rejects_invalid_duplicate_conflicting_and_mutated_uses() {
    for expr in [
        "-1",
        "1.5",
        "true",
        "gain",
        "4294967296",
        "i32(true || missing)",
        "i32(true || 1)",
    ] {
        for source in [
            format!("latency {expr}\nparams {{ gain = 1 }}\nsample {{ out1 = in1 }}"),
            format!(
                "proc Main {{ latency {expr}\nparams {{ gain = 1 }}\nsample {{ out1 = in1 }} }}"
            ),
        ] {
            let errors = analyze(parse_program(&source).unwrap()).unwrap_err();
            assert!(
                errors.iter().any(|error| error.message.contains("latency")),
                "{expr}: {errors:?}"
            );
        }
    }

    // Valid short-circuit skips dead division by zero.
    assert_eq!(
        analyze_source("latency i32(true || (1 / 0 == 0))\nsample { out1 = in1 }").latency_samples,
        1
    );

    for bad in [
        // Duplicates & entry mixing
        "latency 1\nlatency 2\nsample { out1 = in1 }",
        "proc Main { latency 1\nlatency 2\nsample { out1 = in1 } }",
        "latency 1\nproc Main { sample { out1 = in1 } }",
        // Forward const reference
        "latency Later\nconst Later = 4\nsample { out1 = in1 }",
        // Missing sample block
        "latency 16",
        // Generic proc instantiated with float
        "proc C<T> { latency T(4)\nsample { out1 = in1 } }\ninit { c = C<f32>() }\nsample { out1 = c(in1) }",
        // Inherited oversampling makes SR-dependent latency negative
        "proc Bad { latency 2 - i32(SR / HOST_SR)\nsample { out1 = in1 } }\ninit { b = Bad() }\nsample 4 { out1 = b(in1) }",
        // Assigning to read-only instance.latency
        "proc P { latency 8\nsample { out1 = in1 } }\ninit { p = P() }\nsample { p.latency = 4\nout1 = p(in1) }",
        "proc P { latency 8\nsample { out1 = in1 } }\ninit { ps: P[2] }\nsample { ps[0].latency = 4\nout1 = ps[0](in1) }",
        // Conflicting latency declaration and member named `latency`
        "proc Conflict { latency 8\nparams { latency = 1.0 }\nsample { out1 = in1 } }\nsample { out1 = in1 }",
        // Indexing a scalar proc or invalid/out-of-bounds proc array index in `.latency`
        "proc P { latency 8\nsample { out1 = in1 } }\ninit { p = P() }\nlatency p[0].latency\nsample { out1 = p(in1) }",
        "proc P { latency 8\nsample { out1 = in1 } }\ninit { ps: P[2] }\nlatency ps[2].latency\nsample { out1 = ps[0](in1) }",
        "proc P { latency 8\nsample { out1 = in1 } }\ninit { ps: P[2] }\nlatency ps[-1].latency\nsample { out1 = ps[0](in1) }",
        "proc P { latency 8\nsample { out1 = in1 } }\ninit { ps: P[2] }\nsample { x = ps[missing].latency\nout1 = ps[0](in1) }",
        "proc P { latency 8\nsample { out1 = in1 } }\ninit { ps: P[2] }\nsample { x = ps[1.5].latency\nout1 = ps[0](in1) }",
        "proc P { latency 8\nsample { out1 = in1 } }\nparams { idx = 0 }\ninit { ps: P[2] }\nsample { x = ps[idx].latency\nout1 = ps[0](in1) }",
        // Invalid forwarded type argument inside an uninstantiated generic proc latency declaration
        "proc Bad<T> { latency helper<U>()\nsample { out1 = in1 } }\nsample { out1 = in1 }",
    ] {
        assert!(
            parse_program(bad).and_then(analyze).is_err(),
            "expected error for:\n{bad}"
        );
    }
}

#[test]
fn latency_handles_const_defs_in_init_and_graph_aliases_sr_aliases_and_shadowing() {
    // 1. `const def` applied to `<instance>.latency` in init array size, binding range, and graph delay.
    let const_def_graph = r#"
const def doubled(n: i32) -> i32:
  return n * 2

proc Stage:
  latency 32
  ins 1
  outs 1
  graph:
    in1 >>[32] out1

init:
  stage = Stage()
  ring: f32[doubled(stage.latency)]
  idx: i32 = 0 {0..doubled(stage.latency)}
latency doubled(stage.latency)
graph:
  in1 >> stage.in1
  stage.out1 >> out1
  in1 >>[doubled(stage.latency)] out2
"#;
    let typed = analyze_source(const_def_graph);
    assert_eq!(typed.latency_samples, 64);
    assert!(lower_graphs_for_inspection_with_options(
        parse_program(const_def_graph).unwrap(),
        AnalysisOptions::default(),
    )
    .is_ok());

    // 2. `SAMPLE_RATE` alias and SR-dependent `const def` defer properly through rate-inheriting wrappers,
    // while fixed `const`s fold directly without changing type context.
    let sr_alias_source = r#"
const FixedI64: i64 = 16
const def scaled_hop(hop: i32) -> i32:
  return hop / i32(SAMPLE_RATE / HOST_SR)

proc Fixed:
  latency FixedI64
  sample:
    out1 = in1

proc Scaled:
  latency scaled_hop(128)
  sample:
    out1 = in1

proc Wrapper:
  init:
    f = Fixed()
    s = Scaled()
  latency s.latency + f.latency
  sample:
    # `f.latency` folds as a contextual int literal even inside a rate-inheriting proc.
    as_f32: f32 = f.latency
    out1 = f(s(in1)) + as_f32 * 0.0 + f32(s.latency) * 0.0

proc Main:
  init:
    w = Wrapper()
  latency w.latency
  sample 4:
    out1 = w(in1)
"#;
    // At 4x: Scaled = 128/4 = 32, Fixed = 16 -> 48.
    assert_eq!(analyze_source(sr_alias_source).latency_samples, 48);

    // 3. Forward-declared nested chains (`Outer` before `Wrapper`/`Delay`)
    // and valid constant index expressions in `bank[idx].latency`.
    let nested_chain_source = r#"
const Slot = 1

proc Outer:
  init:
    w = Wrapper()
    bank: Delay[3]
  latency w.d.latency + bank[0].latency + bank[Slot + 1].latency
  sample:
    out1 = w(in1) + bank[0](in1)

proc Wrapper:
  init:
    d = Delay()
  sample:
    out1 = d(in1)

proc Delay:
  latency 20
  sample:
    out1 = in1

proc Main:
  init:
    o = Outer()
  latency o.latency
  sample:
    out1 = o(in1)
"#;
    assert_eq!(analyze_source(nested_chain_source).latency_samples, 60);

    // 4. Event parameter shadowing does not clobber struct `.latency` fields.
    let shadow_source = r#"
struct Info:
  latency: bool = true

proc Delay:
  latency 64
  sample:
    out1 = in1

init:
  d = Delay()
  flag = false

event update(d: Info):
  flag = d.latency

latency d.latency
sample:
  out1 = d(in1) + f32(flag) * 0.0
"#;
    assert_eq!(analyze_source(shadow_source).latency_samples, 64);
}

#[test]
fn latency_sized_proc_arrays_enforce_bounds_and_reject_duplicate_or_nested_array_chains() {
    // Proc arrays sized by an earlier `<instance>.latency` resolve concrete lengths
    // across top-level `latency`, `proc` `latency`, `sample`, and forward-declared procs.
    let valid_top_after_sample = r#"
proc Stage:
  latency 4
  sample:
    out1 = in1

latency bank[3].latency

sample:
  out1 = a(in1) + bank[0](in1) + f32(bank[3].latency) * 0.0

init:
  a = Stage()
  bank: Stage[a.latency]
"#;
    assert_eq!(analyze_source(valid_top_after_sample).latency_samples, 4);

    let valid_nested_proc_array = r#"
proc Stage:
  latency 4
  sample:
    out1 = in1

proc Outer:
  init:
    a = Stage()
    bank: Stage[a.latency]
  latency bank[3].latency
  sample:
    out1 = a(in1) + bank[0](in1)

init:
  o = Outer()
latency o.bank[3].latency + o.bank.latency
sample:
  out1 = o(in1)
"#;
    assert_eq!(analyze_source(valid_nested_proc_array).latency_samples, 8);

    // Out-of-bounds indices on latency-sized proc arrays are rejected everywhere.
    for bad in [
        // Top-level `latency` OOB on latency-sized proc array
        "proc Stage { latency 4\nsample { out1 = in1 } }\ninit { a = Stage()\nbank: Stage[a.latency] }\nlatency bank[4].latency\nsample { out1 = a(in1) + bank[0](in1) }",
        // Top-level `sample` OOB when `init` appears after `sample`
        "proc Stage { latency 4\nsample { out1 = in1 } }\nsample { out1 = a(in1) + bank[0](in1) + f32(bank[4].latency) * 0.0 }\ninit { a = Stage()\nbank: Stage[a.latency] }",
        // Proc `latency` OOB on latency-sized proc array
        "proc Stage { latency 4\nsample { out1 = in1 } }\nproc Outer { init { a = Stage()\nbank: Stage[a.latency] }\nlatency bank[4].latency\nsample { out1 = a(in1) + bank[0](in1) } }\ninit { o = Outer() }\nsample { out1 = o(in1) }",
        // Forward-declared child proc `o.bank[4].latency` OOB
        "proc Parent { init { o = Outer()\nx = o.bank[4].latency }\nsample { out1 = o(in1) + f32(x) * 0.0 } }\nproc Outer { init { a = Stage()\nbank: Stage[a.latency] }\nsample { out1 = a(in1) + bank[0](in1) } }\nproc Stage { latency 4\nsample { out1 = in1 } }\ninit { p = Parent() }\nsample { out1 = p(in1) }",
        // Intermediate array segment (`bank.leaf.latency`) is rejected
        "proc Leaf { latency 8\nsample { out1 = in1 } }\nproc Wrapper { init { leaf = Leaf() }\nsample { out1 = leaf(in1) } }\ninit { bank: Wrapper[2] }\nlatency bank.leaf.latency\nsample { out1 = bank[0](in1) }",
    ] {
        assert!(
            parse_program(bad).and_then(analyze).is_err(),
            "expected error for:\n{bad}"
        );
    }

    // Invalid `<instance>[...].latency` inside `ArrayCtor` size reports only a single diagnostic.
    let dup_check_source = r#"
proc Stage:
  latency 4
  sample:
    out1 = in1
init:
  ps: Stage[2]
  ring: f32[ps[99].latency]
sample:
  out1 = ps[0](in1) + ring[0] * 0.0
"#;
    let errors = analyze(parse_program(dup_check_source).unwrap()).unwrap_err();
    let oob_count = errors
        .iter()
        .filter(|diag| diag.message.contains("out of bounds"))
        .count();
    assert_eq!(
        oob_count, 1,
        "expected exactly 1 OOB diagnostic: {errors:?}"
    );

    // Duplicate top-level `latency` is also rejected by `--dump-graph` inspection.
    let dup_graph = "latency 1\nlatency 2\ngraph { in1 >> out1 }";
    let graph_errors = lower_graphs_for_inspection_with_options(
        parse_program(dup_graph).unwrap(),
        AnalysisOptions::default(),
    )
    .unwrap_err();
    assert!(
        graph_errors
            .iter()
            .any(|diag| diag.message.contains("duplicate top-level latency")),
        "{graph_errors:?}"
    );
}

#[test]
fn latency_supports_events_delegates_local_defs_and_inherited_clocks_across_proc_sections() {
    let signatures_source = r#"
proc Stage:
  latency 4
  sample:
    out1 = in1

proc Host:
  init:
    s = Stage()
  delegate reported(samples: i32 = s.latency, window: f32[s.latency])
  event configure(offset: i32 = s.latency, tap: f32[s.latency]):
    reported(offset, tap)
  def read_first(buf: f32[s.latency]) -> f32[s.latency]:
    return buf
  latency s.latency
  sample:
    tmp: f32[s.latency]
    out_buf = read_first(tmp)
    out1 = s(in1) + out_buf[0] * 0.0

init:
  h = Host()
delegate top_reported(samples: i32 = h.latency)
event top_configure(offset: i32 = h.latency, tap: f32[h.latency]):
  top_reported(offset)
latency h.latency
sample:
  out1 = h(in1)
"#;
    assert_eq!(analyze_source(signatures_source).latency_samples, 4);

    // Rate-inheriting proc reading `d.latency` in `init`, `block`, `event`, `task`, and `sample`,
    // while fixed array dimensions and static integer ranges stay at declaration clock.
    let inherited_sections_source = r#"
proc Delay:
  latency 128 / i32(SR / HOST_SR)
  sample:
    out1 = in1

proc Wrapper:
  outs 4
  init:
    d = Delay()
    init_lat = d.latency
    block_lat = 0
    event_lat = 0
    ring: f32[d.latency]
    idx: i32 = d.latency {0..d.latency}
  event refresh():
    event_lat = d.latency
  block:
    block_lat = d.latency
    sample:
      out1 = d(in1) + f32(init_lat) * 0.0 + ring[0] * 0.0 + f32(idx) * 0.0
      out2 = f32(block_lat)
      out3 = f32(event_lat)
      out4 = f32(d.latency)

proc Main:
  outs 4
  init:
    w = Wrapper()
    w.refresh()
  latency w.latency
  sample 4:
    out1, out2, out3, out4 = w(in1)
"#;
    let typed = analyze_source(inherited_sections_source);
    assert_eq!(typed.latency_samples, 0);
    assert!(lower_program_to_validated_mir(&typed).is_ok());
}

#[test]
fn latency_validates_deferred_unstepped_reads_cyclic_array_sizes_large_indices_and_child_conflicts()
{
    // 1. Rate-inheriting wrapper reading an unstepped child's SR-dependent `.latency`
    // must still validate the child's latency at the wrapper's materialized 4x clock.
    for unstepped_source in [
        r#"
proc Bad:
  latency 2 - i32(SR / HOST_SR)
  sample:
    out1 = in1

proc Wrapper:
  init:
    b = Bad()
  sample:
    x = b.latency
    out1 = in1 + f32(x) * 0.0

init:
  w = Wrapper()
sample 4:
  out1 = w(in1)
"#,
        r#"
proc Bad:
  latency 2 - i32(SR / HOST_SR)
  sample:
    out1 = in1

proc Wrapper:
  init:
    b = Bad()
    cached = b.latency
  sample:
    out1 = in1 + f32(cached) * 0.0

init:
  w = Wrapper()
sample 4:
  out1 = w(in1)
"#,
    ] {
        let errors = analyze(parse_program(unstepped_source).unwrap()).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|diag| diag.message.contains("0..=4294967295")),
            "expected latency range error for:\n{unstepped_source}\ngot: {errors:?}"
        );
    }

    // 2. Self-referential proc-array size referencing `[0].latency` from a forward-declared proc
    // fails cleanly without stack overflow in `resolve_array_len`.
    let cyclic_arrays = r#"
proc Parent:
  init:
    o = Outer()
    x = o.bank[0].latency
  sample:
    out1 = o(in1) + f32(x) * 0.0

proc Outer:
  init:
    bank: Stage[bank[0].latency]
  sample:
    out1 = bank[0](in1)

proc Stage:
  latency 4
  sample:
    out1 = in1

init:
  p = Parent()
sample:
  out1 = p(in1)
"#;
    assert!(analyze(parse_program(cyclic_arrays).unwrap()).is_err());

    // 3. Large 64-bit array index (1 << 32) is rejected as out of bounds (including on 32-bit wasm).
    let huge_index = r#"
proc Stage:
  latency 8
  sample:
    out1 = in1

init:
  ps: Stage[2]
latency ps[4294967296].latency
sample:
  out1 = ps[0](in1)
"#;
    let huge_errors = analyze(parse_program(huge_index).unwrap()).unwrap_err();
    assert!(
        huge_errors
            .iter()
            .any(|diag| diag.message.contains("out of bounds")),
        "{huge_errors:?}"
    );

    // 4. Nested child proc named `latency` conflicts with an explicit `latency` declaration,
    // and otherwise yields `outer.latency` to the child while allowing `outer.latency.latency`.
    let child_conflict = r#"
proc Child:
  latency 12
  sample:
    out1 = in1

proc Outer:
  latency 4
  init:
    latency = Child()
  sample:
    out1 = latency(in1)

init:
  o = Outer()
sample:
  out1 = o(in1)
"#;
    let conflict_errors = analyze(parse_program(child_conflict).unwrap()).unwrap_err();
    assert!(
        conflict_errors.iter().any(|diag| diag
            .message
            .contains("cannot declare both a latency expression")),
        "{conflict_errors:?}"
    );

    let child_named_latency = r#"
proc Child:
  latency 12
  sample:
    out1 = in1

proc Outer:
  init:
    latency = Child()
  sample:
    out1 = latency(in1)

init:
  o = Outer()
latency o.latency.latency
sample:
  out1 = o.latency(in1)
"#;
    assert_eq!(analyze_source(child_named_latency).latency_samples, 12);

    // 5. Event or delegate named `latency` conflicts with an explicit `latency` declaration,
    // and otherwise leaves `p.latency(...)` free for the event/delegate.
    for conflict in [
        "proc P { latency 8\nevent latency(x: i32) { y = x }\nsample { out1 = in1 } }\nsample { out1 = in1 }",
        "proc P { latency 8\ndelegate latency(x: i32)\nsample { out1 = in1 } }\nsample { out1 = in1 }",
    ] {
        let errs = analyze(parse_program(conflict).unwrap()).unwrap_err();
        assert!(
            errs.iter()
                .any(|diag| diag.message.contains("cannot declare both a latency expression")),
            "expected conflict for:\n{conflict}\ngot: {errs:?}"
        );
    }

    // 6. Rate-inheriting proc reading a child whose latency uses a `const def` with an
    // SR-dependent default array (synthesized `ConstContext::Caller` entry) or a helper
    // captured in a namespace `ConstEnvironment` defers to the caller's oversampled clock.
    let env_sr_source = r#"
namespace helper:
  const def ratio() -> i32:
    return i32(SR / HOST_SR)

  const def from_nested(hop: i32) -> i32:
    return hop / ratio()

const def from_default_array(factors: i32[1] = [i32(SR / HOST_SR)]) -> i32:
  return 128 / factors[0]

proc DefaultArrayDelay:
  latency from_default_array()
  sample:
    out1 = in1

proc NamespacedDelay:
  latency helper::from_nested(128)
  sample:
    out1 = in1

proc Wrapper:
  init:
    a = DefaultArrayDelay()
    b = NamespacedDelay()
  latency a.latency + b.latency
  sample:
    out1 = a(b(in1)) + f32(a.latency + b.latency) * 0.0

proc Main:
  init:
    w = Wrapper()
  latency w.latency
  sample 4:
    out1 = w(in1)
"#;
    // At 4x: a = 32, b = 32 -> 64. Also verify runtime evaluation in Wrapper doesn't fail or
    // eagerly freeze at 1x when DefaultArrayDelay is bad at 4x.
    assert_eq!(analyze_source(env_sr_source).latency_samples, 64);

    let bad_default_array_sr = r#"
const def bad_from_default(factors: i32[1] = [i32(SR / HOST_SR)]) -> i32:
  return 2 - factors[0]

proc Bad:
  latency bad_from_default()
  sample:
    out1 = in1

proc Wrapper:
  init:
    b = Bad()
  sample:
    x = b.latency
    out1 = in1 + f32(x) * 0.0

init:
  w = Wrapper()
sample 4:
  out1 = w(in1)
"#;
    let bad_default_errors = analyze(parse_program(bad_default_array_sr).unwrap()).unwrap_err();
    assert!(
        bad_default_errors
            .iter()
            .any(|diag| diag.message.contains("0..=4294967295")),
        "expected deferred SR default-array latency error, got: {bad_default_errors:?}"
    );

    // 7. Invalid indexed latency read inside a rate-inheriting child's `latency` declaration
    // reports only a single OOB diagnostic even when a rate-inheriting parent also reads it.
    let single_oob = r#"
proc Leaf:
  latency 4
  sample:
    out1 = in1

proc Middle:
  init:
    cs: Leaf[2]
  latency cs[99].latency
  sample:
    out1 = cs[0](in1)

proc Outer:
  init:
    m = Middle()
  sample:
    x = m.latency
    out1 = m(in1) + f32(x) * 0.0

init:
  o = Outer()
sample:
  out1 = o(in1)
"#;
    let single_oob_errors = analyze(parse_program(single_oob).unwrap()).unwrap_err();
    let single_oob_count = single_oob_errors
        .iter()
        .filter(|diag| diag.message.contains("out of bounds"))
        .count();
    assert_eq!(
        single_oob_count, 1,
        "expected exactly 1 OOB diagnostic, got: {single_oob_errors:?}"
    );
}

#[test]
fn top_level_indexed_latency_uses_each_sections_sample_rate_clock() {
    // Under `sample 4:`, top-level `init`/`block`/`event` run at HOST_SR (ratio == 1),
    // while `latency` and `sample 4:` run at 4x (ratio == 4).
    let valid_host_sections = r#"
const def ratio() -> i32:
  return i32(SR / HOST_SR)

proc Stage:
  latency 128 / i32(SR / HOST_SR)
  sample:
    out1 = in1

init:
  ps: Stage[2]
  from_init = ps[ratio()].latency
  from_block = 0
  from_event = 0

event refresh():
  from_event = ps[ratio()].latency

latency ps[ratio() - 3].latency

block:
  from_block = ps[ratio()].latency
  sample 4:
    from_sample = ps[ratio() - 3].latency
    out1 = ps[0](in1) + f32(from_init + from_block + from_event + from_sample) * 0.0
"#;
    assert_eq!(analyze_source(valid_host_sections).latency_samples, 32);

    // At 4x inside `latency` and `sample 4:`, `ratio()` is 4 which is out of bounds for `ps: Stage[2]`.
    for bad in [
        r#"
const def ratio() -> i32:
  return i32(SR / HOST_SR)
proc Stage:
  latency 8
  sample:
    out1 = in1
init:
  ps: Stage[2]
latency ps[ratio()].latency
sample 4:
  out1 = ps[0](in1)
"#,
        r#"
const def ratio() -> i32:
  return i32(SR / HOST_SR)
proc Stage:
  latency 8
  sample:
    out1 = in1
init:
  ps: Stage[2]
sample 4:
  x = ps[ratio()].latency
  out1 = ps[0](in1) + f32(x) * 0.0
"#,
        // In host-rate `block:`, `ratio() - 3` is `-2`, which is out of bounds.
        r#"
const def ratio() -> i32:
  return i32(SR / HOST_SR)
proc Stage:
  latency 8
  sample:
    out1 = in1
init:
  ps: Stage[2]
block:
  x = ps[ratio() - 3].latency
  sample 4:
    out1 = ps[0](in1) + f32(x) * 0.0
"#,
    ] {
        let errs = analyze(parse_program(bad).unwrap()).unwrap_err();
        assert!(
            errs.iter()
                .any(|diag| diag.message.contains("out of bounds")),
            "expected OOB diagnostic for:\n{bad}\ngot: {errs:?}"
        );
    }
}

#[test]
fn rate_inheriting_event_delegate_defaults_deferred_indices_and_top_level_kouts() {
    // 1. Rate-inheriting proc `event` and `delegate` defaults reading an `SR`-dependent
    // child `.latency` must validate at materialized oversampled clocks.
    for bad_default in [
        r#"
proc Bad:
  latency 2 - i32(SR / HOST_SR)
  sample:
    out1 = in1

proc Wrapper:
  init:
    b = Bad()
    v = 0
  event configure(offset: i32 = b.latency):
    v = offset
  sample:
    out1 = in1 + f32(v) * 0.0

proc Main:
  init:
    w = Wrapper()
    w.configure()
  sample 4:
    out1 = w(in1)
"#,
        r#"
proc Bad:
  latency 2 - i32(SR / HOST_SR)
  sample:
    out1 = in1

proc Wrapper:
  init:
    b = Bad()
  delegate reported(offset: i32 = b.latency)
  event trigger():
    reported()
  sample:
    out1 = in1

proc Main:
  init:
    w = Wrapper()
  block:
    w.trigger()
    sample 4:
      out1 = w(in1)
"#,
    ] {
        let errs = analyze(parse_program(bad_default).unwrap()).unwrap_err();
        assert!(
            errs.iter()
                .any(|diag| diag.message.contains("0..=4294967295")),
            "expected deferred 4x latency range error for:\n{bad_default}\ngot: {errs:?}"
        );
    }

    // 2. `SR`-dependent index in `ps[...].latency` inside a rate-inheriting proc body
    // must be re-validated at materialized oversampled clocks, even when no proc declares
    // an explicit `latency` expression.
    for bad_index in [
        r#"
const def ratio() -> i32:
  return i32(SR / HOST_SR)

proc Plain:
  sample:
    out1 = in1

proc Wrapper:
  init:
    ps: Plain[2]
  sample:
    x = ps[ratio()].latency
    out1 = ps[0](in1) + f32(x) * 0.0

proc Main:
  init:
    w = Wrapper()
  sample 4:
    out1 = w(in1)
"#,
        r#"
proc Delay:
  latency 4 / i32(SR / HOST_SR)
  sample:
    out1 = in1

proc Wrapper:
  init:
    a = Delay()
    ps: Delay[2]
  sample:
    x = ps[a.latency - 3].latency
    out1 = a(in1) + ps[0](in1) + f32(x) * 0.0

proc Main:
  init:
    w = Wrapper()
  sample 4:
    out1 = w(in1)
"#,
    ] {
        let errs = analyze(parse_program(bad_index).unwrap()).unwrap_err();
        assert!(
            errs.iter()
                .any(|diag| diag.message.contains("out of bounds")),
            "expected deferred 4x OOB diagnostic for:\n{bad_index}\ngot: {errs:?}"
        );
    }

    // 3. Bare top-level `block:` executes at HOST_SR even under `sample 4:`, so a top-level
    // block-timed (`kouts`) child proc resolves its `.latency` at 1x, whereas `proc Main`
    // runs its own `block:` at 4x.
    let top_level_kouts = r#"
proc Ctrl:
  latency 128 / i32(SR / HOST_SR)
  kouts 1
  block:
    kout1 = 0.0

init:
  c = Ctrl()
  k = 0.0
latency c.latency
block:
  k = c()
  sample 4:
    out1 = in1 + k
"#;
    assert_eq!(analyze_source(top_level_kouts).latency_samples, 128);

    let main_kouts = r#"
proc Ctrl:
  latency 128 / i32(SR / HOST_SR)
  kouts 1
  block:
    kout1 = 0.0

proc Main:
  init:
    c = Ctrl()
    k = 0.0
  latency c.latency
  block:
    k = c()
    sample 4:
      out1 = in1 + k
"#;
    assert_eq!(analyze_source(main_kouts).latency_samples, 32);
}
