use super::*;

fn compile_opts(opt_level: TargetOptLevel, fast_math: bool) -> MirCompileOptions {
    MirCompileOptions {
        math: crate::FloatMathPolicy {
            reassociate: fast_math,
            contract: fast_math,
            no_signed_zeros: fast_math,
        },
        fast_math,
        opt_level,
    }
}

fn run_mono_blocks(
    source: &str,
    block_size: usize,
    blocks: &[Vec<f32>],
    opts: MirCompileOptions,
    param_overrides: Option<&[(usize, Vec<u8>)]>,
) -> Vec<f32> {
    let (_, mir) = source_program(source, block_size);
    let native = lower_mir_and_jit_with_options(mir, opts).expect("program should JIT compile");
    let mut params = native.default_param_bytes();
    let mut state = native.initialize_state(&params).expect("state init");
    let buffers: [*mut u8; 0] = [];
    let metadata_i32: [i32; 0] = [];
    let metadata_f32: [f32; 0] = [];
    let mut all_out = Vec::with_capacity(blocks.len() * block_size);
    let mut out_buf = vec![0.0_f32; block_size];
    for (bi, inp) in blocks.iter().enumerate() {
        if let Some(overrides) = param_overrides {
            for (target_bi, bytes) in overrides {
                if *target_bi == bi {
                    params = bytes.clone();
                }
            }
        }
        let inputs = [inp.as_ptr().cast::<u8>()];
        let outputs = [out_buf.as_mut_ptr().cast::<u8>()];
        native
            .test_process_checked(
                &mut state,
                &params,
                0,
                block_size,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &inputs,
                &outputs,
                &buffers,
                &metadata_i32,
                &metadata_i32,
                &metadata_f32,
            )
            .expect("process block");
        all_out.extend_from_slice(&out_buf);
    }
    all_out
}

fn test_signal(block_size: usize, num_blocks: usize) -> Vec<Vec<f32>> {
    let mut blocks = Vec::with_capacity(num_blocks);
    for b in 0..num_blocks {
        let mut blk = Vec::with_capacity(block_size);
        for i in 0..block_size {
            let n = (b * block_size + i) as f32;
            blk.push(
                0.4 * (n * 0.13).sin() + 0.3 * (n * 0.47).cos() + 0.1 * ((i % 7) as f32 - 3.0),
            );
        }
        blocks.push(blk);
    }
    blocks
}

fn max_abs_diff(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b.iter())
        .map(|(&x, &y)| {
            assert!(
                x.is_finite() && y.is_finite(),
                "non-finite output: {x} vs {y}"
            );
            (x - y).abs()
        })
        .fold(0.0_f32, f32::max)
}

#[test]
fn settled_loop_excludes_coupled_lfo_and_handles_delay_array() {
    let source = r#"
ins 1
params:
  gain = 0.5 {0.0, 2.0}
init:
  gPrev = 0.0
  gErr = 0.0
  oscS = 0.0
  oscC = 1.0
  buf: f32[256]
  w = 0 {256, wrap}
sample:
  gErr = 0.99 * (gErr + (gPrev - gain))
  gPrev = gain
  g = gain + gErr
  sNext = oscS * 0.9998 + oscC * 0.019998667
  cNext = oscC * 0.9998 - oscS * 0.019998667
  oscS = sNext
  oscC = cNext
  d = buf[(w - 64) & 255]
  y = (in1 + 0.35 * d) * (g + 0.1 * oscS)
  buf[w] = y
  w += 1
  out1 = y
"#;
    let (_, mir) = source_program(source, 256);
    let ir_strict =
        lower_mir_to_llvm_ir_with_options(&mir, compile_opts(TargetOptLevel::O3, false))
            .expect("strict O3 IR");
    assert!(
        ir_strict.contains("settled.guard"),
        "expected settled-loop versioning despite active coupled LFO and delay array:\n{ir_strict}"
    );

    let blocks = test_signal(256, 6);
    let step_params = 1.25_f32.to_ne_bytes().to_vec();
    let overrides = [(3usize, step_params)];
    let ref_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        Some(&overrides),
    );
    let strict_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        Some(&overrides),
    );
    let fm_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        Some(&overrides),
    );
    assert!(
        max_abs_diff(&ref_out, &strict_out) < 1e-5,
        "strict diff = {}",
        max_abs_diff(&ref_out, &strict_out)
    );
    assert!(
        max_abs_diff(&ref_out, &fm_out) < 1e-4,
        "fm diff = {}",
        max_abs_diff(&ref_out, &fm_out)
    );
}

#[test]
fn cascade_wavefront_vectorizes_df2_and_tdf2_biquads() {
    let df2_source = r#"
ins 1
params:
  fc = 1000.0 {100.0, 8000.0}
struct Biquad:
  z1 = 0.0
  z2 = 0.0
  def tick(self, x: f32, b0: f32, na1: f32, na2: f32) -> f32:
    w = b0 * x + (na1 * self.z1 + na2 * self.z2)
    y = (w + self.z2) + 2.0 * self.z1
    self.z2 = self.z1
    self.z1 = w
    return y
init:
  s0 = Biquad()
  s1 = Biquad()
  s2 = Biquad()
  s3 = Biquad()
  s4 = Biquad()
  s5 = Biquad()
  s6 = Biquad()
  s7 = Biquad()
block:
  k = fc / SR
  b0 = 0.05 + k
  na1 = 0.35 - 0.1 * k
  na2 = -0.12 - 0.1 * k
  sample:
    x = s0.tick(in1, b0,      na1,      na2)
    x = s1.tick(x,   b0+0.01, na1-0.01, na2-0.01)
    x = s2.tick(x,   b0+0.02, na1-0.02, na2-0.02)
    x = s3.tick(x,   b0+0.03, na1-0.03, na2-0.03)
    x = s4.tick(x,   b0+0.04, na1-0.04, na2-0.04)
    x = s5.tick(x,   b0+0.05, na1-0.05, na2-0.05)
    x = s6.tick(x,   b0+0.06, na1-0.06, na2-0.06)
    x = s7.tick(x,   b0+0.07, na1-0.07, na2-0.07)
    out1 = x
"#;
    let tdf2_source = r#"
ins 1
params:
  fc = 1000.0 {100.0, 8000.0}
init:
  s1: f32[8]
  s2: f32[8]
block:
  k = fc / SR
  b0: f32[8]
  b1: f32[8]
  b2: f32[8]
  a1: f32[8]
  a2: f32[8]
  for i in 0..8:
    fi = f32(i)
    b0[i] = 0.95 + k + 0.01 * fi
    b1[i] = -1.40 + k + 0.05 * fi
    b2[i] = 0.72 + k - 0.01 * fi
    a1[i] = -1.40 + 0.5 * k + 0.05 * fi
    a2[i] = 0.67 + 0.5 * k - 0.01 * fi
  sample:
    x = in1
    for i in 0..8:
      y = b0[i] * x + s1[i]
      s1[i] = b1[i] * x - a1[i] * y + s2[i]
      s2[i] = b2[i] * x - a2[i] * y
      x = y
    out1 = x
"#;
    let blocks = test_signal(256, 4);
    for (name, src) in [("df2", df2_source), ("tdf2", tdf2_source)] {
        let (_, mir) = source_program(src, 256);
        let mut target_strict = crate::TargetConfig::host();
        target_strict.opt_level = TargetOptLevel::O3;
        let ir_strict = lower_mir_to_target_llvm_ir(
            &mir,
            &MirTargetOptions {
                math: crate::FloatMathPolicy::default(),
                fast_math: false,
                target: target_strict.clone(),
            },
        )
        .expect("strict cascade IR");
        let ir_fm = lower_mir_to_target_llvm_ir(
            &mir,
            &MirTargetOptions {
                math: crate::FloatMathPolicy {
                    reassociate: true,
                    contract: true,
                    no_signed_zeros: true,
                },
                fast_math: true,
                target: target_strict,
            },
        )
        .expect("fm cascade IR");
        assert!(
            ir_strict.contains("wf."),
            "{name} strict should wavefront-vectorize 8 stages:\n{ir_strict}"
        );
        assert!(
            ir_fm.contains("wf."),
            "{name} fm should wavefront-vectorize 8 stages:\n{ir_fm}"
        );

        let ref_out = run_mono_blocks(
            src,
            256,
            &blocks,
            compile_opts(TargetOptLevel::O0, false),
            None,
        );
        let strict_out = run_mono_blocks(
            src,
            256,
            &blocks,
            compile_opts(TargetOptLevel::O3, false),
            None,
        );
        let fm_out = run_mono_blocks(
            src,
            256,
            &blocks,
            compile_opts(TargetOptLevel::O3, true),
            None,
        );
        assert!(
            max_abs_diff(&ref_out, &strict_out) < 1e-5,
            "{name} strict max diff = {}",
            max_abs_diff(&ref_out, &strict_out)
        );
        assert!(
            max_abs_diff(&ref_out, &fm_out) < 5e-5,
            "{name} fm max diff = {}",
            max_abs_diff(&ref_out, &fm_out)
        );
    }
}

#[test]
fn recurrence_lookahead_lcg_is_bit_exact_and_lerp_iir_parallelizes() {
    let source = r#"
ins 1
params:
  damp = 0.9 {0.0, 0.999}
init:
  seed: i32 = 123456
  lp = 0.0
block:
  scale = (1.0 - damp) * (1.0 / 2147483647.0)
  sample:
    seed = seed * 1103515245 + 12345
    lp = f32(seed) * scale + lp * damp
    out1 = lp + 0.0 * in1
"#;
    let (_, mir) = source_program(source, 256);
    let ir_fm = lower_mir_to_llvm_ir_with_options(&mir, compile_opts(TargetOptLevel::O3, true))
        .expect("fm noise IR");
    assert!(
        ir_fm.contains("la."),
        "expected lookahead recurrence transform on LCG + 1-pole filter:\n{ir_fm}"
    );

    let blocks = test_signal(256, 4);
    let ref_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        None,
    );
    let strict_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        None,
    );
    let fm_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        None,
    );

    for (i, (&r, &s)) in ref_out.iter().zip(strict_out.iter()).enumerate() {
        assert_eq!(
            r.to_bits(),
            s.to_bits(),
            "strict LCG lookahead must be bit-exact at sample {i}: ref={r} strict={s}"
        );
    }
    assert!(
        max_abs_diff(&ref_out, &fm_out) < 1e-5,
        "fm lookahead diff = {}",
        max_abs_diff(&ref_out, &fm_out)
    );
}

#[test]
fn delay_decouple_zero_copy_direct_read_matches_scalar_reference() {
    let source = r#"
ins 1
params:
  del0 = 137.0 {64.0, 400.0}
  del1 = 211.0 {64.0, 400.0}
init:
  d0: f32[512]
  d1: f32[512]
  w = 0 {512, wrap}
block:
  k0 = i32(del0)
  k1 = i32(del1)
  sample:
    y0 = d0[(w - k0) & 511]
    y1 = d1[(w - k1) & 511]
    d0[w] = in1 + 0.3 * y0 + 0.2 * y1
    d1[w] = in1 - 0.2 * y0 + 0.3 * y1
    w += 1
    out1 = 0.5 * (y0 + y1)
"#;
    let (_, mir) = source_program(source, 256);
    let ir_strict =
        lower_mir_to_llvm_ir_with_options(&mir, compile_opts(TargetOptLevel::O3, false))
            .expect("strict delay IR");
    assert!(
        ir_strict.contains("dd.chunk"),
        "expected delay decoupling on feedback delay network:\n{ir_strict}"
    );

    let blocks = test_signal(256, 8);
    let ref_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        None,
    );
    let strict_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        None,
    );
    let fm_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        None,
    );

    assert!(
        max_abs_diff(&ref_out, &strict_out) < 1e-5,
        "strict delay diff = {}",
        max_abs_diff(&ref_out, &strict_out)
    );
    assert!(
        max_abs_diff(&ref_out, &fm_out) < 1e-5,
        "fm delay diff = {}",
        max_abs_diff(&ref_out, &fm_out)
    );
}

