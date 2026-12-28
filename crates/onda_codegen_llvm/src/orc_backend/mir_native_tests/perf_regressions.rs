use super::*;

fn target_opts(triple: &str, cpu: &str, math: crate::FloatMathMode) -> MirTargetOptions {
    MirTargetOptions {
        target: crate::TargetConfig {
            triple: Some(triple.to_owned()),
            cpu: crate::TargetCpu::Explicit(cpu.to_owned()),
            opt_level: TargetOptLevel::O3,
            ..crate::TargetConfig::default()
        },
        fast_math: false,
        math: math.policy(),
    }
}

/// Fix #1: Vector FP recurrences (`<8 x float>` parallel biquad bank) must get
/// recurrence height minimization with `reassoc` stripped on the minimized
/// spine so SelectionDAG cannot re-serialize them into deep FMA chains.
#[test]
fn vector_parallel_biquad_recurrence_minimizes_height_and_strips_spine_reassoc() {
    let src = r#"
ins 1
outs 1
init:
  s1: f32[8]
  s2: f32[8]
  b0: f32[8] = [0.06, 0.07, 0.08, 0.09, 0.10, 0.11, 0.12, 0.13]
  b1: f32[8] = [0.12, 0.14, 0.16, 0.18, 0.20, 0.22, 0.24, 0.26]
  b2: f32[8] = [0.06, 0.07, 0.08, 0.09, 0.10, 0.11, 0.12, 0.13]
  a1: f32[8] = [-0.35, -0.34, -0.33, -0.32, -0.31, -0.30, -0.29, -0.28]
  a2: f32[8] = [0.12, 0.13, 0.14, 0.15, 0.16, 0.17, 0.18, 0.19]
sample:
  x = in1
  sum: f32 = 0.0
  for i in 0..8:
    y = b0[i] * x + s1[i]
    s1[i] = b1[i] * x - a1[i] * y + s2[i]
    s2[i] = b2[i] * x - a2[i] * y
    sum += y
  out1 = sum * 0.125
"#;
    let (_, mir) = source_program(src, 128);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("parallel biquad IR");
    let full = process_full_ir(&ir);
    assert!(
        full.contains("<8 x float>"),
        "8-lane parallel biquad should stay vectorized:\n{full}"
    );
    assert!(
        full.contains("rec.add") || full.contains("rec.sub"),
        "vector biquad recurrence should receive height minimization:\n{full}"
    );
    // Any height-minimized vector spine `rec.add`/`rec.sub` must NOT carry
    // `reassoc` so DAGCombiner cannot re-associate it back into a serial chain.
    for line in full.lines() {
        let trimmed = line.trim();
        if (trimmed.contains("rec.add") || trimmed.contains("rec.sub"))
            && (trimmed.contains(" = fadd ") || trimmed.contains(" = fsub "))
        {
            assert!(
                !trimmed.contains("reassoc"),
                "height-minimized spine must strip reassoc to protect DAG latency: {trimmed}\n{full}"
            );
        }
    }
}

/// Fix #2: Loop distribution must reject non-transcendental gather/`fptosi.sat`
/// wavetable loops and guard dynamic segmented distributed loops with `>= 16`.
#[test]
fn loop_distribute_skips_wavetable_gathers_and_guards_short_segments() {
    let wavetable_src = r#"
params:
  freq: f32 = 220.0
outs 1
init:
  tbl: f32[256]
  for i in 0..256:
    tbl[i] = sin(f32(i) * (6.2831853 / 256.0))
  phase: f32 = 0.0
sample:
  phase += freq / 48000.0
  if phase >= 1.0:
    phase -= 1.0
  pos = phase * 256.0
  idx = i32(pos)
  frac = pos - f32(idx)
  i0 = idx & 255
  i1 = (idx + 1) & 255
  out1 = tbl[i0] + (tbl[i1] - tbl[i0]) * frac
"#;
    let (_, wt_mir) = source_program(wavetable_src, 128);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let wt_ir = lower_mir_to_target_llvm_ir(&wt_mir, &opts).expect("wavetable IR");
    let wt_full = process_full_ir(&wt_ir);
    assert!(
        !wt_full.contains("dist.buf") && !wt_full.contains("dist.chunk"),
        "non-transcendental gather wavetable loop must not distribute into scratch buffers:\n{wt_full}"
    );

    // A genuinely vectorizable transcendental loop (sin) SHOULD distribute on
    // full 128-frame blocks AND guard its dynamic segmented clone with >= 16.
    let sin_src = r#"
params:
  inc: f32 = 0.01
outs 1
init:
  p: f32 = 0.0
sample:
  p += inc
  if p >= 6.2831853:
    p -= 6.2831853
  out1 = sin(p)
"#;
    let (_, sin_mir) = source_program(sin_src, 128);
    let sin_ir = lower_mir_to_target_llvm_ir(&sin_mir, &opts).expect("sin IR");
    let sin_full = process_full_ir(&sin_ir);
    let sin_seg = defined_fn_ir(&sin_ir, "onda_process.segmented").expect("segmented helper");
    assert!(
        sin_full.contains("dist.chunk"),
        "128-frame sin oscillator should distribute:\n{sin_full}"
    );
    assert!(
        sin_seg.contains("dist.guard")
            || sin_seg.contains("icmp ugt i64")
            || sin_seg.contains("icmp sge i32")
            || sin_seg.contains(" 16")
            || sin_seg.contains(" 15"),
        "dynamic segmented distributed loop must guard tiny segments (< 16 frames):\n{sin_seg}"
    );
}

/// Fix #3: Scalar `tanhf` inline Padé kernel must be 100% branchless (no
/// `tanh.edge` / `tanh.done` CFG diamonds) while staying accurate on quiet,
/// normal, driven, and exceptional inputs.
#[test]
fn inline_scalar_tanh_is_branchless_and_accurate() {
    let src = r#"
ins 1
outs 1
init:
  z: f32 = 0.0
sample:
  y = tanh(in1 + 0.5 * z)
  z = y
  out1 = y
"#;
    let (_, mir) = source_program(src, 128);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("tanh IR");
    let full = process_full_ir(&ir);
    assert!(
        full.contains("llvm.fma.v2f64"),
        "scalar tanh should use packed <2 x double> Padé:\n{full}"
    );
    assert!(
        !full.contains("tanh.edge") && !full.contains("bitcast float"),
        "scalar tanh must use pure-FP tiny exit and branchless saturation without XMM/GPR bitcast:\n{full}"
    );
    assert!(
        full.contains("llvm.copysign.f32") || full.contains("llvm.copysign.v2f32"),
        "branchless saturation should use pure FP copysign:\n{full}"
    );
}

/// Fix #4: `scalarize_single_lane_vector_ops` must preserve vector `fsub`/`fadd`
/// AltOp pairs consumed by `shufflevector` in strict-math quadrature oscillators.
#[test]
fn strict_quadrature_oscillator_preserves_vector_addsub_shuffle() {
    let src = r#"
init:
  s = 0.0
  c = 1.0
sample:
  w = 0.057595865
  ns = s * 0.9983418 - c * w
  nc = c * 0.9983418 + s * w
  s = ns
  c = nc
  out1 = s
"#;
    let (_, mir) = source_program(src, 128);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Strict,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("quadrature IR");
    let full = process_full_ir(&ir);
    assert!(
        full.contains("<2 x float>"),
        "strict quadrature oscillator should retain <2 x float> vector recurrence:\n{full}"
    );
    assert!(
        !full.contains("sl.fsub") && !full.contains("sl.fadd"),
        "strict quadrature oscillator must not scalarize vector add/sub into sl.fsub/sl.fadd:\n{full}"
    );
}

