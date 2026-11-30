use super::*;

#[test]
fn stdlib_sign_preserves_numeric_types_and_handles_extremes() {
    let source = r#"
import std/math
outs 10
sample:
  a: i32 = sign(i32(-2147483648))
  b: i64 = sign(i64(-9223372036854775808))
  c: f32 = sign(f32(-0.0))
  d: f64 = sign(f64(0.0))
  out1 = f32(a)
  out2 = f32(b)
  out3 = c
  out4 = f32(d)
  out5 = f32(sign(i64(9223372036854775807)))
  out6 = f32(sign(i32(2147483647)))
  out7 = sign(f32(1.0) / f32(0.0))
  out8 = f32(sign(f64(-1.0) / f64(0.0)))
  out9 = sign(f32(0.0) / f32(0.0))
  out10 = f32(sign(f64(0.0) / f64(0.0)))
"#;
    let (mut instance, _, _) = compile_instance(source, 1);
    let mut output = [0.0; 10];
    process_interleaved(&mut instance, &[], &mut output, 1).expect("process");
    assert_eq!(&output[..8], &[-1.0, -1.0, 0.0, 0.0, 1.0, 1.0, 1.0, -1.0]);
    assert!(output[8].is_nan());
    assert!(output[9].is_nan());
}

#[test]
fn representative_checked_in_onda_examples_analyze_and_lower() {
    const EXAMPLES: &[&str] = &[
        "basic/polyphonic_saw.onda",
        "buffers/sample_player.onda",
        "effects/schroeder_reverb.onda",
        "feedback/cybernetic_feedback_graph.onda",
        "feedback/benjolin.onda",
        "instruments/drum_machine.onda",
        "plugins/effects/tempo_ping_pong.onda",
        "plugins/instruments/fm_bells.onda",
        "soundscapes/glass_garden.onda",
        "spectral/paul_stretch.onda",
        "spectral/spectral_freeze.onda",
        "projects/wavetable_garden/code/main.onda",
    ];
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples");

    for relative in EXAMPLES {
        let path = root.join(relative);
        let parsed = parse_program_file(&path)
            .unwrap_or_else(|errors| panic!("{} should parse: {errors:#?}", path.display()));
        let typed = analyze(parsed)
            .unwrap_or_else(|errors| panic!("{} should analyze: {errors:#?}", path.display()));
        onda_semantics::lower_program_to_optimized_mir(&typed).unwrap_or_else(|errors| {
            panic!(
                "{} should lower to optimized MIR: {errors:#?}",
                path.display()
            )
        });
    }
}

#[test]
fn plugin_note_off_captures_release_controls_at_the_event() {
    const FRAMES: usize = 128;
    const FM_BELLS: &str = include_str!("../../../../examples/plugins/instruments/fm_bells.onda");
    const POLY_SAW: &str = include_str!("../../../../examples/plugins/instruments/poly_saw.onda");
    let note = [
        7_i32.to_ne_bytes(),
        0_i32.to_ne_bytes(),
        60_i32.to_ne_bytes(),
        1.0_f32.to_ne_bytes(),
    ]
    .concat();
    for (source, wet, controls) in [
        (FM_BELLS, "space", &["release_s"][..]),
        (
            POLY_SAW,
            "reverb_level",
            &["release_s", "filter_release_s"][..],
        ),
    ] {
        let (mut instance, inputs, outputs) = compile_instance(source, FRAMES);
        let input = vec![0.0; inputs * FRAMES];
        let mut output = vec![0.0; outputs * FRAMES];
        let trigger = |instance: &mut Instance, name| {
            let event = instance.event_index(name).unwrap();
            trigger_event_by_index_checked(
                instance,
                event,
                &note,
                onda_runtime::ExecutionOutput::none(),
            )
            .unwrap();
        };
        set_param_f32(&mut instance, wet, 0.0);
        set_param_f32(&mut instance, "sustain", 1.0);
        for &control in controls {
            set_param_f32(&mut instance, control, 1.0);
        }
        trigger(&mut instance, "note_on");
        for _ in 0..80 {
            process_interleaved(&mut instance, &input, &mut output, FRAMES).unwrap();
        }
        let held = instance.snapshot_state_bytes().unwrap();
        for &control in controls {
            // Replay the same note, changing only when the host writes this control.
            let mut release = |before_block, at_note_off| {
                instance.restore_state_bytes(&held).unwrap();
                set_param_f32(&mut instance, control, before_block);
                process_interleaved(&mut instance, &input, &mut output, FRAMES).unwrap();
                set_param_f32(&mut instance, control, at_note_off);
                trigger(&mut instance, "note_off");
                for _ in 0..20 {
                    process_interleaved(&mut instance, &input, &mut output, FRAMES).unwrap();
                }
                output.clone()
            };
            let short = release(0.02, 0.02);
            let at_event = release(1.0, 0.02);
            let long = release(1.0, 1.0);
            assert_ne!(short, long, "{control} must affect the rendered tail");
            assert!(at_event == short, "{control} was stale at note-off");
        }
    }
}

#[test]
fn effect_auditions_consume_triggers_during_live_input() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/effects");
    for example in [
        "compressor.onda",
        "fdn_reverb.onda",
        "live_tape_looper.onda",
        "schroeder_reverb.onda",
        "shimmer_echo.onda",
        "stereo_chorus.onda",
        "tape_echo.onda",
        "wavefolder.onda",
    ] {
        let path = root.join(example);
        let typed = analyze(parse_program_file(&path).unwrap()).unwrap();
        let sample_rate = typed.analysis_options.sample_rate;
        let frames = typed.analysis_options.block_size;
        let jit = lower_typed_and_jit(
            typed,
            CompileOptions {
                sample_rate,
                block_size: frames,
                fast_math: false,
                opt_level: TargetOptLevel::O3,
            },
        )
        .unwrap();
        let mut instance = onda_runtime::create_instance(jit, None).unwrap();
        init_checked(
            &mut instance,
            InitMode::Full,
            onda_runtime::ExecutionOutput::none(),
        )
        .unwrap();
        let auto_play = instance.param_index("auto_play").unwrap();
        let live_input = instance.param_index("live_input").unwrap();
        let bang = instance.event_index("bang").unwrap();
        set_param_by_index(&mut instance, auto_play, &[0]).unwrap();
        onda_runtime::set_param_plain_f64(&mut instance, live_input, 1.0).unwrap();
        let trigger = |instance: &mut Instance| {
            trigger_event_by_index_checked(
                instance,
                bang,
                &[],
                onda_runtime::ExecutionOutput::none(),
            )
            .unwrap();
        };
        let input = vec![0.0; frames * 2];
        let mut output = vec![0.0; frames * 2];
        trigger(&mut instance);
        process_interleaved(&mut instance, &input, &mut output, frames).unwrap();
        assert!(
            output.iter().all(|&sample| sample == 0.0),
            "{example} in live mode"
        );
        onda_runtime::set_param_plain_f64(&mut instance, live_input, 0.0).unwrap();
        process_interleaved(&mut instance, &input, &mut output, frames).unwrap();
        assert!(
            output.iter().all(|&sample| sample == 0.0),
            "{example} after leaving live mode"
        );
        trigger(&mut instance);
        process_interleaved(&mut instance, &input, &mut output, frames).unwrap();
        assert!(max_abs(&output) > 0.01, "{example}");
    }
}

#[test]
fn effect_audition_retriggers_with_a_short_fade() {
    let audition = include_str!("../../../../examples/effects/processors/effect_audition.onda");
    let source = format!(
        r#"{audition}
outs<f64> 1
init:
  cue = EffectAudition()
  frame = 0
sample:
  if frame == 35000:
    cue.bang()
  left, right = cue()
  out1 = f64(left)
  frame += 1
"#
    );
    let output = render_f64(&source, 48_000.0, 153_602).remove(0);
    for retrigger in [35_000, 153_600] {
        assert!(
            (output[retrigger] - output[retrigger - 1]).abs() < 0.002,
            "discontinuity at sample {retrigger}"
        );
    }
    assert!(output[153_601].abs() > 0.0);
}

#[test]
fn effect_audition_finishes_the_fade_and_leaves_manual_notes_idle() {
    let audition = include_str!("../../../../examples/effects/processors/effect_audition.onda");
    let source = format!(
        r#"{audition}
init:
  cue = EffectAudition(auto_play = false, interval_s = 0.0)
event bang():
  cue.decay_s = 1.3
  cue.bang()
event fade_out():
  cue.decay_s = 0.0
  cue.bang()
sample:
  left, right = cue()
  out1 = left
"#
    );
    const FRAMES: usize = 128;
    let (mut instance, _, _) = compile_instance(&source, FRAMES);
    let fire = |instance: &mut Instance, name: &str| {
        let event = instance.event_index(name).unwrap();
        trigger_event_by_index_checked(instance, event, &[], onda_runtime::ExecutionOutput::none())
            .unwrap();
    };
    let mut output = [0.0; FRAMES];
    fire(&mut instance, "bang");
    process_interleaved(&mut instance, &[], &mut output, FRAMES).unwrap();
    let previous = output[FRAMES - 1];
    assert!(previous.abs() > 0.01);

    fire(&mut instance, "fade_out");
    process_interleaved(&mut instance, &[], &mut output, FRAMES).unwrap();
    let fade_samples = (0.002_f32 * 48_000.0).ceil() as usize;
    assert!((output[0] - previous * (1.0 - 1.0 / fade_samples as f32)).abs() < 1e-6);
    assert!(output[fade_samples - 2].abs() > 0.0);
    assert!(output[fade_samples - 1..]
        .iter()
        .all(|&sample| sample == 0.0));

    // The one-sample clock period leaves it at the same point each block.
    let idle = instance.snapshot_state_bytes().unwrap();
    process_interleaved(&mut instance, &[], &mut output, FRAMES).unwrap();
    assert!(output.iter().all(|&sample| sample == 0.0));
    assert!(
        instance.snapshot_state_bytes().unwrap() == idle,
        "idle state advanced"
    );

    fire(&mut instance, "bang");
    process_interleaved(&mut instance, &[], &mut output, FRAMES).unwrap();
    assert!(max_abs(&output) > 0.01);
}

// ---- Phase 0: Namespace Const Fixes — Integration tests ----

#[test]

fn nested_namespace_template_compiles_and_runs() {
    let src = r#"

namespace Outer<A = 1>:

  namespace Inner<B = 2>:

    struct S:

      x: f32

      def val(self):

        return f32(A + B)

outs 1

init:

  s = Outer<10>::Inner<20>::S()

sample:

  out1 = s.val()

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 30.0, 1e-6);
    }
}

