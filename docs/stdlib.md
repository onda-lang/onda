---
title: Standard library
description: Generated reference for Onda's built-in standard-library modules, enums, functions, structs, and processors.
permalink: /docs/stdlib/
section: reference
eyebrow: Language reference
---

# Onda standard library

This page is generated from the standard library embedded in the compiler. Run `scripts/update_stdlib_docs.sh` on Unix or `scripts/update_stdlib_docs.ps1` on Windows after changing `stdlib/`; `npm run docs:stdlib` is the equivalent package command, and CI verifies that the checked-in reference is current. Declarations whose names begin with `_` are implementation helpers and are omitted.

Common utilities are loaded automatically by `std/prelude`; its import list is shown below. Import additional modules explicitly before using their qualified APIs.

## Modules

| Module | Provides |
| --- | --- |
| [`std/math`](#stdmath) | `ampdb`, `clamp`, `cpsmidi`, `cpsoct`, `cubic_interp`, `dbamp`, `expexp`, `explin`, `fract`, `inverse_lerp`, `lerp`, `linexp`, `linlin`, `map`, `midicps`, `midiratio`, `octcps`, `ratiomidi`, `sign`, `smoothstep`, `wrap` |
| [`std/complex`](#stdcomplex) | `Complex`, `polar` |
| [`std/osc`](#stdosc) | `KSine`, `Phasor`, `Pulse`, `Saw`, `SawDown`, `Sine`, `Square`, `Triangle`, `poly_blep` |
| [`std/filter`](#stdfilter) | `Biquad`, `BiquadCoefficients`, `DCBlock`, `OnePole`, `OnePoleMode`, `Resonator`, `Svf`, `SvfMode`, `design_highpass`, `design_lowpass` |
| [`std/env`](#stdenv) | `ADSR`, `AR`, `ASR`, `Decay`, `DecayEnv` |
| [`std/reverb`](#stdreverb) | `Schroeder` |
| [`std/pitch_shift`](#stdpitch_shift) | `BufferSize`, `DualWindow` |
| [`std/noise`](#stdnoise) | `Brown`, `Pink`, `White` |
| [`std/levels`](#stdlevels) | `DB_PER_NAT`, `HALF_PI`, `MIN_FLOAT`, `Pan3db`, `db_to_gain`, `gain_to_db`, `pan_3db`, `pan_linear` |
| [`std/mix`](#stdmix) | `Crossfade`, `MonoToStereo`, `StereoToMono`, `WeightedSum`, `chans` |
| [`std/gain`](#stdgain) | `Constant`, `Db`, `Smoothed`, `SmoothedDb` |
| [`std/pitch`](#stdpitch) | `A4_HZ`, `MIDI_A4`, `MIN_FLOAT`, `hz_to_note`, `note_to_hz`, `ratio_between`, `ratio_from_semitones`, `semitones_from_ratio` |
| [`std/smoothing`](#stdsmoothing) | `Lag`, `LagUD`, `Ramp`, `RampShape`, `Slew`, `lag_coefficient` |
| [`std/dynamics`](#stddynamics) | `Compressor`, `Gate`, `Limiter`, `PeakFollower`, `RmsFollower`, `soft_knee_reduction_db` |
| [`std/delay`](#stddelay) | `Allpass`, `Crossfade`, `CrossfadeDelay`, `Cubic`, `Delay`, `Integer`, `Line`, `Linear`, `Smooth` |
| [`std/sample`](#stdsample) | `Player` |
| [`std/data`](#stddata) | `Data` |
| [`std/fft`](#stdfft) | `Blackman`, `FFT`, `Hamming`, `Hann`, `RealFFT`, `RealIFFT`, `RealTransform`, `Rectangular`, `STFT`, `StreamingWindowKind`, `WindowKind` |
| [`std/convolution`](#stdconvolution) | `BlockConvolver`, `DirectTaps`, `FinalStageCapacity`, `HeadFFTSize`, `HeadStageCapacity`, `HeadStageEnd`, `HopSize`, `LargeFFTSize`, `LargeStageCapacity`, `LargeStageEnd`, `MidFFTSize`, `MidStageCapacity`, `MidStageEnd`, `TailStart`, `TimeDomainConvolver`, `ZeroLatencyConvolver`, `impulse_window_count`, `impulse_window_end`, `stage_window_count` |
| [`std/lookup`](#stdlookup) | `read`, `readC`, `readCW`, `readL`, `readLW`, `write` |
| [`std/random`](#stdrandom) | `RNG_INC`, `RNG_MASK`, `RNG_MULT`, `Rng`, `seed_state`, `step_state` |
| [`std/prelude`](#stdprelude) | Automatically imports `std/math`, `std/lookup`, `std/random` |

## `std/math`

Numeric utilities for interpolation, wrapping, and mapping values between ranges.
Also provides convenient conversions for audio levels and musical pitch.

```onda
import std/math
```

### Unqualified functions

```onda
def clamp<T>(x: T, lo: T, hi: T) -> T:
def lerp<T>(a: T, b: T, t: T) -> T:
def inverse_lerp(a, b, x):
def map(in_lo, in_hi, out_lo, out_hi, x):
def sign(x):
def fract(x):
def wrap(x, lo, hi):
def cubic_interp(y0, y1, y2, y3, t):
def smoothstep(edge0, edge1, x):
def linlin(x, in_lo, in_hi, out_lo, out_hi):
def linexp(x, in_lo, in_hi, out_lo, out_hi):
def explin(x, in_lo, in_hi, out_lo, out_hi):
def expexp(x, in_lo, in_hi, out_lo, out_hi):
def dbamp(db):
def ampdb(amp):
def midicps(note):
def cpsmidi(freq):
def midiratio(semitones):
def ratiomidi(ratio):
def octcps(oct):
def cpsoct(freq):
```

Namespace: `std::math`.

### Functions

```onda
def clamp<T>(x: T, lo: T, hi: T) -> T:
def lerp<T>(a: T, b: T, t: T) -> T:
def inverse_lerp(a, b, x):
def map(in_lo, in_hi, out_lo, out_hi, x):
def sign<T>(x: T) -> T:
def fract(x):
def wrap(x, lo, hi):
def cubic_interp(y0, y1, y2, y3, t):
def smoothstep(edge0, edge1, x):
def linlin(x, in_lo, in_hi, out_lo, out_hi):
def linexp(x, in_lo, in_hi, out_lo, out_hi):
def explin(x, in_lo, in_hi, out_lo, out_hi):
def expexp(x, in_lo, in_hi, out_lo, out_hi):
def dbamp(db):
def ampdb(amp):
def midicps(note):
def cpsmidi(freq):
def midiratio(semitones):
def ratiomidi(ratio):
def octcps(oct):
def cpsoct(freq):
```


## `std/complex`

Complex-number arithmetic with Cartesian and polar representations.
Supports calculations involving magnitude, phase, and frequency-domain signals.

```onda
import std/complex
```

Namespace: `std::complex`.

### Functions

```onda
def polar<T>(magnitude: T, phase: T) -> Complex<T>:
```

### Struct `Complex<T>`

```onda
struct Complex<T>:
  re: T = 0.0
  im: T = 0.0
  def real(self):
  def imag(self):
  def set(self, re, im):
  def clear(self):
  def copy(self, other: Complex):
  def set_polar(self, magnitude, phase):
  def add_assign(self, other: Complex):
  def added(self, other: Complex) -> Complex<T>:
  def add_parts(self, re, im):
  def sub_assign(self, other: Complex):
  def subtracted(self, other: Complex) -> Complex<T>:
  def sub_parts(self, re, im):
  def mul_assign(self, other: Complex):
  def multiplied(self, other: Complex) -> Complex<T>:
  def mul_parts(self, re, im):
  def scale_assign(self, gain):
  def scaled(self, gain) -> Complex<T>:
  def conjugate(self):
  def conjugated(self) -> Complex<T>:
  def power(self):
  def magnitude(self):
  def phase(self):
```


## `std/osc`

Periodic signal generators for synthesis and modulation.
Provides common oscillator waveforms and phase ramps at audio or block rate.

```onda
import std/osc
```

Namespace: `std::osc`.

### Functions

```onda
def poly_blep<T>(t: T, dt: T) -> T:
```

### Processor `Sine`

```onda
proc Sine:
  params:
    freq = 440.0 => update_freq
    amp = 1.0
    phase_offset_rad = 0.0 => update_phase_offset
  events:
    reset(phase_cycles: f32 = 0.0):
```

### Processor `KSine`

```onda
proc KSine:
  params:
    freq = 1.0 => update_freq
    amp = 1.0
    phase_offset_rad = 0.0 => update_phase_offset
  events:
    reset(phase_cycles: f32 = 0.0):
```

### Processor `Phasor<T>`

```onda
proc Phasor<T>:
  outs<T> 1
  params:
    freq: T = 1.0 => update_freq
  events:
    reset(phase_cycles: T = 0.0):
```

### Processor `Saw<T>`

```onda
proc Saw<T>:
  outs<T> 1
  params:
    freq: T = 440.0 => update_freq
    amp: T = 1.0
  events:
    reset(phase_cycles: T = 0.0):
```

### Processor `SawDown<T>`

```onda
proc SawDown<T>:
  outs<T> 1
  params:
    freq: T = 440.0 => update_freq
    amp: T = 1.0
  events:
    reset(phase_cycles: T = 0.0):
```

### Processor `Pulse<T>`

```onda
proc Pulse<T>:
  outs<T> 1
  params:
    freq: T = 440.0 => update_freq
    width: T = 0.5 {0.001, 0.999} => update_width
    amp: T = 1.0
  events:
    reset(phase_cycles: T = 0.0):
```

### Processor `Square<T>`

```onda
proc Square<T>:
  outs<T> 1
  params:
    freq: T = 440.0 => update_freq
    amp: T = 1.0
  events:
    reset(phase_cycles: T = 0.0):
```

### Processor `Triangle<T>`

```onda
proc Triangle<T>:
  outs<T> 1
  params:
    freq: T = 440.0 => update_freq
    amp: T = 1.0
  events:
    reset(phase_cycles: T = 0.0):
```


## `std/filter`

Filters for shaping frequency content, emphasizing resonances, and removing DC.
Includes reusable filter processors and helpers for designing filter coefficients.
Biquad stores coefficients and feedback in T. Use f64 for poles very close to DC.

```onda
import std/filter
```

Namespace: `std::filter`.

### Functions

```onda
def design_lowpass<T>(cutoff: T, q: T) -> BiquadCoefficients<T>:
def design_highpass<T>(cutoff: T, q: T) -> BiquadCoefficients<T>:
```

### Enum `OnePoleMode`

```onda
enum OnePoleMode:
  LowPass
  HighPass
```

### Enum `SvfMode`

```onda
enum SvfMode:
  LowPass
  HighPass
  BandPass
  Notch
  Peak
  AllPass
```

### Struct `BiquadCoefficients<T>`

```onda
struct BiquadCoefficients<T>:
  b0: T = 1.0
  b1: T = 0.0
  b2: T = 0.0
  a1: T = 0.0
  a2: T = 0.0
```

### Processor `Biquad<T>`

```onda
proc Biquad<T>:
  ins<T> 1
  outs<T> 1
  events:
    set_coefficients(value: BiquadCoefficients<T>):
    reset():
```

### Processor `OnePole<T>`

```onda
proc OnePole<T>:
  ins<T> 1
  outs<T> 1
  params:
    cutoff: T = 1000.0 {0.0, T(SR * 0.48), unit = "Hz"} => update_cutoff
    mode: OnePoleMode = OnePoleMode::LowPass
```

### Processor `DCBlock<T>`

```onda
proc DCBlock<T>:
  ins<T> 1
  outs<T> 1
```

### Processor `Resonator<T>`

```onda
proc Resonator<T>:
  ins<T> 1
  outs<T> 1
  params:
    freq: T = 1000.0 {1.0, T(SR * 0.48), unit = "Hz"} => update_coefficients
    bandwidth: T = 120.0 {1.0, T(SR * 0.48), unit = "Hz"} => update_coefficients
```

### Processor `Svf<T>`

```onda
proc Svf<T>:
  ins<T> 1
  outs<T> 1
  params:
    private cutoff: T = 1000.0 {0.0, T(SR * 0.48), unit = "Hz"}
    private q: T = 0.707107
    mode: SvfMode = SvfMode::LowPass
  events:
    update_coeffs(cutoff_v: T, q_v: T):
```


## `std/env`

Triggered and gated envelopes for shaping amplitude and other control signals over time.
Finite envelopes reach their endpoint after each stage's duration in seconds and
emit finished() at the end. Each ramp captures its settings when it starts.

```onda
import std/env
```

Namespace: `std::env`.

### Processor `Decay<T>`

```onda
proc Decay<T>:
  ins<T> 1
  outs<T> 1
  params:
    decay_60db_s: T = 0.2 => update_decay
  events:
    reset():
```

### Processor `DecayEnv<T>`

```onda
proc DecayEnv<T>:
  outs<T> 1
  params:
    decay_s: T = 0.2
    shape: std::smoothing::RampShape = std::smoothing::RampShape::Exponential
    curve: T = -4.0 {-60.0, 60.0}
    trigger: T = 0.0 {0.0, 1.0} => update_trigger
  delegates:
    finished()
  events:
    start(level: T = 1.0):
    reset():
```

### Processor `AR<T>`

```onda
proc AR<T>:
  outs<T> 1
  params:
    attack_s: T = 0.01
    release_s: T = 0.1
    attack_shape: std::smoothing::RampShape = std::smoothing::RampShape::Linear
    attack_curve: T = -4.0 {-60.0, 60.0}
    release_shape: std::smoothing::RampShape = std::smoothing::RampShape::Linear
    release_curve: T = -4.0 {-60.0, 60.0}
    trigger: T = 0.0 {0.0, 1.0} => update_trigger
  delegates:
    finished()
  events:
    start():
    reset():
```

### Processor `ASR<T>`

```onda
proc ASR<T>:
  outs<T> 1
  params:
    attack_s: T = 0.01
    sustain: T = 1.0 {0.0, 1.0} => update_sustain
    release_s: T = 0.1
    attack_shape: std::smoothing::RampShape = std::smoothing::RampShape::Linear
    attack_curve: T = -4.0 {-60.0, 60.0}
    release_shape: std::smoothing::RampShape = std::smoothing::RampShape::Linear
    release_curve: T = -4.0 {-60.0, 60.0}
    gate: T = 0.0 {0.0, 1.0} => update_gate
  delegates:
    finished()
  events:
    start():
    release():
    reset():
```

### Processor `ADSR<T>`

```onda
proc ADSR<T>:
  outs<T> 1
  params:
    attack_s: T = 0.01
    decay_s: T = 0.1
    sustain: T = 0.7 {0.0, 1.0} => update_sustain
    release_s: T = 0.2
    attack_shape: std::smoothing::RampShape = std::smoothing::RampShape::Linear
    attack_curve: T = -4.0 {-60.0, 60.0}
    decay_shape: std::smoothing::RampShape = std::smoothing::RampShape::Linear
    decay_curve: T = -4.0 {-60.0, 60.0}
    release_shape: std::smoothing::RampShape = std::smoothing::RampShape::Linear
    release_curve: T = -4.0 {-60.0, 60.0}
    gate: T = 0.0 {0.0, 1.0} => update_gate
  delegates:
    finished()
  events:
    start():
    release():
    reset():
```


## `std/reverb`

Artificial reverberation for adding space and a decaying tail to audio.
Combines delayed reflections and diffusion with controls for decay and stereo character.

```onda
import std/reverb
```

Namespace: `std::reverb`.

### Namespace `Schroeder<CombCapacity = 8192, AllpassCapacity = 4096>`

#### Processor `Reverb<T>`

```onda
proc Reverb<T>:
  ins<T> 2
  outs<T> 2
  params:
    decay_60db_s: T = 2.5 {0.0, 60.0, unit = "s"} => update_decay
    damping: T = 0.34 {0.0, 0.98}
    width: T = 0.92 {0.0, 1.0}
    mix: T = 1.0 {0.0, 1.0}
```


## `std/pitch_shift`

Real-time pitch transposition of incoming audio.
Useful for harmonization, detuning, and pitch-shifted feedback effects.

```onda
import std/pitch_shift
```

Namespace: `std::pitch_shift`.

### Constants

```onda
const BufferSize = i32(SR / 2)
```

### Processor `DualWindow<T>`

```onda
proc DualWindow<T>:
  ins<T> 1
  outs<T> 1
  params:
    semitones: T = 12.0 => update_pitch
    window_s: T = 0.09 {T(16.0) / SR, T(BufferSize - 2) / SR, unit = "s"} => update_window
```


## `std/noise`

Noise generators with white, pink, and brown spectral characteristics.
Useful as audio sources, excitation signals, and random modulation.

```onda
import std/noise
```

Namespace: `std::noise`.

### Processor `White<T>`

```onda
proc White<T>:
  outs<T> 1
  params:
    amp: T = 1.0
  events:
    seed(value: i64):
```

### Processor `Pink<T>`

```onda
proc Pink<T>:
  outs<T> 1
  params:
    amp: T = 1.0
  events:
    seed(value: i64):
```

### Processor `Brown<T>`

```onda
proc Brown<T>:
  outs<T> 1
  params:
    amp: T = 1.0
  events:
    seed(value: i64):
```


## `std/levels`

Conversions between linear amplitude and decibels, plus stereo panning.
Provides gain calculations and a panning processor for positioning mono signals.

```onda
import std/levels
```

Namespace: `std::levels`.

### Constants

```onda
const HALF_PI: f64 = PI / 2.0
const DB_PER_NAT = 8.685889638065037
const MIN_FLOAT = 0.00000000000000000001
```

### Functions

```onda
def db_to_gain<T>(x: T):
def gain_to_db<T>(x: T):
def pan_linear<T>(x: T):
def pan_3db<T>(x: T):
```

### Processor `Pan3db<T>`

```onda
proc Pan3db<T>:
  ins<T> 1
  outs<T> 2
  params:
    pan: T = 0.0 => update_pan
```


## `std/mix`

Signal routing, channel conversion, and mixing.
Combines signals through sums, averages, weighted mixes, and crossfades.

```onda
import std/mix
```

Namespace: `std::mix`.

### Namespace `chans<N = 2>`

#### Processor `Broadcast<T>`

```onda
proc Broadcast<T>:
  ins<T> 1
  outs<T> N
```

#### Processor `Sum<T>`

```onda
proc Sum<T>:
  ins<T> N
  outs<T> 1
```

#### Processor `Average<T>`

```onda
proc Average<T>:
  ins<T> N
  outs<T> 1
```

#### Processor `Crossfade<T>`

```onda
proc Crossfade<T>:
  ins:
    a: T[N]
    b: T[N]
  outs:
    out: T[N]
  params:
    mix: T = 0.5 {0.0, 1.0}
```

### Processor `MonoToStereo<T>`

```onda
proc MonoToStereo<T>:
  ins<T> 1
  outs<T> 2
```

### Processor `StereoToMono<T>`

```onda
proc StereoToMono<T>:
  ins<T> 2
  outs<T> 1
  params:
    norm: T = 0.5
```

### Processor `WeightedSum<T>`

```onda
proc WeightedSum<T>:
  ins<T> 2
  outs<T> 1
  params:
    gain1: T = 1.0
    gain2: T = 1.0
```

### Processor `Crossfade<T>`

```onda
proc Crossfade<T>:
  ins<T> 2
  outs<T> 1
  params:
    mix: T = 0.5 {0.0, 1.0}
```


## `std/gain`

Amplitude adjustment in linear gain or decibels.
Supports both direct control and smoothed gain changes.
Smoothed and SmoothedDb start at the requested initial gain and smooth later
changes in linear amplitude. SmoothedDb converts its dB target before smoothing.
lag_s is a time constant: about 63.2% of the remaining change in that time.

```onda
import std/gain
```

Namespace: `std::gain`.

### Processor `Constant<T>`

```onda
proc Constant<T>:
  ins<T> 1
  outs<T> 1
  params:
    gain: T = 1.0
```

### Processor `Db<T>`

```onda
proc Db<T>:
  ins<T> 1
  outs<T> 1
  params:
    db: T = 0.0 => update_gain
```

### Processor `Smoothed<T>`

```onda
proc Smoothed<T>:
  ins<T> 1
  outs<T> 1
  params:
    gain: T = 1.0
    lag_s: T = 0.05 => update_lag
```

### Processor `SmoothedDb<T>`

```onda
proc SmoothedDb<T>:
  ins<T> 1
  outs<T> 1
  params:
    db: T = 0.0 => update_gain
    lag_s: T = 0.05 => update_lag
```


## `std/pitch`

Conversions between musical notes, frequencies, semitone intervals, and pitch ratios.
Supports reference tuning when translating between note numbers and frequencies.

```onda
import std/pitch
```

Namespace: `std::pitch`.

### Constants

```onda
const A4_HZ: f64 = 440.0
const MIDI_A4 = 69.0
const MIN_FLOAT = 0.00000000000000000001
```

### Functions

```onda
def ratio_from_semitones<T>(semitones: T):
def semitones_from_ratio<T>(ratio: T):
def note_to_hz<T>(note: T):
def note_to_hz<T>(note: T, a4_hz: T):
def hz_to_note<T>(hz: T):
def hz_to_note<T>(hz: T, a4_hz: T):
def ratio_between<T>(source_note: T, target_note: T):
```


## `std/smoothing`

Tools for smoothing changing signals and controlling how values move over time.
Lag covers about 63.2% of a step in lag_s. Slew limits the rate of change per second.
A ramp reaches its target after ceil(duration_s * SR) samples and captures its
shape at each target change. For Exponential, a negative curve moves early,
a positive curve moves late, and zero is linear.

```onda
import std/smoothing
```

Namespace: `std::smoothing`.

### Functions

```onda
def lag_coefficient<T>(lag_s: T) -> f64:
```

### Enum `RampShape`

```onda
enum RampShape:
  Linear
  SCurve {label = "S-curve"}
  Exponential
```

### Processor `Lag<T>`

```onda
proc Lag<T>:
  ins<T> 1
  outs<T> 1
  params:
    lag_s: T = 0.05 => update_lag
  events:
    reset(value: T = 0.0):
```

### Processor `LagUD<T>`

```onda
proc LagUD<T>:
  ins<T> 1
  outs<T> 1
  params:
    rise_lag_s: T = 0.01 => update_rise
    fall_lag_s: T = 0.1 => update_fall
  events:
    reset(value: T = 0.0):
```

### Processor `Slew<T>`

```onda
proc Slew<T>:
  ins<T> 1
  outs<T> 1
  params:
    rise_per_s: T = 1.0 => update_rise
    fall_per_s: T = 1.0 => update_fall
  events:
    reset(value: T = 0.0):
```

### Processor `Ramp<T>`

```onda
proc Ramp<T>:
  ins<T> 1
  outs<T> 1
  params:
    duration_s: T = 0.05 => update_plan
    shape: RampShape = RampShape::Linear => update_plan
    curve: T = -4.0 {-60.0, 60.0} => update_plan
  events:
    reset(value: T = 0.0):
```


## `std/dynamics`

Amplitude tracking and dynamic-range processing for audio signals.
Provides envelope followers, compression, limiting, and gating.
RmsFollower applies attack_lag_s and release_lag_s to squared amplitude.
After one attack time constant, a unit step from silence reaches about 0.632
in mean square, giving an RMS output of about 0.795.

```onda
import std/dynamics
```

Namespace: `std::dynamics`.

### Functions

```onda
def soft_knee_reduction_db<T>(level_db: T, threshold_db: T, ratio: T, knee_db: T):
```

### Processor `PeakFollower<T>`

```onda
proc PeakFollower<T>:
  ins<T> 1
  outs<T> 1
  params:
    attack_lag_s: T = 0.01 => update_attack
    release_lag_s: T = 0.1 => update_release
  events:
    reset():
```

### Processor `RmsFollower<T>`

```onda
proc RmsFollower<T>:
  ins<T> 1
  outs<T> 1
  params:
    attack_lag_s: T = 0.01 => update_attack
    release_lag_s: T = 0.1 => update_release
  events:
    reset():
```

### Processor `Compressor<T>`

```onda
proc Compressor<T>:
  ins<T> 2
  outs<T> 2
  params:
    threshold_db: T = -18.0 => update_threshold
    ratio: T = 4.0 => update_ratio
    attack_lag_s: T = 0.01 => update_attack
    release_lag_s: T = 0.1 => update_release
    knee_db: T = 6.0 => update_knee
    makeup_db: T = 0.0 => update_makeup
  events:
    reset():
```

### Processor `Limiter<T>`

```onda
proc Limiter<T>:
  ins<T> 2
  outs<T> 2
  params:
    ceiling_db: T = -0.3 => update_ceiling
    release_lag_s: T = 0.05 => update_release
  events:
    reset():
```

### Processor `Gate<T>`

```onda
proc Gate<T>:
  ins<T> 2
  outs<T> 2
  params:
    threshold_db: T = -48.0 => update_threshold
    attack_lag_s: T = 0.002 => update_attack
    release_lag_s: T = 0.08 => update_release
  events:
    reset():
```


## `std/delay`

Delay lines and echo processors for shifting audio in time and building feedback effects.
Supports interpolated reads, diffusion, and smooth transitions between delay positions.
Capacity is at least two. Cubic uses a fixed one-sample tap with up to four slots.
Delay and CrossfadeDelay use a fixed one-sample tap with up to three slots.
With two slots, Linear, Smooth, and Crossfade pass the current sample through.
The upper tap bounds in samples are Capacity - 2 for linear reads,
max(Capacity - 3, 1) for Cubic, and max(Capacity - 2, 1) for feedback delays.

```onda
import std/delay
```

Namespace: `std::delay<Capacity = SR * 2>`.

### Struct `Line<T>`

```onda
struct Line<T>:
  data: std::data<Capacity>::Data<T>
  write_index = 0 {Capacity, wrap}
  def read(self, delay_samples: i32):
  def readL(self, delay_samples: T):
  def readC(self, delay_samples: T):
  def write(self, value: T):
  def advance(self):
  def clear(self):
```

### Processor `Allpass<T>`

```onda
proc Allpass<T>:
  ins<T> 1
  outs<T> 1
  params:
    delay_samples = 1 {1, Capacity - 1, unit = "samples"}
    feedback: T = 0.5 {-0.999, 0.999}
  events:
    reset():
```

### Processor `Integer<T>`

```onda
proc Integer<T>:
  ins<T> 1
  outs<T> 1
  params:
    delay_samples = 1 {0, Capacity - 1, unit = "samples"}
  events:
    reset():
```

### Processor `Linear<T>`

```onda
proc Linear<T>:
  ins<T> 1
  outs<T> 1
  params:
    delay_samples: T = 1.0 {0.0, _MaxLinearTap, unit = "samples"}
  events:
    reset():
```

### Processor `Cubic<T>`

```onda
proc Cubic<T>:
  ins<T> 1
  outs<T> 1
  params:
    delay_samples: T = 1.0 {1.0, _MaxCubicTap, unit = "samples"}
  events:
    reset():
```

### Processor `Smooth<T>`

```onda
proc Smooth<T>:
  ins<T> 1
  outs<T> 1
  params:
    delay_samples: T = 1.0 {0.0, _MaxLinearTap, unit = "samples"}
    lag_s: T = 0.02 => update_lag
  events:
    reset():
```

### Processor `Crossfade<T>`

```onda
proc Crossfade<T>:
  ins<T> 1
  outs<T> 1
  params:
    delay_samples: T = 1.0 {0.0, _MaxLinearTap, unit = "samples"}
    fade_s: T = 0.02
  events:
    reset():
```

### Processor `Delay<T>`

```onda
proc Delay<T>:
  ins<T> 1
  outs<T> 1
  params:
    delay_s: T = 0.1 {T(1.0) / SR, T(_MaxFeedbackTap) / SR, unit = "s"}
    feedback: T = 0.0 {-0.999, 0.999}
    mix: T = 1.0 {0.0, 1.0}
    lag_s: T = 0.02 => update_lag
  events:
    reset():
```

### Processor `CrossfadeDelay<T>`

```onda
proc CrossfadeDelay<T>:
  ins<T> 1
  outs<T> 1
  params:
    delay_s: T = 0.1 {T(1.0) / SR, T(_MaxFeedbackTap) / SR, unit = "s"}
    feedback: T = 0.0 {-0.999, 0.999}
    mix: T = 1.0 {0.0, 1.0}
    fade_s: T = 0.02
  events:
    reset():
```


## `std/sample`

Playback of audio clips supplied through host-bound buffers.
Supports variable speed, reverse playback, looping, and playback-position control.
`Player<Precision, Sample>` uses `Precision` for playback position, speed, interpolation,
and outputs. `Sample` is the clip's element type. Both default to `f32`.
Use `Player<f64, f32>` to retain single-frame resolution past frame 16,777,216 in an `f32` clip.

```onda
import std/sample
```

Namespace: `std::sample<Channels = 2>`.

### Processor `Player<Precision, Sample>`

```onda
proc Player<Precision, Sample>:
  outs<Precision> Channels
  params:
    speed: Precision = 1.0
    looping = false
  buffers:
    clip: Sample[]
  delegates:
    finished()
    looped()
  events:
    play(start_sample: Precision = 0.0):
    stop():
    seek(position_samples: Precision):
    reset():
```


## `std/data`

Fixed-size, multichannel sample storage for building stateful audio algorithms.
Provides indexed writes, wrapped reads, and interpolation between stored samples.

```onda
import std/data
```

Namespace: `std::data<S = SR, C = 1>`.

### Struct `Data<T>`

```onda
struct Data<T>:
  storage: T[S * C]
  def len(self):
  def samples(self):
  def chans(self):
  def read(self, sample_index: i32, ch_i: i32 = 0):
  def write(self, sample_index: i32, value: T, ch_i: i32 = 0):
  def readL(self, pos, ch_i: i32 = 0):
  def readC(self, pos, ch_i: i32 = 0):
```


## `std/fft`

Fourier transforms for working with audio in the frequency domain.
Includes real and complex transforms, windowing, and streaming analysis and resynthesis.

```onda
import std/fft
```

Namespace: `std::fft<N = 256>`.

### Constants

```onda
const Hann: f64[N] = _hann_window()
const Rectangular: f64[N] = _rectangular_window()
const Hamming: f64[N] = _hamming_window()
const Blackman: f64[N] = _blackman_window()
```

### Enum `WindowKind`

```onda
enum WindowKind:
  Hann
  Rectangular
  Hamming
  Blackman
```

### Enum `StreamingWindowKind`

```onda
enum StreamingWindowKind:
  Hann
  Rectangular
```

### Struct `FFT<T>`

```onda
struct FFT<T>:
  bin_real: T[N]
  bin_imag: T[N]
  def size(self):
  def real_bin_count(self):
  def clear(self):
  def set_bin(self, i: i32, re, im):
  def load_real(self, input: T[]):
  def load_complex(self, real: T[], imag: T[]):
  def load_complex(self, input: std::complex::Complex<T>[]):
  def store_real(self, output: T[]):
  def store_imag(self, output: T[]):
  def store_complex(self, output: std::complex::Complex<T>[]):
  def store_magnitude(self, output: T[]):
  def store_power(self, output: T[]):
  def store_phase(self, output: T[]):
  def store_real_packed(self, output: T[]):
  def load_real_packed(self, input: T[]):
  def store_real_spectrum_magnitude(self, output: T[]):
  def store_real_spectrum_power(self, output: T[]):
  def store_real_spectrum_phase(self, output: T[]):
  def real(self, i: i32):
  def imag(self, i: i32):
  def power(self, i: i32):
  def magnitude(self, i: i32):
  def phase(self, i: i32):
  def forward_real(self, input: T[]):
  def forward_real_packed(self, input: T[], output: T[]):
  def forward_complex(self, real: T[], imag: T[]):
  def forward_complex(self, input: std::complex::Complex<T>[]):
  def forward_real_magnitude(self, input: T[], output: T[]):
  def forward_real_power(self, input: T[], output: T[]):
  def forward_real_phase(self, input: T[], output: T[]):
  def forward(self):
  def inverse(self):
  def inverse_real_packed(self, input: T[], output: T[]):
```

### Struct `RealTransform<T>`

```onda
struct RealTransform<T>:
  bin_real: T[(N >> 1) + 1]
  bin_imag: T[(N >> 1) + 1]
  def size(self):
  def real_bin_count(self):
  def clear(self):
  def real(self, i: i32):
  def imag(self, i: i32):
  def forward(self, input: T[]):
  def inverse(self, real: T[], imag: T[], output: T[]):
```

### Struct `STFT<T>`

```onda
struct STFT<T>:
  fft: FFT<T>
  window_kind = WindowKind::Hann
  def size(self):
  def real_bin_count(self):
  def set_hann(self):
  def set_rectangular(self):
  def set_hamming(self):
  def set_blackman(self):
  def window_value(self, i: i32):
  def store_window(self, output: T[]):
  def clear(self):
  def real(self, i: i32):
  def imag(self, i: i32):
  def power(self, i: i32):
  def magnitude(self, i: i32):
  def phase(self, i: i32):
  def store_real_packed(self, output: T[]):
  def store_real_spectrum_magnitude(self, output: T[]):
  def store_real_spectrum_power(self, output: T[]):
  def store_real_spectrum_phase(self, output: T[]):
  def forward_real(self, input: T[]):
  def forward_real_packed(self, input: T[], output: T[]):
  def forward_real_magnitude(self, input: T[], output: T[]):
  def forward_real_power(self, input: T[], output: T[]):
  def forward_real_phase(self, input: T[], output: T[]):
```

### Struct `RealFFT<T>`

```onda
struct RealFFT<T>:
  fft: FFT<T>
  input: T[N]
  window_kind = StreamingWindowKind::Hann
  write = 0 {N, wrap}
  filled = 0
  since_hop = 0
  ready = false
  def size(self):
  def real_bin_count(self):
  def hop_size(self):
  def set_rectangular(self):
  def set_hann(self):
  def clear(self):
  def push(self, x: T):
  def is_ready(self):
  def real(self, i: i32):
  def imag(self, i: i32):
  def power(self, i: i32):
  def magnitude(self, i: i32):
  def phase(self, i: i32):
  def packed_value(self, i: i32):
  def store_real_packed(self, output: T[]):
```

### Struct `RealIFFT<T>`

```onda
struct RealIFFT<T>:
  fft: FFT<T>
  output: T[N]
  norm: T[N]
  window_kind = StreamingWindowKind::Hann
  frame = 0 {N, wrap}
  pending = 0
  overlap_frames = 0
  def size(self):
  def hop_size(self):
  def set_hann(self):
  def set_rectangular(self):
  def clear(self):
  def load_packed(self, input: T[]):
  def load_complex(self, real: T[], imag: T[]):
  def tick(self):
  def is_active(self):
```


## `std/convolution`

Filters audio with an impulse response, for sampled acoustics and other linear effects.
Provides direct and FFT-based convolution for responses of different lengths.

```onda
import std/convolution
```

Namespace: `std::convolution<FFTSize = 256, MaxImpulseLen = 16384>`.

### Constants

```onda
const HopSize = FFTSize / 2
const HeadFFTSize = min(FFTSize, 256)
const MidFFTSize = min(FFTSize, 1024)
const LargeFFTSize = min(FFTSize, 4096)
const DirectTaps = HeadFFTSize / 2
const TailStart = DirectTaps
const HeadStageEnd = MidFFTSize / 2
const MidStageEnd = LargeFFTSize / 2
const LargeStageEnd = HopSize
const HeadStageCapacity = max(HeadStageEnd - DirectTaps, 1)
const MidStageCapacity = max(MidStageEnd - HeadStageEnd, 1)
const LargeStageCapacity = max(LargeStageEnd - MidStageEnd, 1)
const FinalStageCapacity = max(MaxImpulseLen - LargeStageEnd, 1)
```

### Functions

```onda
def stage_window_count(samples: i32, start: i32, end: i32, window_size: i32) -> i32:
def impulse_window_count(samples: i32) -> i32:
def impulse_window_end(start: i32, samples: i32) -> i32:
```

### Processor `TimeDomainConvolver<T>`

```onda
proc TimeDomainConvolver<T>:
  ins<T> 1
  outs<T> 1
  events:
    set_impulse(values: T[]):
    reset():
```

### Processor `BlockConvolver<T>`

```onda
proc BlockConvolver<T>:
  ins<T> 1
  outs<T> 1
  latency HopSize / i32(SR / HOST_SR)
  events:
    set_offset(value: i32 = -1):
    set_impulse(values: T[]):
    reset():
```

### Processor `ZeroLatencyConvolver<T>`

```onda
proc ZeroLatencyConvolver<T>:
  ins<T> 1
  outs<T> 1
  events:
    set_offset(value: i32 = -1):
    set_channel(channel: i32):
    set_impulse(values: T[]):
    begin_impulse(value_count: i32):
    set_impulse_window(start: i32, values: T[]):
    reset():
```


## `std/lookup`

Indexed reads and writes for arrays and audio buffers.
Includes interpolated and wrapping reads for sample playback and wavetable lookup.

```onda
import std/lookup
```

### Unqualified functions

```onda
def read(buf, i: i32):
def read(buf, ch: i32, i: i32):
def write(buf, i: i32, value):
def write(buf, ch: i32, i: i32, value):
def readL(buf, pos):
def readL(buf, ch: i32, pos):
def readLW(buf, pos):
def readLW(buf, ch: i32, pos):
def readC(buf, pos):
def readC(buf, ch: i32, pos):
def readCW(buf, pos):
def readCW(buf, ch: i32, pos):
```

Namespace: `std::lookup`.

### Functions

```onda
def read(buf, i: i32):
def read(buf, ch: i32, i: i32):
def write(buf, i: i32, value):
def write(buf, ch: i32, i: i32, value):
def readL(buf, pos):
def readL(buf, ch: i32, pos):
def readLW(buf, pos):
def readLW(buf, ch: i32, pos):
def readC(buf, pos):
def readC(buf, ch: i32, pos):
def readCW(buf, pos):
def readCW(buf, ch: i32, pos):
```


## `std/random`

Seedable pseudorandom sequences for repeatable audio and control algorithms.
Provides random values in unipolar, bipolar, and custom ranges.

```onda
import std/random
```

Namespace: `std::random`.

### Constants

```onda
const RNG_MASK: i64 = 2147483647
const RNG_MULT: i64 = 1103515245
const RNG_INC: i64 = 12345
```

### Functions

```onda
def seed_state(seed: i64):
def step_state(state: i64):
```

### Struct `Rng<T>`

```onda
struct Rng<T>:
  state: i64 = 1
  def seed(self, seed: i64):
  def next_u31(self):
  def next(self):
  def bipolar(self):
  def range(self, lo: T, hi: T):
```


## `std/prelude`

Common utilities loaded automatically into every Onda program.
Makes math, sample lookup, random generation, level conversion, and pitch helpers available.

Imported automatically. It loads:

- `std/math`
- `std/lookup`
- `std/random`