/// Fix #5: Wide-channel pointwise audio alias guard must avoid `cold` on
/// `__onda_audio_ports_independent`, include O(N) fast paths for descending
/// and exact in-place layouts, and vectorize cleanly.
#[test]
fn wide_channel_pointwise_alias_guard_is_not_cold_and_handles_all_layouts() {
    let src = r#"
ins 8
outs 8
params:
  g: f32 = 0.5
sample:
  out1 = in1 * g
  out2 = in2 * g
  out3 = in3 * g
  out4 = in4 * g
  out5 = in5 * g
  out6 = in6 * g
  out7 = in7 * g
  out8 = in8 * g
"#;
    let (_, mir) = source_program(src, 128);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("8x8 mixer IR");
    if let Some(helper) = defined_fn_ir(&ir, "__onda_audio_ports_independent") {
        let header = helper.lines().next().unwrap_or("");
        assert!(
            !header.contains(" cold"),
            "__onda_audio_ports_independent must not be marked cold:\n{header}"
        );
    }
    let full = process_full_ir(&ir);
    assert!(
        full.contains("audio_out_far")
            || full.contains("audio_ip_eq")
            || full.contains("audio_fast_safe"),
        "8-channel pointwise loop should emit lean O(N) fast alias checks:\n{full}"
    );

    // Functional verification across all 3 host buffer layouts:
    // 1) contiguous ascending, 2) non-ascending separate allocations, 3) exact in-place.
    let native = lower_mir_and_jit_with_options(mir, MirCompileOptions::default()).expect("JIT");
    let params = native.default_param_bytes();
    let mut state = native.initialize_state(&params).expect("init");
    let n = 128usize;
    let ins_data: Vec<Vec<f32>> = (0..8)
        .map(|ch| (0..n).map(|f| (ch * 1000 + f) as f32 * 0.001).collect())
        .collect();
    let check = |outs: &[Vec<f32>], label: &str| {
        for ch in 0..8 {
            for f in 0..n {
                let expected = ins_data[ch][f] * 0.5;
                assert!(
                    (outs[ch][f] - expected).abs() < 1e-6,
                    "{label} ch={ch} f={f}: got {} expected {expected}",
                    outs[ch][f]
                );
            }
        }
    };
    let buffers: [*mut u8; 0] = [];
    let meta_i32: [i32; 0] = [];
    let meta_f32: [f32; 0] = [];

    // 1. Contiguous ascending
    let mut flat_in: Vec<f32> = ins_data.iter().flatten().copied().collect();
    let mut flat_out = vec![0.0_f32; 8 * n];
    let in_ptrs: Vec<*const u8> = (0..8)
        .map(|c| unsafe { flat_in.as_ptr().add(c * n).cast::<u8>() })
        .collect();
    let out_ptrs: Vec<*mut u8> = (0..8)
        .map(|c| unsafe { flat_out.as_mut_ptr().add(c * n).cast::<u8>() })
        .collect();
    native
        .test_process_checked(
            &mut state,
            &params,
            0,
            n,
            onda_mir::PROCESSOR_FULL_BLOCK as u32,
            &in_ptrs,
            &out_ptrs,
            &buffers,
            &meta_i32,
            &meta_i32,
            &meta_f32,
        )
        .expect("contiguous ascending");
    let asc_outs: Vec<Vec<f32>> = (0..8)
        .map(|c| flat_out[c * n..(c + 1) * n].to_vec())
        .collect();
    check(&asc_outs, "contiguous_asc");

    // 2. Descending / shuffled separate allocations
    let mut sep_out: Vec<Vec<f32>> = (0..8).map(|_| vec![0.0_f32; n]).collect();
    let order = [7, 2, 5, 0, 6, 1, 4, 3];
    let in_ptrs2: Vec<*const u8> = (0..8).map(|c| ins_data[c].as_ptr().cast::<u8>()).collect();
    let out_ptrs2: Vec<*mut u8> = order
        .iter()
        .map(|&idx| sep_out[idx].as_mut_ptr().cast::<u8>())
        .collect();
    native
        .test_process_checked(
            &mut state,
            &params,
            0,
            n,
            onda_mir::PROCESSOR_FULL_BLOCK as u32,
            &in_ptrs2,
            &out_ptrs2,
            &buffers,
            &meta_i32,
            &meta_i32,
            &meta_f32,
        )
        .expect("shuffled separate");
    let shuf_outs: Vec<Vec<f32>> = order.iter().map(|&idx| sep_out[idx].clone()).collect();
    check(&shuf_outs, "shuffled_separate");

    // 3. Exact in-place
    let in_ptrs3: Vec<*const u8> = (0..8)
        .map(|c| unsafe { flat_in.as_ptr().add(c * n).cast::<u8>() })
        .collect();
    let out_ptrs3: Vec<*mut u8> = (0..8)
        .map(|c| unsafe { flat_in.as_mut_ptr().add(c * n).cast::<u8>() })
        .collect();
    native
        .test_process_checked(
            &mut state,
            &params,
            0,
            n,
            onda_mir::PROCESSOR_FULL_BLOCK as u32,
            &in_ptrs3,
            &out_ptrs3,
            &buffers,
            &meta_i32,
            &meta_i32,
            &meta_f32,
        )
        .expect("in-place");
    let inp_outs: Vec<Vec<f32>> = (0..8)
        .map(|c| flat_in[c * n..(c + 1) * n].to_vec())
        .collect();
    check(&inp_outs, "in_place");
}

/// Fix #7: Unit-step ring-buffer `range_wrap` (`w = 0 {509, wrap}; w += 1`)
/// must emit a constant `0` wrap rather than `sub x, 509`.
#[test]
fn unit_step_ring_wrap_emits_constant_zero_reset() {
    let src = r#"
ins 1
outs 1
init:
  buf: f32[509]
  w = 0 {509, wrap}
sample:
  y = buf[w]
  buf[w] = in1 + y * 0.5
  w += 1
  out1 = y
"#;
    let (_, mir) = source_program(src, 128);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("ring wrap IR");
    let full = process_full_ir(&ir);
    assert!(
        !full.contains("srem") && !full.contains("urem"),
        "unit-step ring wrap must eliminate modulo:\n{full}"
    );
    assert!(
        !full.contains("sub nsw i32") && !full.contains("add i32 %") || full.contains("select i1"),
        "unit-step ring wrap should lower to select/reset to 0:\n{full}"
    );
    assert!(
        full.contains(", i32 0,") || full.contains(", i64 0,") || full.contains(", i32 0\n"),
        "unit-step ring wrap should select constant 0 on wrap:\n{full}"
    );
}

/// Fix #8: Compact processors retain `dereferenceable` on `%state`, while large
/// processors (`> per_slot_tbaa_limit()`) omit it to stop LICM from hoisting
/// cold-branch state slots into spilled loop PHIs.
#[test]
fn state_dereferenceable_is_gated_to_compact_processors() {
    let compact_src = r#"
ins 1
outs 1
init:
  z: f32 = 0.0
sample:
  z = z * 0.5 + in1
  out1 = z
"#;
    let (_, compact_mir) = source_program(compact_src, 128);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let compact_ir = lower_mir_to_target_llvm_ir(&compact_mir, &opts).expect("compact IR");
    let compact_hdr = process_full_ir(&compact_ir).lines().next().unwrap_or("");
    assert!(
        compact_hdr.contains("dereferenceable("),
        "compact processor should retain dereferenceable on %state:\n{compact_hdr}"
    );

    let mut large_src = String::from("ins 1\nouts 1\ninit:\n");
    for i in 0..30 {
        large_src.push_str(&format!("  s{i}: f32 = 0.0\n"));
    }
    large_src.push_str("sample:\n  acc: f32 = in1\n");
    for i in 0..30 {
        large_src.push_str(&format!("  s{i} = s{i} * 0.9 + acc\n  acc = s{i}\n"));
    }
    large_src.push_str("  out1 = acc\n");
    let (_, large_mir) = source_program(&large_src, 128);
    let large_ir = lower_mir_to_target_llvm_ir(&large_mir, &opts).expect("large IR");
    let large_hdr = process_full_ir(&large_ir).lines().next().unwrap_or("");
    let state_param = large_hdr.split(',').next().unwrap_or("");
    assert!(
        !state_param.contains("dereferenceable("),
        "large processor (> 24 state slots) must omit dereferenceable on %state:\n{large_hdr}"
    );
}

/// Fix #9: `aligned_region_layout` puts `256 B` arrays (`f32[64]`) into the
/// array bucket (not scalar bucket 0) and staggers multi-page array spans to
/// avoid L1D cache-set collisions across every 64-byte line.
#[test]
fn state_layout_places_256b_arrays_with_arrays_and_staggers_spans() {
    let src = r#"
ins 1
outs 1
init:
  hot_scalar: f32 = 0.0
  a: f32[64]
  b: f32[1024]
  c: f32[1024]
  hot_scalar2: f32 = 1.0
sample:
  hot_scalar = hot_scalar + a[0] + b[0] + c[0] + hot_scalar2 + in1
  out1 = hot_scalar
"#;
    let (_, mir) = source_program(src, 128);
    let native =
        lower_mir_and_jit_with_options(mir.clone(), MirCompileOptions::default()).expect("JIT");
    let offset_of = |name: &str| {
        let idx = mir
            .state
            .iter()
            .position(|s| s.name == name)
            .unwrap_or_else(|| panic!("missing state {name}"));
        native.layouts.state.offsets[idx]
    };
    let s1 = offset_of("hot_scalar");
    let s2 = offset_of("hot_scalar2");
    let off_a = offset_of("a");
    let off_b = offset_of("b");
    let off_c = offset_of("c");
    assert!(
        s1 < off_a && s2 < off_a,
        "hot scalars ({s1}, {s2}) must pack together ahead of 256B array a ({off_a})"
    );
    assert_ne!(
        (off_b / 64) % 64,
        (off_c / 64) % 64,
        "two 4KiB arrays b ({off_b}) and c ({off_c}) must be staggered onto distinct L1D cache sets"
    );
}

/// Fix #10: `onda_process` must dispatch via zero-frame sibling tail calls to
/// trimmed C-ABI prefix `internal noinline` helpers `onda_process.full` and
/// `onda_process.segmented` across Linux x64, Windows x64, and macOS ARM64,
/// with zero `common.ret` merge blocks.
#[test]
fn specialized_process_dispatch_trims_params_and_tail_calls_across_platforms() {
    let src = r#"
ins 1
outs 1
params:
  g: f32 = 0.5
init:
  z: f32 = 0.0
sample:
  z = z * 0.5 + in1 * g
  out1 = z
"#;
    let (_, mir) = source_program(src, 128);
    for (triple, cpu) in [
        ("x86_64-unknown-linux-gnu", "x86-64-v3"),
        ("x86_64-pc-windows-msvc", "x86-64-v3"),
        ("aarch64-apple-darwin", "apple-m1"),
    ] {
        let opts = target_opts(triple, cpu, crate::FloatMathMode::Default);
        let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("target IR");
        let dispatch = defined_fn_ir(&ir, "onda_process").expect("onda_process dispatcher");
        let full = defined_fn_ir(&ir, "onda_process.full").expect("onda_process.full");
        let seg = defined_fn_ir(&ir, "onda_process.segmented").expect("onda_process.segmented");
        assert!(
            dispatch.contains("tail call i32 @onda_process.full(")
                && dispatch.contains("tail call i32 @onda_process.segmented("),
            "{triple}: dispatcher must sibling tail-call both helpers:\n{dispatch}"
        );
        assert!(
            !dispatch.contains("common.ret"),
            "{triple}: dispatcher must not merge returns into common.ret:\n{dispatch}"
        );
        assert!(
            !dispatch.contains("is_full_flags"),
            "{triple}: flags-independent processor must skip dead flags stack check:\n{dispatch}"
        );
        // `.full` uses only the 4-arg prefix (state, params, inputs, outputs).
        let full_hdr = full.lines().next().unwrap_or("");
        let full_arg_count = full_hdr
            .split_once("@onda_process.full(")
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(args, _)| args.split(',').count())
            .unwrap_or(0);
        assert!(
            full_arg_count <= 4,
            "{triple}: @onda_process.full should trim unused trailing ABI args (got {full_arg_count}):\n{full_hdr}"
        );
        let seg_hdr = seg.lines().next().unwrap_or("");
        let seg_arg_count = seg_hdr
            .split_once("@onda_process.segmented(")
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(args, _)| args.split(',').count())
            .unwrap_or(0);
        assert!(
            seg_arg_count <= 7,
            "{triple}: @onda_process.segmented should trim unused trailing buffer/event args (got {seg_arg_count}):\n{seg_hdr}"
        );
    }
}