#[test]

fn three_level_nested_namespace_template_compiles_and_runs() {
    let src = r#"

namespace L1<A = 1>:

  namespace L2<B = 2>:

    namespace L3<C = 3>:

      def sum():

        return f32(A + B + C)

outs 1

sample:

  out1 = L1<10>::L2<20>::L3<30>::sum()

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 60.0, 1e-6);
    }
}

#[test]

fn generic_struct_inside_namespace_template_t_s_pattern_compiles_and_runs() {
    let src = r#"

namespace Data<S = SR>:

  struct Store<T>:

    buf: T[S]

    def write_first(self, v: T):

      self.buf[0] = v

    def read_first(self):

      return self.buf[0]

outs 1

init:

  s = Data<4>::Store<f32>()

sample:

  s.write_first(0.75)

  out1 = s.read_first()

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 0.75, 1e-6);
    }
}

#[test]

fn generic_struct_method_typed_array_param_compile_and_run() {
    let src = r#"

namespace NS:

  struct Store<T>:

    buf: T[2]

    def load(self, input: T[]):

      self.buf[0] = input[0]

      self.buf[1] = input[1]

    def sum(self):

      return self.buf[0] + self.buf[1]

outs 1

init:

  input: f64[2] = [1.25, 0.75]

  s = NS::Store<f64>()

sample:

  s.load(input)

  out1 = f32(s.sum())

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 2.0, 1e-6);
    }
}

#[test]

fn generic_proc_t_cast_integer_specialization_compile_and_run() {
    let src = r#"

proc ConstVal<T>:

  outs<T> 1

  init:

    v: T = T(3)

  sample:

    out1 = v

outs 1

init:

  p = ConstVal<i64>()

sample:

  out1 = f32(p())

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 3.0, 1e-6);
    }
}

#[test]

fn generic_proc_inside_namespace_template_compiles_and_runs() {
    let src = r#"

namespace FX:

  proc Gain<T>:

    ins<T> 1

    outs<T> 1

    params<T>:

      g = 1.0

    sample:

      out1 = in1 * g

outs 1

init:

  g = FX::Gain<f64>(g = f64(0.5))

sample:

  out1 = f32(g(f64(2.0)))

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 1.0, 1e-6);
    }
}

#[test]

fn generic_proc_inside_namespace_template_preserves_typed_f64_const_defaults() {
    // Verify that f64-typed const defaults propagate through the param pipeline.

    let src = r#"

namespace FX<N = 1>:

  const EXACT: f64 = 1.234567890123

  proc Gain<T>:

    outs<T> 1

    params<T>:

      g = EXACT

    sample:

      out1 = g

outs { out1: f64 }

init:

  g = FX<1>::Gain<f64>()

sample:

  out1 = g()

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut out_bytes = vec![0_u8; frames * std::mem::size_of::<f64>()];

    bind_output(&mut instance, 0, out_bytes.as_mut_ptr(), out_bytes.len()).expect("bind output");

    onda_runtime::process_checked_segment(
        &mut instance,
        0,
        frames,
        onda_runtime::PROCESSOR_FULL_BLOCK,
        onda_runtime::ExecutionOutput::none(),
    )
    .expect("process checked");

    let out = decode_planar_f64(&out_bytes);

    for sample in &out {
        let delta = (*sample - 1.234567890123_f64).abs();

        assert!(
            delta <= 1e-12,
            "expected exact f64 value: {sample} ~= 1.234567890123, delta={delta}"
        );
    }
}

#[test]

fn generic_proc_inside_namespace_template_preserves_typed_i32_const_defaults() {
    let src = r#"

namespace FX<N = 1>:

  const EXACT: i32 = 1234567890

  proc Gain<T>:

    outs<T> 1

    params<T>:

      g = EXACT

    sample:

      out1 = g

outs 1

init:

  g = FX<1>::Gain<i32>()

sample:

  if (g() == i32(1234567890)):

    out1 = 1.0

  else:

    out1 = 0.0

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 1.0, 1e-6);
    }
}

#[test]

fn generic_proc_inside_namespace_template_preserves_typed_i64_const_defaults() {
    let src = r#"

namespace FX<N = 1>:

  const EXACT: i64 = 9007199254740993

  proc Gain<T>:

    outs 1

    params<T>:

      g = EXACT

    sample:

      if (g == i64(9007199254740993)):

        out1 = 1.0

      else:

        out1 = 0.0

outs 1

init:

  g = FX<1>::Gain<i64>()

sample:

  out1 = g()

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 1.0, 1e-6);
    }
}

#[test]

fn namespace_qualified_generic_type_from_enclosing_generic_owner_compiles_and_runs() {
    let src = r#"

namespace NS:

  struct Pair:

    a: f64

    b: f64

proc Container:

  outs 1

  init:

    p = NS::Pair(f64(1.0), f64(2.0))

  sample:

    out1 = f32(p.a + p.b)

outs 1

init:

  c = Container()

sample:

  out1 = c()

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 3.0, 1e-6);
    }
}

#[test]

fn multiple_specializations_of_generic_struct_inside_namespace_template_compiles_and_runs() {
    let src = r#"

namespace Data<S = 4>:

  struct Store<T>:

    buf: T[S]

    def first(self):

      return self.buf[0]

outs 1

init:

  sf = Data<4>::Store<f32>()

  sd = Data<4>::Store<f64>()

sample:

  out1 = sf.first() + f32(sd.first())

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 0.0, 1e-6);
    }
}

#[test]

fn nested_template_with_alias_compiles_and_runs() {
    let src = r#"

namespace Outer<S = SR>:

  namespace Inner<C = 1>:

    struct Buf:

      data: f32[S * C]

      def capacity(self):

        return i32(S * C)

namespace MyBuf = Outer<100>::Inner<2>

outs 1

init:

  b = MyBuf::Buf()

sample:

  out1 = f32(b.capacity())

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 200.0, 1e-6);
    }
}

#[test]

fn namespace_local_alias_to_generic_struct_runtime_compile_and_run() {
    let src = r#"

namespace A:

  namespace Data<S = 4>:

    struct Store<T>:

      storage: T[S]

  namespace D = Data<4>

  proc Runner:

    outs 1

    init:

      s = D::Store<f32>()

    sample:

      s.storage[0] = 1.25

      out1 = s.storage[0]

outs 1

init:

  r = A::Runner()

sample:

  out1 = r()

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 1.25, 1e-6);
    }
}

#[test]

fn namespace_local_alias_to_generic_struct_proc_method_sugar_compile_and_run() {
    let src = r#"

namespace A:

  namespace Data<S = 4>:

    struct Store<T>:

      storage: T[S]

      def write_first(self, v: T):

        self.storage[0] = v

      def read_first(self):

        return self.storage[0]

  namespace D = Data<4>

  proc Runner:

    outs 1

    init:

      s = D::Store<f32>()

    sample:

      s.write_first(1.25)

      out1 = s.read_first()

outs 1

init:

  r = A::Runner()

sample:

  out1 = r()

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 1.25, 1e-6);
    }
}

#[test]

fn namespace_consts_size_processors_and_compile_and_run() {
    let src = r#"

namespace Synth<N = 2>:

  const Base = N + 1



  const Count = Base + 1

  proc Voice:

    ins Count

    outs Count



    sample:

      out1 = in1

      out2 = in2

      out3 = f32(Count)

      out4 = f32(Base)



outs { out1, out2, out3, out4 }

init:

  v = Synth<2>::Voice()

sample:

  v(1.0, 2.0, 3.0, 4.0)

  out1 = v.out1

  out2 = v.out2

  out3 = v.out3

  out4 = v.out4

"#;

    let frames = 1;

    let (mut instance, in_channels, out_channels) = compile_instance(src, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 4);

    let mut output = vec![0.0_f32; frames * out_channels];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    assert_near(output[0], 1.0, 1e-6);

    assert_near(output[1], 2.0, 1e-6);

    assert_near(output[2], 4.0, 1e-6);

    assert_near(output[3], 3.0, 1e-6);
}

#[test]

fn nested_namespace_instantiated_generic_struct_with_nested_struct_field_compiles_and_runs() {
    let src = r#"

namespace Outer<S = 3>:

  namespace Inner<C = 2>:

    struct Pair<T>:

      values: T[S * C]

      def write_ends(self, a: T, b: T):

        self.values[0] = a

        self.values[S * C - 1] = b

      def sum_ends(self):

        return self.values[0] + self.values[S * C - 1]



    struct Wrap<T>:

      pair: Pair<T>

      def init_vals(self, a: T, b: T):

        self.pair.write_ends(a, b)

      def sum_vals(self):

        return self.pair.sum_ends()



outs 1

init:

  w = Outer<3>::Inner<2>::Wrap<f32>()

sample:

  w.init_vals(1.0, 2.5)

  out1 = w.sum_vals()

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 3.5, 1e-6);
    }
}

#[test]

fn namespace_param_return_without_i32_cast_infers_i32() {
    let src = r#"

namespace Outer<S = SR>:

  struct Buf:

    marker: i32 = 0

    def capacity(self):

      return S

outs 1

init:

  b = Outer<200>::Buf()

sample:

  frames: i32 = b.capacity()

  out1 = f32(frames)

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 200.0, 1e-6);
    }
}

#[test]

fn generic_typed_decl_in_proc_sample_block() {
    let parsed = parse_program(
        r#"

proc Gen<T> {

  outs { out1: T }

  init {

    v: T = 1.0

  }

  sample {

    tmp: T = v + 1.0

    out1 = tmp

  }

}

outs { out1 }

init {

  g = Gen<f64>()

}

sample {

  out1 = f32(g.out1)

}

"#,
    )
    .expect("parse should succeed");

    let result = analyze(parsed);

    assert!(
        result.is_ok(),
        "semantic analysis should accept generic typed declarations in proc sample blocks: {:?}",
        result.err()
    );
}

#[test]

fn generic_typed_decl_in_struct_method() {
    let src = r#"

namespace NS:

  struct Pair<T>:

    a: T

    b: T

    def sum(self):

      tmp: T = self.a + self.b

      return tmp

outs 1

init:

  p = NS::Pair<f64>(3.0, 4.0)

sample:

  out1 = f32(p.sum())

"#;

    let frames = 4;

    let (mut instance, _, _) = compile_instance(src, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 7.0, 1e-6);
    }
}

