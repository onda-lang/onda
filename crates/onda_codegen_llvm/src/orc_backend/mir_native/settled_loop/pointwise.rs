//! Pure-pointwise loop parallelization (`llvm.loop.parallel_accesses` behind an
//! O(W + R) audio alias guard) and vector-reduction scalarization.

use std::collections::HashMap;

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target_machine::{LLVMCodeGenOptLevel, LLVMTargetMachineRef};
use llvm_sys::transforms::pass_builder::*;
use llvm_sys::{LLVMOpcode, LLVMTypeKind};

use super::super::codegen_diagnostic;
use super::super::llvm_ir_utils::is_process_function;
use super::cfg::{
    can_wire_exit_edge, clone_versioned_loop, find_innermost_loops, fn_name, header_phis,
    is_defined_in_loop, is_volatile_or_atomic, redirect_terminator_target, SimpleLoop,
};
use super::state_promote::{is_pure_math_callee_name, scalar_or_vec_byte_size};
use crate::MirCodegenError;

/// Match `gep elem_ty, base_ptr, iv` (with `base_ptr` loop-invariant) and
/// return `(base_ptr, elem_byte_size)`.
unsafe fn linear_iv_gep_base(
    ptr: LLVMValueRef,
    iv: LLVMValueRef,
    lp: &SimpleLoop,
) -> Option<(LLVMValueRef, u64)> {
    let gep = LLVMIsAInstruction(ptr);
    if gep.is_null()
        || LLVMGetInstructionOpcode(gep) != LLVMOpcode::LLVMGetElementPtr
        || LLVMGetNumOperands(gep) != 2
    {
        return None;
    }
    let base = LLVMGetOperand(gep, 0);
    let idx = LLVMGetOperand(gep, 1);
    if idx != iv || is_defined_in_loop(base, &lp.block_set) {
        return None;
    }
    let elem_bytes = scalar_or_vec_byte_size(LLVMGetGEPSourceElementType(gep))? as u64;
    Some((base, elem_bytes))
}