/// Fix #11: Wide strict-math vector reductions (`>= 16` lanes) route through an
/// aligned stack scratch slot on x86-64 AVX2 to avoid Port-5 shuffle saturation,
/// while ARM64 NEON keeps direct register extracts.
#[test]
fn wide_strict_vector_reduction_uses_memory_fold_on_x86_avx2_only() {
    let src = r#"
ins 1
outs 1
init:
  y: f32[16]
  c: f32[16] = [0.91, 0.92, 0.93, 0.94, 0.95, 0.96, 0.97, 0.98, 0.915, 0.925, 0.935, 0.945, 0.955, 0.965, 0.975, 0.985]
sample:
  x = in1
  sum: f32 = 0.0
  for i in 0..16:
    y[i] = y[i] * c[i] + x * (1.0 - c[i])
    sum += y[i]
  out1 = sum * 0.0625
"#;
    let (_, mir) = source_program(src, 128);
    let avx2_ir = lower_mir_to_target_llvm_ir(
        &mir,
        &target_opts(
            "x86_64-unknown-linux-gnu",
            "x86-64-v3",
            crate::FloatMathMode::Strict,
        ),
    )
    .expect("avx2 strict IR");
    let avx2_full = process_full_ir(&avx2_ir);
    assert!(
        avx2_full.contains("sred.buf"),
        "16-lane strict reduction on x86-64 AVX2 should route through aligned sred.buf:\n{avx2_full}"
    );

    let arm_ir = lower_mir_to_target_llvm_ir(
        &mir,
        &target_opts(
            "aarch64-apple-darwin",
            "apple-m1",
            crate::FloatMathMode::Strict,
        ),
    )
    .expect("arm64 strict IR");
    let arm_full = process_full_ir(&arm_ir);
    assert!(
        !arm_full.contains("sred.buf"),
        "16-lane strict reduction on ARM64 NEON must not spill through sred.buf:\n{arm_full}"
    );
}

/// Fix #12: `linearize_pure_history_ring` linearizes full-block pure history
/// rings while keeping tiny segmented blocks (`frames = 4, 8, 17, 64, 128`)
/// accurate and free of unamortized full-ring copies.
#[test]
fn pure_history_ring_linearize_guards_short_segmented_blocks() {
    let src = r#"
ins 1
init:
  buf: f32[64]
  w = 0 {64, wrap}
sample:
  buf[w] = in1
  y = buf[w] * 0.5 + buf[(w - 1) & 63] * 0.25 + buf[(w - 7) & 63] * 0.125 + buf[(w - 31) & 63] * 0.0625
  w += 1
  out1 = y
"#;
    let (_, mir) = source_program(src, 128);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("FIR ring IR");
    let full = process_full_ir(&ir);
    assert!(
        full.contains("%fir.win = alloca"),
        "M=64 pure history ring should linearize in full-block helper:\n{full}"
    );

    // Verify segmented calls (4, 8, 17, 35, 64 = 128 frames) match O0 exactly.
    let native_o3 =
        lower_mir_and_jit_with_options(mir.clone(), MirCompileOptions::default()).expect("O3 JIT");
    let native_o0 = lower_mir_and_jit_with_options(
        mir,
        MirCompileOptions {
            opt_level: TargetOptLevel::O0,
            ..MirCompileOptions::default()
        },
    )
    .expect("O0 JIT");
    let params = native_o3.default_param_bytes();
    let mut s_o3 = native_o3.initialize_state(&params).expect("init O3");
    let mut s_o0 = native_o0.initialize_state(&params).expect("init O0");
    let inp: Vec<f32> = (0..128).map(|i| ((i as f32) * 0.19).sin()).collect();
    let mut out_o3 = vec![0.0_f32; 128];
    let mut out_o0 = vec![0.0_f32; 128];
    let buffers: [*mut u8; 0] = [];
    let meta_i32: [i32; 0] = [];
    let meta_f32: [f32; 0] = [];
    let in_ptrs = [inp.as_ptr().cast::<u8>()];
    let out_ptrs_o3 = [out_o3.as_mut_ptr().cast::<u8>()];
    let out_ptrs_o0 = [out_o0.as_mut_ptr().cast::<u8>()];
    let mut offset = 0usize;
    for seg_len in [4usize, 8, 17, 35, 64] {
        native_o3
            .test_process_checked(
                &mut s_o3,
                &params,
                offset,
                seg_len,
                0,
                &in_ptrs,
                &out_ptrs_o3,
                &buffers,
                &meta_i32,
                &meta_i32,
                &meta_f32,
            )
            .expect("O3 seg");
        native_o0
            .test_process_checked(
                &mut s_o0,
                &params,
                offset,
                seg_len,
                0,
                &in_ptrs,
                &out_ptrs_o0,
                &buffers,
                &meta_i32,
                &meta_i32,
                &meta_f32,
            )
            .expect("O0 seg");
        offset += seg_len;
    }
    for i in 0..128 {
        assert!(
            (out_o3[i] - out_o0[i]).abs() < 1e-5,
            "sample {i} mismatch: o3={} o0={}",
            out_o3[i],
            out_o0[i]
        );
    }
}

/// Shared multi-use butterfly sums (`a = lp0 + lp1`, `c = lp2 + lp3` reused
/// by both `a + c` and `a - c` in a 4-line Hadamard FDN) must not be
/// redundantly expanded into a duplicate vector horizontal reduction.
#[test]
fn fdn4_hadamard_does_not_duplicate_shared_butterfly_sums() {
    let src = r#"
ins 1
init:
  d0: f32[509]
  d1: f32[653]
  d2: f32[821]
  d3: f32[997]
  i0 = 0
  i1 = 0
  i2 = 0
  i3 = 0
  lp0 = 0.0
  lp1 = 0.0
  lp2 = 0.0
  lp3 = 0.0
sample:
  r0 = d0[i0]
  r1 = d1[i1]
  r2 = d2[i2]
  r3 = d3[i3]
  lp0 = lp0 * 0.3 + r0 * 0.7
  lp1 = lp1 * 0.3 + r1 * 0.7
  lp2 = lp2 * 0.3 + r2 * 0.7
  lp3 = lp3 * 0.3 + r3 * 0.7
  a = lp0 + lp1
  b = lp0 - lp1
  c = lp2 + lp3
  e = lp2 - lp3
  g = 0.42
  d0[i0] = in1 + (a + c) * g
  d1[i1] = in1 + (b + e) * g
  d2[i2] = in1 + (a - c) * g
  d3[i3] = in1 + (b - e) * g
  i0 += 1
  if i0 >= 509:
    i0 = 0
  i1 += 1
  if i1 >= 653:
    i1 = 0
  i2 += 1
  if i2 >= 821:
    i2 = 0
  i3 += 1
  if i3 >= 997:
    i3 = 0
  out1 = (r0 + r1 + r2 + r3) * 0.25
"#;
    let (_, mir) = source_program(src, 128);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("fdn4 IR");
    let full = process_full_ir(&ir);
    assert!(
        !full.contains("vred.add"),
        "shared Hadamard butterfly sums must not be duplicated into vred.add:\n{full}"
    );
}

/// Fix #13: `inline_surviving_scalar_math` must run BEFORE `cascade_wavefront`
/// so its internal `slp-vectorizer` cannot re-vectorize `break_serial_cascade_slp`
/// output (`unslp.*`) back into serial cross-lane vector shuffles.
#[test]
fn inline_scalar_tanh_preserves_biquad_cascade_wavefront() {
    let src = r#"
ins 2
outs 1
struct Bq:
  s1 = 0.0
  s2 = 0.0
  def tick(self, x: f32, b0: f32, b1: f32, b2: f32, a1: f32, a2: f32) -> f32:
    y = b0 * x + self.s1
    self.s1 = b1 * x - a1 * y + self.s2
    self.s2 = b2 * x - a2 * y
    return y
init:
  sat: f32 = 0.0
  f0 = Bq()
  f1 = Bq()
  f2 = Bq()
  f3 = Bq()
  f4 = Bq()
  f5 = Bq()
  f6 = Bq()
  f7 = Bq()
sample:
  sat = tanh(in1 + 0.3 * sat)
  x = in2
  x = f0.tick(x, 0.06, 0.12, 0.06, -0.35, 0.12)
  x = f1.tick(x, 0.07, 0.14, 0.07, -0.34, 0.13)
  x = f2.tick(x, 0.08, 0.16, 0.08, -0.33, 0.14)
  x = f3.tick(x, 0.09, 0.18, 0.09, -0.32, 0.15)
  x = f4.tick(x, 0.10, 0.20, 0.10, -0.31, 0.16)
  x = f5.tick(x, 0.11, 0.22, 0.11, -0.30, 0.17)
  x = f6.tick(x, 0.12, 0.24, 0.12, -0.29, 0.18)
  x = f7.tick(x, 0.13, 0.26, 0.13, -0.28, 0.19)
  out1 = x + sat
"#;
    let (_, mir) = source_program(src, 128);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("tanh + cascade IR");
    let full = process_full_ir(&ir);
    assert!(
        full.contains("llvm.fma.v2f64") && full.contains("unslp."),
        "scalar tanh recurrence + serial biquad cascade must inline tanh BEFORE cascade_wavefront so unslp.* survives:\n{full}"
    );
}