#[test]

fn generic_typed_decl_in_proc_event() {
    let parsed = parse_program(
        r#"

proc Gen<T> {

  outs { out1: T }

  events {

    reset() {

      tmp: T = 42.0

      v = tmp

    }

  }

  init {

    v: T = 0.0

  }

  sample {

    out1 = v

  }

}

outs { out1 }

init {

  g = Gen<f64>()

}

sample {

  out1 = f32(g.out1)

}

"#,
    )
    .expect("parse should succeed");

    let result = analyze(parsed);

    assert!(
        result.is_ok(),
        "semantic analysis should accept generic typed declarations in proc event blocks: {:?}",
        result.err()
    );
}

#[test]

fn bool_type_arg_rejected_for_struct() {
    let parsed = parse_program(
        r#"

outs { out1 }

struct Box<T> { v: T }

init {

  b = Box<bool>(true)

}

sample {

  out1 = 0.0

}

"#,
    )
    .expect("parse should succeed");

    let result = analyze(parsed);

    assert!(
        result.is_err(),
        "semantic analysis should reject 'bool' as a generic type argument for structs"
    );
}

#[test]

fn bool_type_arg_rejected_for_proc() {
    let parsed = parse_program(
        r#"

proc Gen<T> {

  outs { out1: T }

  sample { out1 = 0.0 }

}

outs { out1 }

init {

  g = Gen<bool>()

}

sample {

  out1 = 0.0

}

"#,
    )
    .expect("parse should succeed");

    let result = analyze(parsed);

    assert!(
        result.is_err(),
        "semantic analysis should reject 'bool' as a generic type argument for processors"
    );
}

// ---------------------------------------------------------------------------

// Phase 3: Generic def parameters — typed array, untyped array, bare buffer

// ---------------------------------------------------------------------------

// Typed array param analysis/parsing coverage.

// Compile-and-run coverage for typed/untyped array params appears below.

const DEF_TYPED_BUFFER_PARAM: &str = r#"

ins { in1 }

outs { out1 }

buffers { buf }

def read_buf(b: buffer<f32>, idx: i32) {

  return b[idx]

}

sample {

  buf[0] = in1

  out1 = read_buf(buf, 0)

}

"#;

#[test]

fn def_typed_buffer_param_baseline() {
    let frames = 4;

    let (mut instance, _, _) = compile_instance(DEF_TYPED_BUFFER_PARAM, frames);

    let input: Vec<f32> = (0..frames).map(|n| (n + 1) as f32 * 0.25).collect();

    let mut output = vec![0.0_f32; frames];

    let buf_idx = instance.buffer_index("buf").expect("buf");

    let buf_data = vec![0.0_f32; frames];

    bind_buffer(
        &mut instance,
        buf_idx,
        buf_data.as_ptr() as *mut u8,
        frames,
        1,
        48_000.0,
        PrimitiveType::F32,
    )
    .expect("bind");

    process_interleaved(&mut instance, &input, &mut output, frames)
        .expect("process should succeed");

    for (idx, sample) in output.iter().enumerate() {
        assert_near(*sample, input[idx], 1e-6);
    }
}

// Parse-only tests for new syntax

#[test]

fn parse_typed_array_param_syntax() {
    let src = r#"

outs { out1 }

def foo(arr: f32[]) {

  return arr[0]

}

sample { out1 = 0.0 }

"#;

    let parsed = parse_program(src);

    assert!(
        parsed.is_ok(),
        "should parse f32[] param type: {:?}",
        parsed.err()
    );
}

#[test]

fn parse_untyped_array_param_syntax() {
    let src = r#"

outs { out1 }

def foo(arr: []) {

  return arr[0]

}

sample { out1 = 0.0 }

"#;

    let parsed = parse_program(src);

    assert!(
        parsed.is_ok(),
        "should parse [] param type: {:?}",
        parsed.err()
    );
}

#[test]

fn parse_bare_buffer_param_syntax() {
    let src = r#"

outs { out1 }

def foo(b: buffer) {

  return b[0]

}

sample { out1 = 0.0 }

"#;

    let parsed = parse_program(src);

    assert!(
        parsed.is_ok(),
        "should parse bare buffer param type: {:?}",
        parsed.err()
    );
}

#[test]

fn parse_mixed_new_param_types() {
    let src = r#"

outs { out1 }

def process(arr: f32[], b: buffer, x: f32) {

  return x

}

sample { out1 = 0.0 }

"#;

    let parsed = parse_program(src);

    assert!(
        parsed.is_ok(),
        "should parse mixed new param types: {:?}",
        parsed.err()
    );
}

// Test that typed array param is correctly analyzed

#[test]

fn analyze_typed_array_param() {
    let src = r#"

outs { out1 }

def sum_arr(arr: f32[], n: i32) {

  result = 0.0

  for i in 0..n {

    result = result + arr[i]

  }

  return result

}

init {

  data: f32[4] = [1.0, 2.0, 3.0, 4.0]

}

sample {

  out1 = sum_arr(data, 4)

}

"#;

    let parsed = parse_program(src).expect("parse should succeed");

    let result = analyze(parsed);

    assert!(
        result.is_ok(),
        "analysis should succeed: {:?}",
        result.err()
    );
}

// Test that bare buffer param is correctly analyzed

#[test]

fn analyze_bare_buffer_param() {
    let src = r#"

ins { in1 }

outs { out1 }

buffers { buf }

def read_first(b: buffer) {

  return b[0]

}

sample {

  buf[0] = in1

  out1 = read_first(buf)

}

"#;

    let parsed = parse_program(src).expect("parse should succeed");

    let result = analyze(parsed);

    assert!(
        result.is_ok(),
        "analysis should succeed: {:?}",
        result.err()
    );
}

#[test]

fn bitwise_ops_compile_and_run() {
    let frames = 2;

    let (mut instance, in_channels, out_channels) = compile_instance(BITWISE_OPS_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 1);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 24.0, 1e-6);
    }
}

#[test]

fn bitwise_ops_reject_float_operands() {
    let parsed = parse_program(BITWISE_FLOAT_OPERAND_ERROR_EXAMPLE).expect("parse should succeed");

    let result = analyze(parsed);

    assert!(
        result.is_err(),
        "semantic analysis should reject float operands for bitwise ops"
    );
}

#[test]

fn assert_compile_time_check_passes() {
    let frames = 2;

    let (mut instance, in_channels, out_channels) = compile_instance(ASSERT_PASSES_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 1);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 1.0, 1e-6);
    }
}

#[test]

fn assert_rejects_false_namespace_compile_time_condition() {
    let parsed =
        parse_program(ASSERT_NAMESPACE_POWER_OF_TWO_ERROR_EXAMPLE).expect("parse should succeed");

    let result = analyze(parsed);

    assert!(
        result.is_err(),
        "semantic analysis should reject false compile-time assert conditions"
    );
}

#[test]

fn stdlib_decay_env_start_preserves_level_while_trigger_is_held() {
    let source = r#"
import std/env

events:
  restart():
    decay.start(0.25)

init:
  decay = std::env::DecayEnv(decay_s = 1.0, trigger = 1.0)

sample:
  out1 = decay(trigger = 1.0)
"#;
    let frames = 1;
    let (mut instance, in_channels, out_channels) = compile_instance(source, frames);
    assert_eq!(in_channels, 0);
    assert_eq!(out_channels, 1);

    let mut output = [0.0_f32; 1];
    process_interleaved(&mut instance, &[], &mut output, frames)
        .expect("initial processing should succeed");

    let restart = instance
        .event_index("restart")
        .expect("restart event should exist");
    trigger_event_by_index_checked(
        &mut instance,
        restart,
        &[],
        onda_runtime::ExecutionOutput::none(),
    )
    .expect("restart should succeed");
    process_interleaved(&mut instance, &[], &mut output, frames)
        .expect("processing after restart should succeed");

    let coefficient = 1.0 - (-4.0_f64 / 48_000.0).exp_m1() / (-4.0_f64).exp_m1();
    assert_near(output[0], (0.25 * coefficient) as f32, 1e-6);
}

#[test]

fn stdlib_fft_impulse_compile_and_run() {
    let frames = 2;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_FFT_IMPULSE_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 1);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 8.0, 1e-4);
    }
}

#[test]

fn stdlib_complex_mul_assign_overlapping_arguments() {
    for scalar in ["f32", "f64"] {
        let source = format!(
            r#"
import std/complex
outs 4
init:
  direct: std::complex::Complex<{scalar}>
  values: std::complex::Complex<{scalar}>[2]
  index = 1
sample:
  direct.set(1.0, 2.0)
  direct.mul_assign(direct)
  values[index].re = 1.0
  values[index].im = 2.0
  values[index].mul_assign(values[99])
  out1 = f32(direct.re)
  out2 = f32(direct.im)
  out3 = f32(values[index].re)
  out4 = f32(values[index].im)
"#
        );
        let (mut instance, _, out_channels) = compile_instance(&source, 1);
        assert_eq!(out_channels, 4);
        let mut output = [0.0_f32; 4];
        process_interleaved(&mut instance, &[], &mut output, 1).expect("process should succeed");
        assert_eq!(output, [-3.0, 4.0, -3.0, 4.0], "{scalar}");
    }
}

#[test]
fn stdlib_complex_struct_compile_and_run() {
    let frames = 1;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_COMPLEX_STRUCT_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 4);

    let mut output = vec![0.0_f32; frames * out_channels];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    assert_near(output[0], 11.0, 1e-6);

    assert_near(output[1], 2.0, 1e-6);

    assert_near(output[2], 125.0_f32.sqrt(), 1e-5);

    assert_near(output[3], 2.0_f32.atan2(11.0), 1e-5);
}

#[test]

fn stdlib_complex_polar_f64_compile_and_run() {
    let frames = 1;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_COMPLEX_POLAR_F64_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 3);

    let mut output = vec![0.0_f32; frames * out_channels];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    assert_near(output[0], 0.5_f32.cos(), 1e-5);

    assert_near(output[1], -0.5_f32.sin(), 1e-5);

    assert_near(output[2], 1.0, 1e-6);
}

#[test]

fn stdlib_fft_f64_impulse_compile_and_run() {
    let frames = 2;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_FFT_IMPULSE_F64_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 1);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 8.0, 1e-4);
    }
}

#[test]

fn stdlib_fft_real_packed_compile_and_run() {
    let frames = 2;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_FFT_REAL_PACKED_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 1);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 5.0, 1e-4);
    }
}

