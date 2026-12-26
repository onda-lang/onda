//! Ring-buffer linearization and delay-line chunk decoupling for LLVM IR.
//!
//! Runs after Stage 1 scalar canonicalization + settled-loop versioning and
//! right before `loop_distribute::distribute_sample_loops`.
//!
//! Two complementary, 100% bit-exact transforms:
//!
//! 1. **Pure-history small ring-buffer linearization** (`fir32c` and any
//!    small power-of-2 FIR / tapped delay line `h[M]`, `M <= 128`):
//!    When `h[idx]` is written only from an audio input stream and read at
//!    constant lags `h[(idx - c) & (M - 1)]`, materializes a contiguous stack
//!    window `win[M - 1 + N]` before the loop (prologue history + `memcpy` of
//!    input), turning every modulo tap read into a unit-stride contiguous load
//!    `win[(M - 1 - c) + k]` and writing back the final `M` samples at loop
//!    exit. Completely alias-safe even for overlapping in/out buffers and
//!    enables full 8-wide SIMD FIR in both strict and fast-math modes.
//!
//! 2. **Delay-line chunk decoupling** (`tapiir`, `fdn8`, `freeverb`,
//!    `dattorro`, `diffuser32`, `zita_rev`):
//!    Tiles a single-block sample loop into `CHUNK_SIZE = 64` chunks whenever
//!    one or more state delay lines have length `M >= 64` (fixed-length ring
//!    `load B[idx]; store B[idx]` or power-of-2 runtime delay `store B[w];
//!    load B[(w - k) & (M - 1)]` guarded by `64 <= k < M`). Pre-reads each
//!    delay line's 64 delayed samples into a 32-byte-aligned `[65 x T]` stack
//!    buffer (wrapping at most once via `llvm.memcpy`), absorbing any 1-sample
//!    feedback PHI `y = phi [y_prev], [load]` into `d_rd[k]` / `d_rd[k + 1]`,
//!    writes new delay inputs to `[64 x T]` and copies them back to `B` after
//!    the chunk. Eliminates per-sample modulo indexing, breaks delay-line
//!    recurrences, and lets either `LoopVectorize` (directly for `tapiir`) or
//!    `loop_distribute` (for `fdn8` damping + 8-wide Hadamard) vectorize the
//!    inner chunk loop.

mod chunk_decouple;
mod linearize;
mod pure_history;
mod ring_utils;
#[cfg(test)]
mod tests;

use std::collections::HashSet;

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target_machine::{LLVMCodeGenOptLevel, LLVMTargetMachineRef};
use llvm_sys::transforms::pass_builder::*;
use llvm_sys::{LLVMOpcode, LLVMTypeKind};

use super::codegen_diagnostic;
use super::llvm_ir_utils::{is_process_function, run_function_passes};
use super::loop_distribute::match_canonical_iv;
use super::settled_loop::{find_innermost_loops, header_phis};
use super::target_tuning::TargetTuning;
use crate::MirCodegenError;

use self::chunk_decouple::decouple_delay_lines;
use self::linearize::linearize_pure_history_ring;
use self::pure_history::decouple_pure_history_ring_write;
use self::ring_utils::match_state_array_gep;

/// Check whether `function` has any innermost sample loop that mixes state-array
/// GEPs with SLP-packed vector integer PHIs (e.g. `<4 x i32>` / `<8 x i32>`
/// wrapping delay indices produced by Stage 1 `default<O3>`).
unsafe fn needs_vector_index_scalarize(function: LLVMValueRef, chunk_size: u64) -> bool {
    let state_param = if LLVMCountParams(function) >= 1 {
        LLVMGetParam(function, 0)
    } else {
        return false;
    };
    for lp in find_innermost_loops(function) {
        if match_canonical_iv(&lp).is_none() {
            continue;
        }
        let has_vec_int_phi = header_phis(lp.header).into_iter().any(|p| {
            let ty = LLVMTypeOf(p);
            if LLVMGetTypeKind(ty) != LLVMTypeKind::LLVMVectorTypeKind {
                return false;
            }
            let elem = LLVMGetElementType(ty);
            LLVMGetTypeKind(elem) == LLVMTypeKind::LLVMIntegerTypeKind
                && matches!(LLVMGetIntTypeWidth(elem), 32 | 64)
        });
        if !has_vec_int_phi {
            continue;
        }
        let mut inst = LLVMGetFirstInstruction(lp.header);
        while !inst.is_null() {
            let op = LLVMGetInstructionOpcode(inst);
            if op == LLVMOpcode::LLVMLoad || op == LLVMOpcode::LLVMStore {
                let ptr = LLVMGetOperand(inst, if op == LLVMOpcode::LLVMStore { 1 } else { 0 });
                if let Some(sag) = match_state_array_gep(ptr, state_param) {
                    if sag.arr_len >= chunk_size || sag.arr_len.is_power_of_two() {
                        return true;
                    }
                }
            }
            inst = LLVMGetNextInstruction(inst);
        }
    }
    false
}