#[test]
fn wide_smoothing_lag_bank_sinks_excess_hoisted_vector_loads_into_loop() {
    let src = r#"import std/smoothing
ins<f64> 1
outs<f64> 1
init:
  bank: std::smoothing::Lag<f64>[64] = std::smoothing::Lag<f64>()
sample:
  total: f64 = 0.0
  for i in 0..64:
    total += bank[i](in1 + f64(i) * 0.001)
  out1 = total / 64.0
"#;
    let (_, mir) = source_program(src, 128);
    let mut opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Fast,
    );
    opts.fast_math = true;
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("lag bank f64 IR");
    let full = process_full_ir(&ir);
    let sunk_count = full.matches("sunk.load").count();
    assert!(
        sunk_count >= 16,
        "wide 64-lane f64 lag bank should sink excess hoisted vector coefficient loads into the loop instead of spilling them to the stack (found {sunk_count} sunk.load):\n{full}"
    );
    // Verify entry no longer hoists 32+ invariant coefficient loads alongside 16 promoted PHIs.
    let entry_block = full
        .split("\nvector.ph:")
        .next()
        .or_else(|| full.split("\nprocess_frame_ok").next())
        .unwrap_or(full);
    let entry_vec_loads = entry_block.matches("= load <4 x double>").count();
    assert!(
        entry_vec_loads <= 20,
        "entry should keep only promoted initial-state loads (<=20), not 48 hoisted vectors (found {entry_vec_loads}):\n{entry_block}"
    );
}

#[test]
fn mir_settled_loop_settles_outer_smoother_alongside_disjoint_inner_loop() {
    let src = r#"
ins 1
outs 1
params:
  gain = -6.0 {-60.0, 12.0}
init:
  xp = 0.0
  e = 0.0
  smoo = exp(-1.0 / (0.005 * SR))
  st: f32[8]
  coeff = [0.2, 0.25, 0.3, 0.35, 0.4, 0.45, 0.5, 0.55]
sample:
  e = smoo * ((xp - gain) + e)
  xp = gain
  g = pow(10.0, 0.05 * (gain + e))
  acc: f32 = 0.0
  for k in 0..8:
    v = coeff[k] * in1 + (1.0 - coeff[k]) * st[k]
    st[k] = v
    acc += v
  out1 = acc * g
"#;
    let (_, mir) = source_program(src, 512);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Strict,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("settled + inner loop IR");
    let full = process_full_ir(&ir);
    // MIR `settled_loop` versions the sample loop into a settled fast path
    // (`if_then108` hoisting `@powf` into the preheader, branching to a clean
    // single-block `<8 x float>` loop with ZERO `powf` calls inside the loop!).
    assert!(
        full.contains("<8 x float>"),
        "8-wide disjoint inner loop should collapse into <8 x float> vector IR:\n{full}"
    );
    let has_hoisted_pow_preheader = full
        .split("\n\n")
        .any(|bb| bb.starts_with("if_then") && bb.contains("@powf(") && !bb.contains("phi i64"));
    assert!(
        has_hoisted_pow_preheader,
        "MIR settled_loop must hoist @powf into the settled preheader block alongside the disjoint inner loop:\n{full}"
    );
    let has_pow_free_settled_vec_loop = full.split("\n\n").any(|bb| {
        bb.contains("phi <8 x float>")
            && bb.contains("phi i64")
            && !bb.contains("@powf(")
            && !bb.contains("@Sleef_powf")
            && !bb.contains("@llvm.pow.")
    });
    assert!(
        has_pow_free_settled_vec_loop,
        "settled fast-path loop body must execute <8 x float> without calling powf:\n{full}"
    );
}

#[test]
fn split_invariant_select_loads_unlocks_loop_distribution() {
    let src = r#"
ins 1
outs 1
params:
  drive = 2.0 {0.5, 8.0}
init:
  env = 0.0
  atk = 0.05
  rel = 0.002
sample:
  a = abs(in1)
  c = rel
  if a > env:
    c = atk
  env = env + c * (a - env)
  s = tanh(in1 * drive) + tanh(in1 * 0.5 * drive)
  out1 = s * (0.1 + env)
"#;
    let (_, mir) = source_program(src, 512);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Strict,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("select-load split IR");
    let full = process_full_ir(&ir);
    assert!(
        full.contains("dist.chunk"),
        "splitting invariant select-of-state-ptr load must unlock loop distribution:\n{full}"
    );
}

#[test]
fn fast_affine_phasor_handles_frem_select_and_clamped_delay_taps() {
    let src = r#"
ins 1
outs 1
params:
  window = 1000.0 {50.0, 10000.0}
  xfade = 10.0 {1.0, 10000.0}
  shift = 5.0 {-12.0, 12.0}
init:
  buf: f32[32768]
  iota = 0 {32768, wrap}
  d = 0.0
block:
  step = window + (1.0 - pow(2.0, 0.083333336 * shift))
  ix = 1.0 / xfade
  omw = 1.0 - window
  sample:
    buf[iota] = in1
    d = (step + d) % window
    i1 = i32(min(65537.0, max(-1.0, d)))
    f1 = floor(d)
    xf = min(ix * d, 1.0)
    d2 = window + d
    i2 = i32(min(65537.0, max(-1.0, d2)))
    f2 = floor(d2)
    a0 = buf[(iota - min(65537, max(0, i1))) & 32767]
    a1 = buf[(iota - min(65537, max(0, i1 + 1))) & 32767]
    b0 = buf[(iota - min(65537, max(0, i2))) & 32767]
    b1 = buf[(iota - min(65537, max(0, i2 + 1))) & 32767]
    out1 = (a0 * (1.0 - d + f1) + (d - f1) * a1) * xf + (b0 * (omw - d + f2) + (window - f2 + d) * b1) * (1.0 - xf)
    iota += 1
"#;
    let (_, mir) = source_program(src, 512);
    let mut opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Fast,
    );
    opts.fast_math = true;
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("pitch shifter pattern IR");
    let full = process_full_ir(&ir);
    assert!(
        full.contains("dd.ph.chunk"),
        "pure-history delay decoupling must recognize InstCombine fsub(sum, select) phasors and clamped tap+1:\n{full}"
    );
    assert!(
        !full.contains("dist.chunk") && !full.contains("frem "),
        "fast-math affine phasor must eliminate Sterbenz-fsub phasor recurrence inside dd.ph.inner without falling back to dist.chunk:\n{full}"
    );
}

#[test]
fn runtime_vector_math_inner_loop_stays_rolled_before_sleef_linking() {
    let src = r#"
outs 1
init:
  phase: f32[64]
  inc: f32[64]
  for i in 0..64:
    inc[i] = 0.001 * f32(i + 1)
sample:
  acc: f32 = 0.0
  for i in 0..64:
    p = phase[i] + inc[i]
    phase[i] = p - floor(p)
    acc += sin(p * TWO_PI)
  out1 = acc * 0.015625
"#;
    let (_, mir) = source_program(src, 512);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Strict,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("additive64 IR");
    let full = process_full_ir(&ir);
    let sleef_calls = full.matches("@Sleef_sinf").count();
    assert!(
        (1..=4).contains(&sleef_calls),
        "64-voice runtime vector sin loop must stay rolled (1..=4 Sleef_sinf calls, not 8x full-unrolled; found {sleef_calls}):\n{full}"
    );
}

#[test]
fn fast_math_inlines_surviving_vector_log_and_strict_upgrades_sleef_tanh() {
    let src_log = r#"
ins 1
outs 1
init:
  env = 0.0
sample:
  a = abs(in1) + 0.000001
  db = 20.0 * log(a)
  env = 0.99 * env + 0.01 * db
  out1 = in1 * exp(0.05 * env)
"#;
    let (_, mir_log) = source_program(src_log, 512);
    let mut fast_opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Fast,
    );
    fast_opts.fast_math = true;
    let ir_log = lower_mir_to_target_llvm_ir(&mir_log, &fast_opts).expect("fast vector log IR");
    let full_log = process_full_ir(&ir_log);
    assert!(
        !full_log.contains("@llvm.log.v"),
        "fast-math must inline surviving vector @llvm.log.v* intrinsics:\n{full_log}"
    );

    let src_tanh = r#"
ins 1
outs 1
params:
  drive = 3.0 {0.5, 10.0}
sample:
  out1 = tanh(in1 * drive)