#[test]

fn stdlib_fft_real_packed_roundtrip_compile_and_run() {
    let frames = 2;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_FFT_REAL_PACKED_ROUNDTRIP_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 4);

    let mut output = vec![0.0_f32; frames * out_channels];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for frame in 0..frames {
        let base = frame * out_channels;

        assert_near(output[base], 1.0, 1e-4);

        assert_near(output[base + 1], 2.0, 1e-4);

        assert_near(output[base + 2], 3.0, 1e-4);

        assert_near(output[base + 3], 4.0, 1e-4);
    }
}

#[test]
fn stdlib_fft_external_namespace_generic_field_method_compile_and_run() {
    let src = r#"
import std/fft

namespace Wrap<N = 8>:
  struct Real<T>:
    fft: std::fft<N>::FFT<T>

    def forward(self, input: T[], packed: T[]):
      self.fft.forward_real_packed(input, packed)

outs 1

init:
  w: Wrap<8>::Real<f32>
  input: f32[8]
  packed: f32[8]
  input[0] = 1.0
  input[1] = 0.0
  input[2] = 0.0
  input[3] = 0.0
  input[4] = 0.0
  input[5] = 0.0
  input[6] = 0.0
  input[7] = 0.0

sample:
  w.forward(input, packed)
  out1 = packed[0] + packed[1] + packed[2] + packed[3] + packed[4] + packed[5] + packed[6] + packed[7]
"#;

    let frames = 2;
    let (mut instance, in_channels, out_channels) = compile_instance(src, frames);

    assert_eq!(in_channels, 0);
    assert_eq!(out_channels, 1);

    let mut output = vec![0.0_f32; frames];
    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 5.0, 1e-6);
    }
}

#[test]

fn stdlib_fft_real_spectrum_helpers_compile_and_run() {
    let frames = 2;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_FFT_REAL_SPECTRUM_HELPERS_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 4);

    let mut output = vec![0.0_f32; frames * out_channels];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for frame in 0..frames {
        let base = frame * out_channels;

        assert_near(output[base], 5.0, 1e-4);

        assert_near(output[base + 1], 5.0, 1e-4);

        assert_near(output[base + 2], -0.5 * std::f32::consts::PI, 1e-4);

        assert_near(output[base + 3], 13.0, 1e-6);
    }
}

#[test]

fn stdlib_stft_hann_window_compile_and_run() {
    let frames = 2;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_STFT_HANN_WINDOW_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 4);

    let mut output = vec![0.0_f32; frames * out_channels];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for frame in 0..frames {
        let base = frame * out_channels;

        assert_near(output[base], 0.941_275_5, 1e-4);

        assert_near(output[base + 1], 0.376_510_2, 1e-4);

        assert_near(output[base + 2], 0.188_255_1, 1e-4);

        assert_near(output[base + 3], 13.0, 1e-6);
    }
}

#[test]

fn stdlib_stft_default_hann_window_compile_and_run() {
    let frames = 2;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_STFT_DEFAULT_HANN_WINDOW_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 2);

    let mut output = vec![0.0_f32; frames * out_channels];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for frame in 0..frames {
        let base = frame * out_channels;

        assert_near(output[base], 1.5, 1e-6);

        assert_near(output[base + 1], 2.25, 1e-6);
    }
}

#[test]

fn stdlib_realfft_struct_compile_and_run() {
    let frames = 128;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_REALFFT_STRUCT_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 1);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    assert!(
        output.iter().any(|v| v.abs() > 1e-4),
        "real fft proc should produce non-zero output after its frame latency"
    );
}

#[test]

fn stdlib_realfft_matches_full_complex_reference() {
    let frames = 64;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_REALFFT_REFERENCE_EXAMPLE, frames);

    assert_eq!(in_channels, 0);
    assert_eq!(out_channels, 1);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    assert_near(output[frames - 1], 0.0, 2e-4);
}

#[test]
fn stdlib_real_transform_roundtrips_non_windowed_blocks() {
    let frames = 2;
    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_REAL_TRANSFORM_ROUNDTRIP_EXAMPLE, frames);

    assert_eq!(in_channels, 0);
    assert_eq!(out_channels, 4);

    let mut output = vec![0.0_f32; frames * out_channels];
    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for frame in 0..frames {
        let base = frame * out_channels;
        assert_near(output[base], 0.25, 1e-5);
        assert_near(output[base + 1], -0.5, 1e-5);
        assert_near(output[base + 2], 0.5, 1e-5);
        assert_near(output[base + 3], -0.25, 1e-5);
    }
}

#[test]

fn stdlib_realfft_namespaced_proc_compile_and_run() {
    let frames = 128;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_REALFFT_NAMESPACED_PROC_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 1);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    assert!(
        output.iter().any(|v| v.abs() > 1e-4),
        "namespaced real fft proc should produce non-zero output after its frame latency"
    );
}

#[test]

fn stdlib_realfft_hann_ola_passthrough_compile_and_run() {
    let frames = 2048;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_REALFFT_HANN_OLA_PASSTHROUGH_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 3);

    let mut output = vec![0.0_f32; frames * out_channels];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    let mut peak = 0.0_f32;

    for frame in 256..frames {
        let base = frame * out_channels;

        peak = peak.max(output[base].abs());

        assert_near(output[base + 1], 32.0, 1e-6);

        assert_near(output[base + 2], 32.0, 1e-6);
    }

    assert!(

        peak < 5e-4,

        "hann overlap-add passthrough should reconstruct the delayed signal closely, peak error was {peak}"

    );
}

#[test]
fn stdlib_realifft_hann_waits_for_stable_overlap_normalization() {
    let frames = 64;
    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_REALIFFT_HANN_PRIMING_EXAMPLE, frames);

    assert_eq!(in_channels, 0);
    assert_eq!(out_channels, 1);

    let mut output = vec![0.0_f32; frames];
    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    assert!(output[..32].iter().all(|sample| *sample == 0.0));
    assert!(output[32..].iter().any(|sample| sample.abs() > 1e-4));
    assert!(output.iter().all(|sample| sample.is_finite()));
    let peak = output
        .iter()
        .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
    assert!(peak <= 2.0, "primed overlap-add peak was {peak}");
}

#[test]
fn stdlib_realifft_hann_reprimes_after_becoming_inactive() {
    let frames = 160;
    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_REALIFFT_HANN_PRIMING_EXAMPLE, frames);

    assert_eq!(in_channels, 0);
    assert_eq!(out_channels, 1);

    let mut output = vec![0.0_f32; frames];
    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    assert!(
        output[128..].iter().all(|sample| *sample == 0.0),
        "an isolated Hann frame after inactivity must wait for a new overlapping frame"
    );
}

#[test]
fn stdlib_realifft_first_frame_uses_compile_time_twiddles() {
    let frames = 64;
    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_REALIFFT_FIRST_FRAME_EXAMPLE, frames);

    assert_eq!(in_channels, 0);
    assert_eq!(out_channels, 1);

    let mut output = vec![0.0_f32; frames];
    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    let peak_error = output
        .iter()
        .copied()
        .fold(0.0_f32, |peak, error| peak.max(error));
    assert!(
        peak_error < 2e-5,
        "first-frame inverse error was {peak_error}"
    );
}

#[test]

fn stdlib_convolution_time_domain_event_compile_and_run() {
    let frames = 8;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_CONVOLUTION_TIME_DOMAIN_EVENT_EXAMPLE, frames);

    assert_eq!(in_channels, 1);

    assert_eq!(out_channels, 1);

    let idx = instance
        .event_index("set_ir")
        .expect("set_ir event must exist");

    let mut payload = Vec::new();

    payload.extend_from_slice(&1.0_f32.to_ne_bytes());

    payload.extend_from_slice(&0.5_f32.to_ne_bytes());

    payload.extend_from_slice(&0.25_f32.to_ne_bytes());

    payload.extend_from_slice(&0.0_f32.to_ne_bytes());

    trigger_event_by_index_checked(
        &mut instance,
        idx,
        &payload,
        onda_runtime::ExecutionOutput::none(),
    )
    .expect("event trigger should succeed");

    let input = vec![1.0_f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &input, &mut output, frames)
        .expect("process should succeed");

    assert_near(output[0], 1.0, 1e-6);

    assert_near(output[1], 0.5, 1e-6);

    assert_near(output[2], 0.25, 1e-6);

    assert_near(output[3], 0.0, 1e-6);

    for sample in output.iter().skip(4) {
        assert_near(*sample, 0.0, 1e-6);
    }
}

#[test]

fn stdlib_convolution_time_domain_mirrored_history_wraps_at_capacity() {
    let frames = 12;
    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_CONVOLUTION_TIME_DOMAIN_WRAP_EXAMPLE, frames);

    assert_eq!(in_channels, 1);
    assert_eq!(out_channels, 1);

    let input = [
        1.0_f32, -0.5, 0.25, 2.0, -1.0, 0.75, 0.125, -0.25, 1.5, -2.0, 0.5, 1.0,
    ];
    let mut output = vec![0.0_f32; frames];
    process_interleaved(&mut instance, &input, &mut output, frames)
        .expect("process should succeed");

    for frame in 0..frames {
        let previous = frame.checked_sub(1).map_or(0.0, |previous| input[previous]);
        let expected = input[frame] * 0.75 - previous * 0.25;
        assert_near(output[frame], expected, 1e-6);
    }
}

#[test]

fn stdlib_convolution_block_compile_and_run() {
    let frames = 8;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_CONVOLUTION_BLOCK_EXAMPLE, frames);

    assert_eq!(in_channels, 1);

    assert_eq!(out_channels, 1);

    let input = vec![1.0_f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &input, &mut output, frames)
        .expect("process should succeed");

    assert_near(output[0], 0.0, 1e-5);

    assert_near(output[1], 0.0, 1e-5);

    assert_near(output[2], 0.0, 1e-5);

    assert_near(output[3], 0.0, 1e-5);

    assert_near(output[4], 1.0, 1e-4);

    assert_near(output[5], 0.5, 1e-4);

    assert_near(output[6], 0.25, 1e-4);

    assert_near(output[7], 0.0, 1e-4);
}

