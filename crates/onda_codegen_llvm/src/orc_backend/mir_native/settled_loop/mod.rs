//! Post-inlining sample-loop optimization: large-loop scalar state promotion,
//! pre-sample-0 invariant-assigned versioning (3-regime smoother state machine),
//! exact fixed-point loop versioning for settled parameter smoothers, and
//! pure-pointwise audio-alias parallelization.
//!
//! Uses only the portable LLVM-C API (`llvm_sys`) so it works identically on
//! static and shared LLVM builds across Linux, macOS, and Windows.

use std::collections::HashSet;

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target_machine::{LLVMCodeGenOptLevel, LLVMTargetMachineRef};
use llvm_sys::transforms::pass_builder::*;

use super::codegen_diagnostic;
use super::llvm_ir_utils::is_process_function;
use crate::MirCodegenError;

mod cfg;
mod pointwise;
mod state_promote;
#[cfg(test)]
mod tests;
mod versioning;

pub(super) use cfg::{
    can_wire_exit_edge, find_innermost_loops, fn_name, header_phis, is_defined_in_loop,
    is_volatile_or_atomic, phi_incoming_for, redirect_terminator_target, replace_phi_incoming_edge,
    retarget_header_phis, wire_exit_edge, SimpleLoop,
};
pub(super) use pointwise::{
    expand_vector_reductions_in_block, parallelize_stateless_pointwise_loops,
};
pub(super) use state_promote::{
    constant_state_offset, is_pure_math_callee_name, scalar_or_vec_byte_size,
};

use cfg::{is_fp_scalar_or_vec, loop_instruction_count};
use pointwise::parallelize_pure_pointwise_settled_loop;
use state_promote::{promote_constant_state_slots, promote_invariant_branch_state_flags};
use versioning::{
    detect_error_decay, inv_phi_controls_loop_branch, peel_invariant_assigned_loop,
    repair_error_smoother_reassoc_in_blocks, repair_prepeeled_error_reassoc,
    specialize_invariant_bypass_loop, version_invariant_assigned_loop, version_settled_loop,
};