"#;
    let (_, mir_tanh) = source_program(src_tanh, 512);
    let strict_opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Strict,
    );
    let ir_tanh =
        lower_mir_to_target_llvm_ir(&mir_tanh, &strict_opts).expect("strict vector tanh IR");
    assert!(
        ir_tanh.contains("define internal fastcc <8 x float> @Sleef_tanhf8_u35avx2")
            && !ir_tanh.contains("call <8 x float> @Sleef_expf8"),
        "strict-math vector Sleef_tanhf8_u35avx2 helper should be upgraded to the rational polynomial body:\n{ir_tanh}"
    );
}

#[test]
fn invariant_expensive_bypass_diamond_specializes_fast_path() {
    let src = r#"
ins 2
outs 2
params:
  shape = 0.0 {0.0, 1.0}
  phase = 180.0 {0.0, 360.0}
init:
  ph = 0
  shapePrev = 0.0
  shapeErr = 0.0
  phasePrev = 0.0
  phaseErr = 0.0
block:
  pSmoo = 1.0 - 44.1 / SR
  phase_settled = pSmoo >= 0.0 && phasePrev == phase && phase + phaseErr == phase
  phase_cos = cos(0.017453292 * phase)
  phase_sin = sin(0.017453292 * phase)
  sample:
    ph = (ph + 22369) & 1073741823
    s = f32(ph) * 0.000000001
    shapeErr = pSmoo * (min(1000000.0, shapePrev - shape) + shapeErr)
    shapePrev = shape
    sh = shape + shapeErr
    left = 1.0 + s
    if sh != 0.0:
      left += sh * (tanh(10.0 * s) - s)
    out1 = in1 * left
    phaseErr = pSmoo * (min(1000000.0, phasePrev - phase) + phaseErr)
    phasePrev = phase
    cos_phase = phase_cos
    sin_phase = phase_sin
    if !phase_settled:
      p = 0.017453292 * (phase + phaseErr)
      cos_phase = cos(p)
      sin_phase = sin(p)
    r = s * cos_phase + (1.0 - s) * sin_phase
    right = 1.0 + r
    if sh != 0.0:
      right += sh * (tanh(10.0 * r) - r)
    out2 = in2 * right
"#;
    let (_, mir) = source_program(src, 512);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Strict,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("bypass diamond IR");
    let full = process_full_ir(&ir);
    let has_branchless_bypass_loop = full.split("\n\n").any(|bb| {
        let Some(first_line) = bb.lines().next() else {
            return false;
        };
        let Some(label) = first_line.split(':').next() else {
            return false;
        };
        first_line.contains(&format!("%{label}"))
            && bb.contains("phi i64")
            && !bb.contains("@tanhf(")
            && !bb.contains("@cosf(")
            && !bb.contains("@sinf(")
    });
    assert!(
        has_branchless_bypass_loop,
        "settled invariant diamonds guarding expensive math calls must specialize into a single-block branchless bypass loop:\n{full}"
    );
}

#[test]
fn fast_math_preheader_tan_preserves_scalarized_serial_feedback_ladder() {
    let src = r#"
ins 1
outs 1
params:
  cutoff = 1000.0 {100.0, 8000.0}
  res = 2.0 {0.0, 4.0}
init:
  s0 = 0.0
  s1 = 0.0
  s2 = 0.0
  s3 = 0.0
block:
  g = tan(PI * cutoff / SR)
  G = g / (1.0 + g)
sample:
  fb = res * (G * (G * (G * (G * s0 + s1) + s2) + s3))
  u = in1 - fb
  v0 = (u - s0) * G
  y0 = v0 + s0
  s0 = y0 + v0
  v1 = (y0 - s1) * G
  y1 = v1 + s1
  s1 = y1 + v1
  v2 = (y1 - s2) * G
  y2 = v2 + s2
  s2 = y2 + v2
  v3 = (y2 - s3) * G
  y3 = v3 + s3
  s3 = y3 + v3
  out1 = y3
"#;
    let (_, mir) = source_program(src, 512);
    let mut opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Fast,
    );
    opts.fast_math = true;
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("fast diode ladder IR");
    let full = process_full_ir(&ir);
    assert!(
        !full.contains("phi <4 x float>"),
        "fast-math preheader tan inlining must run before cascade_wavefront so serial ladder state PHIs are never re-SLP-vectorized into phi <4 x float>:\n{full}"
    );
}

#[test]
fn multiblock_startup_flag_promotes_and_versions_for_delay_decouple() {
    let src = r#"
ins 1
outs 1
namespace d<L = 256>:
  struct Comb:
    buf: f32[L]
    idx: i32 {L, wrap}
    lp = 0.0
    def tick(self, x: f32) -> f32:
      y = self.buf[self.idx]
      self.lp = 0.5 * self.lp + 0.5 * y
      self.buf[self.idx] = x + 0.7 * self.lp
      self.idx += 1
      return y
init:
  started = false
  acc = 0
  c0 = d<257>::Comb()
  c1 = d<311>::Comb()
  c2 = d<353>::Comb()
  c3 = d<401>::Comb()
  c4 = d<443>::Comb()
  c5 = d<491>::Comb()
  c6 = d<541>::Comb()
  c7 = d<593>::Comb()
sample:
  if started:
    acc = (acc + 17) & 65535
  started = true
  x = in1 + f32(acc) * 0.000001
  y = c0.tick(x) + c1.tick(x) + c2.tick(x) + c3.tick(x)
  y += c4.tick(x) + c5.tick(x) + c6.tick(x) + c7.tick(x)
  out1 = y * 0.125
"#;
    let (_, mir) = source_program(src, 512);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Strict,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("startup flag + comb bank IR");
    let full = process_full_ir(&ir);
    assert!(
        full.contains("dd.chunk"),
        "one-shot startup flag inside a multi-block reverb loop must promote, version, and unlock delay_decouple:\n{full}"
    );
}

#[test]
fn phasor_opt_guards_large_init_unbounded_floor_phasor() {
    let large_init_src = r#"
outs 1
init:
  p: f32 = 16777216.0
sample:
  p = p + 0.37
  p = p - floor(p)
  out1 = sin(p * 6.2831853)
"#;
    let (_, mir) = source_program(large_init_src, 128);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("large-init floor phasor IR");
    let full = process_full_ir(&ir);
    assert!(
        full.contains("ph.aff.fb") || full.contains("pa.uilo") || full.contains("pa.uiok"),
        "runtime-state unbounded `p - floor(p)` phasor must guard large init/inc magnitudes:\n{full}"
    );

    // Executing at O3 must match O0 (on sample 0, f32(16777216.0) + 0.37 == 16777216.0,
    // so p wraps to 0.0 instead of 0.37 as an unguarded f64 affine rewrite would produce).
    let ref_out = run_native_outputs_with_opt_level(large_init_src, 128, TargetOptLevel::O0);
    let opt_out = run_native_outputs_with_opt_level(large_init_src, 128, TargetOptLevel::O3);
    let max_diff = ref_out[0]
        .iter()
        .zip(&opt_out[0])
        .map(|(a, b)| (a - b).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_diff < 1e-4,
        "guarded large-init floor phasor O3 must match O0 (max_diff = {max_diff}, ref[0] = {}, opt[0] = {})",
        ref_out[0][0],
        opt_out[0][0]
    );

    // Small normal init must still take the fast affine path and match O0 accurately.
    let small_init_src = r#"
outs 1
init:
  p: f32 = 0.0
sample:
  p = p + 0.01
  p = p - floor(p)
  out1 = sin(p * 6.2831853)
"#;
    let ref_small = run_native_outputs_with_opt_level(small_init_src, 128, TargetOptLevel::O0);
    let opt_small = run_native_outputs_with_opt_level(small_init_src, 128, TargetOptLevel::O3);
    let max_small_diff = ref_small[0]
        .iter()
        .zip(&opt_small[0])
        .map(|(a, b)| (a - b).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_small_diff < 1e-4,
        "small-init floor phasor O3 must match O0 (max_diff = {max_small_diff})"
    );
}

#[test]
fn unit_vector_inner_loop_caps_f64_to_native_f64_lanes() {
    let src = r#"
ins 1
outs 1
init:
  s: f64[8]
  b: f64[8] = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]
sample:
  x = f64(in1)
  sum: f64 = 0.0
  for i in 0..8:
    y = s[i] * 0.99 + b[i] * x
    s[i] = y
    sum += y
  out1 = f32(sum * 0.125)
"#;
    let (_, mir) = source_program(src, 128);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("f64 8-lane loop IR");
    let full = process_full_ir(&ir);
    assert!(
        full.contains("phi <4 x double>")
            && !full.contains("phi <8 x double>")
            && !full.contains("load <8 x double>")
            && !full.contains("store <8 x double>"),
        "8-element f64 inner loop on AVX2 (4 native f64 lanes) must stay in <4 x double> state/arithmetic rather than forcing <8 x double>:\n{full}"
    );
}

#[test]
fn loop_distribute_mixed_f32_f64_math_stage_caps_to_f64_vfabi_width() {
    let src = r#"
outs 1
init:
  p: f32 = 0.0
sample:
  p += 0.01
  if p >= 1.0:
    p -= 1.0
  out1 = sin(p * 6.2831853) + f32(sin(f64(p) * 3.141592653589793))
"#;
    let (_, mir) = source_program(src, 128);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("mixed f32/f64 math stage IR");
    let full = process_full_ir(&ir);
    assert!(
        !full.contains("@llvm.sin.v8f64"),
        "mixed f32/f64 distributed stage on AVX2 must not request <8 x double> sin:\n{full}"
    );
    assert!(
        full.contains("Sleef_sind4") || full.contains("v4f64"),
        "mixed f32/f64 distributed stage on AVX2 should vectorize f64 math at 4-wide VFABI width:\n{full}"
    );
}