#[test]
fn block_convolver_instance_latency_aligns_parallel_graph_and_matches_oversampled_impulses() {
    // 1x graph dry/wet alignment using `conv.latency` directly in a delayed graph edge!
    let graph_source = r#"
import std/convolution

ins<f32> 1
outs<f32> 2

init:
  conv = std::convolution<256, 4>::BlockConvolver<f32>()
  ir: f32[1] = [1.0]
  conv.set_offset(0)
  conv.set_impulse(ir)

latency conv.latency

graph:
  in1 >> conv.in1
  conv.out1 >> out1
  in1 >>[conv.latency] out2
"#;
    let typed = analyze(parse_program(graph_source).unwrap()).unwrap();
    assert_eq!(typed.latency_samples, 128);
    let frames = 320;
    let (mut instance, in_channels, out_channels) = compile_instance(graph_source, frames);
    assert_eq!(in_channels, 1);
    assert_eq!(out_channels, 2);
    assert_eq!(instance.latency_samples(), 128);
    let mut input = vec![0.0_f32; frames];
    input[10] = 0.5;
    let mut output = vec![0.0_f32; frames * 2];
    process_interleaved(&mut instance, &input, &mut output, frames)
        .expect("process should succeed");
    let (pairs, _) = output.as_chunks::<2>();
    let wet: Vec<f32> = pairs.iter().map(|pair| pair[0]).collect();
    let dry: Vec<f32> = pairs.iter().map(|pair| pair[1]).collect();
    let peak = |samples: &[f32]| {
        let (index, value) = samples
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
            .unwrap();
        assert!(value.abs() > 0.1);
        index
    };
    assert_eq!(peak(&wet), 10 + 128);
    assert_eq!(peak(&dry), 10 + 128);

    // Oversampled impulse alignment at 1x, 2x, 4x via `latency conv.latency`.
    for factor in [1, 2, 4] {
        let source = format!(
            r#"
import std/convolution
outs<f64> 2
init:
  conv = std::convolution<256, 4>::BlockConvolver<f32>()
  ir: f32[1] = [1.0]
  conv.set_offset(0)
  conv.set_impulse(ir)
  n = 0
latency conv.latency
sample {factor}:
  x: f32 = 0.0
  if n == 128:
    x = 0.5
  out1 = f64(x)
  out2 = f64(conv(x))
  n += 1
"#
        );
        let typed = analyze(parse_program(&source).unwrap()).unwrap();
        let outputs = render_f64(&source, 48_000.0, 320);
        let peak_f64 = |channel: &[f64]| {
            let (index, value) = channel
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
                .unwrap();
            assert!(value.abs() > 0.01);
            index
        };
        let observed = (peak_f64(&outputs[1]) - peak_f64(&outputs[0])) as u32;
        assert_eq!(observed, (128 / factor) as u32);
        assert_eq!(typed.latency_samples, observed);
    }

    // Rate-inheriting proc reads child `.latency` consistently across `init`, `block`, `event`,
    // `event`/`delegate` defaults, and `sample` when instantiated inside a 4x oversampled caller.
    let inherited_source = r#"
proc Delay:
  latency 128 / i32(SR / HOST_SR)
  sample:
    out1 = in1

proc Wrapper:
  outs<f64> 5
  init:
    d = Delay()
    init_lat = d.latency
    block_lat = 0
    event_lat = 0
    default_lat = 0
  delegate reported(samples: i32 = d.latency)
  event refresh(default_offset: i32 = d.latency):
    event_lat = d.latency
    default_lat = default_offset
    reported()
  block:
    block_lat = d.latency
    sample:
      out1 = f64(init_lat) + f64(d(in1)) * 0.0
      out2 = f64(block_lat)
      out3 = f64(event_lat)
      out4 = f64(d.latency)
      out5 = f64(default_lat)

proc Main:
  outs<f64> 6
  init:
    w = Wrapper()
    delegate_lat = 0
  when w.reported(samples):
    delegate_lat = samples
  block:
    w.refresh()
    sample 4:
      a, b, c, d, e = w(0.0)
      out1 = a
      out2 = b
      out3 = c
      out4 = d
      out5 = e
      out6 = f64(delegate_lat)
"#;
    let outputs = render_f64(inherited_source, 48_000.0, 128);
    for (channel, values) in outputs.iter().enumerate() {
        let steady = *values.last().unwrap();
        assert!(
            (steady - 32.0).abs() < 1e-2,
            "channel {channel} expected 32.0 at 4x inherited clock, got {steady}"
        );
    }
}

#[test]
fn stdlib_convolution_block_spreads_multi_partition_work_without_changing_output() {
    let frames = 40;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_CONVOLUTION_BLOCK_SPREAD_EXAMPLE, frames);

    assert_eq!(in_channels, 1);
    assert_eq!(out_channels, 1);

    let mut input = vec![0.0_f32; frames];
    input[..8].copy_from_slice(&[0.75, -0.25, 0.5, 0.125, -0.4, 0.2, 0.1, -0.05]);

    let impulse = [
        1.0_f32, -0.5, 0.25, 0.125, -0.75, 0.3, -0.2, 0.1, 0.05, -0.04, 0.03, -0.02, 0.01,
    ];
    let mut expected = vec![0.0_f32; frames];
    let latency = 4;
    for (output_frame, expected_sample) in expected.iter_mut().enumerate().skip(latency) {
        let convolution_frame = output_frame - latency;
        for (tap, coefficient) in impulse.iter().copied().enumerate() {
            if tap <= convolution_frame {
                *expected_sample += input[convolution_frame - tap] * coefficient;
            }
        }
    }

    let mut output = vec![0.0_f32; frames];
    process_interleaved(&mut instance, &input, &mut output, frames)
        .expect("process should succeed");

    for (frame, (actual, expected)) in output
        .iter()
        .copied()
        .zip(expected.iter().copied())
        .enumerate()
    {
        assert_near(actual, expected, 2e-4);
        assert!(actual.is_finite(), "frame {frame} must be finite");
    }
}

#[test]

fn stdlib_convolution_zero_latency_compile_and_run() {
    let frames = 8;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_CONVOLUTION_ZERO_LATENCY_EXAMPLE, frames);

    assert_eq!(in_channels, 1);

    assert_eq!(out_channels, 1);

    let input = vec![1.0_f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &input, &mut output, frames)
        .expect("process should succeed");

    assert_near(output[0], 1.0, 1e-4);

    assert_near(output[1], 0.5, 1e-4);

    assert_near(output[2], 0.25, 1e-4);

    assert_near(output[3], 0.0, 1e-4);

    assert_near(output[4], 0.125, 1e-4);

    for sample in output.iter().skip(5) {
        assert_near(*sample, 0.0, 1e-4);
    }
}

#[test]
fn stdlib_convolution_incremental_loading_preserves_the_impulse() {
    let frames = 4;
    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_CONVOLUTION_TASK_LOADED_EXAMPLE, frames);
    assert_eq!(in_channels, 1);
    assert_eq!(out_channels, 1);

    let silence = [0.0_f32; 4];
    let mut output = [99.0_f32; 4];
    for _ in 0..4 {
        process_interleaved(&mut instance, &silence, &mut output, frames)
            .expect("task loading block should process");
        assert_eq!(output, [0.0; 4]);
    }

    let impulse = [1.0_f32, 0.0, 0.0, 0.0];
    process_interleaved(&mut instance, &impulse, &mut output, frames)
        .expect("task completion block should process");
    for (actual, expected) in output.iter().zip([1.0, 0.5, 0.25, 0.125]) {
        assert_near(*actual, expected, 1e-4);
    }

    process_interleaved(&mut instance, &silence, &mut output, frames)
        .expect("partitioned tail block should process");
    for (actual, expected) in output.iter().zip([-0.5, 0.3, -0.2, 0.1]) {
        assert_near(*actual, expected, 2e-4);
    }

    let reload = instance
        .event_index("reload_impulse")
        .expect("reload event should exist");
    trigger_event_by_index_checked(
        &mut instance,
        reload,
        &[],
        onda_runtime::ExecutionOutput::none(),
    )
    .expect("reload event should succeed");
    for _ in 0..4 {
        process_interleaved(&mut instance, &silence, &mut output, frames)
            .expect("reloading block should process");
        assert_eq!(output, [0.0; 4]);
    }
    process_interleaved(&mut instance, &impulse, &mut output, frames)
        .expect("reloaded task completion block should process");
    for (actual, expected) in output.iter().zip([1.0, 0.5, 0.25, 0.125]) {
        assert_near(*actual, expected, 1e-4);
    }
}

#[test]
fn stdlib_convolution_counts_incremental_loading_windows() {
    let frames = 128;
    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_CONVOLUTION_WINDOW_COUNT_EXAMPLE, frames);
    assert_eq!(in_channels, 0);
    assert_eq!(out_channels, 1);

    let mut output = vec![0.0_f32; frames * out_channels];
    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in output {
        assert_eq!(sample, 54.0);
    }
}

#[test]

fn stdlib_convolution_zero_latency_aligns_every_non_uniform_stage() {
    let frames = 8_304;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_CONVOLUTION_ZERO_LATENCY_MULTISTAGE_EXAMPLE, frames);

    assert_eq!(in_channels, 1);
    assert_eq!(out_channels, 1);

    let mut input = vec![0.0_f32; frames];
    input[0] = 1.0;

    let mut expected = vec![0.0_f32; frames];
    for (frame, value) in [
        (0, 0.75),
        (127, -0.5),
        (128, 0.375),
        (511, -0.25),
        (512, 0.2),
        (2_047, -0.15),
        (2_048, 0.125),
        (8_191, -0.1),
        (8_192, 0.075),
        (8_199, -0.05),
    ] {
        expected[frame] = value;
    }

    let assert_matches = |output: &[f32]| {
        for (frame, (actual, expected)) in output
            .iter()
            .copied()
            .zip(expected.iter().copied())
            .enumerate()
        {
            let error = (actual - expected).abs();
            assert!(
                error < 2e-3,
                "frame {frame}: expected {expected}, got {actual}, error {error}"
            );
        }
    };

    let mut output = vec![0.0_f32; frames];
    process_interleaved(&mut instance, &input, &mut output, frames)
        .expect("process should succeed");
    assert_matches(&output);

    let reset = instance
        .event_index("reset_conv")
        .expect("reset_conv event must exist");
    trigger_event_by_index_checked(
        &mut instance,
        reset,
        &[],
        onda_runtime::ExecutionOutput::none(),
    )
    .expect("reset event should succeed");

    output.fill(0.0);
    process_interleaved(&mut instance, &input, &mut output, frames)
        .expect("processing after reset should succeed");
    assert_matches(&output);
}

#[test]

