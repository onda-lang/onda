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
    vfabi_f32_lanes: Option<u32>,
}

impl Default for TargetTuning {
    fn default() -> Self {
        Self::from_hardware(16, 14, 16, false)
    }
}

impl TargetTuning {
    pub(super) const fn from_hardware(
        simd_reg_count: usize,
        gpr_reg_count: usize,
        native_simd_bytes: u32,
        has_hw_fma: bool,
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
            );
        }
        let mut simd_reg_count = 16u32;
        let mut gpr_reg_count = 14u32;
        let mut native_simd_bytes = 0u32;
        let mut has_hw_fma = 0u32;
        onda_target_hardware_profile(
            machine,
            &mut simd_reg_count,
            &mut gpr_reg_count,
            &mut native_simd_bytes,
            &mut has_hw_fma,
        );
        let mut tuning = Self::from_hardware(
            simd_reg_count as usize,
            gpr_reg_count as usize,
            native_simd_bytes,
            has_hw_fma != 0,
        );
        tuning.vfabi_f32_lanes =
            super::vector_math::Library::for_target(machine, triple).max_f32_lanes();
        tuning
    }

    /// Maximum `f32` lane count supported by linked SLEEF VFABI vector math on this target.
    pub(super) const fn vfabi_f32_lanes(self) -> Option<u32> {
        self.vfabi_f32_lanes
    }

    /// Number of `f32` lanes in one native SIMD register (`1` on scalar-only targets).
    pub(super) const fn native_f32_lanes(self) -> u32 {
        let lanes = self.native_simd_bytes / 4;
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

    /// Whether the target has vector SIMD registers (`>= 128`-bit).
    pub(super) const fn has_simd(self) -> bool {
        self.native_simd_bytes >= 16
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
    /// Keeps baseline L1 scratch footprint under 16 KiB on 16-register targets
    /// (`simd_reg_count * 4 = 64`), expanding to 24 KiB (`simd_reg_count * 6 = 96`)
    /// only when distributed stages vectorize expensive transcendentals/divisions.
    pub(super) const fn loop_dist_max_buffer_edges(self, has_expensive_simd_math: bool) -> usize {
        if has_expensive_simd_math {
            self.simd_reg_count * 6
        } else {
            self.simd_reg_count * 4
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
        let sse2 = TargetTuning::from_hardware(16, 14, 16, false);
        assert_eq!(sse2.native_f32_lanes(), 4);
        assert!(!sse2.has_hw_fma());
        assert_eq!(sse2.wavefront_widths(false), &[4]);
        assert_eq!(sse2.loop_dist_high_pressure_fp(), 26);
        assert_eq!(sse2.wide_transcendental_unroll_threshold(), 16);

        let avx2 = TargetTuning::from_hardware(16, 14, 32, true);
        assert_eq!(avx2.native_f32_lanes(), 8);
        assert!(avx2.has_hw_fma());
        assert_eq!(avx2.wavefront_widths(false), &[8, 4]);
        assert_eq!(avx2.loop_dist_high_pressure_fp(), 26);
        assert_eq!(avx2.loop_dist_max_stage_fp_states(), 18);
        assert_eq!(avx2.delay_decouple_max_lines(), 36);
        assert_eq!(avx2.wide_transcendental_unroll_threshold(), 32);

        let arm64 = TargetTuning::from_hardware(32, 28, 16, true);
        assert_eq!(arm64.native_f32_lanes(), 4);
        assert!(arm64.has_hw_fma());
        assert_eq!(arm64.wavefront_widths(false), &[8, 4]);
        assert_eq!(arm64.loop_dist_high_pressure_fp(), 42);
        assert_eq!(arm64.loop_dist_max_stage_fp_states(), 34);
        assert_eq!(arm64.delay_decouple_max_lines(), 64);

        let scalar = TargetTuning::from_hardware(16, 14, 0, false);
        assert!(!scalar.has_simd());
        assert!(scalar.wavefront_widths(false).is_empty());
        assert_eq!(scalar.loop_dist_min_acyclic_fp_ops(), usize::MAX);
    }
}