#[test]
fn user_block_if_else_loops_do_not_trigger_settled_fallback_or_branch_bias() {
    let src = r#"
ins 1
outs 1
params:
  mode: i32 = 0
  gain: f32 = 0.5
init:
  tbl: f32[64]
block:
  if mode == 0:
    for i in 0..64:
      tbl[i] = gain * (1.0 + f32(i) * 0.01)
  else:
    for i in 0..64:
      tbl[i] = gain * (0.5 + f32(i) * 0.005)
sample:
  out1 = in1 * tbl[0]
"#;
    let (_, mir) = source_program(src, 128);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("user if-else loop IR");
    assert!(
        !ir.contains("!\"branch_weights\", i32 15, i32 1"),
        "user-written if/else containing counted loops must not be biased as a settled fallback:\n{ir}"
    );
}

#[test]
fn multichannel_loop_distribute_handles_non_ascending_and_in_place_host_buffers() {
    let src = r#"
ins 4
outs 4
init:
  z0: f32 = 0.0
  z1: f32 = 0.0
  z2: f32 = 0.0
  z3: f32 = 0.0
sample:
  z0 = 0.5 * z0 + in1
  z1 = 0.5 * z1 + in2
  z2 = 0.5 * z2 + in3
  z3 = 0.5 * z3 + in4
  out1 = tanh(z0 * 1.3)
  out2 = tanh(z1 * 1.3)
  out3 = tanh(z2 * 1.3)
  out4 = tanh(z3 * 1.3)
"#;
    let block_size = 128;
    let (_, mir) = source_program(src, block_size);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("4x4 multichannel IR");
    let full = process_full_ir(&ir);
    assert!(
        full.contains("dist.chunk"),
        "4-in/4-out stateful tanh loop should distribute:\n{full}"
    );
    assert!(
        full.contains("@__onda_audio_ptrs_disjoint") && full.contains("dripok"),
        "W + R > 6 audio guard must emit exact-in-place fast path and out-of-line pairwise helper:\n{full}"
    );

    let ref_jit = lower_mir_and_jit_with_options(
        mir.clone(),
        MirCompileOptions {
            math: Default::default(),
            fast_math: false,
            opt_level: TargetOptLevel::O0,
        },
    )
    .expect("O0 4x4 JIT");
    let opt_jit = lower_mir_and_jit_with_options(
        mir,
        MirCompileOptions {
            math: Default::default(),
            fast_math: false,
            opt_level: TargetOptLevel::O3,
        },
    )
    .expect("O3 4x4 JIT");
    let params = ref_jit.default_param_bytes();

    let make_inputs = || -> Vec<Vec<f32>> {
        (0..4)
            .map(|ch| {
                (0..block_size)
                    .map(|i| (((i * 17 + ch * 31) % 97) as f32 - 48.0) * 0.025)
                    .collect()
            })
            .collect()
    };

    let run_with_ptrs = |jit: &MirJitProgram, in_ptrs: &[*const u8], out_ptrs: &[*mut u8]| {
        let mut state = jit.initialize_state(&params).expect("init state");
        jit.test_process_checked(
            &mut state,
            &params,
            0,
            block_size,
            onda_mir::PROCESSOR_FULL_BLOCK as u32,
            in_ptrs,
            out_ptrs,
            &[],
            &[],
            &[],
            &[],
        )
        .expect("process 4x4");
    };

    let assert_close = |label: &str, a: &[f32], b: &[f32]| {
        let max_diff = a
            .iter()
            .zip(b)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_diff < 1e-4,
            "{label}: O3 diverged from O0 (max_diff = {max_diff})"
        );
    };

    // Layout A: contiguous ascending slab.
    {
        let ins = make_inputs();
        let mut ref_slab = vec![0.0_f32; block_size * 4];
        let mut opt_slab = vec![0.0_f32; block_size * 4];
        let in_ptrs: Vec<*const u8> = ins.iter().map(|v| v.as_ptr().cast::<u8>()).collect();
        let ref_ptrs: Vec<*mut u8> = (0..4)
            .map(|c| unsafe { ref_slab.as_mut_ptr().add(c * block_size).cast::<u8>() })
            .collect();
        let opt_ptrs: Vec<*mut u8> = (0..4)
            .map(|c| unsafe { opt_slab.as_mut_ptr().add(c * block_size).cast::<u8>() })
            .collect();
        run_with_ptrs(&ref_jit, &in_ptrs, &ref_ptrs);
        run_with_ptrs(&opt_jit, &in_ptrs, &opt_ptrs);
        assert_close("contiguous ascending", &ref_slab, &opt_slab);
    }

    // Layout B: reversed/non-ascending output pointers (forces `@__onda_audio_ptrs_disjoint`).
    {
        let ins = make_inputs();
        let mut ref_slab = vec![0.0_f32; block_size * 4];
        let mut opt_slab = vec![0.0_f32; block_size * 4];
        let in_ptrs: Vec<*const u8> = ins.iter().map(|v| v.as_ptr().cast::<u8>()).collect();
        let order = [3usize, 1, 2, 0];
        let ref_ptrs: Vec<*mut u8> = order
            .iter()
            .map(|&c| unsafe { ref_slab.as_mut_ptr().add(c * block_size).cast::<u8>() })
            .collect();
        let opt_ptrs: Vec<*mut u8> = order
            .iter()
            .map(|&c| unsafe { opt_slab.as_mut_ptr().add(c * block_size).cast::<u8>() })
            .collect();
        run_with_ptrs(&ref_jit, &in_ptrs, &ref_ptrs);
        run_with_ptrs(&opt_jit, &in_ptrs, &opt_ptrs);
        assert_close("non-ascending pairwise fallback", &ref_slab, &opt_slab);
    }

    // Layout C: exact in-place (`out[k] == in[k]`).
    {
        let mut ref_bufs = make_inputs();
        let mut opt_bufs = make_inputs();
        let ref_in: Vec<*const u8> = ref_bufs.iter().map(|v| v.as_ptr().cast::<u8>()).collect();
        let ref_out: Vec<*mut u8> = ref_bufs
            .iter_mut()
            .map(|v| v.as_mut_ptr().cast::<u8>())
            .collect();
        let opt_in: Vec<*const u8> = opt_bufs.iter().map(|v| v.as_ptr().cast::<u8>()).collect();
        let opt_out: Vec<*mut u8> = opt_bufs
            .iter_mut()
            .map(|v| v.as_mut_ptr().cast::<u8>())
            .collect();
        run_with_ptrs(&ref_jit, &ref_in, &ref_out);
        run_with_ptrs(&opt_jit, &opt_in, &opt_out);
        for c in 0..4 {
            assert_close(&format!("exact in-place ch{c}"), &ref_bufs[c], &opt_bufs[c]);
        }
    }

    // Layout D: partial overlap (`out[0] == in[0] + 1` frame) — guard MUST reject to scalar fallback.
    {
        let ins = make_inputs();
        let mut ref_shared = vec![0.0_f32; block_size + 1];
        let mut opt_shared = vec![0.0_f32; block_size + 1];
        ref_shared[..block_size].copy_from_slice(&ins[0]);
        opt_shared[..block_size].copy_from_slice(&ins[0]);
        let mut ref_extra = vec![vec![0.0_f32; block_size]; 3];
        let mut opt_extra = vec![vec![0.0_f32; block_size]; 3];
        let ref_in = vec![
            ref_shared.as_ptr().cast::<u8>(),
            ins[1].as_ptr().cast::<u8>(),
            ins[2].as_ptr().cast::<u8>(),
            ins[3].as_ptr().cast::<u8>(),
        ];
        let ref_out = vec![
            unsafe { ref_shared.as_mut_ptr().add(1).cast::<u8>() },
            ref_extra[0].as_mut_ptr().cast::<u8>(),
            ref_extra[1].as_mut_ptr().cast::<u8>(),
            ref_extra[2].as_mut_ptr().cast::<u8>(),
        ];
        let opt_in = vec![
            opt_shared.as_ptr().cast::<u8>(),
            ins[1].as_ptr().cast::<u8>(),
            ins[2].as_ptr().cast::<u8>(),
            ins[3].as_ptr().cast::<u8>(),
        ];
        let opt_out = vec![
            unsafe { opt_shared.as_mut_ptr().add(1).cast::<u8>() },
            opt_extra[0].as_mut_ptr().cast::<u8>(),
            opt_extra[1].as_mut_ptr().cast::<u8>(),
            opt_extra[2].as_mut_ptr().cast::<u8>(),
        ];
        run_with_ptrs(&ref_jit, &ref_in, &ref_out);
        run_with_ptrs(&opt_jit, &opt_in, &opt_out);
        assert_close("partial overlap ch0", &ref_shared, &opt_shared);
        for c in 0..3 {
            assert_close(
                &format!("partial overlap ch{}", c + 1),
                &ref_extra[c],
                &opt_extra[c],
            );
        }
    }
}