fn stdlib_convolution_zero_latency_with_const_namespace_args_compile_and_run() {
    let frames = 8;

    let (mut instance, in_channels, out_channels) = compile_instance(
        STDLIB_CONVOLUTION_ZERO_LATENCY_CONST_NAMESPACE_EXAMPLE,
        frames,
    );

    assert_eq!(in_channels, 1);

    assert_eq!(out_channels, 1);

    let input = vec![1.0_f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &input, &mut output, frames)
        .expect("process should succeed");

    assert_near(output[0], 1.0, 1e-4);

    assert_near(output[1], 0.5, 1e-4);

    assert_near(output[2], 0.25, 1e-4);

    assert_near(output[3], 0.0, 1e-4);

    assert_near(output[4], 0.125, 1e-4);

    for sample in output.iter().skip(5) {
        assert_near(*sample, 0.0, 1e-4);
    }
}

#[test]

fn stdlib_convolution_zero_latency_large_const_namespace_args_analyze() {
    let parsed = parse_program(STDLIB_CONVOLUTION_ZERO_LATENCY_LARGE_CONST_ANALYZE_EXAMPLE)
        .expect("parse should succeed");

    let _typed = analyze_with_options(
        parsed,
        AnalysisOptions {
            sample_rate: 44_100.0,

            block_size: 1024,
        },
    )
    .expect("semantic analysis should succeed");
}

#[test]

fn stdlib_convolution_zero_latency_large_const_wrapper_namespace_analyze() {
    let parsed = parse_program(STDLIB_CONVOLUTION_ZERO_LATENCY_LARGE_CONST_WRAPPER_ANALYZE_EXAMPLE)
        .expect("parse should succeed");

    let _typed = analyze_with_options(
        parsed,
        AnalysisOptions {
            sample_rate: 44_100.0,

            block_size: 1024,
        },
    )
    .expect("semantic analysis should succeed");
}

#[test]

fn stdlib_convolution_generic_f64_compile_and_run() {
    let frames = 8;

    let (mut instance, in_channels, out_channels) =
        compile_instance(STDLIB_CONVOLUTION_F64_EXAMPLE, frames);

    assert_eq!(in_channels, 1);

    assert_eq!(out_channels, 1);

    let input = vec![1.0_f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &input, &mut output, frames)
        .expect("process should succeed");

    assert_near(output[0], 1.0, 1e-4);

    assert_near(output[1], 0.5, 1e-4);

    assert_near(output[2], 0.25, 1e-4);

    assert_near(output[3], 0.0, 1e-4);
}

#[test]

fn nested_struct_field_and_method_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) = compile_instance(NESTED_STRUCT_FIELD_AND_METHOD_EXAMPLE, frames);

    let mut outputs = vec![0.0_f32; frames * 2];

    process_interleaved(&mut instance, &[], &mut outputs, frames).expect("process should succeed");

    for frame in 0..frames {
        let base = frame * 2;

        assert_near(outputs[base], 1.5, 1e-6);

        assert_near(outputs[base + 1], 4.0, 1e-6);
    }
}

#[test]

fn multiline_struct_method_call_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) = compile_instance(MULTILINE_STRUCT_METHOD_CALL_EXAMPLE, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 2.75, 1e-6);
    }
}

#[test]

fn nested_generic_struct_array_field_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) = compile_instance(NESTED_GENERIC_STRUCT_ARRAY_FIELD_EXAMPLE, frames);

    let mut outputs = vec![0.0_f32; frames * 2];

    process_interleaved(&mut instance, &[], &mut outputs, frames).expect("process should succeed");

    for frame in 0..frames {
        let base = frame * 2;

        assert_near(outputs[base], 1.0, 1e-6);

        assert_near(outputs[base + 1], 3.0, 1e-6);
    }
}

#[test]

fn stdlib_fft_rejects_zero_size() {
    let parsed = parse_program(STDLIB_FFT_ZERO_SIZE_ERROR_EXAMPLE).expect("parse should succeed");

    let result = analyze(parsed);

    assert!(
        result.is_err(),
        "semantic analysis should reject zero-sized std::fft instantiations"
    );
}

#[test]

fn analyze_mutable_typed_array_param() {
    let src = r#"

outs { out1 }

init {

  data: f32[4] = [1.0, 2.0, 3.0, 4.0]

}

def write_first(arr: f32[]) {

  arr[0] = 9.0

  return arr[0]

}

sample {

  out1 = write_first(data)

}

"#;

    let parsed = parse_program(src).expect("parse should succeed");

    let result = analyze(parsed);

    assert!(
        result.is_ok(),
        "analysis should allow mutable array params in def: {:?}",
        result.err()
    );
}

#[test]

fn analyze_mutable_buffer_param() {
    let src = r#"

ins { in1 }

outs { out1 }

buffers { buf }

def write_first(b: buffer<f32>, x: f32) {

  b[0] = x

  return b[0]

}

sample {

  out1 = write_first(buf, in1)

}

"#;

    let parsed = parse_program(src).expect("parse should succeed");

    let result = analyze(parsed);

    assert!(
        result.is_ok(),
        "analysis should allow mutable buffer params in def: {:?}",
        result.err()
    );
}

// Test generic struct def param (monomorphization)

#[test]

fn analyze_generic_struct_def_param() {
    let src = r#"

outs { out1 }

struct Box<T> {

  value: T = 0.0

}

def unbox(b: Box) {

  return b.value

}

init {

  mybox = Box<f32>(value = 42.0)

}

sample {

  out1 = unbox(mybox)

}

"#;

    let parsed = parse_program(src).expect("parse should succeed");

    let result = analyze(parsed);

    assert!(
        result.is_ok(),
        "analysis should succeed for generic struct def param: {:?}",
        result.err()
    );
}

// Test generic struct def param compiles and runs

const DEF_GENERIC_STRUCT_PARAM: &str = r#"

outs { out1 }

struct Box<T> {

  value: T = 0.0

}

def unbox(b: Box) {

  return b.value

}

init {

  mybox = Box<f32>(value = 42.0)

}

sample {

  out1 = unbox(mybox)

}

"#;

#[test]

fn def_generic_struct_param_compiles_and_runs() {
    let frames = 2;

    let (mut instance, _, _) = compile_instance(DEF_GENERIC_STRUCT_PARAM, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 42.0, 1e-6);
    }
}

// ── Array param ABI fix tests (ptr+len) ──────────────────────────────

const ARRAY_PARAM_SUM_EXAMPLE: &str = r#"

outs { out1 }

init {

    data: f32[4]

    data[0] = 1.0

    data[1] = 2.0

    data[2] = 3.0

    data[3] = 4.0

}

def sum_array(arr: f32[]) {

    total = 0.0

    n = arr.len()

    for i in 0..n {

        total = total + arr[i]

    }

    return total

}

sample {

    out1 = sum_array(data)

}

"#;

#[test]

fn array_param_sum_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) = compile_instance(ARRAY_PARAM_SUM_EXAMPLE, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 10.0, 1e-6);
    }
}

const ARRAY_PARAM_SINGLE_DEF_EXAMPLE: &str = r#"

outs { out1 }

init {

    data: f32[2]

    data[0] = 10.0

    data[1] = 20.0

}

def first(arr: f32[]) { return arr[0] }

sample {

    out1 = first(data)

}

"#;

#[test]

fn array_param_single_def_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) = compile_instance(ARRAY_PARAM_SINGLE_DEF_EXAMPLE, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 10.0, 1e-6);
    }
}

const ARRAY_PARAM_DEF_TO_DEF_EXAMPLE: &str = r#"

outs { out1 }

init {

    data: f32[2]

    data[0] = 10.0

    data[1] = 20.0

}

def first(arr: f32[]) { return arr[0] }

def wrap_first(arr: f32[]) { return first(arr) }

sample {

    out1 = wrap_first(data)

}

"#;

#[test]

fn array_param_def_to_def_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) = compile_instance(ARRAY_PARAM_DEF_TO_DEF_EXAMPLE, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 10.0, 1e-6);
    }
}

const ARRAY_PARAM_LEN_FORWARDED_EXAMPLE: &str = r#"

outs { out1 }

init {

    data: f32[3]

    data[0] = 5.0

    data[1] = 10.0

    data[2] = 15.0

}

def get_len(arr: f32[]) { return arr.len() }

sample {

    out1 = get_len(data)

}

"#;

#[test]

fn array_param_len_forwarded_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) = compile_instance(ARRAY_PARAM_LEN_FORWARDED_EXAMPLE, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 3.0, 1e-6);
    }
}

const ARRAY_PARAM_MUTATION_EXAMPLE: &str = r#"

outs { out1 }

init {

    data: f32[4]

    data[0] = 1.0

    data[1] = 2.0

    data[2] = 3.0

    data[3] = 4.0

}

def write_and_sum(arr: f32[]) {

    arr[0] = arr[1] + arr[2]

    return arr[0] + arr[3]

}

sample {

    out1 = write_and_sum(data)

}

"#;

#[test]

fn array_param_mutation_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) = compile_instance(ARRAY_PARAM_MUTATION_EXAMPLE, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 9.0, 1e-6);
    }
}

const BUFFER_PARAM_MUTATION_EXAMPLE: &str = r#"

ins { in1 }

outs { out1 }

buffers { buf: buffer<f32> }

def write_first(b: buffer<f32>, x: f32) {

    b[0] = x

    return b[0]

}

sample {

    out1 = write_first(buf, in1)

}

"#;

#[test]

fn buffer_param_mutation_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) = compile_instance(BUFFER_PARAM_MUTATION_EXAMPLE, frames);

    let input: Vec<f32> = (0..frames).map(|n| (n + 1) as f32 * 0.25).collect();

    let mut output = vec![0.0_f32; frames];

    let buf_idx = instance.buffer_index("buf").expect("buf");

    let mut buf_data = vec![0.0_f32; frames];

    bind_buffer(
        &mut instance,
        buf_idx,
        buf_data.as_mut_ptr() as *mut u8,
        frames,
        1,
        48_000.0,
        PrimitiveType::F32,
    )
    .expect("bind");

    process_interleaved(&mut instance, &input, &mut output, frames)
        .expect("process should succeed");

    for (idx, sample) in output.iter().enumerate() {
        assert_near(*sample, input[idx], 1e-6);
    }
}

const UNTYPED_ARRAY_PARAM_FROM_INIT_ARRAY_EXAMPLE: &str = r#"

outs { out1 }

init {

    data = [0.5, 1.0, 2.5]

}

def sum_first_last(arr: []) {

    return arr[0] + arr[2]

}

