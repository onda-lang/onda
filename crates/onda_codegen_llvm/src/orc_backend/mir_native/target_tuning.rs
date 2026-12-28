//! Target-derived hardware tuning profile for native MIR/LLVM optimization passes.
//!
//! Queries the resolved LLVM `TargetMachine` (covering both host JIT and explicit
//! cross-compilation AOT targets across x86-64, AArch64, and RISC-V) and derives
//! register-pressure budgets, SIMD wavefront widths, unroll thresholds, and FMA
//! availability from a single authoritative source instead of hardcoded host constants.
use llvm_sys::target_machine::LLVMTargetMachineRef;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TargetTuning {
    simd_reg_count: usize,
    gpr_reg_count: usize,
    native_simd_bytes: u32,
    has_hw_fma: bool,
    has_hw_round: bool,
    is_x86_64: bool,
    vfabi_f32_lanes: Option<u32>,
}

impl Default for TargetTuning {
    fn default() -> Self {
        Self::from_hardware(16, 14, 16, false, false)
    }
}

impl TargetTuning {
    pub(super) const fn from_hardware(
        simd_reg_count: usize,
        gpr_reg_count: usize,
        native_simd_bytes: u32,
        has_hw_fma: bool,
        has_hw_round: bool,
    ) -> Self {
        let vfabi_f32_lanes = if native_simd_bytes >= 16 {
            Some(native_simd_bytes / 4)
        } else {
            None
        };
        Self {
            simd_reg_count,
            gpr_reg_count,
            native_simd_bytes,
            has_hw_fma,
            has_hw_round,
            is_x86_64: false,
            vfabi_f32_lanes,
        }
    }

    pub(super) unsafe fn for_target(machine: LLVMTargetMachineRef, triple: &str) -> Self {
        unsafe extern "C" {
            fn onda_target_hardware_profile(
                machine: LLVMTargetMachineRef,
                simd_reg_count: *mut u32,
                gpr_reg_count: *mut u32,
                native_simd_bytes: *mut u32,
                has_hw_fma: *mut u32,
                has_hw_round: *mut u32,
            );
        }
        let mut simd_reg_count = 16u32;
        let mut gpr_reg_count = 14u32;
        let mut native_simd_bytes = 0u32;
        let mut has_hw_fma = 0u32;
        let mut has_hw_round = 0u32;
        onda_target_hardware_profile(
            machine,
            &mut simd_reg_count,
            &mut gpr_reg_count,
            &mut native_simd_bytes,
            &mut has_hw_fma,
            &mut has_hw_round,
        );
        let mut tuning = Self::from_hardware(
            simd_reg_count as usize,
            gpr_reg_count as usize,
            native_simd_bytes,
            has_hw_fma != 0,
            has_hw_round != 0,
        );
        tuning.is_x86_64 = triple.starts_with("x86_64") || triple.starts_with("amd64");
        tuning.vfabi_f32_lanes =
            super::vector_math::Library::for_target(machine, triple).max_f32_lanes();
        tuning
    }

    /// MemorySSA access cap for LLVM LICM scalar promotion. On 16-register
    /// targets (SSE2/AVX2 x86-64), capping promotion on large loops avoids
    /// promoting 30+ state slots into stack-spilled loop PHIs.
    pub(super) const fn licm_promotion_cap(self) -> Option<u32> {
        if self.simd_reg_count <= 16 {
            Some(120)
        } else {
            None
        }
    }

    /// Maximum state-slot count for emitting per-slot TBAA metadata.
    /// Scales with the target's register file (`24` on 16-reg x86-64,
    /// `40` on 32-reg AArch64/AVX-512) so medium processors keep full
    /// inlining-immune alias separation without over-promoting on 16-reg hosts.
    pub(super) const fn per_slot_tbaa_limit(self) -> usize {
        self.simd_reg_count + 8
    }

    /// Maximum count of loop-carried FP/SIMD PHIs plus hoisted invariant
    /// `%state`/`%params` loads allowed to stay live across a hot sample loop
    /// before excess single-use hoisted loads are sunk back to their loop use
    /// (`12` on 16-reg x86-64, `28` on 32-reg AArch64/AVX-512, leaving 4
    /// scratch registers for arithmetic).
    pub(super) const fn hoisted_load_reg_budget(self) -> usize {
        self.simd_reg_count.saturating_sub(4)
    }

    /// Maximum lane count supported by linked SLEEF VFABI vector math for the
    /// widest floating-point element width in a stage (`f64` halves `f32` lanes).
    pub(super) const fn vfabi_lanes(self, is_f64: bool) -> Option<u32> {
        match self.vfabi_f32_lanes {
            Some(f32_lanes) => {
                let lanes = if is_f64 { f32_lanes / 2 } else { f32_lanes };
                if lanes >= 2 {
                    Some(lanes)
                } else {
                    None
                }
            }
            None => None,
        }
    }