#[test]
fn bounded_fptosi_handles_clamped_range_and_nan() {
    let source = r#"
ins 1
init:
  tbl: f32[256]
  for i in 0..256:
    tbl[i] = f32(i) * 0.00390625
sample:
  clamped = max(0.0, min(255.0, in1 * 128.0 + 128.0))
  idx = i32(clamped)
  out1 = tbl[idx & 255]
"#;
    let (_, mir) = source_program(source, 256);
    let ir_fm = lower_mir_to_llvm_ir_with_options(&mir, compile_opts(TargetOptLevel::O3, true))
        .expect("fm clamped fptosi IR");
    assert!(
        !ir_fm.contains("fptosi.sat"),
        "bounded clamped float-to-int under fast-math should drop saturating intrinsic:\n{ir_fm}"
    );

    let mut blk = vec![0.0_f32; 256];
    for (i, x) in blk.iter_mut().enumerate() {
        *x = match i {
            0 => -1000.0,
            1 => 1000.0,
            2 => f32::NAN,
            3 => f32::INFINITY,
            4 => f32::NEG_INFINITY,
            _ => (i as f32 / 128.0) - 1.0,
        };
    }
    let blocks = vec![blk];
    let strict_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        None,
    );
    let ref_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        None,
    );
    assert_eq!(strict_out, ref_out);
}

#[test]
fn pointwise_wide_channel_uses_cold_helper_and_handles_all_aliasing_modes() {
    let source = r#"
ins 6
outs 6
sample:
  out1 = 0.5 * in1 + 0.25 * in2
  out2 = 0.5 * in2 + 0.25 * in3
  out3 = 0.5 * in3 + 0.25 * in4
  out4 = 0.5 * in4 + 0.25 * in5
  out5 = 0.5 * in5 + 0.25 * in6
  out6 = 0.5 * in6 + 0.25 * in1
"#;
    let (_, mir) = source_program(source, 256);
    let ir = lower_mir_to_llvm_ir_with_options(&mir, compile_opts(TargetOptLevel::O3, true))
        .expect("wide pointwise IR");
    assert!(
        ir.contains("__onda_audio_ports_independent"),
        "expected out-of-line cold pairwise alias helper for 6x6 pointwise processor:\n{ir}"
    );

    let native = lower_mir_and_jit_with_options(mir, compile_opts(TargetOptLevel::O3, true))
        .expect("JIT wide pointwise");
    let params = native.default_param_bytes();
    let mut state = native.initialize_state(&params).expect("init");
    let buffers: [*mut u8; 0] = [];
    let metadata_i32: [i32; 0] = [];
    let metadata_f32: [f32; 0] = [];

    let mut arena = vec![0.0_f32; 16 * 256];
    for ch in 0..6 {
        for i in 0..256 {
            arena[ch * 256 + i] = ((ch + 1) as f32) * 0.1 + (i as f32) * 0.001;
        }
    }
    let expected = |ch: usize, i: usize| -> f32 {
        let a = ((ch + 1) as f32) * 0.1 + (i as f32) * 0.001;
        let b = (((ch + 1) % 6 + 1) as f32) * 0.1 + (i as f32) * 0.001;
        0.5 * a + 0.25 * b
    };

    // 1. Contiguous disjoint buffers (fast O(I+O) path).
    {
        let base = arena.as_mut_ptr();
        let ins: Vec<*const u8> = (0..6)
            .map(|c| unsafe { base.add(c * 256).cast::<u8>() as *const u8 })
            .collect();
        let outs: Vec<*mut u8> = (6..12)
            .map(|c| unsafe { base.add(c * 256).cast::<u8>() })
            .collect();
        native
            .test_process_checked(
                &mut state,
                &params,
                0,
                256,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &ins,
                &outs,
                &buffers,
                &metadata_i32,
                &metadata_i32,
                &metadata_f32,
            )
            .expect("contiguous disjoint");
        for c in 0..6 {
            for i in 0..256 {
                assert!((arena[(6 + c) * 256 + i] - expected(c, i)).abs() < 1e-6);
            }
        }
    }

    // 2. Reverse-ordered disjoint output buffers (cold pairwise helper returns true).
    {
        let base = arena.as_mut_ptr();
        let ins: Vec<*const u8> = (0..6)
            .map(|c| unsafe { base.add(c * 256).cast::<u8>() as *const u8 })
            .collect();
        let outs: Vec<*mut u8> = (0..6)
            .map(|c| unsafe { base.add((11 - c) * 256).cast::<u8>() })
            .collect();
        native
            .test_process_checked(
                &mut state,
                &params,
                0,
                256,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &ins,
                &outs,
                &buffers,
                &metadata_i32,
                &metadata_i32,
                &metadata_f32,
            )
            .expect("reverse disjoint");
        for c in 0..6 {
            for i in 0..256 {
                assert!((arena[(11 - c) * 256 + i] - expected(c, i)).abs() < 1e-6);
            }
        }
    }

    // 3. Partially overlapping buffer (out1 starts at in1 + 1 sample -> cold helper returns false -> scalar path).
    {
        let mut overlap = vec![0.0_f32; 12 * 256 + 16];
        for c in 0..6 {
            for i in 0..256 {
                overlap[c * 256 + i] = ((c + 1) as f32) * 0.1 + (i as f32) * 0.001;
            }
        }
        let mut expected_overlap = overlap.clone();
        for i in 0..256 {
            let v0 = expected_overlap[i];
            let v1 = expected_overlap[256 + i];
            let v2 = expected_overlap[2 * 256 + i];
            let v3 = expected_overlap[3 * 256 + i];
            let v4 = expected_overlap[4 * 256 + i];
            let v5 = expected_overlap[5 * 256 + i];
            expected_overlap[1 + i] = 0.5 * v0 + 0.25 * v1;
            expected_overlap[6 * 256 + i] = 0.5 * v1 + 0.25 * v2;
            expected_overlap[7 * 256 + i] = 0.5 * v2 + 0.25 * v3;
            expected_overlap[8 * 256 + i] = 0.5 * v3 + 0.25 * v4;
            expected_overlap[9 * 256 + i] = 0.5 * v4 + 0.25 * v5;
            expected_overlap[10 * 256 + i] = 0.5 * v5 + 0.25 * v0;
        }
        let base = overlap.as_mut_ptr();
        let ins: Vec<*const u8> = (0..6)
            .map(|c| unsafe { base.add(c * 256).cast::<u8>() as *const u8 })
            .collect();
        let outs: Vec<*mut u8> = vec![
            unsafe { base.add(1).cast::<u8>() },
            unsafe { base.add(6 * 256).cast::<u8>() },
            unsafe { base.add(7 * 256).cast::<u8>() },
            unsafe { base.add(8 * 256).cast::<u8>() },
            unsafe { base.add(9 * 256).cast::<u8>() },
            unsafe { base.add(10 * 256).cast::<u8>() },
        ];
        native
            .test_process_checked(
                &mut state,
                &params,
                0,
                256,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &ins,
                &outs,
                &buffers,
                &metadata_i32,
                &metadata_i32,
                &metadata_f32,
            )
            .expect("partial overlap scalar fallback");
        for i in 0..256 {
            assert!(
                (overlap[1 + i] - expected_overlap[1 + i]).abs() < 1e-5,
                "partial overlap mismatch at {i}: {} vs {}",
                overlap[1 + i],
                expected_overlap[1 + i]
            );
        }
    }
}

#[test]
fn wide_transcendental_loop_stays_rolled_without_64_lane_slp_explosion() {
    let source = r#"
ins 1
params:
  freq = 110.0 {20.0, 200.0}
init:
  phase: f32[64]
  amp: f32[64]
  harm: f32[64]
  for k in 0..64:
    h = f32(k + 1)
    harm[k] = h
    amp[k] = 1.0 / h
block:
  inc = freq / SR
  incs: f32[64]
  y: f32[64]
  for k in 0..64:
    incs[k] = inc * harm[k]
  sample:
    for k in 0..64:
      p = phase[k] + incs[k]
      p -= floor(p)
      phase[k] = p
      y[k] = sin(TWO_PI * p) * amp[k]
    a0 = 0.0
    a1 = 0.0
    a2 = 0.0
    a3 = 0.0
    a4 = 0.0
    a5 = 0.0
    a6 = 0.0
    a7 = 0.0
    for g in 0..8:
      b = g * 8
      a0 += y[b]
      a1 += y[b + 1]
      a2 += y[b + 2]
      a3 += y[b + 3]
      a4 += y[b + 4]
      a5 += y[b + 5]
      a6 += y[b + 6]
      a7 += y[b + 7]
    out1 = ((a0 + a1) + (a2 + a3) + (a4 + a5) + (a6 + a7)) * 0.1 + 0.0 * in1
"#;
    let (_, mir) = source_program(source, 256);
    let ir_fm = lower_mir_to_llvm_ir_with_options(&mir, compile_opts(TargetOptLevel::O3, true))
        .expect("fm additive64 IR");
    assert!(
        !ir_fm.contains("llvm.fma.v64f32"),
        "wide transcendental loop should stay rolled instead of forming <64 x float> FMA SLP trees"
    );

    let blocks = test_signal(256, 2);
    let ref_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        None,
    );
    let strict_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        None,
    );
    let fm_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        None,
    );
    assert!(
        max_abs_diff(&ref_out, &strict_out) < 1e-4,
        "strict diff = {}",
        max_abs_diff(&ref_out, &strict_out)
    );
    assert!(
        max_abs_diff(&ref_out, &fm_out) < 5e-4,
        "fm diff = {}",
        max_abs_diff(&ref_out, &fm_out)
    );
}

#[test]
fn oversample_nested_loop_preserves_exit_dominance() {
    let source = r#"
outs { out1 }
init { x = 0.0 }
sample 512 {
  x = x + 1.0
  out1 = x
}
"#;
    let (_, mir) = source_program(source, 4);
    for fast_math in [false, true] {
        let ir =
            lower_mir_to_llvm_ir_with_options(&mir, compile_opts(TargetOptLevel::O3, fast_math))
                .expect("oversample 512 should lower and pass LLVM verification");
        assert!(ir.contains("@onda_process"));
    }
}

#[test]
fn recurrence_lookahead_handles_vector_and_scalar_equally() {
    let implicit = concat!(
        "proc Voice<T>:\n  ins:\n    x: T[2] = [3000.0, 5000.0] {0.0, SR, lag = 4.0 / SR}\n  sample 4:\n    out1 = f32(x[0] + x[1])\n",
        "init:\n  voice = Voice<f32>()\nsample:\n  out1 = voice([f32(in1), f32(in1)])\n"
    );
    let explicit = concat!(
        "import std/smoothing\nproc Voice<T>:\n  ins:\n    x: T[2]\n  init:\n    a = std::smoothing::Lag<T>(lag_s = 4.0 / SR)\n    b = std::smoothing::Lag<T>(lag_s = 4.0 / SR)\n    a.reset(clamp(3000.0, 0.0, SR))\n    b.reset(clamp(5000.0, 0.0, SR))\n  sample 4:\n    out1 = f32(a(x[0]) + b(x[1]))\n",
        "init:\n  voice = Voice<f32>()\nsample:\n  out1 = voice([f32(in1), f32(in1)])\n"
    );
    let lower = |src: &str| {
        let typed = onda_semantics::analyze_with_options(
            onda_frontend::parse_program(src).expect("parse"),
            onda_semantics::AnalysisOptions {
                sample_rate: 1000.0,
                block_size: 8,
            },
        )
        .expect("analyze");
        onda_semantics::lower_program_to_optimized_mir(&typed).expect("mir")
    };
    let mir_imp = lower(implicit);
    let mir_exp = lower(explicit);
    let ir_imp = lower_mir_to_llvm_ir_with_options(
        &mir_imp.as_program().clone(),
        MirCompileOptions::default(),
    )
    .expect("ir imp");
    let ir_exp = lower_mir_to_llvm_ir_with_options(
        &mir_exp.as_program().clone(),
        MirCompileOptions::default(),
    )
    .expect("ir exp");
    assert!(
        ir_imp.contains("%la.p") && ir_exp.contains("%la.p"),
        "expected both scalar and vector 1st-order recurrences to receive lookahead"
    );
    let run = |mir: &onda_mir::OptimizedProgram| -> Vec<f32> {
        let native =
            lower_mir_and_jit_with_options(mir.as_program().clone(), MirCompileOptions::default())
                .expect("jit");
        let params = native.default_param_bytes();
        let mut state = native.initialize_state(&params).expect("init");
        let inp = [0.0_f32; 8];
        let mut out = vec![0.0_f32; 8];
        let inputs = [inp.as_ptr().cast::<u8>()];
        let outputs = [out.as_mut_ptr().cast::<u8>()];
        native
            .test_process_checked(
                &mut state,
                &params,
                0,
                8,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &inputs,
                &outputs,
                &[],
                &[],
                &[],
                &[],
            )
            .expect("process");
        out
    };
    assert_eq!(run(&mir_imp), run(&mir_exp));
}