/// Run ring-buffer linearization and delay-line chunk decoupling across all
/// `onda_process*` functions. Returns `(changed_any, cold_fallback_headers)`.
pub(super) unsafe fn decouple_sample_delays(
    module: LLVMModuleRef,
    target_machine: LLVMTargetMachineRef,
    opt_level: LLVMCodeGenOptLevel,
    block_size: u32,
    tuning: TargetTuning,
    skip_headers: &HashSet<LLVMBasicBlockRef>,
) -> Result<(bool, HashSet<LLVMBasicBlockRef>), MirCodegenError> {
    if opt_level == LLVMCodeGenOptLevel::LLVMCodeGenLevelNone {
        return Ok((false, HashSet::new()));
    }
    let context = LLVMGetModuleContext(module);
    let mut changed_any = false;
    let mut fallback_headers: HashSet<LLVMBasicBlockRef> = skip_headers.clone();
    let mut vec_fns: Vec<LLVMValueRef> = Vec::new();

    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        if is_process_function(function) {
            if needs_vector_index_scalarize(function, tuning.chunk_size()) {
                run_function_passes(
                    function,
                    c"scalarizer<load-store>,instcombine<no-verify-fixpoint>,lcssa,dce",
                    target_machine,
                    "failed to scalarize packed delay-index PHIs",
                )?;
            }
            let mut visited: HashSet<LLVMBasicBlockRef> = skip_headers.clone();
            let mut need_vec = false;
            loop {
                let loops = find_innermost_loops(function);
                let mut did = false;
                for lp in &loops {
                    if !visited.insert(lp.header) {
                        continue;
                    }
                    let (ok1, v1) = linearize_pure_history_ring(
                        context, module, function, lp, block_size, tuning,
                    )?;
                    if ok1 {
                        changed_any = true;
                        fallback_headers.insert(lp.header);
                        need_vec |= v1;
                        did = true;
                        break;
                    }
                    let (ok1b, v1b) = decouple_pure_history_ring_write(
                        context, module, function, lp, block_size, tuning,
                    )?;
                    if ok1b {
                        changed_any = true;
                        fallback_headers.insert(lp.header);
                        need_vec |= v1b;
                        did = true;
                        break;
                    }
                    let (ok2, v2) =
                        decouple_delay_lines(context, module, function, lp, block_size, tuning)?;
                    if ok2 {
                        changed_any = true;
                        fallback_headers.insert(lp.header);
                        need_vec |= v2;
                        did = true;
                        break;
                    }
                }
                if !did {
                    break;
                }
            }
            if need_vec {
                vec_fns.push(function);
            }
        }
        function = LLVMGetNextFunction(function);
    }

    for func in vec_fns {
        let options = LLVMCreatePassBuilderOptions();
        LLVMPassBuilderOptionsSetLoopVectorization(options, 1);
        LLVMPassBuilderOptionsSetLoopInterleaving(options, 1);
        LLVMPassBuilderOptionsSetLicmMssaOptCap(options, 512);
        let error = LLVMRunPassesOnFunction(
            func,
            c"instcombine<no-verify-fixpoint>,scalarizer,instcombine<no-verify-fixpoint>,dce,loop-simplify,lcssa,loop-mssa(licm),loop-vectorize<no-interleave-forced-only;no-vectorize-forced-only>,instcombine<no-verify-fixpoint>,dce"
                .as_ptr(),
            target_machine,
            options,
        );
        LLVMDisposePassBuilderOptions(options);
        if !error.is_null() {
            return Err(codegen_diagnostic(
                super::super::jit_utils::llvm_error_to_diag(
                    "failed to vectorize decoupled delay loop",
                    error,
                ),
            ));
        }
    }

    Ok((changed_any, fallback_headers))
}