    /// Number of `f32` lanes in one native SIMD register (`1` on scalar-only targets).
    pub(super) const fn native_f32_lanes(self) -> u32 {
        self.native_lanes_for_elem_bytes(4)
    }

    /// Number of elements of size `elem_bytes` fitting in one native SIMD register.
    pub(super) const fn native_lanes_for_elem_bytes(self, elem_bytes: u32) -> u32 {
        let bytes = if elem_bytes == 0 { 4 } else { elem_bytes };
        let lanes = self.native_simd_bytes / bytes;
        if lanes == 0 {
            1
        } else {
            lanes
        }
    }

    /// Whether the target executes `llvm.fma.*` in hardware rather than a libm call.
    pub(super) const fn has_hw_fma(self) -> bool {
        self.has_hw_fma
    }

    /// Whether the target executes `llvm.floor.*` / `llvm.rint.*` in hardware
    /// (SSE4.1+/AVX on x86-64, ARMv8 FP/NEON on AArch64) rather than scalar libm calls.
    pub(super) const fn has_hw_round(self) -> bool {
        self.has_hw_round
    }

    /// Whether our inline FMA/rint transcendental kernels can lower without scalar libcalls
    /// or range-reduction cancellation.
    pub(super) const fn supports_inline_math(self) -> bool {
        self.has_hw_fma && self.has_hw_round
    }

    /// Whether the target has vector SIMD registers (`>= 128`-bit).
    pub(super) const fn has_simd(self) -> bool {
        self.native_simd_bytes >= 16
    }

    /// Whether wide (`>= 8`-lane) strict sequential FP horizontal reductions
    /// run faster via aligned stack-temp memory-folded `vaddss`/`vaddsd` than
    /// via 14+ Port-5 cross-lane shuffle/extract chains (true on AVX2/AVX-512
    /// x86-64; false on ARM64 NEON where all vector pipes execute lane moves
    /// and scalar FP adds cannot fold memory operands).
    pub(super) const fn prefers_memory_folded_strict_vec_reduction(self) -> bool {
        self.is_x86_64 && self.native_simd_bytes >= 32
    }

    /// Sample chunk length for L1-resident loop distribution and delay decoupling.
    /// 64 frames = 256 bytes per `f32` stream (4 cache lines) and an exact multiple
    /// of 4-, 8-, and 16-lane SIMD registers across x86-64 and AArch64.
    pub(super) const fn chunk_size(self) -> u64 {
        64
    }

    /// Stack-buffer alignment matching native vector width (at least 16, capped at 64).
    pub(super) const fn chunk_buffer_align(self) -> u32 {
        if self.native_simd_bytes >= 64 {
            64
        } else if self.native_simd_bytes >= 32 {
            32
        } else {
            16
        }
    }

    /// FP/SIMD live-state count above which cyclic loop stages split to avoid spilling.
    /// Yields 26 on 16-register x86-64 (SSE/AVX2) and 42 on 32-register AArch64/AVX-512.
    pub(super) const fn loop_dist_high_pressure_fp(self) -> usize {
        self.simd_reg_count + 10
    }

    /// Maximum FP/SIMD live states packed into one split cyclic stage.
    /// Yields 18 on 16-register x86-64 and 34 on 32-register AArch64/AVX-512.
    pub(super) const fn loop_dist_max_stage_fp_states(self) -> usize {
        self.simd_reg_count + 2
    }

    /// Integer GPR live-state count above which cyclic stages split to avoid spilling.
    /// Yields 26 on 14-GPR x86-64 and 40 on 28-GPR AArch64.
    pub(super) const fn loop_dist_high_pressure_int(self) -> usize {
        self.gpr_reg_count + 12
    }

    /// Maximum integer GPR live states packed into one split cyclic stage.
    /// Yields 18 on 14-GPR x86-64 and 32 on 28-GPR AArch64.
    pub(super) const fn loop_dist_max_stage_int_states(self) -> usize {
        self.gpr_reg_count + 4
    }

    /// Cap on total inter-stage scalar/lane scratch buffers allocated for one loop.
    /// Keeps baseline L1 scratch footprint under 16 KiB (`64` `f32` buffers),
    /// expanding to 24 KiB (`96` `f32` buffers) only when distributed stages
    /// vectorize expensive transcendentals/divisions — independent of SIMD
    /// register count so 32-register AArch64/AVX-512 targets do not exceed L1D.
    pub(super) const fn loop_dist_max_buffer_edges(self, has_expensive_simd_math: bool) -> usize {
        if has_expensive_simd_math {
            96
        } else {
            64
        }
    }