#[test]
fn cross_target_sse2_without_fma_avoids_fma_intrinsics_and_aarch64_compiles_cleanly() {
    let source = r#"
ins 1
params:
  drive = 1.5 {0.5, 4.0}
init:
  dPrev = 0.0
  dErr = 0.0
  pole = exp(-(50.0 / SR))
sample:
  dErr = pole * (dErr + (dPrev - drive))
  dPrev = drive
  g = drive + dErr
  a = in1 * g
  out1 = tanh(sin(a) + cos(a)) + exp(-abs(a)) * 0.1
"#;
    let (_, mir) = source_program(source, 256);

    // 1. Baseline x86-64 (SSE2, no FMA): must not emit `llvm.fma` or `fmaf` libcalls.
    let mut x86_sse2 = crate::TargetConfig::for_triple("x86_64-unknown-linux-gnu");
    x86_sse2.cpu = crate::TargetCpu::Explicit("x86-64".to_owned());
    x86_sse2.features = Some("-fma,-avx,-avx2".to_owned());
    for fast_math in [false, true] {
        let ir = lower_mir_to_target_llvm_ir(
            &mir,
            &MirTargetOptions {
                fast_math,
                math: crate::FloatMathPolicy {
                    reassociate: fast_math,
                    contract: fast_math,
                    no_signed_zeros: fast_math,
                },
                target: x86_sse2.clone(),
            },
        )
        .expect("x86-64 SSE2 IR");
        assert!(
            !ir.contains("llvm.fma.") && !ir.contains("@fmaf("),
            "baseline x86-64 SSE2 (fast_math={fast_math}) must not emit hardware FMA or fmaf libcalls:\n{ir}"
        );
    }

    // 2. AArch64 Apple Silicon (32 NEON registers + hardware FMA): compiles cleanly.
    let mut arm64 = crate::TargetConfig::for_triple("aarch64-apple-darwin");
    arm64.cpu = crate::TargetCpu::Explicit("apple-m1".to_owned());
    arm64.features = None;
    for fast_math in [false, true] {
        let obj = lower_mir_to_object_artifact(
            &mir,
            &MirTargetOptions {
                fast_math,
                math: crate::FloatMathPolicy {
                    reassociate: fast_math,
                    contract: fast_math,
                    no_signed_zeros: fast_math,
                },
                target: arm64.clone(),
            },
        )
        .expect("aarch64-apple-darwin object");
        assert!(!obj.object_bytes.is_empty());
    }
}

#[test]
fn fast_sincos_fusion_shares_range_reduction_and_matches_strict_reference() {
    let source = r#"
ins 1
sample:
  a = in1 * 6.2831855
  out1 = sin(a) * 0.6 + cos(a) * 0.4
"#;
    let (_, mir) = source_program(source, 256);
    let ir_fm = lower_mir_to_llvm_ir_with_options(&mir, compile_opts(TargetOptLevel::O3, true))
        .expect("fm sincos IR");
    // Paired `sin(a)` + `cos(a)` must fuse into a single pi/2 range reduction
    // (1 `llvm.rint` per vector/scalar evaluation rather than 2) and never keep
    // the separate `1/pi` constant (`0x3FD45F30...`).
    assert!(
        !ir_fm.contains("0x3FD45F30"),
        "paired sin(a)+cos(a) should fuse via shared pi/2 reduction instead of separate 1/pi reduction:\n{ir_fm}"
    );
    let blocks = test_signal(256, 2);
    let strict_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        None,
    );
    let fm_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        None,
    );
    assert!(
        max_abs_diff(&strict_out, &fm_out) < 1e-5,
        "sincos fusion diff = {}",
        max_abs_diff(&strict_out, &fm_out)
    );
}

#[test]
fn fractional_part_float_to_int_eliminates_saturating_casts_and_matches_o0() {
    let source = r#"
ins 1
sample:
  xc = 1073741824.0 * (in1 - round(in1))
  fl = floor(xc)
  a = i32(fl)
  b = i32(16777216.0 * (xc - fl))
  out1 = f32((a & 1023) + (b & 1023)) * 0.0005
"#;
    let (_, mir) = source_program(source, 256);
    for fast_math in [false, true] {
        let ir =
            lower_mir_to_llvm_ir_with_options(&mir, compile_opts(TargetOptLevel::O3, fast_math))
                .expect("fractional fptosi IR");
        assert!(
            !ir.contains("fptosi.sat"),
            "fractional-part float-to-int (fast_math={fast_math}) should lower without fptosi.sat:\n{ir}"
        );
    }
    let mut blk = test_signal(256, 1).pop().expect("signal block");
    blk[0] = f32::NAN;
    blk[1] = f32::INFINITY;
    blk[2] = f32::NEG_INFINITY;
    blk[3] = -0.5;
    blk[4] = 0.5;
    blk[5] = -1.0e-8;
    let blocks = vec![blk];
    let strict_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        None,
    );
    let ref_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        None,
    );
    assert_eq!(strict_out, ref_out);
}

#[test]
fn monotone_ftz_recurrence_decoupling_is_bit_exact_and_breaks_feedback_cycle() {
    let source = r#"
ins 1
params:
  gain = 0.5 {0.0, 1.0}
init:
  s = pow(0.999, 44100.0 / SR)
  e = 0.0000000000000000000000000000000000000125
  gE = 0.0
  gXp = 0.0
sample:
  e = e * s
  if abs(e) <= 0.000000000000000000000000000000000000011754944:
    e = 0.0
  gE = s * (gE + (gXp - gain))
  gXp = gain
  out1 = in1 * (gain + gE) + e * 100000000000000000000000000000000000000.0
"#;
    let blocks = test_signal(256, 4);
    let overrides = [
        (1, 0.25_f32.to_le_bytes().to_vec()),
        (2, 0.75_f32.to_le_bytes().to_vec()),
        (3, 0.40_f32.to_le_bytes().to_vec()),
    ];
    let strict_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        Some(&overrides),
    );
    let ref_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        Some(&overrides),
    );
    assert_eq!(strict_out, ref_out);
    let fm_out = run_mono_blocks(
        source,
        256,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        Some(&overrides),
    );
    assert!(
        max_abs_diff(&ref_out, &fm_out) < 1e-5,
        "ftz decouple fm diff = {}",
        max_abs_diff(&ref_out, &fm_out)
    );
}

#[test]
fn error_smoother_fast_math_peeled_loop_settles_without_limit_cycle() {
    let source = r#"
ins 1
params:
  freq = 0.1 {0.0, 1.0}
  duty = 0.5 {0.0, 1.0}
init:
  sp = 1.0 - 44.1 / SR
  c1 = TWO_PI / SR
  nE = 0.0
  nXp = 0.0
  dE = 0.0
  dXp = 0.0
  s1 = 0.0
block:
  dutyC = 1.0 - duty
sample:
  nE = sp * ((nXp - freq) + nE)
  nXp = freq
  nf = freq + nE
  g = tan(c1 * pow(10.0, 1.0 + 3.0 * nf))
  dE = 0.99 * ((dXp - duty) + dE)
  dXp = duty
  dc = dutyC - dE
  s1 = s1 * 0.5 + (in1 + g * 0.001 + dc) * 0.5
  out1 = s1
"#;
    let (_, mir) = source_program(source, 512);
    let n_e_idx = mir
        .state
        .iter()
        .position(|s| s.name == "nE")
        .expect("nE state slot");
    let d_e_idx = mir
        .state
        .iter()
        .position(|s| s.name == "dE")
        .expect("dE state slot");
    let ir = lower_mir_to_llvm_ir_with_options(&mir, compile_opts(TargetOptLevel::O3, true))
        .expect("error smoother fm IR");
    let native = lower_mir_and_jit_with_options(mir, compile_opts(TargetOptLevel::O3, true))
        .expect("error smoother fm JIT");
    let params = native.default_param_bytes();
    let mut state = native.initialize_state(&params).expect("state init");
    let inp = vec![0.0_f32; 512];
    let mut out = vec![0.0_f32; 512];
    let inputs = [inp.as_ptr().cast::<u8>()];
    let outputs = [out.as_mut_ptr().cast::<u8>()];
    let buffers: [*mut u8; 0] = [];
    let metadata_i32: [i32; 0] = [];
    let metadata_f32: [f32; 0] = [];
    for _ in 0..80 {
        native
            .test_process_checked(
                &mut state,
                &params,
                0,
                512,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &inputs,
                &outputs,
                &buffers,
                &metadata_i32,
                &metadata_i32,
                &metadata_f32,
            )
            .expect("process");
    }
    // Check that the error states settled to exact 0.0 (not trapped in -2 ULP limit cycle).
    let n_e_off = native.state_byte_offsets()[n_e_idx];
    let d_e_off = native.state_byte_offsets()[d_e_idx];
    let n_e = f32::from_ne_bytes(
        state.bytes()[n_e_off..n_e_off + 4]
            .try_into()
            .expect("nE bytes"),
    );
    let d_e = f32::from_ne_bytes(
        state.bytes()[d_e_off..d_e_off + 4]
            .try_into()
            .expect("dE bytes"),
    );
    assert_eq!(n_e, 0.0, "nE failed to settle (got {n_e:e}):\n{ir}");
    assert_eq!(d_e, 0.0, "dE failed to settle (got {d_e:e}):\n{ir}");
}