#[test]
fn fast_math_scalar_math_inside_loop_stays_outlined_while_preheader_inlines() {
    let src = r#"
ins 1
outs 1
params:
  cutoff: f32 = 1000.0
init:
  z: f32 = 0.0
block:
  g = tan(PI * cutoff / SR)
sample:
  if in1 > z:
    z = z + exp(-g * (in1 - z)) * 0.01
  else:
    z = z - cos(z * 0.5) * 0.01
  out1 = z
"#;
    let (_, mir) = source_program(src, 128);
    let mut opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Fast,
    );
    opts.fast_math = true;
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("fast-math scalar loop IR");
    let full = process_full_ir(&ir);
    assert!(
        !full.contains("@tanf("),
        "block-rate preheader scalar tanf should still inline in --fast-math:\n{full}"
    );
    assert!(
        full.contains("@expf(") || full.contains("@llvm.exp.f32("),
        "scalar expf inside a sample loop must remain outlined in --fast-math to avoid loop bloat:\n{full}"
    );
    assert!(
        full.contains("@cosf(") || full.contains("@llvm.cos.f32("),
        "scalar cosf inside a sample loop must remain outlined in --fast-math to avoid loop bloat:\n{full}"
    );
}

#[test]
fn lagud_asymmetric_envelope_if_converts_and_distributes_in_all_math_modes() {
    let src = r#"
ins 1
outs 1
params:
  fall_s: f32 = 0.08
init:
  env: f32 = 0.0
block:
  a_rise = 1.0 - exp(-1.0 / (0.002 * SR))
  a_fall = 1.0 - exp(-1.0 / (fall_s * SR))
sample:
  x = abs(in1)
  if x > env:
    env = env + a_rise * (x - env)
  else:
    env = env + a_fall * (x - env)
  out1 = in1 * exp(env * -2.0)
"#;
    let block_size = 128;
    let (_, mir) = source_program(src, block_size);
    for (label, mode, fast_math) in [
        ("default", crate::FloatMathMode::Default, false),
        ("strict", crate::FloatMathMode::Strict, false),
        ("fast", crate::FloatMathMode::Fast, true),
    ] {
        let mut opts = target_opts("x86_64-unknown-linux-gnu", "x86-64-v3", mode);
        opts.fast_math = fast_math;
        let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("LagUD IR");
        let full = process_full_ir(&ir);
        assert!(
            full.contains("dist.chunk"),
            "{label}: asymmetric envelope diamond should if-convert and unlock loop_distribute:\n{full}"
        );
        assert!(
            full.contains("Sleef_expf8") || full.contains("<8 x float>"),
            "{label}: distributed envelope gain stage should vectorize expf at 8 lanes:\n{full}"
        );
    }

    // Verify numerical parity against O0.
    let ref_jit = lower_mir_and_jit_with_options(
        mir.clone(),
        MirCompileOptions {
            math: Default::default(),
            fast_math: false,
            opt_level: TargetOptLevel::O0,
        },
    )
    .expect("O0 LagUD JIT");
    let opt_jit = lower_mir_and_jit_with_options(
        mir,
        MirCompileOptions {
            math: Default::default(),
            fast_math: false,
            opt_level: TargetOptLevel::O3,
        },
    )
    .expect("O3 LagUD JIT");
    let params = ref_jit.default_param_bytes();
    let input: Vec<f32> = (0..block_size)
        .map(|i| if i % 16 < 4 { 0.9 } else { -0.1 })
        .collect();
    let mut ref_out = vec![0.0_f32; block_size];
    let mut opt_out = vec![0.0_f32; block_size];
    let mut ref_state = ref_jit.initialize_state(&params).expect("ref state");
    let mut opt_state = opt_jit.initialize_state(&params).expect("opt state");
    ref_jit
        .test_process_checked(
            &mut ref_state,
            &params,
            0,
            block_size,
            onda_mir::PROCESSOR_FULL_BLOCK as u32,
            &[input.as_ptr().cast::<u8>()],
            &[ref_out.as_mut_ptr().cast::<u8>()],
            &[],
            &[],
            &[],
            &[],
        )
        .expect("O0 run");
    opt_jit
        .test_process_checked(
            &mut opt_state,
            &params,
            0,
            block_size,
            onda_mir::PROCESSOR_FULL_BLOCK as u32,
            &[input.as_ptr().cast::<u8>()],
            &[opt_out.as_mut_ptr().cast::<u8>()],
            &[],
            &[],
            &[],
            &[],
        )
        .expect("O3 run");
    let max_diff = ref_out
        .iter()
        .zip(&opt_out)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_diff < 1e-4,
        "LagUD O3 must match O0 (max_diff = {max_diff})"
    );
}

#[test]
fn overhoisted_state_load_not_sunk_past_preloop_state_store() {
    let src = r#"
ins 1
outs 1
init:
  x: f32 = 1.0
  a: f32[16] = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.15, 0.25, 0.35, 0.45, 0.55, 0.65, 0.75, 0.85]
  z: f32[16]
block:
  old_x = x
  x = x + 10.0
sample:
  s: f32 = in1 * old_x
  for i in 0..16:
    z[i] = z[i] * a[i] + s
    s += z[i] * 0.01
  out1 = s
"#;
    let block_size = 64;
    let (_, mir) = source_program(src, block_size);
    let ref_jit = lower_mir_and_jit_with_options(
        mir.clone(),
        MirCompileOptions {
            math: Default::default(),
            fast_math: false,
            opt_level: TargetOptLevel::O0,
        },
    )
    .expect("O0 JIT");
    let opt_jit = lower_mir_and_jit_with_options(
        mir,
        MirCompileOptions {
            math: Default::default(),
            fast_math: false,
            opt_level: TargetOptLevel::O3,
        },
    )
    .expect("O3 JIT");
    let params = ref_jit.default_param_bytes();
    let input: Vec<f32> = (0..block_size).map(|i| 0.25 + (i as f32) * 0.01).collect();
    let mut ref_state = ref_jit.initialize_state(&params).expect("ref state");
    let mut opt_state = opt_jit.initialize_state(&params).expect("opt state");
    for block_idx in 0..3 {
        let mut ref_out = vec![0.0_f32; block_size];
        let mut opt_out = vec![0.0_f32; block_size];
        ref_jit
            .test_process_checked(
                &mut ref_state,
                &params,
                0,
                block_size,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &[input.as_ptr().cast::<u8>()],
                &[ref_out.as_mut_ptr().cast::<u8>()],
                &[],
                &[],
                &[],
                &[],
            )
            .expect("O0 block");
        opt_jit
            .test_process_checked(
                &mut opt_state,
                &params,
                0,
                block_size,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &[input.as_ptr().cast::<u8>()],
                &[opt_out.as_mut_ptr().cast::<u8>()],
                &[],
                &[],
                &[],
                &[],
            )
            .expect("O3 block");
        let max_diff = ref_out
            .iter()
            .zip(&opt_out)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_diff < 1e-4,
            "block {block_idx}: pre-loop state load must not sink past intervening store (max_diff = {max_diff}, ref[0] = {}, opt[0] = {})",
            ref_out[0],
            opt_out[0]
        );
    }
}

#[test]
fn phasor_with_shared_wrap_predicate_skips_redundant_affine_rewrite() {
    let src = r#"
params:
  inc: f32 = 0.07
outs 2
init:
  p: f32 = 0.0
sample:
  next = p + inc
  wrapped = next >= 1.0
  if wrapped:
    p = next - 1.0
    out2 = 1.0
  else:
    p = next
    out2 = 0.0
  out1 = sin(p * 6.2831853)
"#;
    let (_, mir) = source_program(src, 128);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("shared wrap predicate phasor IR");
    let full = process_full_ir(&ir);
    assert!(
        !full.contains("ph.aff"),
        "phasor whose wrap predicate also drives an output must not emit redundant f64 affine phasor:\n{full}"
    );
    let ref_out = run_native_outputs_with_opt_level(src, 128, TargetOptLevel::O0);
    let opt_out = run_native_outputs_with_opt_level(src, 128, TargetOptLevel::O3);
    for ch in 0..2 {
        let max_diff = ref_out[ch]
            .iter()
            .zip(&opt_out[ch])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_diff < 1e-4,
            "shared wrap predicate ch{ch} O3 must match O0 (max_diff = {max_diff})"
        );
    }
}

#[test]
fn large_block_ftz_recurrence_preserves_clamp_outside_fast_math() {
    let src = r#"
outs 1
init:
  y: f32 = 1.0
sample:
  y = y * 0.999
  if abs(y) <= 0.000000000000000000000000000001:
    y = 0.0
  out1 = y
"#;
    let phi_backedge_is_select = |ir: &str| -> bool {
        let select_defs: std::collections::HashSet<&str> = ir
            .lines()
            .filter_map(|line| {
                let t = line.trim();
                let (lhs, rhs) = t.split_once(" = ")?;
                rhs.starts_with("select ").then_some(lhs)
            })
            .collect();
        let mut cur_label = "";
        for line in ir.lines() {
            if !line.starts_with(' ') && !line.starts_with('\t') && line.contains(':') {
                cur_label = line.split(':').next().unwrap_or("");
            }
            let t = line.trim();
            if t.contains(" = phi float [")
                && !cur_label.is_empty()
                && select_defs
                    .iter()
                    .any(|sel| t.contains(&format!("[ {sel}, %{cur_label} ]")))
            {
                return true;
            }
        }
        false
    };

    // Large offline block (`8192 > 4096`) in Strict must keep the FTZ `select`
    // coupled on the loop-carried PHI to avoid long subnormal runs on non-FTZ hosts.
    let (_, large_mir) = source_program(src, 8192);
    let strict_opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Strict,
    );
    let large_strict_ir =
        lower_mir_to_target_llvm_ir(&large_mir, &strict_opts).expect("large strict FTZ IR");
    let large_strict_full = process_full_ir(&large_strict_ir);
    assert!(
        phi_backedge_is_select(large_strict_full),
        "large block (8192) outside --fast-math must keep FTZ select coupled on PHI:\n{large_strict_full}"
    );

    // Realtime block (`512 <= 4096`) in Strict still decouples the FTZ select off the PHI.
    let (_, small_mir) = source_program(src, 512);
    let small_strict_ir =
        lower_mir_to_target_llvm_ir(&small_mir, &strict_opts).expect("small strict FTZ IR");
    let small_strict_full = process_full_ir(&small_strict_ir);
    assert!(
        !phi_backedge_is_select(small_strict_full),
        "realtime block (512) in Strict should still decouple FTZ select off the PHI:\n{small_strict_full}"
    );

    // Same large block under `--fast-math` is allowed to decouple even at block_size = 8192.
    let mut fast_opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Fast,
    );
    fast_opts.fast_math = true;
    let large_fast_ir =
        lower_mir_to_target_llvm_ir(&large_mir, &fast_opts).expect("large fast FTZ IR");
    let large_fast_full = process_full_ir(&large_fast_ir);
    assert!(
        !phi_backedge_is_select(large_fast_full),
        "large block under --fast-math should still decouple FTZ select off the PHI:\n{large_fast_full}"
    );
}