sample {

    out1 = sum_first_last(data)

}

"#;

#[test]

fn untyped_array_param_from_init_array_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) =
        compile_instance(UNTYPED_ARRAY_PARAM_FROM_INIT_ARRAY_EXAMPLE, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 3.0, 1e-6);
    }
}

const GENERIC_STRUCT_ARRAY_EXPLICIT_F32_TYPE_ARG_EXAMPLE: &str = r#"

outs { out1 }

struct Stereo<T> {

  v: T[2]

}

init {

  data: Stereo<f32>[1000]

}

sample {

  s = data[10]

  s.v[0] = 0.5

  s.v[1] = 1.5

  out1 = s.v[0] + s.v[1]

}

"#;

#[test]

fn generic_struct_array_explicit_f32_type_arg_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) =
        compile_instance(GENERIC_STRUCT_ARRAY_EXPLICIT_F32_TYPE_ARG_EXAMPLE, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 2.0, 1e-6);
    }
}

const GENERIC_STRUCT_ARRAY_IMPLICIT_DEFAULT_F32_EXAMPLE: &str = r#"

outs { out1 }

struct Stereo<T> {

  v: T[2]

}

init {

  data: Stereo[1000]

}

sample {

  s = data[10]

  s.v[0] = 1.0

  s.v[1] = 2.0

  out1 = s.v[0] + s.v[1]

}

"#;

const GENERIC_STRUCT_ARRAY_INDEXED_METHOD_CALLS_EXAMPLE: &str = r#"

outs { out1 }

struct Complex<T> {

  re: T

  im: T

  def set(self, re, im) {

    self.re = re

    self.im = im

  }

  def mul_parts(self, re, im) {

    old_re = self.re

    old_im = self.im

    self.re = old_re * re - old_im * im

    self.im = old_re * im + old_im * re

  }

  def sum(self) {

    return self.re + self.im

  }

}

init {

  bins: Complex<f32>[4]

}

sample {

  bins[1].set(1.0, 2.0)

  bins[1].mul_parts(3.0, -4.0)

  out1 = bins[1].sum()

}

"#;

const GENERIC_STRUCT_ARRAY_INDEXED_METHOD_CALLS_F64_EXAMPLE: &str = r#"

outs { out1 }

struct Complex<T> {

  re: T

  im: T

  def set_polar(self, magnitude, phase) {

    self.re = magnitude * cos(phase)

    self.im = magnitude * sin(phase)

  }

  def conjugate(self) {

    self.im = -self.im

  }

  def scale_assign(self, gain) {

    self.re = self.re * gain

    self.im = self.im * gain

  }

  def sum(self) {

    return self.re + self.im

  }

}

init {

  bins: Complex<f64>[4]

}

sample {

  bins[0].set_polar(f64(2.0), f64(0.5))

  bins[0].conjugate()

  bins[0].scale_assign(f64(0.5))

  out1 = f32(bins[0].sum())

}

"#;

const STDLIB_COMPLEX_ARRAY_INDEXED_METHOD_CALLS_EXAMPLE: &str = r#"

import std/complex

outs { out1 }

init {

  bins: std::complex::Complex<f32>[4]

}

sample {

  bins[1].set(1.0, 2.0)

  bins[1].mul_parts(3.0, -4.0)

  out1 = bins[1].real() + bins[1].imag()

}

"#;

#[test]

fn generic_struct_array_implicit_default_f32_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) =
        compile_instance(GENERIC_STRUCT_ARRAY_IMPLICIT_DEFAULT_F32_EXAMPLE, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 3.0, 1e-6);
    }
}

#[test]

fn generic_struct_array_indexed_method_calls_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) =
        compile_instance(GENERIC_STRUCT_ARRAY_INDEXED_METHOD_CALLS_EXAMPLE, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 13.0, 1e-6);
    }
}

#[test]

fn generic_struct_array_indexed_method_calls_f64_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) = compile_instance(
        GENERIC_STRUCT_ARRAY_INDEXED_METHOD_CALLS_F64_EXAMPLE,
        frames,
    );

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    let expected = 0.5_f32.cos() - 0.5_f32.sin();

    for sample in &output {
        assert_near(*sample, expected, 1e-5);
    }
}

#[test]

fn stdlib_complex_array_indexed_method_calls_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) =
        compile_instance(STDLIB_COMPLEX_ARRAY_INDEXED_METHOD_CALLS_EXAMPLE, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 13.0, 1e-6);
    }
}

const GENERIC_STRUCT_ARRAY_EXPLICIT_F64_TYPE_ARG_EXAMPLE: &str = r#"

outs { out1 }

struct Stereo<T> {

  v: T[2]

}

init {

  data: Stereo<f64>[1000]

}

sample {

  s = data[10]

  s.v[0] = f64(0.5)

  s.v[1] = f64(1.5)

  out1 = f32(s.v[0] + s.v[1])

}

"#;

#[test]

fn generic_struct_array_explicit_f64_type_arg_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) =
        compile_instance(GENERIC_STRUCT_ARRAY_EXPLICIT_F64_TYPE_ARG_EXAMPLE, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 2.0, 1e-6);
    }
}

const GENERIC_STRUCT_ARRAY_EXPLICIT_I32_TYPE_ARG_EXAMPLE: &str = r#"

outs { out1 }

struct Stereo<T> {

  v: T[2]

}

init {

  data: Stereo<i32>[1000]

}

sample {

  s = data[10]

  s.v[0] = 1

  s.v[1] = 2

  out1 = f32(s.v[0] + s.v[1])

}

"#;

#[test]

fn generic_struct_array_explicit_i32_type_arg_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) =
        compile_instance(GENERIC_STRUCT_ARRAY_EXPLICIT_I32_TYPE_ARG_EXAMPLE, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 3.0, 1e-6);
    }
}

const GENERIC_STRUCT_ARRAY_EXPLICIT_I64_TYPE_ARG_EXAMPLE: &str = r#"

outs { out1 }

struct Stereo<T> {

  v: T[2]

}

init {

  data: Stereo<i64>[1000]

}

sample {

  s = data[10]

  s.v[0] = i64(1)

  s.v[1] = i64(3)

  out1 = f32(s.v[0] + s.v[1])

}

"#;

#[test]

fn generic_struct_array_explicit_i64_type_arg_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) =
        compile_instance(GENERIC_STRUCT_ARRAY_EXPLICIT_I64_TYPE_ARG_EXAMPLE, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 4.0, 1e-6);
    }
}

const GENERIC_STRUCT_ARRAY_EXPLICIT_BOOL_TYPE_ARG_ERROR_EXAMPLE: &str = r#"

outs { out1 }

struct Stereo<T> {

  v: T[2]

}

init {

  data: Stereo<bool>[1000]

}

sample {

  out1 = 0.0

}

"#;

#[test]

fn generic_struct_array_explicit_bool_type_arg_is_rejected() {
    let parsed =
        parse_program(GENERIC_STRUCT_ARRAY_EXPLICIT_BOOL_TYPE_ARG_ERROR_EXAMPLE).expect("parse");

    let errs = analyze(parsed).expect_err("bool generic arg should be rejected");

    assert!(
        errs.iter()
            .any(|d| d.message.contains("bool") && d.message.contains("generic type")),
        "expected bool generic type arg rejection, got {:?}",
        errs
    );
}

const GENERIC_STRUCT_TWO_TYPE_PARAMS_EXPLICIT_TYPE_ARGS_EXAMPLE: &str = r#"

outs { out1 }

struct Pair<T, U> {

  a: T

  b: U

}

init {

  p = Pair<f32, i64>(1.5, i64(2))

}

sample {

  out1 = p.a + f32(p.b)

}

"#;

#[test]

fn generic_struct_two_type_params_explicit_type_args_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) = compile_instance(
        GENERIC_STRUCT_TWO_TYPE_PARAMS_EXPLICIT_TYPE_ARGS_EXAMPLE,
        frames,
    );

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 3.5, 1e-6);
    }
}

const GENERIC_STRUCT_ARRAY_TWO_TYPE_PARAMS_EXPLICIT_TYPE_ARGS_EXAMPLE: &str = r#"

outs { out1 }

struct Pair<T, U> {

  a: T

  b: U

}

init {

  data: Pair<f32, i64>[1000]

}

sample {

  s = data[10]

  s.a = 0.5

  s.b = i64(3)

  out1 = s.a + f32(s.b)

}

"#;

#[test]

fn generic_struct_array_two_type_params_explicit_type_args_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) = compile_instance(
        GENERIC_STRUCT_ARRAY_TWO_TYPE_PARAMS_EXPLICIT_TYPE_ARGS_EXAMPLE,
        frames,
    );

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 3.5, 1e-6);
    }
}

const GENERIC_PROC_TWO_TYPE_PARAMS_EXPLICIT_TYPE_ARGS_EXAMPLE: &str = r#"

proc Duo<T, U> {

  ins {

    in1: T

    in2: U

  }

  outs {

    out1: T

    out2: U

  }

  sample {

    out1 = in1

    out2 = in2

  }

}

outs { out1 }

init {

  p = Duo<f32, i64>()

}

sample {

  p(1.25, i64(2))

  out1 = p.out1 + f32(p.out2)

}

"#;

#[test]

fn generic_proc_two_type_params_explicit_type_args_compile_and_run() {
    let frames = 4;

    let (mut instance, _, _) = compile_instance(
        GENERIC_PROC_TWO_TYPE_PARAMS_EXPLICIT_TYPE_ARGS_EXAMPLE,
        frames,
    );

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 3.25, 1e-6);
    }
}

const TOP_LEVEL_CONST_EVENT_SIZE_EXAMPLE: &str = r#"

const N = 3



proc Voice {

  params { sum = 0.0 }

  outs { out1 }

  events {

    load(values: f32[N]) {

      sum = values[0] + values[1] + values[2]

    }

  }

  sample {

    out1 = sum

  }

}



outs { out1 }

events {

  load(values: f32[N]) {

    voice.load(values)

  }

}

init {

  voice = Voice()

}

sample {

  out1 = voice()

}

"#;

#[test]