#[test]
fn cascade_wavefront_handles_tapped_stage_and_same_base_feedback() {
    let tapped = r#"
ins 1
struct Biquad:
  z1 = 0.0
  z2 = 0.0
  def tick(self, x: f32, b0: f32, na1: f32, na2: f32) -> f32:
    w = b0 * x + (na1 * self.z1 + na2 * self.z2)
    y = (w + self.z2) + 2.0 * self.z1
    self.z2 = self.z1
    self.z1 = w
    return y
init:
  s0 = Biquad()
  s1 = Biquad()
  s2 = Biquad()
  s3 = Biquad()
  s4 = Biquad()
  s5 = Biquad()
  s6 = Biquad()
  s7 = Biquad()
sample:
  x = s0.tick(in1, 0.06, 0.35, -0.12)
  x = s1.tick(x,   0.07, 0.34, -0.13)
  x = s2.tick(x,   0.08, 0.33, -0.14)
  tap3 = s3.tick(x, 0.09, 0.32, -0.15)
  x = s4.tick(tap3, 0.10, 0.31, -0.16)
  x = s5.tick(x,   0.11, 0.30, -0.17)
  x = s6.tick(x,   0.12, 0.29, -0.18)
  x = s7.tick(x,   0.13, 0.28, -0.19)
  out1 = x + 0.25 * tap3
"#;
    let feedback_buf = r#"
ins 1
struct Biquad:
  z1 = 0.0
  z2 = 0.0
  def tick(self, x: f32, b0: f32, na1: f32, na2: f32) -> f32:
    w = b0 * x + (na1 * self.z1 + na2 * self.z2)
    y = (w + self.z2) + 2.0 * self.z1
    self.z2 = self.z1
    self.z1 = w
    return y
init:
  buf: f32[256]
  for i in 0..256:
    buf[i] = f32(i) * 0.001
  s0 = Biquad()
  s1 = Biquad()
  s2 = Biquad()
  s3 = Biquad()
  s4 = Biquad()
  s5 = Biquad()
  s6 = Biquad()
  s7 = Biquad()
block:
  for i in 0..256:
    x = buf[i]
    x = s0.tick(x, 0.06, 0.35, -0.12)
    x = s1.tick(x, 0.07, 0.34, -0.13)
    x = s2.tick(x, 0.08, 0.33, -0.14)
    x = s3.tick(x, 0.09, 0.32, -0.15)
    x = s4.tick(x, 0.10, 0.31, -0.16)
    x = s5.tick(x, 0.11, 0.30, -0.17)
    x = s6.tick(x, 0.12, 0.29, -0.18)
    x = s7.tick(x, 0.13, 0.28, -0.19)
    buf[(i + 1) & 255] = x
  sample:
    out1 = buf[0] + 0.0 * in1
"#;
    let blocks = test_signal(256, 2);
    for (name, src) in [("tapped", tapped), ("feedback_buf", feedback_buf)] {
        let ref_out = run_mono_blocks(
            src,
            256,
            &blocks,
            compile_opts(TargetOptLevel::O0, false),
            None,
        );
        let strict_out = run_mono_blocks(
            src,
            256,
            &blocks,
            compile_opts(TargetOptLevel::O3, false),
            None,
        );
        let fm_out = run_mono_blocks(
            src,
            256,
            &blocks,
            compile_opts(TargetOptLevel::O3, true),
            None,
        );
        assert!(
            max_abs_diff(&ref_out, &strict_out) < 1e-5,
            "{name} strict diff = {}",
            max_abs_diff(&ref_out, &strict_out)
        );
        assert!(
            max_abs_diff(&ref_out, &fm_out) < 1e-4,
            "{name} fm diff = {}",
            max_abs_diff(&ref_out, &fm_out)
        );
    }
}

#[test]
fn phasor_optimizations_handle_negative_inc_out_of_range_init_and_shared_floor() {
    let neg_inc_and_zero_period = r#"
ins 1
params:
  inc = -0.1 {-1.0, 2.0}
  per = 1.0 {0.0, 4.0}
init:
  ph = 0.5
sample:
  s = ph + inc
  if s >= per:
    s = s - per
  ph = s
  out1 = ph + 0.0 * in1
"#;
    let init_outside_unit = r#"
ins 1
init:
  ph = 1.5
sample:
  y = ph
  s = ph + 0.125
  ph = s - floor(s)
  out1 = y + 0.0 * in1
"#;
    let shared_floor = r#"
ins 1
init:
  ph = 0.0
  wraps = 0.0
sample:
  s = ph + 0.3
  fl = floor(s)
  ph = s - fl
  wraps = wraps + fl
  out1 = ph + wraps * 0.01 + 0.0 * in1
"#;
    let blocks = test_signal(64, 2);
    for (name, src) in [
        ("neg_inc", neg_inc_and_zero_period),
        ("init_outside_unit", init_outside_unit),
        ("shared_floor", shared_floor),
    ] {
        let ref_out = run_mono_blocks(
            src,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O0, false),
            None,
        );
        let strict_out = run_mono_blocks(
            src,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O3, false),
            None,
        );
        let fm_out = run_mono_blocks(
            src,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O3, true),
            None,
        );
        assert!(
            max_abs_diff(&ref_out, &strict_out) < 1e-5,
            "{name} strict diff = {}",
            max_abs_diff(&ref_out, &strict_out)
        );
        assert!(
            max_abs_diff(&ref_out, &fm_out) < 1e-4,
            "{name} fm diff = {}",
            max_abs_diff(&ref_out, &fm_out)
        );
    }
}

#[test]
fn delay_decouple_and_loop_distribute_handle_partial_audio_overlap() {
    let fir_ring = r#"
ins 1
init:
  h: f32[8]
  w = 0 {8, wrap}
sample:
  h[w] = in1
  y = 0.4 * h[w] + 0.3 * h[(w - 1) & 7] + 0.2 * h[(w - 2) & 7] + 0.1 * h[(w - 3) & 7]
  w += 1
  out1 = y
"#;
    let dynamic_ring = r#"
ins 1
params:
  tap = 16.0 {2.0, 100.0}
init:
  h: f32[256]
  w = 0 {256, wrap}
block:
  k = i32(tap)
  sample:
    h[w] = in1
    out1 = h[(w - k) & 255]
    w += 1
"#;
    for (name, src) in [("fir_ring", fir_ring), ("dynamic_ring", dynamic_ring)] {
        let (_, mir) = source_program(src, 128);
        for fast_math in [false, true] {
            let ref_native = lower_mir_and_jit_with_options(
                mir.clone(),
                compile_opts(TargetOptLevel::O0, false),
            )
            .expect("O0 jit");
            let opt_native = lower_mir_and_jit_with_options(
                mir.clone(),
                compile_opts(TargetOptLevel::O3, fast_math),
            )
            .expect("O3 jit");
            let params = ref_native.default_param_bytes();
            let mut ref_state = ref_native.initialize_state(&params).expect("init ref");
            let mut opt_state = opt_native.initialize_state(&params).expect("init opt");
            let mut ref_arena: Vec<f32> = (0..140).map(|i| (i as f32) * 0.01 + 0.1).collect();
            let mut opt_arena = ref_arena.clone();
            let buffers: [*mut u8; 0] = [];
            let m32: [i32; 0] = [];
            let mf32: [f32; 0] = [];
            // Partial overlap: `out1 = in1 + 1` sample!
            for (native, state, arena) in [
                (&ref_native, &mut ref_state, &mut ref_arena),
                (&opt_native, &mut opt_state, &mut opt_arena),
            ] {
                let base = arena.as_mut_ptr();
                let ins = [base.cast::<u8>() as *const u8];
                let outs = [unsafe { base.add(1).cast::<u8>() }];
                native
                    .test_process_checked(
                        state,
                        &params,
                        0,
                        128,
                        onda_mir::PROCESSOR_FULL_BLOCK as u32,
                        &ins,
                        &outs,
                        &buffers,
                        &m32,
                        &m32,
                        &mf32,
                    )
                    .expect("process partial overlap");
            }
            assert!(
                max_abs_diff(&ref_arena, &opt_arena) < 1e-5,
                "{name} (fast_math={fast_math}) partial-overlap diff = {}",
                max_abs_diff(&ref_arena, &opt_arena)
            );
        }
    }
}

#[test]
fn ftz_recurrence_with_direct_mul_observer_and_strict_pow_match_o0() {
    let ftz_observer = r#"
ins 1
init:
  e = 0.00000000000001
sample:
  mul = e * 0.5
  clamped = mul
  if abs(mul) <= 0.000000000000001:
    clamped = 0.0
  e = clamped
  out1 = mul * 1000000000000000.0 + 0.0 * in1
"#;
    let blocks = test_signal(64, 2);
    let ref_out = run_mono_blocks(
        ftz_observer,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        None,
    );
    let strict_out = run_mono_blocks(
        ftz_observer,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        None,
    );
    let fm_out = run_mono_blocks(
        ftz_observer,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        None,
    );
    assert_eq!(ref_out, strict_out, "strict FTZ observer must match O0");
    assert_eq!(ref_out, fm_out, "fast-math FTZ observer must match O0");

    // Under `--strict-math`, `pow(1e-19, -2.0)` must not prematurely underflow `x*x`
    // to 0.0 under FTZ and produce `+Inf`.
    let strict_pow = r#"
ins 1
sample:
  out1 = pow(in1, -2.0)
"#;
    let pow_blocks = vec![vec![1.0e-19_f32; 64]];
    let pow_ref = run_mono_blocks(
        strict_pow,
        64,
        &pow_blocks,
        compile_opts(TargetOptLevel::O0, false),
        None,
    );
    let pow_strict = run_mono_blocks(
        strict_pow,
        64,
        &pow_blocks,
        compile_opts(TargetOptLevel::O3, false),
        None,
    );
    assert_eq!(
        pow_ref, pow_strict,
        "strict pow(1e-19, -2.0) must match O0 without double-rounding/FTZ divergence"
    );
}

#[test]
fn bounded_fptosi_respects_f32_rounding_overflow_and_fptrunc() {
    // 1. `f32` rounding overflow: `2_147_483_520.0f32 + 64.0f32` rounds to `2^31`,
    //    and `2^31 - 64.0f32` stays `2^31` via round-to-even. Must saturate to `i32::MAX`,
    //    never emit bare `fptosi` UB (`i32::MIN`).
    let round_overflow_src = r#"
ins 1
sample:
  x = max(0.0, min(2147483520.0, in1))
  y = x + 64.0
  z = y - 64.0
  out1 = f32(i32(z))
"#;
    // 2. `f32` overflow to `+Inf * 0.0 = NaN`: `3e38 + 3e38` overflows `f32` to `+Inf`
    //    even though `6e38` is finite in `f64`. Must return `0.0`, never `fptosi(NaN)` UB.
    let inf_nan_src = r#"
ins 1
sample:
  a = max(0.0, min(300000000000000000000000000000000000000.0, in1))
  b = max(0.0, min(300000000000000000000000000000000000000.0, in1))
  z = (a + b) * 0.0
  out1 = f32(i32(z))
"#;
    // 3. `f64 -> f32` `fptrunc` rounding upward to `2^31`: `2_147_483_584.0f64` fits in
    //    `i32` as `f64`, but `f32(2_147_483_584.0f64) == 2_147_483_648.0f32` overflows `i32`.
    let fptrunc_src = r#"
ins 1
sample:
  d = max(f64(0.0), min(f64(2147483584.0), f64(in1)))
  out1 = f32(i32(f32(d)))
"#;

    let mut blk = vec![0.0_f32; 64];
    blk[0] = 2_147_483_520.0;
    blk[1] = 2_147_483_648.0;
    blk[2] = 3.0e38;
    blk[3] = f32::INFINITY;
    blk[4] = f32::NAN;
    blk[5] = -10.0;
    let blocks = vec![blk];

    for (name, src) in [
        ("f32_round_overflow", round_overflow_src),
        ("f32_inf_nan", inf_nan_src),
        ("fptrunc_overflow", fptrunc_src),
    ] {
        let ref_out = run_mono_blocks(
            src,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O0, false),
            None,
        );
        let strict_out = run_mono_blocks(
            src,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O3, false),
            None,
        );
        assert_eq!(ref_out, strict_out, "{name} strict O3 diverged from O0");
    }
}

#[test]
fn pure_history_ring_read_before_write_lag_zero_matches_o0() {
    // Reading `h[w]` BEFORE storing `h[w] = in1` accesses the 8-sample-old value
    // (lag 8), NOT lag 0. `linearize_pure_history_ring` must not miscompile it.
    let source = r#"
ins 1
init:
  h: f32[8]
  w = 0 {8, wrap}
sample:
  y = 0.5 * h[w] + 0.5 * h[(w - 1) & 7]
  h[w] = in1
  w += 1
  out1 = y
"#;
    let blocks = test_signal(128, 4);
    let ref_out = run_mono_blocks(
        source,
        128,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        None,
    );
    let strict_out = run_mono_blocks(
        source,
        128,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        None,
    );
    let fm_out = run_mono_blocks(
        source,
        128,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        None,
    );
    assert!(
        max_abs_diff(&ref_out, &strict_out) < 1e-6,
        "read-before-write ring strict diff = {}",
        max_abs_diff(&ref_out, &strict_out)
    );
    assert!(
        max_abs_diff(&ref_out, &fm_out) < 1e-5,
        "read-before-write ring fm diff = {}",
        max_abs_diff(&ref_out, &fm_out)
    );
}