/// If a pure-pointwise settled loop (`remaining_phis == 1`, single block) only
/// accesses linearly indexed loop-invariant pointers (e.g. planar audio I/O in
/// `hoa_octo`), version it behind a lightweight runtime disjointness guard and
/// attach `llvm.loop.parallel_accesses` so `LoopVectorize` widens it without
/// hitting its O(N^2) runtime memory check threshold.
pub(super) unsafe fn parallelize_pure_pointwise_settled_loop(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    function: LLVMValueRef,
    target_header: LLVMBasicBlockRef,
    _block_size: u32,
) -> Result<bool, MirCodegenError> {
    let loops = find_innermost_loops(function);
    let Some(lp) = loops.into_iter().find(|l| l.header == target_header) else {
        return Ok(false);
    };
    let Some(civ) = super::super::loop_distribute::match_canonical_iv(&lp) else {
        return Ok(false);
    };
    let bb = lp.header;
    let phis = header_phis(bb);
    if phis.len() != 1 || phis[0] != civ.phi {
        return Ok(false);
    }
    let iv = civ.phi;
    let iv_init = civ.init;
    let iv_back = civ.back;

    let mut writes: Vec<(LLVMValueRef, u64)> = Vec::new();
    let mut reads: Vec<(LLVMValueRef, u64)> = Vec::new();

    let mut inst = LLVMGetFirstInstruction(bb);
    while !inst.is_null() {
        match LLVMGetInstructionOpcode(inst) {
            LLVMOpcode::LLVMLoad => {
                if is_volatile_or_atomic(inst) {
                    return Ok(false);
                }
                let ptr = LLVMGetOperand(inst, 0);
                let Some((base, elem_bytes)) = linear_iv_gep_base(ptr, iv, &lp) else {
                    return Ok(false);
                };
                let Some(sz) = scalar_or_vec_byte_size(LLVMTypeOf(inst)) else {
                    return Ok(false);
                };
                if sz as u64 != elem_bytes {
                    return Ok(false);
                }
                if let Some(&(_, prev_eb)) = reads.iter().find(|&&(b, _)| b == base) {
                    if prev_eb != elem_bytes {
                        return Ok(false);
                    }
                } else {
                    reads.push((base, elem_bytes));
                }
            }
            LLVMOpcode::LLVMStore => {
                if is_volatile_or_atomic(inst) {
                    return Ok(false);
                }
                let val = LLVMGetOperand(inst, 0);
                let ptr = LLVMGetOperand(inst, 1);
                let Some((base, elem_bytes)) = linear_iv_gep_base(ptr, iv, &lp) else {
                    return Ok(false);
                };
                let Some(sz) = scalar_or_vec_byte_size(LLVMTypeOf(val)) else {
                    return Ok(false);
                };
                if sz as u64 != elem_bytes {
                    return Ok(false);
                }
                if let Some(&(_, prev_eb)) = writes.iter().find(|&&(b, _)| b == base) {
                    if prev_eb != elem_bytes {
                        return Ok(false);
                    }
                } else {
                    writes.push((base, elem_bytes));
                }
            }
            LLVMOpcode::LLVMCall => {
                let callee = LLVMGetCalledValue(inst);
                if !is_pure_math_callee_name(&fn_name(callee)) {
                    return Ok(false);
                }
            }
            LLVMOpcode::LLVMInvoke | LLVMOpcode::LLVMAtomicRMW | LLVMOpcode::LLVMAtomicCmpXchg => {
                return Ok(false);
            }
            _ => {}
        }
        inst = LLVMGetNextInstruction(inst);
    }

    let Some(audio_guard) =
        super::super::loop_distribute::AudioAliasGuardPlan::new(&writes, &reads, &civ, None)
    else {
        return Ok(false);
    };
    if lp.blocks.is_empty() || !audio_guard.needs_guard() || !can_wire_exit_edge(&lp) {
        return Ok(false);
    }

    let guard_bb = LLVMInsertBasicBlockInContext(context, lp.header, c"par.guard".as_ptr());
    let gb = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderAtEnd(gb, guard_bb);

    let Some(safe) = audio_guard.emit(context, module, gb, &civ) else {
        LLVMDisposeBuilder(gb);
        LLVMDeleteBasicBlock(guard_bb);
        return Ok(false);
    };
    let exit_guard_bb = LLVMGetInsertBlock(gb);
    redirect_terminator_target(lp.preheader, lp.header, guard_bb);

    let mut phi_init_map = HashMap::new();
    let mut phi_back_map = HashMap::new();
    phi_init_map.insert(iv, iv_init);
    phi_back_map.insert(iv, iv_back);
    let empty = HashMap::new();
    let par_bb = clone_versioned_loop(
        context,
        &lp,
        exit_guard_bb,
        gb,
        safe,
        "settled.par",
        &phis,
        &phi_init_map,
        &phi_back_map,
        &empty,
        &empty,
    );
    LLVMDisposeBuilder(gb);
    let term = LLVMGetBasicBlockTerminator(par_bb);
    super::super::llvm_ir_utils::attach_parallel_loop_metadata(context, par_bb, term)?;
    Ok(true)
}

/// Expand `@llvm.vector.reduce.fadd.*` / `@llvm.vector.reduce.fmul.*` inside
/// `bb` into scalar `extractelement` + `fadd`/`fmul` chains (preserving
/// fast-math flags). LLVM's `scalarizer` pass leaves vector reduction
/// intrinsics untouched, which keeps their `<N x float>` operands alive and
/// blocks outer sample-loop `LoopVectorize`.
pub(in super::super) unsafe fn expand_vector_reductions_in_block(
    context: LLVMContextRef,
    bb: LLVMBasicBlockRef,
) {
    let i32_ty = LLVMInt32TypeInContext(context);
    let b = LLVMCreateBuilderInContext(context);
    let mut inst = LLVMGetFirstInstruction(bb);
    while !inst.is_null() {
        let next = LLVMGetNextInstruction(inst);
        if LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMCall {
            let callee = LLVMGetCalledValue(inst);
            let name = fn_name(callee);
            let is_fadd = name.starts_with("llvm.vector.reduce.fadd.");
            let is_fmul = name.starts_with("llvm.vector.reduce.fmul.");
            if (is_fadd || is_fmul) && LLVMGetNumOperands(inst) >= 3 {
                let start = LLVMGetOperand(inst, 0);
                let vec = LLVMGetOperand(inst, 1);
                let vec_ty = LLVMTypeOf(vec);
                if LLVMGetTypeKind(vec_ty) == LLVMTypeKind::LLVMVectorTypeKind {
                    let lanes = LLVMGetVectorSize(vec_ty);
                    if lanes > 0 {
                        let fmf = LLVMGetFastMathFlags(inst);
                        LLVMPositionBuilderBefore(b, inst);
                        let mut acc = start;
                        for lane in 0..lanes {
                            let el = LLVMBuildExtractElement(
                                b,
                                vec,
                                LLVMConstInt(i32_ty, u64::from(lane), 0),
                                c"red.el".as_ptr(),
                            );
                            acc = if is_fadd {
                                LLVMBuildFAdd(b, acc, el, c"red.add".as_ptr())
                            } else {
                                LLVMBuildFMul(b, acc, el, c"red.mul".as_ptr())
                            };
                            LLVMSetFastMathFlags(acc, fmf);
                        }
                        LLVMReplaceAllUsesWith(inst, acc);
                        LLVMInstructionEraseFromParent(inst);
                    }
                }
            }
        }
        inst = next;
    }
    LLVMDisposeBuilder(b);
}