    /// Minimum acyclic FP work weight to justify distributing an acyclic SIMD stage.
    pub(super) const fn loop_dist_min_acyclic_fp_ops(self) -> usize {
        if self.has_simd() {
            6
        } else {
            usize::MAX
        }
    }

    /// Maximum number of simultaneously decoupled delay lines in one sample loop.
    pub(super) const fn delay_decouple_max_lines(self) -> usize {
        self.gpr_reg_count * 2 + 8
    }

    /// Maximum power-of-2 ring length linearized into an outer-buffered FIR window.
    pub(super) const fn delay_decouple_max_linear_ring(self) -> u64 {
        128
    }

    /// Preferred wavefront SIMD widths (descending) for homogeneous IIR cascades.
    /// Targets with 256-bit+ vectors or 32 vector registers (e.g. AVX2, AVX-512,
    /// Apple Silicon / ARM64 NEON) run 8-lane `f32` wavefronts cleanly without
    /// register spills; 16-register 128-bit targets (baseline SSE2) cap at 4 lanes.
    pub(super) const fn wavefront_widths(self, is_f64: bool) -> &'static [u32] {
        if !self.has_simd() {
            return &[];
        }
        if is_f64 {
            if self.native_simd_bytes >= 32 || self.simd_reg_count >= 32 {
                &[4]
            } else {
                &[]
            }
        } else if self.native_simd_bytes >= 32 || self.simd_reg_count >= 32 {
            &[8, 4]
        } else {
            &[4]
        }
    }

    /// Constant trip-count threshold above which inner transcendental loops stay
    /// rolled during Stage 1 so `LoopVectorize` emits native-width SIMD instead
    /// of exploding wide SLP trees (`16` on 128-bit, `32` on 256-bit, `64` on 512-bit).
    pub(super) const fn wide_transcendental_unroll_threshold(self) -> i32 {
        let lanes = self.native_f32_lanes();
        let base = if lanes < 4 { 4 } else { lanes };
        (base * 4) as i32
    }
}

#[cfg(test)]
mod tests {
    use super::TargetTuning;

    #[test]
    fn target_tuning_scales_cleanly_across_desktop_isas() {
        let sse2 = TargetTuning::from_hardware(16, 14, 16, false, false);
        assert_eq!(sse2.native_f32_lanes(), 4);
        assert!(!sse2.has_hw_fma());
        assert!(!sse2.has_hw_round());
        assert!(!sse2.supports_inline_math());
        assert_eq!(sse2.wavefront_widths(false), &[4]);
        assert_eq!(sse2.loop_dist_high_pressure_fp(), 26);
        assert_eq!(sse2.wide_transcendental_unroll_threshold(), 16);

        let avx2 = TargetTuning::from_hardware(16, 14, 32, true, true);
        assert_eq!(avx2.native_f32_lanes(), 8);
        assert!(avx2.has_hw_fma());
        assert!(avx2.has_hw_round());
        assert!(avx2.supports_inline_math());
        assert_eq!(avx2.wavefront_widths(false), &[8, 4]);
        assert_eq!(avx2.loop_dist_high_pressure_fp(), 26);
        assert_eq!(avx2.loop_dist_max_stage_fp_states(), 18);
        assert_eq!(avx2.delay_decouple_max_lines(), 36);
        assert_eq!(avx2.wide_transcendental_unroll_threshold(), 32);
        assert_eq!(avx2.per_slot_tbaa_limit(), 24);
        assert_eq!(avx2.loop_dist_max_buffer_edges(false), 64);
        assert_eq!(avx2.loop_dist_max_buffer_edges(true), 96);

        let arm64 = TargetTuning::from_hardware(32, 28, 16, true, true);
        assert_eq!(arm64.native_f32_lanes(), 4);
        assert!(arm64.has_hw_fma());
        assert!(arm64.has_hw_round());
        assert!(arm64.supports_inline_math());
        assert_eq!(arm64.wavefront_widths(false), &[8, 4]);
        assert_eq!(arm64.loop_dist_high_pressure_fp(), 42);
        assert_eq!(arm64.loop_dist_max_stage_fp_states(), 34);
        assert_eq!(arm64.delay_decouple_max_lines(), 64);
        assert_eq!(arm64.per_slot_tbaa_limit(), 40);
        assert_eq!(arm64.loop_dist_max_buffer_edges(false), 64);
        assert_eq!(arm64.loop_dist_max_buffer_edges(true), 96);

        let scalar = TargetTuning::from_hardware(16, 14, 0, false, false);
        assert!(!scalar.has_simd());
        assert!(!scalar.has_hw_round());
        assert!(scalar.wavefront_widths(false).is_empty());
        assert_eq!(scalar.loop_dist_min_acyclic_fp_ops(), usize::MAX);
    }
}