#[test]
fn delay_decouple_and_loop_distribute_preserve_local_alloca_writes() {
    // 1. Decoupled delay line (`M = 256`) with a loop-carried local stack array `tmp[4]`.
    let delay_with_local_alloca = r#"
ins 1
init:
  d: f32[256]
  w = 0 {256, wrap}
block:
  tmp: f32[4]
  sample:
    y = d[(w - 100) & 255]
    prev = tmp[(w - 1) & 3]
    cur = 0.5 * prev + 0.5 * (in1 + 0.3 * y)
    tmp[w & 3] = cur
    d[w] = in1 + 0.25 * y
    w += 1
    out1 = cur
"#;
    // 2. Sample loop with cyclic state + write-only local stack array `tmp[4]` written
    //    with a non-injective masked index `i & 3` and read after the loop.
    let distribute_with_masked_alloca = r#"
ins 1
init:
  acc = 0.0
block:
  tmp: f32[4]
  for i in 0..128:
    x = f32(i) * 0.01
    acc = acc * 0.9 + x
    tmp[i & 3] = sin(x) + acc
  last = tmp[0] + tmp[1] + tmp[2] + tmp[3]
  sample:
    out1 = in1 * 0.1 + last
"#;
    let blocks = test_signal(128, 3);
    for (name, src) in [
        ("delay_with_local_alloca", delay_with_local_alloca),
        (
            "distribute_with_masked_alloca",
            distribute_with_masked_alloca,
        ),
    ] {
        let ref_out = run_mono_blocks(
            src,
            128,
            &blocks,
            compile_opts(TargetOptLevel::O0, false),
            None,
        );
        let strict_out = run_mono_blocks(
            src,
            128,
            &blocks,
            compile_opts(TargetOptLevel::O3, false),
            None,
        );
        let fm_out = run_mono_blocks(
            src,
            128,
            &blocks,
            compile_opts(TargetOptLevel::O3, true),
            None,
        );
        assert!(
            max_abs_diff(&ref_out, &strict_out) < 1e-5,
            "{name} strict diff = {}",
            max_abs_diff(&ref_out, &strict_out)
        );
        assert!(
            max_abs_diff(&ref_out, &fm_out) < 1e-4,
            "{name} fm diff = {}",
            max_abs_diff(&ref_out, &fm_out)
        );
    }
}

#[test]
fn fast_affine_phasor_wraps_exact_multiples_of_non_pow2_period() {
    // At sample 48, `ph` advances `48 + 1 = 49 == period`, where `49.0 * (1.0 / 49.0) < 1.0`
    // in IEEE-754 `f64`. The affine phasor transform must still wrap `49.0 -> 0.0` (never `49.0`).
    let source = r#"
ins 1
init:
  ph = 0.0
sample:
  s = ph + 1.0
  if s >= 49.0:
    s = s - 49.0
  ph = s
  out1 = ph + 0.0 * in1
"#;
    let blocks = test_signal(128, 2);
    let ref_out = run_mono_blocks(
        source,
        128,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        None,
    );
    let fm_out = run_mono_blocks(
        source,
        128,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        None,
    );
    for (i, (&r, &f)) in ref_out.iter().zip(fm_out.iter()).enumerate() {
        assert!(
            (0.0..49.0).contains(&f),
            "phasor sample {i} out of [0, 49): got {f} (ref {r})"
        );
        assert!(
            (r - f).abs() < 1e-4,
            "phasor mismatch at sample {i}: ref={r} fm={f}"
        );
    }
}

#[test]
fn settled_loop_preserves_signed_zero_oscillation_for_neg_zero_and_fma() {
    // Constant `-0.0` multiplier, runtime `-0.0` multiplier, runtime `-0.0 - x`,
    // and `fma(x, -1.0, -0.0)` all alternate `+0.0 <-> -0.0` every sample.
    // Observe the sign bit of `x` via `1.0 / x` (`+Inf` vs `-Inf`) clamped to `[-1, 1]`.
    let neg_zero_mul = r#"
ins 1
params:
  factor = -0.0 {-1.0, 1.0}
init:
  x = 0.0
sample:
  x = factor * x
  s = max(-1.0, min(1.0, 1.0 / x))
  out1 = s + 0.0 * in1
"#;
    let neg_zero_sub = r#"
ins 1
params:
  base = -0.0 {-1.0, 1.0}
init:
  x = 0.0
sample:
  x = base - x
  s = max(-1.0, min(1.0, 1.0 / x))
  out1 = s + 0.0 * in1
"#;
    let blocks = vec![vec![0.0_f32; 64]];
    for (name, src) in [
        ("neg_zero_mul", neg_zero_mul),
        ("neg_zero_sub", neg_zero_sub),
    ] {
        let neg_zero_param = (-0.0_f32).to_ne_bytes().to_vec();
        let overrides = [(0usize, neg_zero_param)];
        let ref_out = run_mono_blocks(
            src,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O0, false),
            Some(&overrides),
        );
        let strict_out = run_mono_blocks(
            src,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O3, false),
            Some(&overrides),
        );
        assert_eq!(
            ref_out, strict_out,
            "{name}: strict O3 must preserve +0.0/-0.0 oscillation"
        );
    }
}

#[test]
fn cascade_wavefront_inside_conditional_loop_verifies_and_matches_o0() {
    let source = r#"
ins 1
params:
  gate = 1.0 {0.0, 1.0}
struct Biquad:
  z1 = 0.0
  z2 = 0.0
  def tick(self, x: f32, b0: f32, na1: f32, na2: f32) -> f32:
    w = b0 * x + (na1 * self.z1 + na2 * self.z2)
    y = (w + self.z2) + 2.0 * self.z1
    self.z2 = self.z1
    self.z1 = w
    return y
init:
  buf: f32[128]
  for i in 0..128:
    buf[i] = f32(i) * 0.005
  s0 = Biquad()
  s1 = Biquad()
  s2 = Biquad()
  s3 = Biquad()
  s4 = Biquad()
  s5 = Biquad()
  s6 = Biquad()
  s7 = Biquad()
block:
  acc = 0.0
  if gate > 0.5:
    for i in 0..128:
      x = buf[i]
      x = s0.tick(x, 0.06, 0.35, -0.12)
      x = s1.tick(x, 0.07, 0.34, -0.13)
      x = s2.tick(x, 0.08, 0.33, -0.14)
      x = s3.tick(x, 0.09, 0.32, -0.15)
      x = s4.tick(x, 0.10, 0.31, -0.16)
      x = s5.tick(x, 0.11, 0.30, -0.17)
      x = s6.tick(x, 0.12, 0.29, -0.18)
      x = s7.tick(x, 0.13, 0.28, -0.19)
      buf[i] = x
      acc = x
  sample:
    out1 = acc + 0.0 * in1
"#;
    let blocks = test_signal(128, 3);
    let overrides = [(1usize, 0.0_f32.to_ne_bytes().to_vec())];
    let ref_out = run_mono_blocks(
        source,
        128,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        Some(&overrides),
    );
    let strict_out = run_mono_blocks(
        source,
        128,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        Some(&overrides),
    );
    let fm_out = run_mono_blocks(
        source,
        128,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        Some(&overrides),
    );
    assert!(
        max_abs_diff(&ref_out, &strict_out) < 1e-5,
        "conditional cascade strict diff = {}",
        max_abs_diff(&ref_out, &strict_out)
    );
    assert!(
        max_abs_diff(&ref_out, &fm_out) < 1e-4,
        "conditional cascade fm diff = {}",
        max_abs_diff(&ref_out, &fm_out)
    );
}

#[test]
fn settled_loop_fast_math_zero_guard_and_scaled_error_smoother_zero_scale() {
    // 1. Runtime factor = 0.0 under `--fast-math` must not trigger `fdiv ninf 1.0, 0.0` poison.
    let zero_factor = r#"
ins 1
params:
  factor = 0.0 {-1.0, 1.0}
init:
  x = 0.0
sample:
  x = factor * x
  g = cos(x)
  out1 = in1 * g
"#;
    let blocks = test_signal(64, 3);
    let zero_param = 0.0_f32.to_ne_bytes().to_vec();
    let zero_overrides = [(0usize, zero_param)];
    let ref_z = run_mono_blocks(
        zero_factor,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        Some(&zero_overrides),
    );
    let fm_z = run_mono_blocks(
        zero_factor,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        Some(&zero_overrides),
    );
    assert!(
        max_abs_diff(&ref_z, &fm_z) < 1e-5,
        "zero-factor fast-math settled loop diff = {}",
        max_abs_diff(&ref_z, &fm_z)
    );

    // 2. Scaled error smoother (`depth * e + base`): when `depth == 0.0` on block 0
    //    while `e` is unsettled, `e` must NOT be wiped to `0.0` for block 1 when `depth == 1.0`.
    let scaled_err = r#"
ins 1
params:
  target = 1.0 {0.0, 2.0}
  depth = 0.0 {0.0, 2.0}
init:
  xp = 0.0
  e = 0.0
sample:
  e = 0.999 * ((xp - target) + e)
  xp = target
  v = target + depth * e
  g = cos(v)
  out1 = (in1 + 0.25) * g
"#;
    let mut blk0_params = Vec::new();
    blk0_params.extend_from_slice(&1.0_f32.to_ne_bytes());
    blk0_params.extend_from_slice(&0.0_f32.to_ne_bytes());
    let mut blk1_params = Vec::new();
    blk1_params.extend_from_slice(&1.0_f32.to_ne_bytes());
    blk1_params.extend_from_slice(&1.0_f32.to_ne_bytes());
    let overrides = [(0usize, blk0_params), (1usize, blk1_params)];
    let ref_s = run_mono_blocks(
        scaled_err,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        Some(&overrides),
    );
    let strict_s = run_mono_blocks(
        scaled_err,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        Some(&overrides),
    );
    let fm_s = run_mono_blocks(
        scaled_err,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        Some(&overrides),
    );
    assert!(
        max_abs_diff(&ref_s, &strict_s) < 1e-5,
        "scale=0 error smoother strict diff = {}",
        max_abs_diff(&ref_s, &strict_s)
    );
    assert!(
        max_abs_diff(&ref_s, &fm_s) < 1e-4,
        "scale=0 error smoother fm diff = {}",
        max_abs_diff(&ref_s, &fm_s)
    );
}

#[test]
fn recurrence_reassoc_duplicate_fmul_and_delay_decouple_unmatched_state_array() {
    // 1. Duplicate `fmul` leaves in a `reassoc` sum must not cause UAF during erasure.
    let dup_fmul = r#"
ins 1
params:
  c = 0.25 {0.0, 0.4}
init:
  y = 0.0
sample:
  t = c * y
  y = t + t + in1 * 0.1
  out1 = y
"#;
    let blocks = test_signal(128, 3);
    let ref_d = run_mono_blocks(
        dup_fmul,
        128,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        None,
    );
    let fm_d = run_mono_blocks(
        dup_fmul,
        128,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        None,
    );
    assert!(
        max_abs_diff(&ref_d, &fm_d) < 1e-4,
        "duplicate fmul reassoc diff = {}",
        max_abs_diff(&ref_d, &fm_d)
    );

    // 2. Matched delay line alongside an unmatched state array with loop-carried
    //    writes (and an `i64` wrapping write index): must not mark inner loop parallel.
    let mixed_arrays = r#"
ins 1
init:
  d: f32[128]
  w: i64 = 0
  hist: f32[128]
  k = 0
sample:
  prev = d[i32(w)]
  d[i32(w)] = in1 + 0.25 * prev
  w = (w + 1) & 127
  idx = k & 127
  prev_h = hist[(idx - 1) & 127]
  cur_h = prev_h * 0.5 + prev
  hist[idx] = cur_h
  k = (k + 1) & 127
  out1 = cur_h
"#;
    let ref_m = run_mono_blocks(
        mixed_arrays,
        128,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        None,
    );
    let strict_m = run_mono_blocks(
        mixed_arrays,
        128,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        None,
    );
    let fm_m = run_mono_blocks(
        mixed_arrays,
        128,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        None,
    );
    assert!(
        max_abs_diff(&ref_m, &strict_m) < 1e-5,
        "unmatched state array strict diff = {}",
        max_abs_diff(&ref_m, &strict_m)
    );
    assert!(
        max_abs_diff(&ref_m, &fm_m) < 1e-4,
        "unmatched state array fm diff = {}",
        max_abs_diff(&ref_m, &fm_m)
    );
}