/// Version unguarded stateless multi-channel pure-pointwise sample loops (e.g.
/// matrix decoders using local arrays/inner loops that MIR `pointwise.rs` did
/// not guard before Stage 1 SROA/unrolling) behind our O(W + R) disjointness
/// guard and `llvm.loop.parallel_accesses`, avoiding LLVM's O(N^2) `<64 x i1>`
/// runtime memory checks.
pub(in super::super) unsafe fn parallelize_stateless_pointwise_loops(
    module: LLVMModuleRef,
    target_machine: LLVMTargetMachineRef,
    opt_level: LLVMCodeGenOptLevel,
    block_size: u32,
) -> Result<bool, MirCodegenError> {
    if !matches!(
        opt_level,
        LLVMCodeGenOptLevel::LLVMCodeGenLevelDefault
            | LLVMCodeGenOptLevel::LLVMCodeGenLevelAggressive
    ) {
        return Ok(false);
    }
    let context = LLVMGetModuleContext(module);
    let loop_kind = LLVMGetMDKindIDInContext(context, c"llvm.loop".as_ptr(), 9);
    let mut changed_any = false;

    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        if is_process_function(function) {
            // Skip functions already versioned by MIR `pointwise.rs`.
            let mut already_guarded = false;
            let mut bb = LLVMGetFirstBasicBlock(function);
            while !bb.is_null() {
                let mut len = 0;
                let ptr = LLVMGetValueName2(LLVMBasicBlockAsValue(bb), &mut len);
                let name = std::str::from_utf8(std::slice::from_raw_parts(ptr.cast::<u8>(), len))
                    .unwrap_or("");
                if name.starts_with("audio_alias_guard") || name.starts_with("audio_independent") {
                    already_guarded = true;
                    break;
                }
                bb = LLVMGetNextBasicBlock(bb);
            }
            if !already_guarded {
                let candidates: Vec<LLVMBasicBlockRef> = find_innermost_loops(function)
                    .into_iter()
                    .filter(|lp| {
                        if lp.blocks.len() != 1 || lp.exit_from != lp.latch {
                            return false;
                        }
                        if header_phis(lp.header).len() != 1 {
                            return false;
                        }
                        let term = LLVMGetBasicBlockTerminator(lp.latch);
                        term.is_null() || LLVMGetMetadata(term, loop_kind).is_null()
                    })
                    .map(|lp| lp.header)
                    .collect();
                if !candidates.is_empty() {
                    for &header in &candidates {
                        expand_vector_reductions_in_block(context, header);
                    }
                    let mut vectorized_any = false;
                    for header in candidates {
                        vectorized_any |= parallelize_pure_pointwise_settled_loop(
                            context, module, function, header, block_size,
                        )?;
                    }
                    if vectorized_any {
                        changed_any = true;
                        let options = LLVMCreatePassBuilderOptions();
                        LLVMPassBuilderOptionsSetLoopVectorization(options, 1);
                        LLVMPassBuilderOptionsSetLoopInterleaving(options, 1);
                        LLVMPassBuilderOptionsSetLicmMssaOptCap(options, 512);
                        let error = LLVMRunPassesOnFunction(
                            function,
                            c"loop-simplify,lcssa,loop-mssa(licm),gvn,instcombine<no-verify-fixpoint>,loop-mssa(licm),loop-vectorize<no-interleave-forced-only;no-vectorize-forced-only>,instcombine<no-verify-fixpoint>,dce"
                                .as_ptr(),
                            target_machine,
                            options,
                        );
                        LLVMDisposePassBuilderOptions(options);
                        if !error.is_null() {
                            return Err(codegen_diagnostic(
                                super::super::super::jit_utils::llvm_error_to_diag(
                                    "failed to vectorize stateless pointwise loop",
                                    error,
                                ),
                            ));
                        }
                    }
                }
            }
        }
        function = LLVMGetNextFunction(function);
    }

    Ok(changed_any)
}