/// Run state promotion, pre-sample-0 invariant-assigned versioning, and
/// settled-smoother versioning across `onda_process*` functions.
/// Returns `true` if any loop was transformed.
pub(super) unsafe fn optimize_settled_loops(
    module: LLVMModuleRef,
    target_machine: LLVMTargetMachineRef,
    opt_level: LLVMCodeGenOptLevel,
    fast_math: bool,
    block_size: u32,
    target_tuning: super::target_tuning::TargetTuning,
) -> Result<bool, MirCodegenError> {
    if opt_level == LLVMCodeGenOptLevel::LLVMCodeGenLevelNone {
        return Ok(false);
    }
    let context = LLVMGetModuleContext(module);
    let mut changed_any = false;
    let mut phase_a_changed = false;

    // Pass A0: large-loop constant state promotion.
    let mut promoted_any = false;
    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        if is_process_function(function) {
            let mut promoted_headers = HashSet::new();
            loop {
                let loops = find_innermost_loops(function);
                let mut did = false;
                for lp in &loops {
                    if promoted_headers.insert(lp.header)
                        && (promote_constant_state_slots(context, function, lp)
                            || promote_invariant_branch_state_flags(context, function, lp))
                    {
                        promoted_any = true;
                        phase_a_changed = true;
                        changed_any = true;
                        did = true;
                        break;
                    }
                }
                if !did {
                    break;
                }
            }
        }
        function = LLVMGetNextFunction(function);
    }

    // Once huge-loop state stores are promoted to PHIs, MemorySSA shrinks below
    // LLVM's LICM cap, so a quick LICM hoists invariant param loads (e.g. band
    // targets in `filter_bank`) before invariant-assigned versioning runs.
    if promoted_any {
        let options = LLVMCreatePassBuilderOptions();
        super::pipeline::apply_licm_tuning(options, target_tuning, Some(512));
        let error = LLVMRunPasses(
            module,
            c"function(loop-simplify,lcssa,loop-mssa(licm),instcombine<no-verify-fixpoint>,dce)"
                .as_ptr(),
            target_machine,
            options,
        );
        LLVMDisposePassBuilderOptions(options);
        if !error.is_null() {
            return Err(codegen_diagnostic(
                super::super::jit_utils::llvm_error_to_diag(
                    "failed to hoist invariants after state promotion",
                    error,
                ),
            ));
        }
    }

    // Pass A1: pre-sample-0 invariant-assigned versioning.
    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        if is_process_function(function) {
            let mut handled_inv = HashSet::new();
            let mut peel_fallbacks = Vec::new();
            loop {
                let loops = find_innermost_loops(function);
                let mut did = false;
                for lp in &loops {
                    if !handled_inv.insert(lp.header) {
                        continue;
                    }
                    if super::loop_cost::loop_blocks_have_tag(
                        context,
                        &lp.blocks,
                        "onda.settled_fallback",
                    ) {
                        // Repair any error-form smoother sample-0 update that Stage 1
                        // `LoopPeel` + `Reassociate` already folded into `lp.preheader`
                        // as `pole * ((e - x) + xp)` so `e` never traps in a `-2 ULP` cycle.
                        if fast_math {
                            for phi in header_phis(lp.header) {
                                if let (Some(init), Some(back)) = (
                                    phi_incoming_for(phi, lp.preheader),
                                    phi_incoming_for(phi, lp.latch),
                                ) {
                                    if is_fp_scalar_or_vec(LLVMTypeOf(phi))
                                        && is_defined_in_loop(back, &lp.block_set)
                                    {
                                        if let Some((_poles, anchors, _chain)) =
                                            detect_error_decay(phi, back, lp)
                                        {
                                            repair_prepeeled_error_reassoc(
                                                context, function, phi, back, init, &anchors, lp,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        let count = loop_instruction_count(lp);
                        let compact = (lp.blocks.len() == 1 && count <= 600)
                            || (lp.blocks.len() <= 4 && count <= 350);
                        if compact {
                            peel_fallbacks.push(lp.header);
                        } else {
                            let inv_fp_pairs: Vec<(LLVMValueRef, LLVMValueRef)> =
                                header_phis(lp.header)
                                    .into_iter()
                                    .filter_map(|phi| {
                                        let init = phi_incoming_for(phi, lp.preheader)?;
                                        let back = phi_incoming_for(phi, lp.latch)?;
                                        if init != back
                                            && !is_defined_in_loop(back, &lp.block_set)
                                            && is_fp_scalar_or_vec(LLVMTypeOf(phi))
                                        {
                                            Some((phi, back))
                                        } else {
                                            None
                                        }
                                    })
                                    .collect();
                            repair_error_smoother_reassoc_in_blocks(
                                context,
                                &lp.blocks,
                                &inv_fp_pairs,
                            );
                        }
                        continue;
                    }
                    let compact = lp.blocks.len() <= 4 && loop_instruction_count(lp) <= 350;
                    if let Some((inv_header, orig_header)) =
                        version_invariant_assigned_loop(context, lp)
                    {
                        handled_inv.insert(inv_header);
                        // Tag the parameter-changed fallback loop in IR metadata so Pass B
                        // skips versioning it without holding raw block pointers across `simplifycfg`.
                        super::loop_cost::add_loop_metadata_tag(
                            context,
                            LLVMGetBasicBlockTerminator(lp.latch),
                            "onda.skip_settled_versioning",
                        );
                        if compact {
                            peel_fallbacks.push(orig_header);
                        }
                        phase_a_changed = true;
                        changed_any = true;
                        did = true;
                        break;
                    } else if (compact || lp.blocks.len() == 1 || inv_phi_controls_loop_branch(lp))
                        && peel_invariant_assigned_loop(context, lp)
                    {
                        phase_a_changed = true;
                        changed_any = true;
                        did = true;
                        break;
                    }
                }
                if !did {
                    break;
                }
            }

            // Optionally peel iteration 0 on compact changed-parameter fallbacks
            // so `moving` parameter workloads also fold `xp - x` on samples 1..N-1.
            for fb_header in peel_fallbacks {
                let loops = find_innermost_loops(function);
                if let Some(lp) = loops.iter().find(|l| l.header == fb_header) {
                    if peel_invariant_assigned_loop(context, lp) {
                        phase_a_changed = true;
                        changed_any = true;
                    }
                }
            }
        }
        function = LLVMGetNextFunction(function);
    }

    // Simplify `inv.*` and promoted loops so `Smooth.xp - x` folds to `0.0`
    // and `Smooth.e` collapses to `pole * e` before settled-regime analysis.
    if phase_a_changed {
        let options = LLVMCreatePassBuilderOptions();
        let error = LLVMRunPasses(
            module,
            c"function(instcombine<no-verify-fixpoint>,simplifycfg,gvn,dce)".as_ptr(),
            target_machine,
            options,
        );
        LLVMDisposePassBuilderOptions(options);
        if !error.is_null() {
            return Err(codegen_diagnostic(
                super::super::jit_utils::llvm_error_to_diag(
                    "failed to simplify peeled sample loops",
                    error,
                ),
            ));
        }
    }

    // Pass B: settled-smoother loop versioning.
    let mut pure_pointwise_loops: Vec<(LLVMValueRef, Vec<LLVMBasicBlockRef>)> = Vec::new();
    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        if is_process_function(function) {
            let mut versioned_headers = HashSet::new();
            let mut pp_headers = Vec::new();
            loop {
                let loops = find_innermost_loops(function);
                let mut did = false;
                for lp in &loops {
                    if super::loop_cost::loop_blocks_have_tag(
                        context,
                        &lp.blocks,
                        "onda.skip_settled_versioning",
                    ) {
                        continue;
                    }
                    let is_settled_fallback = super::loop_cost::loop_blocks_have_tag(
                        context,
                        &lp.blocks,
                        "onda.settled_fallback",
                    );
                    if is_settled_fallback && !fast_math {
                        continue;
                    }
                    if versioned_headers.insert(lp.header) {
                        let (ok, pp_header) = version_settled_loop(
                            context,
                            function,
                            lp,
                            fast_math,
                            is_settled_fallback,
                        );
                        if ok {
                            changed_any = true;
                            if let Some(h) = pp_header {
                                pp_headers.push(h);
                            }
                            did = true;
                            break;
                        }
                    }
                }
                if !did {
                    break;
                }
            }
            if !pp_headers.is_empty() {
                pure_pointwise_loops.push((function, pp_headers));
            }
        }
        function = LLVMGetNextFunction(function);
    }

    // If a settled loop collapsed to a pure pointwise sample loop (`i = 0..N`
    // only, e.g. `hoa_octo`), scalarize narrow vector ops and add a lightweight
    // disjoint-I/O parallel-accesses fast path so `LoopVectorize` widens the
    // outer sample loop to full target SIMD width (8-wide AVX2 / 4-wide NEON).
    for (func, pp_headers) in pure_pointwise_loops {
        for &header in &pp_headers {
            expand_vector_reductions_in_block(context, header);
        }
        let options = LLVMCreatePassBuilderOptions();
        let error = LLVMRunPassesOnFunction(
            func,
            c"scalarizer,instcombine<no-verify-fixpoint>,dce".as_ptr(),
            target_machine,
            options,
        );
        LLVMDisposePassBuilderOptions(options);
        if !error.is_null() {
            return Err(codegen_diagnostic(
                super::super::jit_utils::llvm_error_to_diag(
                    "failed to scalarize pure-pointwise settled loop",
                    error,
                ),
            ));
        }
        let mut vectorized_any = false;
        for header in pp_headers {
            vectorized_any |=
                parallelize_pure_pointwise_settled_loop(context, module, func, header, block_size)?;
        }
        if vectorized_any {
            // Vectorize the pure-pointwise settled loop while it is still
            // scalar, before Stage 3's `vector-combine` / `slp-vectorizer` can
            // fold inner horizontal lanes into `<4 x float>` reductions that
            // prevent outer sample-axis AVX2/NEON vectorization.
            let options = LLVMCreatePassBuilderOptions();
            LLVMPassBuilderOptionsSetLoopVectorization(options, 1);
            LLVMPassBuilderOptionsSetLoopInterleaving(options, 1);
            super::pipeline::apply_licm_tuning(options, target_tuning, Some(512));
            let error = LLVMRunPassesOnFunction(
                func,
                c"loop-simplify,lcssa,loop-mssa(licm),gvn,instcombine<no-verify-fixpoint>,loop-mssa(licm),loop-vectorize<no-interleave-forced-only;no-vectorize-forced-only>,instcombine<no-verify-fixpoint>,dce"
                    .as_ptr(),
                target_machine,
                options,
            );
            LLVMDisposePassBuilderOptions(options);
            if !error.is_null() {
                return Err(codegen_diagnostic(
                    super::super::jit_utils::llvm_error_to_diag(
                        "failed to vectorize pure-pointwise settled loop",
                        error,
                    ),
                ));
            }
        }
    }

    // Pass C: specialize settled/sample loops whose internal branches are all
    // loop-invariant diamonds guarding expensive math calls (e.g. `autopan`'s
    // `if sh != 0.0: tanh(...)` and `if !phase_settled: cos/sin(...)`), folding
    // the bypass fast path into a single vectorizable block.
    let mut unswitched_any = false;
    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        if is_process_function(function) {
            let mut handled_unsw = HashSet::new();
            loop {
                let loops = find_innermost_loops(function);
                let mut did = false;
                for lp in &loops {
                    if !handled_unsw.insert(lp.header) {
                        continue;
                    }
                    if super::loop_cost::loop_blocks_have_tag(
                        context,
                        &lp.blocks,
                        "onda.settled_fallback",
                    ) {
                        continue;
                    }
                    if let Some(new_header) = specialize_invariant_bypass_loop(context, lp) {
                        handled_unsw.insert(new_header);
                        unswitched_any = true;
                        changed_any = true;
                        did = true;
                        break;
                    }
                }
                if !did {
                    break;
                }
            }
        }
        function = LLVMGetNextFunction(function);
    }
    if unswitched_any {
        let options = LLVMCreatePassBuilderOptions();
        let error = LLVMRunPasses(
            module,
            c"function(simplifycfg,instcombine<no-verify-fixpoint>,dce)".as_ptr(),
            target_machine,
            options,
        );
        LLVMDisposePassBuilderOptions(options);
        if !error.is_null() {
            return Err(codegen_diagnostic(
                super::super::jit_utils::llvm_error_to_diag(
                    "failed to simplify invariant-bypass specialized loops",
                    error,
                ),
            ));
        }
    }

    Ok(changed_any)
}