#[test]
fn bounded_fptosi_minnum_nan_and_sse2_fast_affine_phasor() {
    // 1. `minnum(out_of_range, NaN)` returns `out_of_range` and must stay saturating.
    let minnum_nan = r#"
ins 1
params:
  zero = 0.0 {0.0, 1.0}
sample:
  nan_v = zero / zero
  clamped_nan = min(nan_v, 100.0)
  big = in1 * 1000000000000.0 + 1000000000000.0
  m = min(big, clamped_nan)
  out1 = f32(i32(m) & 255)
"#;
    let blocks = test_signal(64, 2);
    let ref_n = run_mono_blocks(
        minnum_nan,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        None,
    );
    let strict_n = run_mono_blocks(
        minnum_nan,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        None,
    );
    assert_eq!(ref_n, strict_n, "minnum with NaN operand must match O0");

    // 2. Non-FMA x86-64 SSE2 with a `--fast-math` affine phasor must not emit `llvm.fma.f64`.
    let phasor_src = r#"
ins 1
params:
  freq = 440.0 {20.0, 2000.0}
init:
  ph = 0.0
block:
  inc = freq / SR
sample:
  ph = (ph + inc) % 1.0
  out1 = sin(ph * TWO_PI) + 0.0 * in1
"#;
    let (_, mir) = source_program(phasor_src, 256);
    let mut x86_sse2 = crate::TargetConfig::for_triple("x86_64-unknown-linux-gnu");
    x86_sse2.cpu = crate::TargetCpu::Explicit("x86-64".to_owned());
    x86_sse2.features = Some("-fma,-avx,-avx2".to_owned());
    let ir = lower_mir_to_target_llvm_ir(
        &mir,
        &MirTargetOptions {
            fast_math: true,
            math: crate::FloatMathPolicy {
                reassociate: true,
                contract: true,
                no_signed_zeros: true,
            },
            target: x86_sse2,
        },
    )
    .expect("SSE2 fast-affine phasor IR");
    assert!(
        !ir.contains("llvm.fma.") && !ir.contains("@fma(") && !ir.contains("@fmaf("),
        "baseline x86-64 SSE2 fast-affine phasor must not emit FMA intrinsics or libcalls:\n{ir}"
    );
}

#[test]
fn error_smoother_strict_math_preserves_state_and_fast_math_guards_tiny_scale() {
    // 1. Under strict math (`O3`, `fast_math = false`), `(xp + e) - target` with
    //    `pole = 1.0` and `xp == target` must NOT falsely settle or snap `e` to `0.0`:
    //    both outputs and persistent state bytes must be bit-identical to `O0`.
    let strict_err = r#"
ins 1
params:
  target = 100.0 {0.0, 200.0}
init:
  xp = 100.0
  e = 0.00001
sample:
  e = 1.0 * ((xp + e) - target)
  xp = target
  v = target + e
  out1 = cos(v) + 0.0 * in1
"#;
    let (_, mir_strict) = source_program(strict_err, 64);
    let e_slot = mir_strict
        .state
        .iter()
        .position(|s| s.name == "e")
        .expect("e state slot");
    let jit_o0 =
        lower_mir_and_jit_with_options(mir_strict.clone(), compile_opts(TargetOptLevel::O0, false))
            .expect("O0 JIT");
    let jit_o3 =
        lower_mir_and_jit_with_options(mir_strict, compile_opts(TargetOptLevel::O3, false))
            .expect("O3 strict JIT");
    let params = jit_o0.default_param_bytes();
    let mut st0 = jit_o0.initialize_state(&params).expect("init O0");
    let mut st3 = jit_o3.initialize_state(&params).expect("init O3");
    let inp = vec![0.25_f32; 64];
    let mut out0 = vec![0.0_f32; 64];
    let mut out3 = vec![0.0_f32; 64];
    let inputs = [inp.as_ptr().cast::<u8>()];
    let buffers: [*mut u8; 0] = [];
    let meta_i32: [i32; 0] = [];
    let meta_f32: [f32; 0] = [];
    for _ in 0..4 {
        let o0 = [out0.as_mut_ptr().cast::<u8>()];
        let o3 = [out3.as_mut_ptr().cast::<u8>()];
        jit_o0
            .test_process_checked(
                &mut st0,
                &params,
                0,
                64,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &inputs,
                &o0,
                &buffers,
                &meta_i32,
                &meta_i32,
                &meta_f32,
            )
            .expect("O0 process");
        jit_o3
            .test_process_checked(
                &mut st3,
                &params,
                0,
                64,
                onda_mir::PROCESSOR_FULL_BLOCK as u32,
                &inputs,
                &o3,
                &buffers,
                &meta_i32,
                &meta_i32,
                &meta_f32,
            )
            .expect("O3 strict process");
        assert_eq!(out0, out3, "strict O3 output must match O0 bit-for-bit");
    }
    let off0 = jit_o0.state_byte_offsets()[e_slot];
    let off3 = jit_o3.state_byte_offsets()[e_slot];
    let e0 = f32::from_ne_bytes(st0.bytes()[off0..off0 + 4].try_into().unwrap());
    let e3 = f32::from_ne_bytes(st3.bytes()[off3..off3 + 4].try_into().unwrap());
    assert_eq!(
        e0.to_bits(),
        e3.to_bits(),
        "strict O3 persistent state `e` must match O0 bit-for-bit (got O0={e0:e}, O3={e3:e})"
    );

    // 2. Under `--fast-math`, a tiny nonzero scale (`depth = 1e-30` on block 0)
    //    must NOT snap a large unsettled `e` to `0.0` before `depth = 1.0` on block 1.
    let tiny_scale = r#"
ins 1
params:
  target = 1.0 {0.0, 2.0}
  depth = 0.000000000000000000000000000001 {0.0, 2.0}
init:
  xp = 0.0
  e = 0.0
sample:
  e = 0.999 * ((xp - target) + e)
  xp = target
  v = target + depth * e
  g = cos(v)
  out1 = (in1 + 0.25) * g
"#;
    let blocks = test_signal(64, 3);
    let mut blk0_params = Vec::new();
    blk0_params.extend_from_slice(&1.0_f32.to_ne_bytes());
    blk0_params.extend_from_slice(&1e-30_f32.to_ne_bytes());
    let mut blk1_params = Vec::new();
    blk1_params.extend_from_slice(&1.0_f32.to_ne_bytes());
    blk1_params.extend_from_slice(&1.0_f32.to_ne_bytes());
    let overrides = [(0usize, blk0_params), (1usize, blk1_params)];
    let ref_s = run_mono_blocks(
        tiny_scale,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        Some(&overrides),
    );
    let fm_s = run_mono_blocks(
        tiny_scale,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        Some(&overrides),
    );
    assert!(
        max_abs_diff(&ref_s, &fm_s) < 1e-4,
        "tiny nonzero scale must not snap large error state to 0 (diff = {})",
        max_abs_diff(&ref_s, &fm_s)
    );
}

#[test]
fn pure_history_ring_with_widx_output_use_matches_o0() {
    // Pure history ring where `widx` is also observed by the audio output expression.
    // `linearize_pure_history_ring` must NOT drop the output store by tainting `widx` users.
    let source = r#"
ins 1
init:
  h: f32[32]
  w = 0 {32, wrap}
sample:
  h[w] = in1
  y = h[w] * 0.5 + h[(w - 1) & 31] * 0.25 + h[(w - 2) & 31] * 0.125 + f32(w) * 0.01
  w += 1
  out1 = y
"#;
    let blocks = test_signal(64, 3);
    let ref_out = run_mono_blocks(
        source,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        None,
    );
    let strict_out = run_mono_blocks(
        source,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        None,
    );
    let fm_out = run_mono_blocks(
        source,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        None,
    );
    assert_eq!(ref_out, strict_out, "strict O3 output must match O0");
    assert!(
        max_abs_diff(&ref_out, &fm_out) < 1e-5,
        "fast-math O3 output must match O0 (diff = {})",
        max_abs_diff(&ref_out, &fm_out)
    );
}

#[test]
fn delay_decouple_respects_constant_index_ring_reads() {
    // Regression: reading a constant element `buf[0]` alongside a wrapping ring
    // access (`buf[w] = in1; buf[(w - tap) & mask]` or fixed-ring `d = buf[w]; buf[w] = y`)
    // lowers `buf[0]` to a byte-offset state load that is not a 3-operand array GEP.
    // Neither `decouple_pure_history_ring_write` nor `decouple_delay_lines` may ignore it.
    let sources = [
        r#"
ins 1
init:
  buf: f32[256]
  w = 0 {256, wrap}
sample:
  a = buf[0]
  buf[w] = in1
  b = buf[(w - 10) & 255]
  w += 1
  out1 = a * 0.5 + b * 0.5
"#,
        r#"
ins 1
init:
  buf: f32[128]
  w = 0 {128, wrap}
sample:
  d = buf[w]
  buf[w] = in1 + 0.3 * d
  c0 = buf[0]
  w += 1
  out1 = d * 0.6 + c0 * 0.4
"#,
    ];
    let blocks = test_signal(128, 3);
    for (idx, source) in sources.iter().enumerate() {
        let ref_out = run_mono_blocks(
            source,
            128,
            &blocks,
            compile_opts(TargetOptLevel::O0, false),
            None,
        );
        let strict_out = run_mono_blocks(
            source,
            128,
            &blocks,
            compile_opts(TargetOptLevel::O3, false),
            None,
        );
        let fm_out = run_mono_blocks(
            source,
            128,
            &blocks,
            compile_opts(TargetOptLevel::O3, true),
            None,
        );
        assert_eq!(
            ref_out, strict_out,
            "case {idx}: strict O3 must match O0 when buf[0] aliases a delay ring"
        );
        assert!(
            max_abs_diff(&ref_out, &fm_out) < 1e-5,
            "case {idx}: fast-math O3 must match O0 (diff = {})",
            max_abs_diff(&ref_out, &fm_out)
        );
    }
}

#[test]
fn post_tested_loop_with_non_positive_bound_matches_o0() {
    // Regression: a post-tested loop (`loop { ...; i += 1; if i >= n { break; } }`)
    // runs 1 iteration when `n <= 0`. `match_canonical_iv` consumers must guard
    // `init < end` with matching signedness instead of computing `chunk_len = 0`
    // or wrapping negative `n` to a huge unsigned trip count.
    let source = r#"
ins 1
params:
  limit = 0 {-4, 16}
init:
  ph = 0.0
sample:
  acc = 0.0
  i = 0
  while true:
    ph = (ph + 0.01) - floor(ph + 0.01)
    acc = acc + sin(ph * 6.2831853 + in1)
    i = i + 1
    if i >= limit:
      break
  out1 = acc
"#;
    let blocks = test_signal(64, 2);
    for &limit in &[0_i32, -1_i32, -4_i32, 3_i32] {
        let overrides = [(0usize, limit.to_ne_bytes().to_vec())];
        let ref_out = run_mono_blocks(
            source,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O0, false),
            Some(&overrides),
        );
        let strict_out = run_mono_blocks(
            source,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O3, false),
            Some(&overrides),
        );
        let fm_out = run_mono_blocks(
            source,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O3, true),
            Some(&overrides),
        );
        assert!(
            max_abs_diff(&ref_out, &strict_out) < 1e-5,
            "limit={limit}: strict O3 must match O0 (diff = {})",
            max_abs_diff(&ref_out, &strict_out)
        );
        assert!(
            max_abs_diff(&ref_out, &fm_out) < 1e-4,
            "limit={limit}: fast-math O3 must match O0 (diff = {})",
            max_abs_diff(&ref_out, &fm_out)
        );
    }
}