fn top_level_consts_can_drive_event_sizes_and_proc_apis() {
    let frames = 4;

    let (mut instance, in_channels, out_channels) =
        compile_instance(TOP_LEVEL_CONST_EVENT_SIZE_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 1);

    let event_idx = instance.event_index("load").expect("load event must exist");

    assert_eq!(instance.event_payload_bytes(event_idx), Some(12));

    let mut payload = Vec::new();

    payload.extend_from_slice(&1.0_f32.to_ne_bytes());

    payload.extend_from_slice(&2.0_f32.to_ne_bytes());

    payload.extend_from_slice(&3.0_f32.to_ne_bytes());

    trigger_event_by_index_checked(
        &mut instance,
        event_idx,
        &payload,
        onda_runtime::ExecutionOutput::none(),
    )
    .expect("event trigger should work");

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 6.0, 1e-6);
    }
}

const CONST_SCOPE_COMPILE_AND_RUN_EXAMPLE: &str = r#"

const N = 3
const X = 0.5
const BASE: i32 = 1
const SCALE: f32 = 2.0



outs { out1 }



def bonus() {


  return X

}



init {


  vals: f32[N] = [0.0, 0.0, 0.0]

  vals[BASE + 1] = 1.25

  seed = vals[2]

}



sample {


  out1 = seed + bonus() + SCALE

}

"#;

#[test]

fn root_consts_work_in_def_init_and_sample_scopes() {
    let frames = 4;

    let (mut instance, _, _) = compile_instance(CONST_SCOPE_COMPILE_AND_RUN_EXAMPLE, frames);

    let mut output = vec![0.0_f32; frames];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in &output {
        assert_near(*sample, 3.75, 1e-6);
    }
}

const CONST_ASSIGN_ERROR_EXAMPLE: &str = r#"

const X = 1

outs { out1 }

sample {

  X = 2

  out1 = 0.0

}

"#;

const CONST_RESERVED_NAME_ERROR_EXAMPLE: &str = r#"

const SR = 1

outs { out1 }

sample {

  out1 = 0.0

}

"#;

const CONST_RUNTIME_INIT_ERROR_EXAMPLE: &str = r#"

const BAD = x

outs { out1 }

sample {

  x = 1.0


  out1 = 0.0

}

"#;

const NAMESPACE_CONST_ACCESS_EXAMPLE: &str = r#"

import std/convolution



outs {

  out1

  out2

}



sample {

  out1 = f32(std::convolution<8, 8>::HopSize)

  out2 = f32(std::convolution::HopSize)

}

"#;

#[test]

fn consts_reject_assignment_reserved_names_and_runtime_initializers() {
    let program =
        parse_program(CONST_ASSIGN_ERROR_EXAMPLE).expect("local const assignment should parse");
    let errs = analyze(program).expect_err("assigning to a const should be rejected");

    assert!(
        errs.iter()
            .any(|d| d.message.contains("cannot assign to constant 'X'")),
        "expected const assignment error, got {:?}",
        errs
    );

    let program =
        parse_program(CONST_RESERVED_NAME_ERROR_EXAMPLE).expect("reserved const name should parse");
    let errs = analyze(program).expect_err("builtin const names should be reserved");

    assert!(
        errs.iter()
            .any(|d| d.message.contains("constant name 'SR' is reserved")),
        "expected reserved const name error, got {:?}",
        errs
    );

    let program = parse_program(CONST_RUNTIME_INIT_ERROR_EXAMPLE)
        .expect("runtime const initializer should parse");
    let errs = analyze(program).expect_err("runtime initializer should be rejected");

    assert!(
        errs.iter()
            .any(|d| d.message.contains("unknown symbol 'x' in expression")),
        "expected compile-time const initializer error, got {:?}",
        errs
    );
}

#[test]

fn namespace_consts_are_accessible_via_qualified_paths() {
    let frames = 4;

    let (mut instance, in_channels, out_channels) =
        compile_instance(NAMESPACE_CONST_ACCESS_EXAMPLE, frames);

    assert_eq!(in_channels, 0);

    assert_eq!(out_channels, 2);

    let mut output = vec![0.0_f32; frames * 2];

    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for frame in 0..frames {
        assert_near(output[frame * 2], 4.0, 1e-6);

        assert_near(output[frame * 2 + 1], 128.0, 1e-6);
    }
}

#[test]
fn stdlib_schroeder_is_a_configurable_namespace() {
    let source = r#"
import std/reverb

outs 2

init:
  reverb = std::reverb::Schroeder<2048, 1024>::Reverb()
  impulse = 1.0

sample:
  reverb(impulse, impulse)
  impulse = 0.0
  out1 = reverb.out1
  out2 = reverb.out2
"#;
    let frames = 1_400;
    let (mut instance, in_channels, out_channels) = compile_instance(source, frames);

    assert_eq!(in_channels, 0);
    assert_eq!(out_channels, 2);

    let mut output = vec![0.0_f32; frames * 2];
    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    assert_near(output[0], 0.0, 1e-6);
    assert_near(output[1], 0.0, 1e-6);
    assert!(output.iter().all(|sample| sample.is_finite()));
    assert!(output
        .as_chunks::<2>()
        .0
        .iter()
        .any(|frame| { frame[0].abs() > 1e-6 || frame[1].abs() > 1e-6 }));
}

#[test]
fn stdlib_complex_value_operations_preserve_their_operands() {
    let source = r#"
import std/complex

outs 10

init:
  a = std::complex::Complex<f64>(1.0, 2.0)
  b = std::complex::Complex<f64>(3.0, -4.0)
  sum = a.added(b)
  difference = a.subtracted(b)
  product = a.multiplied(b)
  scaled = a.scaled(2.0)
  conjugate = a.conjugated()
  polar = std::complex::polar<f64>(2.0, 0.0)

sample:
  out1 = f32(sum.re)
  out2 = f32(sum.im)
  out3 = f32(difference.re)
  out4 = f32(difference.im)
  out5 = f32(product.re)
  out6 = f32(product.im)
  out7 = f32(scaled.re + scaled.im)
  out8 = f32(conjugate.re + conjugate.im)
  out9 = f32(polar.re + polar.im)
  out10 = f32(a.re + a.im)
"#;
    let (mut instance, in_channels, out_channels) = compile_instance(source, 1);

    assert_eq!(in_channels, 0);
    assert_eq!(out_channels, 10);

    let mut output = vec![0.0_f32; out_channels];
    process_interleaved(&mut instance, &[], &mut output, 1).expect("process should succeed");

    assert_eq!(
        output,
        [4.0, -2.0, -2.0, 6.0, 11.0, 2.0, 6.0, -1.0, 2.0, 3.0]
    );
}

#[test]
fn stdlib_biquad_accepts_structured_coefficients() {
    let source = r#"
import std/filter

outs 4

init:
  filter_f32 = std::filter::Biquad<f32>()
  coefficients_f32 = std::filter::BiquadCoefficients<f32>(b0 = 0.5, b1 = 0.5)
  filter_f64 = std::filter::Biquad<f64>()
  coefficients_f64 = std::filter::BiquadCoefficients<f64>(b0 = 0.5, b1 = 0.5)
  lowpass = std::filter::design_lowpass<f32>(1000.0, 0.707107)
  highpass = std::filter::design_highpass<f64>(1000.0, 0.707107)

event configure():
  filter_f32.set_coefficients(coefficients_f32)
  filter_f64.set_coefficients(coefficients_f64)

sample:
  out1 = filter_f32(1.0)
  out2 = f32(filter_f64(f64(1.0)))
  out3 = f32((lowpass.b0 + lowpass.b1 + lowpass.b2) / (1.0 + lowpass.a1 + lowpass.a2))
  out4 = f32((highpass.b0 - highpass.b1 + highpass.b2) / (f64(1.0) - highpass.a1 + highpass.a2))
"#;
    let frames = 2;
    let (mut instance, in_channels, out_channels) = compile_instance(source, frames);

    assert_eq!(in_channels, 0);
    assert_eq!(out_channels, 4);

    let configure = instance
        .event_index("configure")
        .expect("configure event should exist");
    trigger_event_by_index_checked(
        &mut instance,
        configure,
        &[],
        onda_runtime::ExecutionOutput::none(),
    )
    .expect("configure event should succeed");

    let mut output = vec![0.0_f32; frames * out_channels];
    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    assert_near(output[0], 0.5, 1e-6);
    assert_near(output[1], 0.5, 1e-6);
    assert_near(output[4], 1.0, 1e-6);
    assert_near(output[5], 1.0, 1e-6);
    for frame in 0..frames {
        assert_near(output[frame * out_channels + 2], 1.0, 1e-5);
        assert_near(output[frame * out_channels + 3], 1.0, 1e-5);
    }
}

#[test]
fn stdlib_fft_complex_slice_roundtrip() {
    let source = r#"
import std/fft

outs 4

init:
  input: std::complex::Complex<f64>[4]
  input[0].set(1.0, -0.5)
  input[1].set(2.0, 0.25)
  input[2].set(-3.0, 1.5)
  input[3].set(4.0, -2.0)
  output: std::complex::Complex<f64>[4]
  fft: std::fft<4>::FFT<f64>

sample:
  fft.forward_complex(input)
  fft.inverse()
  fft.store_complex(output)
  out1 = f32(output[0].re + output[0].im)
  out2 = f32(output[1].re + output[1].im)
  out3 = f32(output[2].re + output[2].im)
  out4 = f32(output[3].re + output[3].im)
"#;
    let (mut instance, in_channels, out_channels) = compile_instance(source, 1);

    assert_eq!(in_channels, 0);
    assert_eq!(out_channels, 4);

    let mut output = vec![0.0_f32; out_channels];
    process_interleaved(&mut instance, &[], &mut output, 1).expect("process should succeed");

    assert_near(output[0], 0.5, 1e-5);
    assert_near(output[1], 2.25, 1e-5);
    assert_near(output[2], -1.5, 1e-5);
    assert_near(output[3], 2.0, 1e-5);
}

#[test]
fn generic_processor_struct_array_broadcast_runs() {
    let source = r#"
namespace Bank<N = 2>:
  struct Cell<T>:
    value: T

  proc Reader<T>:
    outs<T> 1

    init:
      cells: Cell<T>[N] = Cell<T>(value = T(0.5))

    sample:
      cell = cells[N - 1]
      out1 = cell.value

outs 1

init:
  reader = Bank<3>::Reader<f64>()

sample:
  out1 = f32(reader())
"#;
    let frames = 4;
    let (mut instance, in_channels, out_channels) = compile_instance(source, frames);

    assert_eq!(in_channels, 0);
    assert_eq!(out_channels, 1);

    let mut output = vec![0.0_f32; frames];
    process_interleaved(&mut instance, &[], &mut output, frames).expect("process should succeed");

    for sample in output {
        assert_near(sample, 0.5, 1e-6);
    }
}