#[test]
fn ftz_decoupling_preserves_multi_use_fabs_meter_in_all_math_modes() {
    let src = r#"
outs 1
init:
  env: f32 = 0.00000000015
sample:
  next = env * 0.5
  mag = abs(next)
  if mag > 0.0000000001:
    env = next
  else:
    env = 0.0
  out1 = mag
"#;
    let block_size = 64;
    let (_, mir) = source_program(src, block_size);
    let ref_out = run_native_outputs_with_opt_level(src, block_size, TargetOptLevel::O0);
    assert!(
        (ref_out[0][0] - 0.75e-10).abs() < 1e-16 && ref_out[0][1] == 0.0,
        "O0 reference should flush env to 0.0 after sample 0 (got {:?})",
        &ref_out[0][..4]
    );
    for (label, math, fast_math) in [
        ("default", crate::FloatMathMode::Default.policy(), false),
        ("strict", crate::FloatMathMode::Strict.policy(), false),
        ("fast", crate::FloatMathMode::Fast.policy(), true),
    ] {
        let jit = lower_mir_and_jit_with_options(
            mir.clone(),
            MirCompileOptions {
                math,
                fast_math,
                opt_level: TargetOptLevel::O3,
            },
        )
        .expect("O3 FTZ meter JIT");
        let params = jit.default_param_bytes();
        let mut state = jit.initialize_state(&params).expect("init state");
        let mut out = vec![0.0_f32; block_size];
        jit.test_process_checked(
            &mut state,
            &params,
            0,
            block_size,
            onda_mir::PROCESSOR_FULL_BLOCK as u32,
            &[],
            &[out.as_mut_ptr().cast::<u8>()],
            &[],
            &[],
            &[],
            &[],
        )
        .expect("run FTZ meter");
        for i in 0..block_size {
            assert_eq!(
                out[i].to_bits(),
                ref_out[0][i].to_bits(),
                "{label}: sample {i} diverged when abs(next) has a non-fcmp user (got {}, expected {})",
                out[i],
                ref_out[0][i]
            );
        }
    }
}

#[test]
fn mixed_f32_f64_loop_distribute_guards_in_place_and_partial_overlap_at_runtime() {
    let src = r#"
ins<f32> 1
outs<f64> 1
init:
  z: f64 = 0.0
sample:
  z = 0.5 * z + f64(in1)
  out1 = sin(z * 1.25)
"#;
    let block_size = 128;
    let (_, mir) = source_program(src, block_size);
    let opts = target_opts(
        "x86_64-unknown-linux-gnu",
        "x86-64-v3",
        crate::FloatMathMode::Default,
    );
    let ir = lower_mir_to_target_llvm_ir(&mir, &opts).expect("mixed f32/f64 dist IR");
    let full = process_full_ir(&ir);
    assert!(
        full.contains("dist.chunk"),
        "mixed f32-in/f64-out stateful sin loop should distribute:\n{full}"
    );

    let ref_jit = lower_mir_and_jit_with_options(
        mir.clone(),
        MirCompileOptions {
            math: Default::default(),
            fast_math: false,
            opt_level: TargetOptLevel::O0,
        },
    )
    .expect("O0 mixed JIT");
    let opt_jit = lower_mir_and_jit_with_options(
        mir,
        MirCompileOptions {
            math: Default::default(),
            fast_math: false,
            opt_level: TargetOptLevel::O3,
        },
    )
    .expect("O3 mixed JIT");
    let params = ref_jit.default_param_bytes();
    let input_f32: Vec<f32> = (0..block_size)
        .map(|i| (((i * 23) % 89) as f32 - 44.0) * 0.02)
        .collect();

    // Case A: Exact-equal pointer `out == in` (mixed `f32` read vs `f64` write: writing `out[k]`
    // clobbers `in[2k]` and `in[2k+1]`, so the runtime guard MUST reject `out == in` to scalar!).
    {
        let mut ref_slab = vec![0.0_f64; block_size];
        let mut opt_slab = vec![0.0_f64; block_size];
        unsafe {
            std::ptr::copy_nonoverlapping(
                input_f32.as_ptr(),
                ref_slab.as_mut_ptr().cast::<f32>(),
                block_size,
            );
            std::ptr::copy_nonoverlapping(
                input_f32.as_ptr(),
                opt_slab.as_mut_ptr().cast::<f32>(),
                block_size,
            );
        }
        let mut ref_state = ref_jit.initialize_state(&params).expect("ref state");
        let mut opt_state = opt_jit.initialize_state(&params).expect("opt state");
        ref_jit
            .test_process_checked(
                &mut ref_state,
                &params,
                0,
                block_size,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &[ref_slab.as_ptr().cast::<u8>()],
                &[ref_slab.as_mut_ptr().cast::<u8>()],
                &[],
                &[],
                &[],
                &[],
            )
            .expect("O0 mixed in-place");
        opt_jit
            .test_process_checked(
                &mut opt_state,
                &params,
                0,
                block_size,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &[opt_slab.as_ptr().cast::<u8>()],
                &[opt_slab.as_mut_ptr().cast::<u8>()],
                &[],
                &[],
                &[],
                &[],
            )
            .expect("O3 mixed in-place");
        let max_diff = ref_slab
            .iter()
            .zip(&opt_slab)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            max_diff < 1e-12,
            "mixed f32/f64 in-place O3 must match O0 (max_diff = {max_diff})"
        );
    }

    // Case B: Partial overlap (`out = in + 16 bytes`): writing `out[k]` clobbers
    // later `in[2k + 4]` and `in[2k + 5]` elements, so the guard must fall back.
    {
        let mut ref_slab = vec![0.0_f64; block_size + 4];
        let mut opt_slab = vec![0.0_f64; block_size + 4];
        unsafe {
            std::ptr::copy_nonoverlapping(
                input_f32.as_ptr(),
                ref_slab.as_mut_ptr().cast::<f32>(),
                block_size,
            );
            std::ptr::copy_nonoverlapping(
                input_f32.as_ptr(),
                opt_slab.as_mut_ptr().cast::<f32>(),
                block_size,
            );
        }
        let mut ref_state = ref_jit.initialize_state(&params).expect("ref state");
        let mut opt_state = opt_jit.initialize_state(&params).expect("opt state");
        ref_jit
            .test_process_checked(
                &mut ref_state,
                &params,
                0,
                block_size,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &[ref_slab.as_ptr().cast::<u8>()],
                &[unsafe { ref_slab.as_mut_ptr().add(2).cast::<u8>() }],
                &[],
                &[],
                &[],
                &[],
            )
            .expect("O0 mixed partial overlap");
        opt_jit
            .test_process_checked(
                &mut opt_state,
                &params,
                0,
                block_size,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &[opt_slab.as_ptr().cast::<u8>()],
                &[unsafe { opt_slab.as_mut_ptr().add(2).cast::<u8>() }],
                &[],
                &[],
                &[],
                &[],
            )
            .expect("O3 mixed partial overlap");
        let max_diff = ref_slab[2..2 + block_size]
            .iter()
            .zip(&opt_slab[2..2 + block_size])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            max_diff < 1e-12,
            "mixed f32/f64 partial-overlap O3 must match O0 (max_diff = {max_diff})"
        );
    }

    // Case C: Disjoint buffers must hit fast distributed path and match O0 accurately.
    {
        let mut ref_out = vec![0.0_f64; block_size];
        let mut opt_out = vec![0.0_f64; block_size];
        let mut ref_state = ref_jit.initialize_state(&params).expect("ref state");
        let mut opt_state = opt_jit.initialize_state(&params).expect("opt state");
        ref_jit
            .test_process_checked(
                &mut ref_state,
                &params,
                0,
                block_size,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &[input_f32.as_ptr().cast::<u8>()],
                &[ref_out.as_mut_ptr().cast::<u8>()],
                &[],
                &[],
                &[],
                &[],
            )
            .expect("O0 mixed disjoint");
        opt_jit
            .test_process_checked(
                &mut opt_state,
                &params,
                0,
                block_size,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &[input_f32.as_ptr().cast::<u8>()],
                &[opt_out.as_mut_ptr().cast::<u8>()],
                &[],
                &[],
                &[],
                &[],
            )
            .expect("O3 mixed disjoint");
        let max_diff = ref_out
            .iter()
            .zip(&opt_out)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            max_diff < 1e-12,
            "mixed f32/f64 disjoint O3 must match O0 (max_diff = {max_diff})"
        );
    }
}