#[test]
fn fast_affine_phasor_default_math_preserves_iter0_on_nonfinite_inc() {
    // Regression: `FloatMathMode::Default` sets `reassoc | contract | nsz` without
    // `nnan`/`ninf`. For unbounded `x - floor(x)` phasors with a constant `init`
    // in `[0, 1)` and a non-finite runtime `inc` (`±Inf` / `NaN`), iteration 0
    // consumes `init` directly and must not turn into `0.0 * ±Inf = NaN`.
    let source = r#"
ins 1
params:
  num = 1.0 {-1.0, 1.0}
  den = 1.0 {0.0, 1.0}
block:
  ph = 0.25
  inc = num / den
  sample:
    out1 = sin(ph * 6.2831853) + in1 * 0.0
    ph = (ph + inc) - floor(ph + inc)
"#;
    let blocks = test_signal(64, 1);
    for &(label, num, den) in &[
        ("+inf", 1.0_f32, 0.0_f32),
        ("-inf", -1.0_f32, 0.0_f32),
        ("nan", 0.0_f32, 0.0_f32),
    ] {
        let mut pbytes = Vec::with_capacity(8);
        pbytes.extend_from_slice(&num.to_ne_bytes());
        pbytes.extend_from_slice(&den.to_ne_bytes());
        let overrides = [(0usize, pbytes)];
        let ref_out = run_mono_blocks(
            source,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O0, false),
            Some(&overrides),
        );
        let default_o3 = run_mono_blocks(
            source,
            64,
            &blocks,
            MirCompileOptions::new(TargetOptLevel::O3, crate::FloatMathMode::Default),
            Some(&overrides),
        );
        assert!(
            ref_out[0].is_finite() && default_o3[0].is_finite(),
            "inc={label}: sample 0 must remain finite under default math (ref={}, o3={})",
            ref_out[0],
            default_o3[0]
        );
        assert!(
            (ref_out[0] - default_o3[0]).abs() < 1e-5,
            "inc={label}: sample 0 mismatch (ref={}, o3={})",
            ref_out[0],
            default_o3[0]
        );
        assert!(
            ref_out[1..].iter().all(|v| v.is_nan()) && default_o3[1..].iter().all(|v| v.is_nan()),
            "inc={label}: samples 1.. should be NaN in both O0 and default O3"
        );
    }
}

#[test]
fn mixed_width_overlapping_audio_buffers_match_o0() {
    // Regression: when `in1` is `f32` (4 B) and `out1` is `f64` (8 B), pointers
    // advance at different strides so a fixed window-sized distance guard (or
    // skipping the guard on `in_base == out_base`) allows mid-loop overlap in
    // `cascade_wavefront`, `delay_decouple::decouple_delay_lines`, and
    // `delay_decouple::linearize_pure_history_ring`.
    let cascade_src = r#"
ins 1
outs<f64> 1
init:
  s0 = 0.0
  s1 = 0.0
  s2 = 0.0
  s3 = 0.0
  s4 = 0.0
  s5 = 0.0
  s6 = 0.0
  s7 = 0.0
sample:
  x = in1
  s0 = 0.5 * x + 0.5 * s0
  s1 = 0.5 * s0 + 0.5 * s1
  s2 = 0.5 * s1 + 0.5 * s2
  s3 = 0.5 * s2 + 0.5 * s3
  s4 = 0.5 * s3 + 0.5 * s4
  s5 = 0.5 * s4 + 0.5 * s5
  s6 = 0.5 * s5 + 0.5 * s6
  s7 = 0.5 * s6 + 0.5 * s7
  out1 = f64(s7)
"#;
    let delay_src = r#"
ins 1
outs<f64> 1
init:
  d: f32[256]
  w = 0 {256, wrap}
sample:
  y = d[w]
  d[w] = in1 + 0.25 * y
  w += 1
  out1 = f64(y + 0.5 * in1)
"#;
    let fir_src = r#"
ins 1
outs<f64> 1
init:
  h: f32[8]
  w = 0 {8, wrap}
sample:
  h[w] = in1
  y = 0.4 * h[w] + 0.3 * h[(w - 1) & 7] + 0.2 * h[(w - 2) & 7] + 0.1 * h[(w - 3) & 7]
  w += 1
  out1 = f64(y)
"#;

    // Each tuple: (name, source, block_size, out_byte_offset, in_byte_offset).
    // Byte offsets are 8-byte aligned so `f64` stores are aligned while
    // `out` catches up to and overwrites unread `in` samples mid-loop.
    let cases = [
        (
            "cascade_out_before_in_64b",
            cascade_src,
            32usize,
            0usize,
            64usize,
        ),
        (
            "delay_out_before_in_512b",
            delay_src,
            256usize,
            0usize,
            512usize,
        ),
        (
            "fir_same_base_mixed_width",
            fir_src,
            64usize,
            0usize,
            0usize,
        ),
    ];

    for (name, src, block_size, out_off, in_off) in cases {
        let (_, mir) = source_program(src, block_size);
        let ref_native =
            lower_mir_and_jit_with_options(mir.clone(), compile_opts(TargetOptLevel::O0, false))
                .expect("O0 jit");
        let opt_native =
            lower_mir_and_jit_with_options(mir, compile_opts(TargetOptLevel::O3, false))
                .expect("O3 jit");
        let params = ref_native.default_param_bytes();
        let mut ref_state = ref_native.initialize_state(&params).expect("init ref");
        let mut opt_state = opt_native.initialize_state(&params).expect("init opt");

        let arena_bytes = (out_off + block_size * 8).max(in_off + block_size * 4) + 64;
        let arena_words = arena_bytes.div_ceil(8);
        let mut ref_arena = vec![0u64; arena_words];
        // Populate `in` slice with distinct finite `f32` samples.
        let in_f32_slice = unsafe {
            std::slice::from_raw_parts_mut(
                ref_arena
                    .as_mut_ptr()
                    .cast::<u8>()
                    .add(in_off)
                    .cast::<f32>(),
                block_size,
            )
        };
        for (i, slot) in in_f32_slice.iter_mut().enumerate() {
            *slot = 0.05 * ((i % 19) as f32 - 9.0) + 0.125;
        }
        let mut opt_arena = ref_arena.clone();

        let buffers: [*mut u8; 0] = [];
        let m32: [i32; 0] = [];
        let mf32: [f32; 0] = [];
        for (native, state, arena) in [
            (&ref_native, &mut ref_state, &mut ref_arena),
            (&opt_native, &mut opt_state, &mut opt_arena),
        ] {
            let base = arena.as_mut_ptr().cast::<u8>();
            let ins = [unsafe { base.add(in_off) as *const u8 }];
            let outs = [unsafe { base.add(out_off) }];
            native
                .test_process_checked(
                    state,
                    &params,
                    0,
                    block_size,
                    onda_mir::PROCESSOR_FULL_BLOCK as u32,
                    &ins,
                    &outs,
                    &buffers,
                    &m32,
                    &m32,
                    &mf32,
                )
                .expect("process mixed-width overlap");
        }
        let ref_out = unsafe {
            std::slice::from_raw_parts(
                ref_arena.as_ptr().cast::<u8>().add(out_off).cast::<f64>(),
                block_size,
            )
        };
        let opt_out = unsafe {
            std::slice::from_raw_parts(
                opt_arena.as_ptr().cast::<u8>().add(out_off).cast::<f64>(),
                block_size,
            )
        };
        for (i, (&r, &o)) in ref_out.iter().zip(opt_out.iter()).enumerate() {
            assert!(
                (r - o).abs() < 1e-6 || (r.is_nan() && o.is_nan()),
                "{name} sample {i}: O3 ({o}) diverged from O0 ({r})"
            );
        }
    }
}

#[test]
fn fast_affine_phasor_runtime_guarded_period_verifies_and_matches_o0() {
    // Regression: single-wrap phasor with runtime period/inc triggers the
    // guarded versioning path (`!period_matches_needing_guard.is_empty()`) in
    // `eliminate_fast_affine_phasors`, which previously freed `orig_phi` via
    // `replace_phi_incoming_edge` before finishing `new_phi`/exit wiring and
    // downstream `iv.phi`/`m.phi` rewriting.
    let src = r#"
ins 1
params:
  period = 3.0 {-4.0, 16.0}
  inc = 0.25 {-4.0, 4.0}
init:
  ph = 0.0
sample:
  ph = ph + inc
  if ph < period:
    ph = ph
  else:
    ph = ph - period
  out1 = sin(ph) + 0.0 * in1
"#;
    let (_, mir) = source_program(src, 64);
    let ir = lower_mir_to_llvm_ir_with_options(&mir, compile_opts(TargetOptLevel::O3, true))
        .expect("guarded fast affine phasor should emit verified LLVM IR");
    assert!(
        ir.contains("ph.aff.fb") || ir.contains("pa.all"),
        "expected guarded fast affine phasor versioning in IR:\n{ir}"
    );

    let blocks = vec![vec![0.0_f32; 64]; 4];
    for (case_name, period_val, inc_val) in [
        ("in_range_fast_path", 3.0_f32, 0.25_f32),
        ("negative_inc_fallback", 3.0_f32, -0.25_f32),
        ("nonpositive_period_fallback", -1.0_f32, 0.25_f32),
    ] {
        let mut param_bytes = Vec::with_capacity(8);
        param_bytes.extend_from_slice(&period_val.to_ne_bytes());
        param_bytes.extend_from_slice(&inc_val.to_ne_bytes());
        let overrides = [(0usize, param_bytes)];
        let ref_out = run_mono_blocks(
            src,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O0, false),
            Some(&overrides),
        );
        let fast_out = run_mono_blocks(
            src,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O3, true),
            Some(&overrides),
        );
        let diff = max_abs_diff(&ref_out, &fast_out);
        assert!(
            diff < 1e-4,
            "{case_name}: fast-math O3 diverged from O0 (max diff = {diff})"
        );
    }
}

#[test]
fn settled_loop_signed_zero_guard_survives_sibling_branch_temp() {
    // Regression: in MIR `settled_loop`, mutating `t = x` in `then_block` must
    // not leak candidate dependence into `else_block`'s `x = x * t`, or the
    // runtime `t >= 0.0` / `not_neg_zero` guard would be omitted and `-0.0`
    // oscillation would be miscompiled.
    let src = r#"
ins 1
params:
  factor = -1.0 {-2.0, 2.0}
  flag = 0.0 {0.0, 1.0}
init:
  x = 0.0
sample:
  t = factor
  if flag > 0.5:
    t = x
  else:
    x = x * t
  s = max(-1.0, min(1.0, 1.0 / x))
  out1 = s + sin(x) + 0.0 * in1
"#;
    let blocks = vec![vec![0.0_f32; 64]];
    let mut param_bytes = Vec::with_capacity(8);
    param_bytes.extend_from_slice(&(-1.0_f32).to_ne_bytes());
    param_bytes.extend_from_slice(&0.0_f32.to_ne_bytes());
    let overrides = [(0usize, param_bytes)];
    let ref_out = run_mono_blocks(
        src,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        Some(&overrides),
    );
    let strict_out = run_mono_blocks(
        src,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        Some(&overrides),
    );
    assert_eq!(
        ref_out, strict_out,
        "strict O3 must preserve signed-zero oscillation when sibling branch mutates temp"
    );
}

#[test]
fn fast_affine_phasor_fptrunc_boundary_stays_strictly_below_period() {
    // Regression: in `eliminate_fast_affine_phasors`, `fptrunc` from `f64` to
    // `f32` can round a wrapped remainder in `[bound - 0.5*ulp_f32(bound), bound)`
    // up to `1.0_f32` or `period`, violating `[0, bound)` under default math.
    let unit_src = r#"
ins 1
params:
  inc = 0.0001 {0.0, 0.5}
init:
  ph = 0.0
sample:
  ph = ph + inc
  ph = ph - floor(ph)
  out1 = ph + 0.0 * in1
"#;
    // `10000.0 * f64::from(0.0001_f32) = 0.9999999747378752_f64` rounds to `1.0_f32`
    // if `fptrunc` is not wrapped back to `0.0_f32`.
    let blocks = vec![vec![0.0_f32; 64]; 160];
    let unit_default = run_mono_blocks(
        unit_src,
        64,
        &blocks,
        compile_opts(TargetOptLevel::O3, false),
        None,
    );
    for (i, &v) in unit_default.iter().enumerate() {
        assert!(
            (0.0..1.0).contains(&v),
            "unit phasor sample {i} escaped [0, 1): got {v}"
        );
    }

    // Immediate near-1.0 boundary (`0.99999994_f32 + 4e-8_f32`).
    let near_one_src = r#"
ins 1
init:
  ph = 0.99999994
sample:
  ph = ph + 0.00000004
  ph = ph - floor(ph)
  out1 = ph + 0.0 * in1
"#;
    let short_blocks = vec![vec![0.0_f32; 64]; 2];
    let near_one_out = run_mono_blocks(
        near_one_src,
        64,
        &short_blocks,
        compile_opts(TargetOptLevel::O3, false),
        None,
    );
    for (i, &v) in near_one_out.iter().enumerate() {
        assert!(
            (0.0..1.0).contains(&v),
            "near-1.0 phasor sample {i} escaped [0, 1): got {v}"
        );
    }

    // Periodic single-wrap phasor (`period = 100.0`, `init = 99.99999`, `inc = 5e-6`).
    let periodic_src = r#"
ins 1
params:
  period = 100.0 {1.0, 200.0}
  inc = 0.000005 {0.0, 1.0}
init:
  ph = 99.99999
sample:
  ph = ph + inc
  if ph < period:
    ph = ph
  else:
    ph = ph - period
  out1 = ph + 0.0 * in1
"#;
    for fast_math in [false, true] {
        let out = run_mono_blocks(
            periodic_src,
            64,
            &short_blocks,
            compile_opts(TargetOptLevel::O3, fast_math),
            None,
        );
        for (i, &v) in out.iter().enumerate() {
            assert!(
                (0.0..100.0).contains(&v),
                "periodic phasor (fast_math={fast_math}) sample {i} escaped [0, 100): got {v}"
            );
        }
    }
}

#[test]
fn pure_history_ring_linearize_caps_stack_alloca_for_large_block_sizes() {
    // Regression: `linearize_pure_history_ring` previously allocated
    // `[(M - 1) + block_size x T]` on the stack, overflowing Onda's 64 KiB
    // call-path stack budget on large offline block sizes such as `65536`.
    let fir_src = r#"
ins 1
init:
  buf: f32[16]
  w = 0 {16, wrap}
sample:
  buf[w] = in1
  y = buf[w] * 0.5 + buf[(w - 1) & 15] * 0.25 + buf[(w - 3) & 15] * 0.125 + buf[(w - 7) & 15] * 0.0625
  w += 1
  out1 = y
"#;
    // First confirm this program triggers `linearize_pure_history_ring` at a
    // normal block size.
    let (_, small_mir) = source_program(fir_src, 512);
    let small_ir =
        lower_mir_to_llvm_ir_with_options(&small_mir, compile_opts(TargetOptLevel::O3, true))
            .expect("normal block_size FIR ring should emit verified LLVM IR");
    assert!(
        small_ir.contains("alloca [527 x float]"),
        "expected linearize_pure_history_ring to allocate [527 x float] for block_size=512:\n{small_ir}"
    );

    let block_size = 65536;
    let (_, mir) = source_program(fir_src, block_size);
    let ir = lower_mir_to_llvm_ir_with_options(&mir, compile_opts(TargetOptLevel::O3, true))
        .expect("large block_size FIR ring should emit verified LLVM IR");
    for line in ir.lines() {
        if line.contains("alloca [") {
            let after_bracket = line.split("alloca [").nth(1).unwrap_or("");
            let len_str = after_bracket.split(" x ").next().unwrap_or("0");
            let win_len: u64 = len_str.trim().parse().expect("parse stack alloca length");
            assert!(
                win_len <= 4096 + 15,
                "stack alloca too large ({win_len} elems) for 64 KiB stack budget:\n{line}"
            );
        }
    }

    let input: Vec<f32> = (0..block_size)
        .map(|i| ((i as f32) * 0.013).sin())
        .collect();
    let blocks = vec![input];
    let ref_out = run_mono_blocks(
        fir_src,
        block_size,
        &blocks,
        compile_opts(TargetOptLevel::O0, false),
        None,
    );
    let fast_out = run_mono_blocks(
        fir_src,
        block_size,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        None,
    );
    let diff = max_abs_diff(&ref_out, &fast_out);
    assert!(
        diff < 1e-5,
        "large block_size FIR O3 diverged from O0 (max diff = {diff})"
    );
}

#[test]
fn settled_loop_preserves_multi_state_signed_zero_swap_and_negation() {
    // Regression: two float states swapping `+0.0` and `-0.0` via nonlinear `min`
    // (or a single state flipping `-0.0 <-> +0.0` via negation) satisfy `next == cur`
    // under IEEE-754 equality, so strict O3 must check zero-sign equality on every
    // float candidate before taking the settled fast path.
    let swap_src = r#"
ins 1
init:
  a = 0.0
  b = -0.0
sample:
  na = min(b, 1.0)
  nb = min(a, 1.0)
  a = na
  b = nb
  out1 = atan2(a, -1.0) + 0.0 * in1
"#;
    let neg_src = r#"
ins 1
init:
  s = -0.0
sample:
  s = -s
  out1 = atan2(s, -1.0) + 0.0 * in1
"#;
    let blocks = vec![vec![0.0_f32; 8], vec![0.0_f32; 8]];
    for (name, src) in [("signed_zero_swap", swap_src), ("signed_zero_neg", neg_src)] {
        let ref_out = run_mono_blocks(
            src,
            8,
            &blocks,
            compile_opts(TargetOptLevel::O0, false),
            None,
        );
        let strict_out = run_mono_blocks(
            src,
            8,
            &blocks,
            compile_opts(TargetOptLevel::O3, false),
            None,
        );
        assert_eq!(
            ref_out, strict_out,
            "{name}: strict O3 must preserve signed-zero oscillation identically to O0"
        );
    }
}

#[test]
fn exp2_fast_core_preserves_min_positive_at_neg_126() {
    // Regression: `build_exp2_fast_core` previously compared `x <= -126.0`
    // (`LLVMRealOLE`), flushing `exp2(-126.0)` to `0.0` instead of `f32::MIN_POSITIVE`.
    let src = r#"
ins 1
sample:
  out1 = pow(2.0, in1)
"#;
    let blocks = vec![vec![
        -126.0_f32, -126.0001, -125.0, 0.0, 1.0, 127.0, 128.0, 129.0,
    ]];
    let fast_out = run_mono_blocks(
        src,
        8,
        &blocks,
        compile_opts(TargetOptLevel::O3, true),
        None,
    );
    assert!(
        (fast_out[0] - f32::MIN_POSITIVE).abs() <= f32::MIN_POSITIVE * 4.0 && fast_out[0] > 0.0,
        "exp2(-126.0) must stay near f32::MIN_POSITIVE, got {}",
        fast_out[0]
    );
    assert_eq!(fast_out[1], 0.0, "exp2(-126.0001) should flush to 0.0");
    assert!(fast_out[6].is_infinite() && fast_out[6].is_sign_positive());
}

#[test]
fn process_only_passes_skip_onda_processor_init_loops() {
    // Regression: `onda_processor_init` has `param 0 = params_ptr` and
    // `param 1 = state_ptr` (swapped relative to `onda_process`).
    // 1. An `init:` loop with an expanding parameter-scaled FTZ recurrence
    //    (`gain = 2.0` at `params_ptr + 0`) alongside a unit-interval state slot
    //    (`unit_coeff = 0.5` at `state_ptr + 0`) must stay clamped to `0.0` and
    //    never be decoupled as a contracting recurrence.
    // 2. A read-modify-write state-array loop in `init:` must preserve exact
    //    loop-carried order across `O0` and `O3` (strict and fast-math).
    let ftz_init_src = r#"
ins 1
params:
  gain = 1.1 {0.0, 4.0}
init:
  unit_coeff = 0.5
  s = 0.0000000000000000000000000000004
  for i in 0..256:
    s = s * gain
    if abs(s) <= 0.000000000000000000000000000001:
      s = 0.0
sample:
  out1 = in1 * unit_coeff + s * 100000000000000000000.0
"#;
    let rmw_init_src = r#"
ins 1
params:
  bias = 0.25 {0.0, 2.0}
init:
  tbl: f32[256]
  tbl[0] = 1.0
  for i in 1..256:
    tbl[i] = tbl[i - 1] * 0.5 + bias
  idx = 0
sample:
  y = tbl[idx & 255]
  idx = (idx + 1) & 255
  out1 = in1 + y
"#;
    let blocks = test_signal(64, 2);
    for (name, src) in [("ftz_init", ftz_init_src), ("rmw_init", rmw_init_src)] {
        let (_, mir) = source_program(src, 64);
        let ir = lower_mir_to_llvm_ir_with_options(&mir, compile_opts(TargetOptLevel::O3, true))
            .expect("init loop O3 IR");
        let init_ir = ir
            .split("@onda_processor_init(")
            .nth(1)
            .and_then(|rest| rest.split("\ndefine ").next())
            .expect("onda_processor_init definition in IR");
        assert!(
            !init_ir.contains("dist.chunk")
                && !init_ir.contains("settled.loop")
                && !init_ir.contains("llvm.loop.parallel_accesses"),
            "{name}: process-only passes must not transform onda_processor_init:\n{init_ir}"
        );

        let ref_out = run_mono_blocks(
            src,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O0, false),
            None,
        );
        let strict_out = run_mono_blocks(
            src,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O3, false),
            None,
        );
        let fm_out = run_mono_blocks(
            src,
            64,
            &blocks,
            compile_opts(TargetOptLevel::O3, true),
            None,
        );
        assert_eq!(
            ref_out, strict_out,
            "{name}: strict O3 diverged from O0 on onda_processor_init loop"
        );
        assert!(
            max_abs_diff(&ref_out, &fm_out) < 1e-6,
            "{name}: fast-math O3 diverged from O0 (max diff = {})",
            max_abs_diff(&ref_out, &fm_out)
        );
    }
}

#[test]
fn specialized_process_with_source_locations_verifies_and_preserves_debug_info() {
    // Regression: `emit_specialized_process_function` emits an `alwaysinline`
    // `onda_process.full` helper with its own `DISubprogram` and a `noinline`
    // `onda_process.segmented` fallback without debug locations. Both O0 and O3
    // (strict and fast-math) with `source_locations = true` must verify cleanly
    // through LLVM inlining and preserve debug metadata on `onda_process`.
    let src = r#"
ins 1
params:
  cutoff = 0.25 {0.01, 0.99}
init:
  sm = 0.0
  z = 0.0
sample:
  sm = sm + (cutoff - sm) * 0.05
  g = sin(sm)
  z = z + (in1 - z) * g
  out1 = z
"#;
    let (_, mir) = source_program(src, 64);
    for (label, opts) in [
        ("O0", compile_opts(TargetOptLevel::O0, false)),
        ("O3_strict", compile_opts(TargetOptLevel::O3, false)),
        ("O3_fast", compile_opts(TargetOptLevel::O3, true)),
    ] {
        let ir = lower_mir_to_llvm_ir_with_options(&mir, opts)
            .unwrap_or_else(|e| panic!("{label}: IR with source_locations failed: {e:?}"));
        assert!(
            ir.contains("!DISubprogram(name: \"onda_process\""),
            "{label}: expected onda_process DISubprogram in IR"
        );
        assert!(
            ir.contains("@onda_process.segmented("),
            "{label}: expected onda_process.segmented fallback helper in IR"
        );
        assert!(
            ir.contains("!dbg !"),
            "{label}: expected !dbg locations preserved in IR"
        );
    }
}
