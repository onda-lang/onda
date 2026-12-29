//! Recurrence-height-minimizing floating-point reassociation for DSP loops.
//!
//! LLVM's IR `Reassociate` pass ranks loop-header PHIs lowest because they appear
//! first in the basic block, turning IIR filter sums such as
//! `(b0*x + b1*x1 + b2*x2) + (a1*y1 - a2*y2)` into left-deep chains rooted at the
//! loop-carried state `((((a1*y1 - a2*y2) + b2*x2) + b1*x1) + b0*x)`. That puts
//! every non-recurrent term serially onto the recurrence critical path.
//!
//! Running after LLVM's O2/O3 pipeline, this pass estimates per-iteration ASAP
//! arrival times across each single-block loop and reassociates `reassoc`-flagged
//! scalar FP `fadd`/`fsub` trees in ascending arrival-time order so non-recurrent
//! and lagged terms fold first and tight distance-1 recurrences combine last as a
//! single FMA. Strict-math (`!reassoc`) instructions are never modified.
use std::collections::{HashMap, HashSet};

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target_machine::LLVMCodeGenOptLevel;
use llvm_sys::{
    LLVMFastMathAllowContract, LLVMFastMathAllowReassoc, LLVMOpcode, LLVMRealPredicate,
    LLVMTypeKind,
};

use super::settled_loop::{
    constant_state_offset, find_innermost_loops, fn_name, header_phis, is_defined_in_loop,
    phi_incoming_for, SimpleLoop,
};

use super::llvm_ir_utils::{
    abi_byte_size, emit_lifetime_marker, get_fast_math_flags, is_process_function, is_scalar_fp_ty,
    single_inst_user,
};
use super::target_tuning::TargetTuning;

const SIM_ITERS: usize = 4;

unsafe fn is_fp_or_fp_vec_ty(ty: LLVMTypeRef) -> bool {
    is_scalar_fp_ty(ty)
        || (LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMVectorTypeKind
            && is_scalar_fp_ty(LLVMGetElementType(ty)))
}

unsafe fn const_fp_splat(ty: LLVMTypeRef, val: f64) -> LLVMValueRef {
    if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMVectorTypeKind {
        let elem = LLVMConstReal(LLVMGetElementType(ty), val);
        let width = LLVMGetVectorSize(ty);
        let mut elems = vec![elem; width as usize];
        LLVMConstVector(elems.as_mut_ptr(), width)
    } else {
        LLVMConstReal(ty, val)
    }
}

unsafe fn is_reassoc_add_sub(inst: LLVMValueRef, bb: LLVMBasicBlockRef) -> bool {
    if inst.is_null() || LLVMGetInstructionParent(inst) != bb {
        return false;
    }
    let op = LLVMGetInstructionOpcode(inst);
    if op != LLVMOpcode::LLVMFAdd && op != LLVMOpcode::LLVMFSub {
        return false;
    }
    is_fp_or_fp_vec_ty(LLVMTypeOf(inst))
        && (LLVMGetFastMathFlags(inst) & LLVMFastMathAllowReassoc) != 0
}

unsafe fn inst_latency(inst: LLVMValueRef) -> u32 {
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMFAdd
        | LLVMOpcode::LLVMFSub
        | LLVMOpcode::LLVMFMul
        | LLVMOpcode::LLVMFNeg => 4,
        LLVMOpcode::LLVMFDiv | LLVMOpcode::LLVMFRem => 12,
        LLVMOpcode::LLVMCall => {
            let name = fn_name(LLVMGetCalledValue(inst));
            if name.starts_with("llvm.fma.") || name.starts_with("llvm.fmuladd.") {
                4
            } else if name.starts_with("llvm.sqrt.") {
                12
            } else if name.starts_with("llvm.fabs.")
                || name.starts_with("llvm.minnum.")
                || name.starts_with("llvm.maxnum.")
                || name.starts_with("llvm.copysign.")
            {
                1
            } else {
                16
            }
        }
        LLVMOpcode::LLVMLoad
        | LLVMOpcode::LLVMFCmp
        | LLVMOpcode::LLVMICmp
        | LLVMOpcode::LLVMSelect
        | LLVMOpcode::LLVMSIToFP
        | LLVMOpcode::LLVMUIToFP
        | LLVMOpcode::LLVMFPToSI
        | LLVMOpcode::LLVMFPToUI => 1,
        _ => 0,
    }
}

unsafe fn compute_arrival_times(bb: LLVMBasicBlockRef) -> HashMap<LLVMValueRef, u32> {
    let phis = header_phis(bb);
    let mut phi_backs: Vec<(LLVMValueRef, LLVMValueRef)> = Vec::with_capacity(phis.len());
    let mut arr: HashMap<LLVMValueRef, u32> = HashMap::new();

    for &phi in &phis {
        arr.insert(phi, 0);
        if let Some(back) = phi_incoming_for(phi, bb) {
            phi_backs.push((phi, back));
        }
    }

    for iter in 0..SIM_ITERS {
        let mut inst = LLVMGetFirstInstruction(bb);
        while !inst.is_null() {
            let op = LLVMGetInstructionOpcode(inst);
            if op != LLVMOpcode::LLVMPHI && LLVMIsATerminatorInst(inst).is_null() {
                let n_ops = LLVMGetNumOperands(inst) as u32;
                let limit = if op == LLVMOpcode::LLVMCall {
                    n_ops.saturating_sub(1)
                } else {
                    n_ops
                };
                let mut max_in = 0u32;
                for oi in 0..limit {
                    let opnd = LLVMGetOperand(inst, oi);
                    if let Some(&t) = arr.get(&opnd) {
                        if t > max_in {
                            max_in = t;
                        }
                    }
                }
                arr.insert(inst, max_in.saturating_add(inst_latency(inst)));
            }
            inst = LLVMGetNextInstruction(inst);
        }
        if iter + 1 < SIM_ITERS {
            let next_phis: Vec<(LLVMValueRef, u32)> = phi_backs
                .iter()
                .map(|&(phi, back)| (phi, arr.get(&back).copied().unwrap_or(0)))
                .collect();
            for (phi, t) in next_phis {
                arr.insert(phi, t);
            }
        }
    }

    arr
}

/// Effective arrival time of an additive leaf, accounting for FMA contraction
/// of single-use `fmul` terms (`fma(a, b, acc)` only needs `a` and `b` ready).
unsafe fn leaf_arrival_key(
    val: LLVMValueRef,
    bb: LLVMBasicBlockRef,
    arr: &HashMap<LLVMValueRef, u32>,
) -> (u32, u8) {
    let inst = LLVMIsAInstruction(val);
    if !inst.is_null()
        && LLVMGetInstructionParent(inst) == bb
        && LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMFMul
        && (LLVMGetFastMathFlags(inst) & LLVMFastMathAllowContract) != 0
    {
        let a = arr.get(&LLVMGetOperand(inst, 0)).copied().unwrap_or(0);
        let b = arr.get(&LLVMGetOperand(inst, 1)).copied().unwrap_or(0);
        // Place non-fmul leaves first among equal arrival times so the initial
        // accumulator avoids an extra `vmulss` before FMA folding begins.
        return (a.max(b), 1);
    }
    (arr.get(&val).copied().unwrap_or(0), 0)
}

unsafe fn is_maximal_tree_root(inst: LLVMValueRef, bb: LLVMBasicBlockRef) -> bool {
    if !is_reassoc_add_sub(inst, bb) {
        return false;
    }
    let Some(user) = single_inst_user(inst) else {
        return true;
    };
    if is_reassoc_add_sub(user, bb) {
        return false;
    }
    if LLVMGetInstructionParent(user) == bb
        && LLVMGetInstructionOpcode(user) == LLVMOpcode::LLVMFNeg
    {
        if let Some(neg_user) = single_inst_user(user) {
            if is_reassoc_add_sub(neg_user, bb) {
                return false;
            }
        }
    }
    true
}

/// Check whether an `fadd`/`fsub` tree rooted at `root` is already a strict
/// left-deep spine (`rhs` is never an expanded internal node).
unsafe fn is_left_deep_spine(
    root: LLVMValueRef,
    bb: LLVMBasicBlockRef,
    internal: &[LLVMValueRef],
) -> bool {
    let mut cur = root;
    loop {
        let rhs = LLVMGetOperand(cur, 1);
        if internal.contains(&rhs) {
            return false;
        }
        let lhs = LLVMGetOperand(cur, 0);
        if internal.contains(&lhs) && is_reassoc_add_sub(lhs, bb) {
            cur = lhs;
        } else {
            return true;
        }
    }
}

/// Decompose a leaf `(val, neg)` into `(base, coeff, neg)` where
/// `leaf = coeff * base` and `coeff` has strictly earlier arrival time than
/// `base` (either loop-invariant or an earlier-arriving non-recurrent coefficient
/// such as a smoothed parameter `fqs` in `inv.0`).
unsafe fn split_factor_by_arrival(
    val: LLVMValueRef,
    neg: bool,
    lp: &SimpleLoop,
    arr: &HashMap<LLVMValueRef, u32>,
) -> Option<(LLVMValueRef, LLVMValueRef, bool)> {
    let ty = LLVMTypeOf(val);
    let inst = LLVMIsAInstruction(val);
    if !inst.is_null()
        && LLVMGetInstructionParent(inst) == lp.header
        && LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMFMul
        && (LLVMGetFastMathFlags(inst) & LLVMFastMathAllowReassoc) != 0
    {
        let a = LLVMGetOperand(inst, 0);
        let b = LLVMGetOperand(inst, 1);
        let a_inv = !is_defined_in_loop(a, &lp.block_set);
        let b_inv = !is_defined_in_loop(b, &lp.block_set);
        if a_inv && !b_inv {
            return Some((b, a, neg));
        }
        if b_inv && !a_inv {
            return Some((a, b, neg));
        }
        let ta = arr.get(&a).copied().unwrap_or(0);
        let tb = arr.get(&b).copied().unwrap_or(0);
        if ta < tb {
            return Some((b, a, neg));
        }
        if tb < ta {
            return Some((a, b, neg));
        }
        return None;
    }
    if is_defined_in_loop(val, &lp.block_set) {
        let one = const_fp_splat(ty, 1.0);
        return Some((val, one, neg));
    }
    None
}

unsafe fn reassociate_loop_block(context: LLVMContextRef, lp: &SimpleLoop) -> bool {
    let bb = lp.header;
    let mut arr = compute_arrival_times(bb);
    let mut roots: Vec<LLVMValueRef> = Vec::new();
    let mut inst = LLVMGetFirstInstruction(bb);
    while !inst.is_null() {
        if is_maximal_tree_root(inst, bb) {
            roots.push(inst);
        }
        inst = LLVMGetNextInstruction(inst);
    }
    if roots.is_empty() {
        return false;
    }

    let builder = LLVMCreateBuilderInContext(context);
    let pre_builder = LLVMCreateBuilderInContext(context);
    let mut changed = false;
    let mut height_minimized_spines: Vec<LLVMValueRef> = Vec::new();

    for root in roots {
        if !is_reassoc_add_sub(root, bb) {
            continue;
        }
        let mut leaves: Vec<(LLVMValueRef, bool)> = Vec::new();
        let mut internal: Vec<LLVMValueRef> = Vec::new();
        let mut fmf_and = LLVMGetFastMathFlags(root);

        // Iteratively flatten `fadd`/`fsub`/`fneg` tree preserving exact signs.
        let mut stack: Vec<(LLVMValueRef, bool, bool)> = vec![(root, false, true)];
        while let Some((val, neg, is_root)) = stack.pop() {
            let v_inst = LLVMIsAInstruction(val);
            let expandable = is_root
                || (!v_inst.is_null()
                    && LLVMGetInstructionParent(v_inst) == bb
                    && single_inst_user(v_inst).is_some());
            if expandable && is_reassoc_add_sub(v_inst, bb) {
                fmf_and &= LLVMGetFastMathFlags(v_inst);
                if !is_root {
                    internal.push(v_inst);
                }
                let lhs = LLVMGetOperand(v_inst, 0);
                let rhs = LLVMGetOperand(v_inst, 1);
                let rhs_neg = if LLVMGetInstructionOpcode(v_inst) == LLVMOpcode::LLVMFSub {
                    !neg
                } else {
                    neg
                };
                // Push rhs first so lhs is processed first (preserves original order).
                stack.push((rhs, rhs_neg, false));
                stack.push((lhs, neg, false));
                continue;
            }
            if expandable
                && !v_inst.is_null()
                && LLVMGetInstructionParent(v_inst) == bb
                && LLVMGetInstructionOpcode(v_inst) == LLVMOpcode::LLVMFNeg
            {
                if !is_root {
                    internal.push(v_inst);
                }
                stack.push((LLVMGetOperand(v_inst, 0), !neg, false));
                continue;
            }
            leaves.push((val, neg));
        }

        if leaves.len() < 3 {
            continue;
        }

        // Factor duplicate loop-varying bases with earlier-arriving coefficients
        // (e.g. `y1 + (-fq) * y1 -> (1.0 - fq) * y1`), hoisting the combined
        // coefficient into `lp.preheader` when all coefficients are loop-invariant.
        let mut combined_factor = false;
        let mut base_counts: HashMap<LLVMValueRef, usize> = HashMap::new();
        let split_info: Vec<Option<(LLVMValueRef, LLVMValueRef, bool)>> = leaves
            .iter()
            .map(|&(val, neg)| {
                let info = split_factor_by_arrival(val, neg, lp, &arr);
                if let Some((base, _, _)) = info {
                    *base_counts.entry(base).or_insert(0) += 1;
                }
                info
            })
            .collect();
        if base_counts.values().any(|&c| c >= 2) {
            let pre_term = if !lp.preheader.is_null() {
                LLVMGetBasicBlockTerminator(lp.preheader)
            } else {
                std::ptr::null_mut()
            };
            LLVMPositionBuilderBefore(builder, root);
            let mut grouped: HashMap<LLVMValueRef, Vec<(LLVMValueRef, bool)>> = HashMap::new();
            let mut group_mul_fmf: HashMap<LLVMValueRef, u32> = HashMap::new();
            let mut group_order: Vec<LLVMValueRef> = Vec::new();
            let mut new_leaves: Vec<(LLVMValueRef, bool)> = Vec::new();
            let mut dead_muls: Vec<LLVMValueRef> = Vec::new();
            for (i, &(val, neg)) in leaves.iter().enumerate() {
                if let Some((base, coeff, c_neg)) = split_info[i] {
                    if base_counts.get(&base).copied().unwrap_or(0) >= 2 {
                        let entry = grouped.entry(base).or_insert_with(|| {
                            group_order.push(base);
                            Vec::new()
                        });
                        entry.push((coeff, c_neg));
                        if val != base {
                            let val_fmf = LLVMGetFastMathFlags(val);
                            group_mul_fmf
                                .entry(base)
                                .and_modify(|m| *m &= val_fmf)
                                .or_insert(val_fmf);
                            if !dead_muls.contains(&val) {
                                dead_muls.push(val);
                            }
                        }
                        continue;
                    }
                }
                new_leaves.push((val, neg));
            }
            for base in group_order {
                let Some(coeffs) = grouped.remove(&base) else {
                    continue;
                };
                let fac_fmf = fmf_and & group_mul_fmf.get(&base).copied().unwrap_or(fmf_and);
                let all_inv = !pre_term.is_null()
                    && coeffs
                        .iter()
                        .all(|&(c, _)| !is_defined_in_loop(c, &lp.block_set));
                let cb = if all_inv {
                    LLVMPositionBuilderBefore(pre_builder, pre_term);
                    pre_builder
                } else {
                    builder
                };
                let mut c_acc = coeffs[0].0;
                let mut c_neg = coeffs[0].1;
                for &(c, n) in &coeffs[1..] {
                    let (next_c, next_n) = match (c_neg, n) {
                        (false, false) => {
                            let v = LLVMBuildFAdd(cb, c_acc, c, c"fac.add".as_ptr());
                            LLVMSetFastMathFlags(v, fac_fmf);
                            (v, false)
                        }
                        (false, true) => {
                            let v = LLVMBuildFSub(cb, c_acc, c, c"fac.sub".as_ptr());
                            LLVMSetFastMathFlags(v, fac_fmf);
                            (v, false)
                        }
                        (true, false) => {
                            let v = LLVMBuildFSub(cb, c, c_acc, c"fac.rsub".as_ptr());
                            LLVMSetFastMathFlags(v, fac_fmf);
                            (v, false)
                        }
                        (true, true) => {
                            let v = LLVMBuildFAdd(cb, c_acc, c, c"fac.nadd".as_ptr());
                            LLVMSetFastMathFlags(v, fac_fmf);
                            (v, true)
                        }
                    };
                    c_acc = next_c;
                    c_neg = next_n;
                }
                let prod = LLVMBuildFMul(builder, base, c_acc, c"fac.mul".as_ptr());
                LLVMSetFastMathFlags(prod, fac_fmf);
                let base_t = arr.get(&base).copied().unwrap_or(0);
                arr.insert(prod, base_t.saturating_add(4));
                new_leaves.push((prod, c_neg));
            }
            leaves = new_leaves;
            for dm in dead_muls {
                if !internal.contains(&dm) {
                    internal.push(dm);
                }
            }
            combined_factor = true;
        }

        let mut indexed: Vec<(u32, u8, usize, LLVMValueRef, bool)> = leaves
            .iter()
            .enumerate()
            .map(|(idx, &(val, neg))| {
                let (t, is_mul) = leaf_arrival_key(val, bb, &arr);
                (t, is_mul, idx, val, neg)
            })
            .collect();

        let min_t = indexed.iter().map(|x| x.0).min().unwrap_or(0);
        let max_t = indexed.iter().map(|x| x.0).max().unwrap_or(0);
        if !combined_factor && min_t == max_t {
            continue;
        }

        indexed.sort_by_key(|&(t, is_mul, idx, _, _)| (t, is_mul, idx));

        // Skip only if we didn't factor terms AND the original tree was already
        // a strict left-deep spine in optimal arrival-time order.
        if !combined_factor
            && indexed.iter().enumerate().all(|(pos, x)| x.2 == pos)
            && is_left_deep_spine(root, bb, &internal)
        {
            continue;
        }

        LLVMPositionBuilderBefore(builder, root);
        let mut acc = indexed[0].3;
        let mut acc_neg = indexed[0].4;
        let freeze_spine = max_t > min_t;
        for &(_, _, _, term, term_neg) in &indexed[1..] {
            let (next_acc, next_neg) = match (acc_neg, term_neg) {
                (false, false) => {
                    let v = LLVMBuildFAdd(builder, acc, term, c"rec.add".as_ptr());
                    LLVMSetFastMathFlags(v, fmf_and);
                    (v, false)
                }
                (false, true) => {
                    let v = LLVMBuildFSub(builder, acc, term, c"rec.sub".as_ptr());
                    LLVMSetFastMathFlags(v, fmf_and);
                    (v, false)
                }
                (true, false) => {
                    let v = LLVMBuildFSub(builder, term, acc, c"rec.rsub".as_ptr());
                    LLVMSetFastMathFlags(v, fmf_and);
                    (v, false)
                }
                (true, true) => {
                    let v = LLVMBuildFAdd(builder, acc, term, c"rec.nadd".as_ptr());
                    LLVMSetFastMathFlags(v, fmf_and);
                    (v, true)
                }
            };
            if freeze_spine {
                height_minimized_spines.push(next_acc);
            }
            acc = next_acc;
            acc_neg = next_neg;
        }
        if acc_neg {
            let neg_v = LLVMBuildFNeg(builder, acc, c"rec.neg".as_ptr());
            LLVMSetFastMathFlags(neg_v, fmf_and);
            acc = neg_v;
        }

        let old_t = arr.get(&root).copied().unwrap_or(0);
        arr.insert(acc, old_t);
        LLVMReplaceAllUsesWith(root, acc);
        LLVMInstructionEraseFromParent(root);
        let mut erased: HashSet<LLVMValueRef> = HashSet::new();
        for node in internal {
            if erased.insert(node) && LLVMGetFirstUse(node).is_null() {
                LLVMInstructionEraseFromParent(node);
            }
        }
        changed = true;
    }

    LLVMDisposeBuilder(pre_builder);
    LLVMDisposeBuilder(builder);
    changed |= decouple_coupled_state_updates(context, lp);
    // Clear `reassoc` (while preserving `contract`, `nsz`, etc.) on the emitted
    // height-minimal spine instructions so SelectionDAG's `DAGCombiner` cannot
    // re-serialize the tree into a deep FMA chain rooted at the late recurrence
    // leaf (e.g. unrolled 8-channel vector biquads). Because LLVM's C API
    // `LLVMSetFastMathFlags` ORs flags onto an instruction rather than clearing
    // them, rebuild each live spine `fadd`/`fsub` with `reassoc` cleared.
    if !height_minimized_spines.is_empty() {
        let mut live_in_bb: HashSet<LLVMValueRef> = HashSet::new();
        let mut scan = LLVMGetFirstInstruction(bb);
        while !scan.is_null() {
            live_in_bb.insert(scan);
            scan = LLVMGetNextInstruction(scan);
        }
        let strip_builder = LLVMCreateBuilderInContext(context);
        for node in height_minimized_spines {
            if !live_in_bb.contains(&node) {
                continue;
            }
            let fmf = LLVMGetFastMathFlags(node);
            if (fmf & LLVMFastMathAllowReassoc) == 0 {
                continue;
            }
            let op = LLVMGetInstructionOpcode(node);
            if op != LLVMOpcode::LLVMFAdd && op != LLVMOpcode::LLVMFSub {
                continue;
            }
            LLVMPositionBuilderBefore(strip_builder, node);
            LLVMSetCurrentDebugLocation2(
                strip_builder,
                llvm_sys::debuginfo::LLVMInstructionGetDebugLoc(node),
            );
            let lhs = LLVMGetOperand(node, 0);
            let rhs = LLVMGetOperand(node, 1);
            let repl = if op == LLVMOpcode::LLVMFAdd {
                LLVMBuildFAdd(strip_builder, lhs, rhs, c"rec.add".as_ptr())
            } else {
                LLVMBuildFSub(strip_builder, lhs, rhs, c"rec.sub".as_ptr())
            };
            let new_fmf = fmf & !LLVMFastMathAllowReassoc;
            if new_fmf != 0 {
                LLVMSetFastMathFlags(repl, new_fmf);
            }
            LLVMReplaceAllUsesWith(node, repl);
            LLVMInstructionEraseFromParent(node);
        }
        LLVMDisposeBuilder(strip_builder);
    }
    changed
}

/// Break serial state-update chains of the form
/// `v_new = T +/- c * w; w_new = w +/- v_new` (with `c` loop-invariant and
/// `reassoc` enabled, e.g. SVF/biquad `crybaby`), rewriting `w_new` into
/// `T + (1 +/- c) * w` with `1 +/- c` hoisted to `lp.preheader` so `v_new` and
/// `w_new` execute in parallel from `T` and `w`.
unsafe fn decouple_coupled_state_updates(context: LLVMContextRef, lp: &SimpleLoop) -> bool {
    let bb = lp.header;
    let arr = compute_arrival_times(bb);
    let pre_term = if !lp.preheader.is_null() {
        LLVMGetBasicBlockTerminator(lp.preheader)
    } else {
        std::ptr::null_mut()
    };

    let mut work: Vec<LLVMValueRef> = Vec::new();
    let mut inst = LLVMGetFirstInstruction(bb);
    while !inst.is_null() {
        if is_reassoc_add_sub(inst, bb) {
            work.push(inst);
        }
        inst = LLVMGetNextInstruction(inst);
    }
    if work.is_empty() {
        return false;
    }

    let builder = LLVMCreateBuilderInContext(context);
    let pre_builder = LLVMCreateBuilderInContext(context);
    let mut changed = false;

    for inst in work {
        if !is_reassoc_add_sub(inst, bb) {
            continue;
        }
        let op = LLVMGetInstructionOpcode(inst);
        let lhs = LLVMGetOperand(inst, 0);
        let rhs = LLVMGetOperand(inst, 1);
        // Check both `(sub_expr, base)` and `(base, sub_expr)` orientations.
        let candidates: [(LLVMValueRef, bool, LLVMValueRef, bool); 2] =
            if op == LLVMOpcode::LLVMFAdd {
                [(lhs, false, rhs, false), (rhs, false, lhs, false)]
            } else {
                [(lhs, false, rhs, true), (rhs, true, lhs, false)]
            };

        for (sub_val, sub_neg, base_val, base_neg) in candidates {
            let sub_inst = LLVMIsAInstruction(sub_val);
            if !is_reassoc_add_sub(sub_inst, bb) {
                continue;
            }
            // Only rewrite when `sub_inst` has multiple uses (single-use trees
            // were already flattened and factored above).
            if single_inst_user(sub_inst).is_some() {
                continue;
            }
            let s_op = LLVMGetInstructionOpcode(sub_inst);
            let s0 = LLVMGetOperand(sub_inst, 0);
            let s1 = LLVMGetOperand(sub_inst, 1);
            let s0_neg = sub_neg;
            let s1_neg = if s_op == LLVMOpcode::LLVMFSub {
                !sub_neg
            } else {
                sub_neg
            };
            // Match either `s0 = c * base_val` (other = s1) or `s1 = c * base_val` (other = s0).
            let matched = if let Some((b, c, cn)) = split_factor_by_arrival(s0, s0_neg, lp, &arr) {
                if b == base_val && s0 != base_val {
                    Some((s1, s1_neg, c, cn, s0))
                } else {
                    None
                }
            } else {
                None
            }
            .or_else(|| {
                if let Some((b, c, cn)) = split_factor_by_arrival(s1, s1_neg, lp, &arr) {
                    if b == base_val && s1 != base_val {
                        Some((s0, s0_neg, c, cn, s1))
                    } else {
                        None
                    }
                } else {
                    None
                }
            });
            let Some((other_t, other_neg, coeff, coeff_neg, mul_val)) = matched else {
                continue;
            };

            let fmf = LLVMGetFastMathFlags(inst)
                & LLVMGetFastMathFlags(sub_inst)
                & LLVMGetFastMathFlags(mul_val);
            let ty = LLVMTypeOf(inst);
            let one = const_fp_splat(ty, 1.0);
            LLVMPositionBuilderBefore(builder, inst);
            let cb = if !pre_term.is_null() && !is_defined_in_loop(coeff, &lp.block_set) {
                LLVMPositionBuilderBefore(pre_builder, pre_term);
                pre_builder
            } else {
                builder
            };
            // Compute combined coefficient `comb = (+/- 1.0) + (+/- coeff)`.
            let (comb_c, comb_neg) = match (base_neg, coeff_neg) {
                (false, false) => {
                    let v = LLVMBuildFAdd(cb, one, coeff, c"dec.c".as_ptr());
                    LLVMSetFastMathFlags(v, fmf);
                    (v, false)
                }
                (false, true) => {
                    let v = LLVMBuildFSub(cb, one, coeff, c"dec.c".as_ptr());
                    LLVMSetFastMathFlags(v, fmf);
                    (v, false)
                }
                (true, false) => {
                    let v = LLVMBuildFSub(cb, coeff, one, c"dec.c".as_ptr());
                    LLVMSetFastMathFlags(v, fmf);
                    (v, false)
                }
                (true, true) => {
                    let v = LLVMBuildFAdd(cb, one, coeff, c"dec.c".as_ptr());
                    LLVMSetFastMathFlags(v, fmf);
                    (v, true)
                }
            };

            LLVMPositionBuilderBefore(builder, inst);
            let prod = LLVMBuildFMul(builder, base_val, comb_c, c"dec.mul".as_ptr());
            LLVMSetFastMathFlags(prod, fmf);
            let (mut res, res_neg) = match (other_neg, comb_neg) {
                (false, false) => {
                    let v = LLVMBuildFAdd(builder, other_t, prod, c"dec.add".as_ptr());
                    LLVMSetFastMathFlags(v, fmf);
                    (v, false)
                }
                (false, true) => {
                    let v = LLVMBuildFSub(builder, other_t, prod, c"dec.sub".as_ptr());
                    LLVMSetFastMathFlags(v, fmf);
                    (v, false)
                }
                (true, false) => {
                    let v = LLVMBuildFSub(builder, prod, other_t, c"dec.rsub".as_ptr());
                    LLVMSetFastMathFlags(v, fmf);
                    (v, false)
                }
                (true, true) => {
                    let v = LLVMBuildFAdd(builder, other_t, prod, c"dec.nadd".as_ptr());
                    LLVMSetFastMathFlags(v, fmf);
                    (v, true)
                }
            };
            if res_neg {
                res = LLVMBuildFNeg(builder, res, c"dec.neg".as_ptr());
                LLVMSetFastMathFlags(res, fmf);
            }
            LLVMReplaceAllUsesWith(inst, res);
            LLVMInstructionEraseFromParent(inst);
            changed = true;
            break;
        }
    }

    LLVMDisposeBuilder(pre_builder);
    LLVMDisposeBuilder(builder);
    changed
}

/// Collect demanded scalar leaves of a `reassoc` floating-point addition tree
/// inside `bb`, tracing through both scalar `fadd fast`, `extractelement`,
/// and vector `fadd fast` / `shufflevector` single-lane reduction chains (as
/// emitted by LLVM `InstCombine` when summing all lanes of `<8 x float>`
/// vectors in modal synthesis like `frenchbell`).
unsafe fn collect_fadd_leaves_with_lanes(
    val: LLVMValueRef,
    lane: Option<u32>,
    is_root: bool,
    bb: LLVMBasicBlockRef,
    leaves: &mut Vec<(LLVMValueRef, Option<u32>)>,
    fmf_acc: &mut u32,
    depth: u8,
) {
    if depth == 0 {
        leaves.push((val, lane));
        return;
    }
    let inst = LLVMIsAInstruction(val);
    if inst.is_null() || LLVMGetInstructionParent(inst) != bb {
        leaves.push((val, lane));
        return;
    }
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMFAdd => {
            let fmf = LLVMGetFastMathFlags(inst);
            let op0 = LLVMGetOperand(inst, 0);
            let op1 = LLVMGetOperand(inst, 1);
            // Do not expand shared multi-use scalar sums (such as FDN Hadamard
            // butterfly sub-sums `a = lp0 + lp1`, `c = lp2 + lp3` reused by
            // `a - c`), and only expand vector `fadd`s that are part of an
            // in-block shuffle-reduction tree (not arbitrary vector data sums
            // whose lanes are still needed elsewhere).
            let can_expand = if lane.is_none() {
                is_root || single_inst_user(inst).is_some()
            } else {
                let is_shuf = |v: LLVMValueRef| {
                    let vi = LLVMIsAInstruction(v);
                    !vi.is_null()
                        && LLVMGetInstructionParent(vi) == bb
                        && LLVMGetInstructionOpcode(vi) == LLVMOpcode::LLVMShuffleVector
                };
                is_shuf(op0) || is_shuf(op1)
            };
            if (fmf & LLVMFastMathAllowReassoc) != 0 && can_expand {
                *fmf_acc &= fmf;
                collect_fadd_leaves_with_lanes(op0, lane, false, bb, leaves, fmf_acc, depth - 1);
                collect_fadd_leaves_with_lanes(op1, lane, false, bb, leaves, fmf_acc, depth - 1);
                return;
            }
        }
        LLVMOpcode::LLVMExtractElement if lane.is_none() => {
            let src = LLVMGetOperand(inst, 0);
            let idx = LLVMGetOperand(inst, 1);
            if LLVMGetTypeKind(LLVMTypeOf(src)) == LLVMTypeKind::LLVMVectorTypeKind
                && !LLVMIsAConstantInt(idx).is_null()
            {
                let l = LLVMConstIntGetZExtValue(idx) as u32;
                collect_fadd_leaves_with_lanes(src, Some(l), false, bb, leaves, fmf_acc, depth - 1);
                return;
            }
        }
        LLVMOpcode::LLVMShuffleVector => {
            if let Some(l) = lane {
                let v0 = LLVMGetOperand(inst, 0);
                if LLVMGetTypeKind(LLVMTypeOf(inst)) == LLVMTypeKind::LLVMVectorTypeKind
                    && LLVMGetTypeKind(LLVMTypeOf(v0)) == LLVMTypeKind::LLVMVectorTypeKind
                {
                    let mask_len = LLVMGetNumMaskElements(inst);
                    if l < mask_len {
                        let src_l = LLVMGetMaskValue(inst, l);
                        if src_l >= 0 {
                            let w0 = LLVMGetVectorSize(LLVMTypeOf(v0)) as i32;
                            if src_l < w0 {
                                collect_fadd_leaves_with_lanes(
                                    v0,
                                    Some(src_l as u32),
                                    false,
                                    bb,
                                    leaves,
                                    fmf_acc,
                                    depth - 1,
                                );
                                return;
                            }
                            let v1 = LLVMGetOperand(inst, 1);
                            if src_l < 2 * w0 {
                                collect_fadd_leaves_with_lanes(
                                    v1,
                                    Some((src_l - w0) as u32),
                                    false,
                                    bb,
                                    leaves,
                                    fmf_acc,
                                    depth - 1,
                                );
                                return;
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    leaves.push((val, lane));
}

/// Collapse deep `reassoc` scalar/shuffle horizontal sums of complete `<W x T>`
/// vectors into a balanced `<W x T>` `fadd` tree followed by a `log2(W)`
/// shuffle horizontal reduction, plus balanced addition of any leftover scalars.
unsafe fn collapse_vector_fadd_reductions(context: LLVMContextRef, lp: &SimpleLoop) -> bool {
    let bb = lp.header;
    let i32_ty = LLVMInt32TypeInContext(context);
    let mut roots: Vec<LLVMValueRef> = Vec::new();
    let mut cur = LLVMGetFirstInstruction(bb);
    while !cur.is_null() {
        let op = LLVMGetInstructionOpcode(cur);
        if op == LLVMOpcode::LLVMFAdd
            && (LLVMGetFastMathFlags(cur) & LLVMFastMathAllowReassoc) != 0
            && LLVMGetTypeKind(LLVMTypeOf(cur)) != LLVMTypeKind::LLVMVectorTypeKind
        {
            // Root iff `cur` is live and no in-block `fadd fast` consumes `cur`.
            let first_use = LLVMGetFirstUse(cur);
            if first_use.is_null() {
                cur = LLVMGetNextInstruction(cur);
                continue;
            }
            let mut has_fadd_user = false;
            let mut u = first_use;
            while !u.is_null() {
                let ui = LLVMIsAInstruction(LLVMGetUser(u));
                if !ui.is_null()
                    && LLVMGetInstructionParent(ui) == bb
                    && LLVMGetInstructionOpcode(ui) == LLVMOpcode::LLVMFAdd
                    && (LLVMGetFastMathFlags(ui) & LLVMFastMathAllowReassoc) != 0
                {
                    has_fadd_user = true;
                    break;
                }
                u = LLVMGetNextUse(u);
            }
            if !has_fadd_user {
                roots.push(cur);
            }
        }
        cur = LLVMGetNextInstruction(cur);
    }

    let mut changed = false;
    let builder = LLVMCreateBuilderInContext(context);

    for root in roots {
        let mut leaves: Vec<(LLVMValueRef, Option<u32>)> = Vec::new();
        let mut fmf = LLVMGetFastMathFlags(root);
        collect_fadd_leaves_with_lanes(root, None, true, bb, &mut leaves, &mut fmf, 96);
        if leaves.len() < 8 {
            continue;
        }

        // Group lane-extracted leaves by `(vec_val, lane)` and detect complete
        // power-of-two vectors (`W >= 4`) where every lane `0..W` is present.
        let mut vec_lanes: HashMap<LLVMValueRef, Vec<u32>> = HashMap::new();
        let mut vec_order: Vec<LLVMValueRef> = Vec::new();
        let mut scalar_leaves: Vec<(LLVMValueRef, Option<u32>)> = Vec::new();
        for &(v, lane) in &leaves {
            if let Some(l) = lane {
                let vty = LLVMTypeOf(v);
                if LLVMGetTypeKind(vty) == LLVMTypeKind::LLVMVectorTypeKind {
                    let w = LLVMGetVectorSize(vty);
                    if w >= 4 && w.is_power_of_two() && l < w {
                        if !vec_lanes.contains_key(&v) {
                            vec_order.push(v);
                        }
                        vec_lanes.entry(v).or_default().push(l);
                        continue;
                    }
                }
            }
            scalar_leaves.push((v, lane));
        }

        let mut complete_by_width: HashMap<u32, Vec<LLVMValueRef>> = HashMap::new();
        let mut leftover_vec_leaves: Vec<(LLVMValueRef, Option<u32>)> = Vec::new();
        for v in vec_order {
            let w = LLVMGetVectorSize(LLVMTypeOf(v));
            let lanes = &mut vec_lanes.get_mut(&v).expect("inserted above");
            let mut counts = vec![0usize; w as usize];
            for &l in lanes.iter() {
                counts[l as usize] += 1;
            }
            let min_complete = counts.iter().copied().min().unwrap_or(0);
            for _ in 0..min_complete {
                complete_by_width.entry(w).or_default().push(v);
            }
            for (l, &cnt) in counts.iter().enumerate() {
                for _ in min_complete..cnt {
                    leftover_vec_leaves.push((v, Some(l as u32)));
                }
            }
        }

        let total_complete: usize = complete_by_width.values().map(Vec::len).sum();
        if total_complete == 0 {
            continue;
        }

        LLVMPositionBuilderBefore(builder, root);
        let mut reduced_scalars: Vec<LLVMValueRef> = Vec::new();
        let mut widths: Vec<u32> = complete_by_width.keys().copied().collect();
        widths.sort_unstable_by(|a, b| b.cmp(a));
        for w in widths {
            let mut vecs = complete_by_width.remove(&w).unwrap_or_default();
            // Balanced vector addition tree `<W x T>`.
            while vecs.len() > 1 {
                let mut next = Vec::with_capacity(vecs.len().div_ceil(2));
                let mut i = 0;
                while i + 1 < vecs.len() {
                    let sum = LLVMBuildFAdd(builder, vecs[i], vecs[i + 1], c"vred.add".as_ptr());
                    LLVMSetFastMathFlags(sum, fmf);
                    next.push(sum);
                    i += 2;
                }
                if i < vecs.len() {
                    next.push(vecs[i]);
                }
                vecs = next;
            }
            let mut acc = vecs[0];
            // Log2(W) horizontal shuffle reduction of `acc`.
            let mut half = w / 2;
            while half >= 1 {
                let mut mask_vals: Vec<LLVMValueRef> = Vec::with_capacity(w as usize);
                for idx in 0..w {
                    if idx < half {
                        mask_vals.push(LLVMConstInt(i32_ty, u64::from(idx + half), 0));
                    } else {
                        mask_vals.push(LLVMGetPoison(i32_ty));
                    }
                }
                let mask = LLVMConstVector(mask_vals.as_mut_ptr(), w);
                let poison_v = LLVMGetPoison(LLVMTypeOf(acc));
                let shifted =
                    LLVMBuildShuffleVector(builder, acc, poison_v, mask, c"vred.sh".as_ptr());
                let added = LLVMBuildFAdd(builder, acc, shifted, c"vred.h".as_ptr());
                LLVMSetFastMathFlags(added, fmf);
                acc = added;
                half /= 2;
            }
            let lane0 = LLVMBuildExtractElement(
                builder,
                acc,
                LLVMConstInt(i32_ty, 0, 0),
                c"vred.s".as_ptr(),
            );
            reduced_scalars.push(lane0);
        }

        // Materialize leftover scalar/partial-vector leaves.
        for (v, lane) in scalar_leaves.into_iter().chain(leftover_vec_leaves) {
            if let Some(l) = lane {
                let e = LLVMBuildExtractElement(
                    builder,
                    v,
                    LLVMConstInt(i32_ty, u64::from(l), 0),
                    c"vred.e".as_ptr(),
                );
                reduced_scalars.push(e);
            } else {
                reduced_scalars.push(v);
            }
        }

        // Balanced binary sum of all scalar terms.
        while reduced_scalars.len() > 1 {
            let mut next = Vec::with_capacity(reduced_scalars.len().div_ceil(2));
            let mut i = 0;
            while i + 1 < reduced_scalars.len() {
                let s = LLVMBuildFAdd(
                    builder,
                    reduced_scalars[i],
                    reduced_scalars[i + 1],
                    c"vred.sum".as_ptr(),
                );
                LLVMSetFastMathFlags(s, fmf);
                next.push(s);
                i += 2;
            }
            if i < reduced_scalars.len() {
                next.push(reduced_scalars[i]);
            }
            reduced_scalars = next;
        }

        let new_root = reduced_scalars[0];
        LLVMReplaceAllUsesWith(root, new_root);
        changed = true;
    }

    if changed {
        // Clean up dead instructions inside `bb` in reverse order after all
        // roots are rewritten so no subsequent root in `roots` is freed early.
        let mut scan = LLVMGetLastInstruction(bb);
        while !scan.is_null() {
            let prev = LLVMGetPreviousInstruction(scan);
            let op = LLVMGetInstructionOpcode(scan);
            if matches!(
                op,
                LLVMOpcode::LLVMFAdd
                    | LLVMOpcode::LLVMShuffleVector
                    | LLVMOpcode::LLVMExtractElement
            ) && LLVMGetFirstUse(scan).is_null()
            {
                LLVMInstructionEraseFromParent(scan);
            }
            scan = prev;
        }
    }

    LLVMDisposeBuilder(builder);
    changed
}

/// Match a single `reassoc` 1st-order recurrence step `y_next = u + p * y_prev`
/// (either `fadd(u, fmul(p, y_prev))` or `llvm.fma/fmuladd(p, y_prev, u)`).
/// Returns `(u, p, fmf, is_lerp)` where `p` is loop-invariant (outside `bb`).
/// When `is_lerp` is `true`, the step is InstCombine's lerp form `(y_prev - u) * p + u`
/// (equivalent to `(1 - p) * u + p * y_prev`).
unsafe fn match_first_order_step(
    inst: LLVMValueRef,
    y_prev: LLVMValueRef,
    bb: LLVMBasicBlockRef,
) -> Option<(LLVMValueRef, LLVMValueRef, u32, bool)> {
    if inst.is_null() || LLVMGetInstructionParent(inst) != bb {
        return None;
    }
    let op = LLVMGetInstructionOpcode(inst);
    if !matches!(op, LLVMOpcode::LLVMFAdd | LLVMOpcode::LLVMCall)
        || !is_fp_or_fp_vec_ty(LLVMTypeOf(inst))
    {
        return None;
    }
    let fmf = get_fast_math_flags(inst);
    if (fmf & LLVMFastMathAllowReassoc) == 0 {
        return None;
    }
    match op {
        LLVMOpcode::LLVMFAdd => {
            let a = LLVMGetOperand(inst, 0);
            let b = LLVMGetOperand(inst, 1);
            for (mul_cand, u) in [(a, b), (b, a)] {
                let mi = LLVMIsAInstruction(mul_cand);
                if !mi.is_null()
                    && LLVMGetInstructionParent(mi) == bb
                    && LLVMGetInstructionOpcode(mi) == LLVMOpcode::LLVMFMul
                    && (LLVMGetFastMathFlags(mi) & LLVMFastMathAllowReassoc) != 0
                {
                    let mul_fmf = fmf & LLVMGetFastMathFlags(mi);
                    let m0 = LLVMGetOperand(mi, 0);
                    let m1 = LLVMGetOperand(mi, 1);
                    if m0 == y_prev && !is_defined_in_bb(m1, bb) {
                        return Some((u, m1, mul_fmf, false));
                    }
                    if m1 == y_prev && !is_defined_in_bb(m0, bb) {
                        return Some((u, m0, mul_fmf, false));
                    }
                    for (sub_cand, p_cand) in [(m0, m1), (m1, m0)] {
                        if is_defined_in_bb(p_cand, bb) {
                            continue;
                        }
                        let si = LLVMIsAInstruction(sub_cand);
                        if !si.is_null()
                            && LLVMGetInstructionParent(si) == bb
                            && LLVMGetInstructionOpcode(si) == LLVMOpcode::LLVMFSub
                            && (LLVMGetFastMathFlags(si) & LLVMFastMathAllowReassoc) != 0
                            && LLVMGetOperand(si, 0) == y_prev
                            && LLVMGetOperand(si, 1) == u
                        {
                            let lerp_fmf = mul_fmf & LLVMGetFastMathFlags(si);
                            return Some((u, p_cand, lerp_fmf, true));
                        }
                    }
                }
            }
            None
        }
        LLVMOpcode::LLVMCall => {
            let name = fn_name(LLVMGetCalledValue(inst));
            if !name.starts_with("llvm.fma.") && !name.starts_with("llvm.fmuladd.") {
                return None;
            }
            let m0 = LLVMGetOperand(inst, 0);
            let m1 = LLVMGetOperand(inst, 1);
            let u = LLVMGetOperand(inst, 2);
            if m0 == y_prev && !is_defined_in_bb(m1, bb) {
                Some((u, m1, fmf, false))
            } else if m1 == y_prev && !is_defined_in_bb(m0, bb) {
                Some((u, m0, fmf, false))
            } else {
                None
            }
        }
        _ => None,
    }
}

unsafe fn is_defined_in_bb(v: LLVMValueRef, bb: LLVMBasicBlockRef) -> bool {
    let inst = LLVMIsAInstruction(v);
    !inst.is_null() && LLVMGetInstructionParent(inst) == bb
}

/// Scattered-lookahead / parallel-prefix rewrite for unrolled `reassoc`
/// 1st-order linear recurrences (`y_k = u_k + p * y_{k-1}`, `k = 0..L-1`,
/// `2 <= L <= 8` with loop-invariant pole `p`, e.g. 4x-unrolled DC blocker in
/// `distortion`). Reduces the loop-carried critical path from `L` serial FMAs
/// down to `1` single FMA (`y_{L-1} = h_{L-1} + p^L * y_phi`).
unsafe fn lookahead_first_order_recurrences(context: LLVMContextRef, lp: &SimpleLoop) -> bool {
    let bb = lp.header;
    let ph_term = LLVMGetBasicBlockTerminator(lp.preheader);
    if ph_term.is_null() {
        return false;
    }
    let pre_b = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(pre_b, ph_term);
    let b = LLVMCreateBuilderInContext(context);
    let mut changed = false;

    for phi in header_phis(bb) {
        if !is_fp_or_fp_vec_ty(LLVMTypeOf(phi)) {
            continue;
        }
        let Some(back) = phi_incoming_for(phi, bb) else {
            continue;
        };

        // Follow the unique chain forward from `phi`: `y_0, y_1, ..., y_{L-1} == back`.
        let mut chain_y: Vec<LLVMValueRef> = Vec::new();
        let mut chain_u: Vec<LLVMValueRef> = Vec::new();
        let mut chain_lerp: Vec<bool> = Vec::new();
        let mut pole: Option<LLVMValueRef> = None;
        let mut fmf_acc = 0u32;
        let mut prev = phi;
        for _ in 0..8 {
            // Find a single matching 1st-order step consuming `prev` in `bb`.
            let mut found: Option<(LLVMValueRef, LLVMValueRef, LLVMValueRef, u32, bool)> = None;
            let mut u_use = LLVMGetFirstUse(prev);
            while !u_use.is_null() {
                let ui = LLVMIsAInstruction(LLVMGetUser(u_use));
                if !ui.is_null() && LLVMGetInstructionParent(ui) == bb {
                    let uop = LLVMGetInstructionOpcode(ui);
                    let cand = if uop == LLVMOpcode::LLVMFMul {
                        single_inst_user(ui)
                    } else if uop == LLVMOpcode::LLVMFSub {
                        single_inst_user(ui).and_then(|mul_u| {
                            if LLVMGetInstructionOpcode(mul_u) == LLVMOpcode::LLVMFMul {
                                single_inst_user(mul_u)
                            } else {
                                None
                            }
                        })
                    } else {
                        Some(ui)
                    };
                    if let Some(step_inst) = cand {
                        if let Some((u_val, p_val, fmf, is_lerp)) =
                            match_first_order_step(step_inst, prev, bb)
                        {
                            if pole.is_none_or(|ep| ep == p_val) {
                                found = Some((step_inst, u_val, p_val, fmf, is_lerp));
                                break;
                            }
                        }
                    }
                }
                u_use = LLVMGetNextUse(u_use);
            }
            let Some((step_inst, u_val, p_val, fmf, is_lerp)) = found else {
                break;
            };
            if pole.is_none() {
                pole = Some(p_val);
                fmf_acc = fmf;
            } else {
                fmf_acc &= fmf;
            }
            chain_y.push(step_inst);
            chain_u.push(u_val);
            chain_lerp.push(is_lerp);
            prev = step_inst;
            if step_inst == back {
                break;
            }
        }

        let len = chain_y.len();
        let Some(p) = pole else {
            continue;
        };
        if len < 2 || chain_y[len - 1] != back {
            continue;
        }

        // Verify none of `chain_u` transitively depend on `phi` or `chain_y` inside `bb`.
        let mut forbid: std::collections::HashSet<LLVMValueRef> = chain_y.iter().copied().collect();
        forbid.insert(phi);
        let mut u_depends_on_y = false;
        let mut seen: std::collections::HashSet<LLVMValueRef> = std::collections::HashSet::new();
        let mut stack: Vec<LLVMValueRef> = chain_u.clone();
        while let Some(v) = stack.pop() {
            if forbid.contains(&v) {
                u_depends_on_y = true;
                break;
            }
            if !seen.insert(v) {
                continue;
            }
            let vi = LLVMIsAInstruction(v);
            if !vi.is_null()
                && LLVMGetInstructionParent(vi) == bb
                && LLVMGetInstructionOpcode(vi) != LLVMOpcode::LLVMPHI
            {
                let n = LLVMGetNumOperands(vi) as u32;
                let lim = if LLVMGetInstructionOpcode(vi) == LLVMOpcode::LLVMCall {
                    n.saturating_sub(1)
                } else {
                    n
                };
                for oi in 0..lim {
                    stack.push(LLVMGetOperand(vi, oi));
                }
            }
        }
        if u_depends_on_y {
            continue;
        }

        // Precompute `p_pow[k] = p^(k+1)` (and `1 - p` for lerp steps) in `lp.preheader`.
        let mut p_pow: Vec<LLVMValueRef> = Vec::with_capacity(len);
        p_pow.push(p);
        for k in 1..len {
            let pk = LLVMBuildFMul(pre_b, p_pow[k - 1], p, c"la.p".as_ptr());
            LLVMSetFastMathFlags(pk, fmf_acc);
            p_pow.push(pk);
        }
        let one_minus_p = if chain_lerp.iter().any(|&is_l| is_l) {
            let one = const_fp_splat(LLVMTypeOf(phi), 1.0);
            let omp = LLVMBuildFSub(pre_b, one, p, c"la.omp".as_ptr());
            LLVMSetFastMathFlags(omp, fmf_acc);
            Some(omp)
        } else {
            None
        };

        // Compute effective inputs `eff_u[k]` (`(1 - p) * x_k` for lerp steps, else `u_k`)
        // and prefix impulse responses `h[k]` (`h[0] = eff_u[0]`, `h[k] = eff_u[k] + p * h[k-1]`,
        // using balanced Estrin `h[3] = (eff_u[3] + p*eff_u[2]) + p^2 * h[1]` when `len == 4`),
        // emitting `new_y[k] = h[k] + p^(k+1) * phi` right before `chain_y[k]`.
        let mut eff_u: Vec<LLVMValueRef> = Vec::with_capacity(len);
        for k in 0..len {
            if chain_lerp[k] {
                LLVMPositionBuilderBefore(b, chain_y[k]);
                let Some(omp) = one_minus_p else {
                    continue;
                };
                let uk = LLVMBuildFMul(b, chain_u[k], omp, c"la.u".as_ptr());
                LLVMSetFastMathFlags(uk, fmf_acc);
                eff_u.push(uk);
            } else {
                eff_u.push(chain_u[k]);
            }
        }
        if eff_u.len() != len {
            continue;
        }
        let mut h_dom: Vec<LLVMValueRef> = Vec::with_capacity(len);
        let mut new_y: Vec<LLVMValueRef> = Vec::with_capacity(len);
        for k in 0..len {
            LLVMPositionBuilderBefore(b, chain_y[k]);
            let hk = if k == 0 {
                eff_u[0]
            } else if k == 3 && len == 4 {
                let m23 = LLVMBuildFMul(b, p, eff_u[2], c"la.m23".as_ptr());
                LLVMSetFastMathFlags(m23, fmf_acc);
                let t23 = LLVMBuildFAdd(b, eff_u[3], m23, c"la.t23".as_ptr());
                LLVMSetFastMathFlags(t23, fmf_acc);
                let m03 = LLVMBuildFMul(b, p_pow[1], h_dom[1], c"la.m03".as_ptr());
                LLVMSetFastMathFlags(m03, fmf_acc);
                let h3 = LLVMBuildFAdd(b, t23, m03, c"la.h3".as_ptr());
                LLVMSetFastMathFlags(h3, fmf_acc);
                h3
            } else {
                let mp = LLVMBuildFMul(b, p, h_dom[k - 1], c"la.mp".as_ptr());
                LLVMSetFastMathFlags(mp, fmf_acc);
                let val = LLVMBuildFAdd(b, eff_u[k], mp, c"la.h".as_ptr());
                LLVMSetFastMathFlags(val, fmf_acc);
                val
            };
            h_dom.push(hk);
            let py = LLVMBuildFMul(b, p_pow[k], phi, c"la.py".as_ptr());
            LLVMSetFastMathFlags(py, fmf_acc);
            let yk = LLVMBuildFAdd(b, hk, py, c"la.y".as_ptr());
            LLVMSetFastMathFlags(yk, fmf_acc);
            new_y.push(yk);
        }
        // Collect dead `fmul` / `fsub` operands before erasing `chain_y`.
        let mut dead_muls: Vec<LLVMValueRef> = Vec::new();
        let mut dead_subs: Vec<LLVMValueRef> = Vec::new();
        for &old_y in &chain_y {
            if LLVMGetInstructionOpcode(old_y) == LLVMOpcode::LLVMFAdd {
                for oi in 0..2 {
                    let opnd = LLVMIsAInstruction(LLVMGetOperand(old_y, oi));
                    if !opnd.is_null()
                        && LLVMGetInstructionParent(opnd) == bb
                        && LLVMGetInstructionOpcode(opnd) == LLVMOpcode::LLVMFMul
                    {
                        dead_muls.push(opnd);
                        for mi in 0..2 {
                            let sop = LLVMIsAInstruction(LLVMGetOperand(opnd, mi));
                            if !sop.is_null()
                                && LLVMGetInstructionParent(sop) == bb
                                && LLVMGetInstructionOpcode(sop) == LLVMOpcode::LLVMFSub
                            {
                                dead_subs.push(sop);
                            }
                        }
                    }
                }
            }
        }
        for k in 0..len {
            LLVMReplaceAllUsesWith(chain_y[k], new_y[k]);
        }
        // Clean up dead original recurrence instructions in reverse order.
        let mut erased: HashSet<LLVMValueRef> = HashSet::new();
        for &old_y in chain_y.iter().rev() {
            if erased.insert(old_y) && LLVMGetFirstUse(old_y).is_null() {
                LLVMInstructionEraseFromParent(old_y);
            }
        }
        for &dm in dead_muls.iter().rev() {
            if erased.insert(dm) && LLVMGetFirstUse(dm).is_null() {
                LLVMInstructionEraseFromParent(dm);
            }
        }
        for &ds in dead_subs.iter().rev() {
            if erased.insert(ds) && LLVMGetFirstUse(ds).is_null() {
                LLVMInstructionEraseFromParent(ds);
            }
        }
        changed = true;
    }

    LLVMDisposeBuilder(pre_b);
    LLVMDisposeBuilder(b);
    changed
}

/// Exact modular lookahead for unrolled scalar integer affine recurrences
/// (`s_k = A * s_{k-1} + C` in `i32`/`i64`, e.g. LCG PRNGs like `noise`).
///
/// Rewrites `s_k = A^k * s_0 + C_k` directly from the header PHI `s_0` for
/// `k = 2..=L`. Because 2's-complement modular arithmetic `(mod 2^W)` is an
/// exact commutative ring, every output bit is preserved identically in both
/// strict and `--fast-math` modes while cutting loop-carried latency by `L`x.
unsafe fn lookahead_affine_int_recurrences(context: LLVMContextRef, lp: &SimpleLoop) -> bool {
    let bb = lp.header;
    let phis = header_phis(bb);
    let mut changed = false;
    let b = LLVMCreateBuilderInContext(context);

    for &phi in &phis {
        let ty = LLVMTypeOf(phi);
        if LLVMGetTypeKind(ty) != LLVMTypeKind::LLVMIntegerTypeKind {
            continue;
        }
        let width = LLVMGetIntTypeWidth(ty);
        if !matches!(width, 32 | 64) {
            continue;
        }
        let Some(back) = phi_incoming_for(phi, bb) else {
            continue;
        };
        let back_inst = LLVMIsAInstruction(back);
        if back_inst.is_null() || LLVMGetInstructionParent(back_inst) != bb {
            continue;
        }

        // Follow `s_k = add(mul(s_{k-1}, A), C)` with constant `(A, C)` inside `bb`.
        let mut chain: Vec<(LLVMValueRef, LLVMValueRef)> = Vec::new();
        let mut const_a: Option<u64> = None;
        let mut const_c: Option<u64> = None;
        let mut prev = phi;

        for _ in 0..16 {
            let mut found: Option<(LLVMValueRef, LLVMValueRef, u64, u64)> = None;
            let mut u = LLVMGetFirstUse(prev);
            while !u.is_null() {
                let ui = LLVMIsAInstruction(LLVMGetUser(u));
                if !ui.is_null()
                    && LLVMGetInstructionParent(ui) == bb
                    && LLVMGetInstructionOpcode(ui) == LLVMOpcode::LLVMMul
                {
                    let m0 = LLVMGetOperand(ui, 0);
                    let m1 = LLVMGetOperand(ui, 1);
                    let a_val = if m0 == prev {
                        m1
                    } else if m1 == prev {
                        m0
                    } else {
                        std::ptr::null_mut()
                    };
                    if !a_val.is_null() && !LLVMIsAConstantInt(a_val).is_null() {
                        let a_u = LLVMConstIntGetZExtValue(a_val);
                        if const_a.is_none_or(|ea| ea == a_u) {
                            let mut mu = LLVMGetFirstUse(ui);
                            while !mu.is_null() {
                                let mui = LLVMIsAInstruction(LLVMGetUser(mu));
                                if !mui.is_null()
                                    && LLVMGetInstructionParent(mui) == bb
                                    && LLVMGetInstructionOpcode(mui) == LLVMOpcode::LLVMAdd
                                {
                                    let a0 = LLVMGetOperand(mui, 0);
                                    let a1 = LLVMGetOperand(mui, 1);
                                    let c_val = if a0 == ui {
                                        a1
                                    } else if a1 == ui {
                                        a0
                                    } else {
                                        std::ptr::null_mut()
                                    };
                                    if !c_val.is_null() && !LLVMIsAConstantInt(c_val).is_null() {
                                        let c_u = LLVMConstIntGetZExtValue(c_val);
                                        if const_c.is_none_or(|ec| ec == c_u) {
                                            found = Some((ui, mui, a_u, c_u));
                                            break;
                                        }
                                    }
                                }
                                mu = LLVMGetNextUse(mu);
                            }
                        }
                    }
                }
                if found.is_some() {
                    break;
                }
                u = LLVMGetNextUse(u);
            }
            let Some((mul_inst, add_inst, a_u, c_u)) = found else {
                break;
            };
            const_a = Some(a_u);
            const_c = Some(c_u);
            chain.push((mul_inst, add_inst));
            prev = add_inst;
            if add_inst == back {
                break;
            }
        }

        let len = chain.len();
        let (Some(a_u), Some(c_u)) = (const_a, const_c) else {
            continue;
        };
        if len < 2 || chain[len - 1].1 != back {
            continue;
        }

        let mask = if width == 32 {
            0xFFFF_FFFFu64
        } else {
            u64::MAX
        };
        let a_m = a_u & mask;
        let c_m = c_u & mask;
        let mut a_pow = a_m;
        let mut c_acc = c_m;
        let mut new_vals: Vec<LLVMValueRef> = Vec::with_capacity(len - 1);
        for &(_, add_inst) in &chain[1..] {
            a_pow = a_pow.wrapping_mul(a_m) & mask;
            c_acc = c_acc.wrapping_mul(a_m).wrapping_add(c_m) & mask;
            LLVMPositionBuilderBefore(b, add_inst);
            let m = LLVMBuildMul(b, phi, LLVMConstInt(ty, a_pow, 0), c"lcg.mul".as_ptr());
            let r = LLVMBuildAdd(b, m, LLVMConstInt(ty, c_acc, 0), c"lcg.add".as_ptr());
            new_vals.push(r);
        }
        for (k, &new_v) in new_vals.iter().enumerate() {
            LLVMReplaceAllUsesWith(chain[k + 1].1, new_v);
        }
        for &(mul_inst, add_inst) in chain[1..].iter().rev() {
            if LLVMGetFirstUse(add_inst).is_null() {
                LLVMInstructionEraseFromParent(add_inst);
            }
            if LLVMGetFirstUse(mul_inst).is_null() {
                LLVMInstructionEraseFromParent(mul_inst);
            }
        }
        changed = true;
    }

    LLVMDisposeBuilder(b);
    changed
}

/// Bit-exact decoupling of monotone contracting FTZ-clamped 1-pole recurrences:
///
///   `mul = phi * s`  (with proven `0.0 <= s <= 1.0`)
///   `clamped = select(|mul| > eps, mul, +0.0)`  (or `select(|mul| <= eps, +0.0, mul)`)
///   `phi <- clamped`
///
/// Whenever `phi` is used solely by `mul`, every subsequent iteration preserves
/// `|b_{k+1}| = |rn(b_k * s)| <= |b_k|`, so once `|b_k| <= eps`, `clamped` stays
/// `+0.0` bit-for-bit on every remaining iteration and at loop exit. Rewiring
/// `phi`'s backedge directly to `mul` breaks the ~10-cycle `fmul -> fabs ->
/// fcmp -> select` loop-carried chain down to a single 4-cycle `fmul` (and 2
/// cycles/sample after lookahead under `--fast-math`) with bit-identical IEEE-754
/// results for all inputs including subnormals, `±0.0`, `±Inf`, and `NaN`.
unsafe fn decouple_ftz_recurrences_in_loop(
    lp: &SimpleLoop,
    state_param: LLVMValueRef,
    unit_interval_state_offsets: &HashSet<i64>,
) -> bool {
    let bb = lp.header;
    let phis = header_phis(bb);
    let mut changed = false;

    for phi in phis {
        if !is_scalar_fp_ty(LLVMTypeOf(phi)) {
            continue;
        }
        // `phi` must be consumed exclusively by a single `fmul` inside `bb`
        // so all in-loop and post-loop consumers still observe `clamped`.
        let Some(mul) = single_inst_user(phi) else {
            continue;
        };
        if LLVMGetInstructionParent(mul) != bb
            || LLVMGetInstructionOpcode(mul) != LLVMOpcode::LLVMFMul
        {
            continue;
        }
        let m0 = LLVMGetOperand(mul, 0);
        let m1 = LLVMGetOperand(mul, 1);
        let scale = if m0 == phi {
            m1
        } else if m1 == phi {
            m0
        } else {
            continue;
        };
        if is_defined_in_loop(scale, &lp.block_set)
            || !is_proven_unit_interval(scale, state_param, unit_interval_state_offsets)
        {
            continue;
        }
        let Some(back) = phi_incoming_for(phi, bb) else {
            continue;
        };
        let back_inst = LLVMIsAInstruction(back);
        if back_inst.is_null()
            || LLVMGetInstructionParent(back_inst) != bb
            || LLVMGetInstructionOpcode(back_inst) != LLVMOpcode::LLVMSelect
        {
            continue;
        }
        let Some((fabs_inst, fcmp_cond)) = is_monotone_ftz_select(back_inst, mul, bb) else {
            continue;
        };
        // `fabs(mul)` must be consumed solely by the FTZ `fcmp` condition;
        // otherwise another observer (e.g. an envelope meter `out1 = abs(next)`)
        // would observe decaying nonzero magnitudes after `back_inst` would have
        // flushed `phi` to `0.0`.
        if single_inst_user(fabs_inst) != Some(fcmp_cond) {
            continue;
        }
        // Every use of `mul` must be either `back_inst` (`select`) or the `llvm.fabs`
        // feeding `back_inst`'s condition; otherwise another observer of `mul` would
        // see nonzero un-zeroed values after `back_inst` would have flushed `phi` to 0.
        let mut mul_only_clamped = true;
        let mut mu = LLVMGetFirstUse(mul);
        while !mu.is_null() {
            let usr = LLVMGetUser(mu);
            if usr != back_inst && usr != fabs_inst {
                mul_only_clamped = false;
                break;
            }
            mu = LLVMGetNextUse(mu);
        }
        if !mul_only_clamped {
            continue;
        }
        // Rewire `phi`'s backedge incoming value from `back` (`clamped`) to `mul`.
        let n_inc = LLVMCountIncoming(phi);
        for i in 0..n_inc {
            if LLVMGetIncomingBlock(phi, i) == bb {
                LLVMSetOperand(phi, i, mul);
                changed = true;
                break;
            }
        }
    }
    changed
}

unsafe fn const_fp_finite(v: LLVMValueRef) -> Option<f64> {
    if LLVMIsAConstantFP(v).is_null() {
        return None;
    }
    let mut loses = 0;
    let c = LLVMConstRealGetDouble(v, &mut loses);
    c.is_finite().then_some(c)
}

unsafe fn is_positive_fp_zero(v: LLVMValueRef) -> bool {
    if !LLVMIsAConstantAggregateZero(v).is_null() {
        return true;
    }
    let Some(c) = const_fp_finite(v) else {
        return false;
    };
    c == 0.0 && c.is_sign_positive()
}

unsafe fn is_proven_unit_interval(
    v: LLVMValueRef,
    state_param: LLVMValueRef,
    unit_interval_state_offsets: &HashSet<i64>,
) -> bool {
    if let Some(c) = const_fp_finite(v) {
        return (0.0..=1.0).contains(&c);
    }
    if state_param.is_null() || unit_interval_state_offsets.is_empty() {
        return false;
    }
    let inst = LLVMIsAInstruction(v);
    if inst.is_null() || LLVMGetInstructionOpcode(inst) != LLVMOpcode::LLVMLoad {
        return false;
    }
    let ptr = LLVMGetOperand(inst, 0);
    constant_state_offset(ptr, state_param)
        .is_some_and(|off| unit_interval_state_offsets.contains(&off))
}

unsafe fn is_fabs_of(v: LLVMValueRef, target: LLVMValueRef, bb: LLVMBasicBlockRef) -> bool {
    let inst = LLVMIsAInstruction(v);
    if inst.is_null()
        || LLVMGetInstructionParent(inst) != bb
        || LLVMGetInstructionOpcode(inst) != LLVMOpcode::LLVMCall
    {
        return false;
    }
    fn_name(LLVMGetCalledValue(inst)).starts_with("llvm.fabs.") && LLVMGetOperand(inst, 0) == target
}

unsafe fn is_monotone_ftz_select(
    sel: LLVMValueRef,
    mul: LLVMValueRef,
    bb: LLVMBasicBlockRef,
) -> Option<(LLVMValueRef, LLVMValueRef)> {
    let cond = LLVMIsAInstruction(LLVMGetOperand(sel, 0));
    if cond.is_null()
        || LLVMGetInstructionParent(cond) != bb
        || LLVMGetInstructionOpcode(cond) != LLVMOpcode::LLVMFCmp
    {
        return None;
    }
    let t_val = LLVMGetOperand(sel, 1);
    let f_val = LLVMGetOperand(sel, 2);
    let keep_on_true = if t_val == mul && is_positive_fp_zero(f_val) {
        true
    } else if is_positive_fp_zero(t_val) && f_val == mul {
        false
    } else {
        return None;
    };

    let c0 = LLVMGetOperand(cond, 0);
    let c1 = LLVMGetOperand(cond, 1);
    let pred = LLVMGetFCmpPredicate(cond);

    // Canonicalize so `abs` is on the LHS and constant `eps` is on the RHS.
    let (fabs_inst, norm_pred, eps) = if is_fabs_of(c0, mul, bb) {
        let eps = const_fp_finite(c1)?;
        (c0, pred, eps)
    } else if is_fabs_of(c1, mul, bb) {
        let eps = const_fp_finite(c0)?;
        let swapped = match pred {
            LLVMRealPredicate::LLVMRealOGT => LLVMRealPredicate::LLVMRealOLT,
            LLVMRealPredicate::LLVMRealOGE => LLVMRealPredicate::LLVMRealOLE,
            LLVMRealPredicate::LLVMRealOLT => LLVMRealPredicate::LLVMRealOGT,
            LLVMRealPredicate::LLVMRealOLE => LLVMRealPredicate::LLVMRealOGE,
            LLVMRealPredicate::LLVMRealUGT => LLVMRealPredicate::LLVMRealULT,
            LLVMRealPredicate::LLVMRealUGE => LLVMRealPredicate::LLVMRealULE,
            LLVMRealPredicate::LLVMRealULT => LLVMRealPredicate::LLVMRealUGT,
            LLVMRealPredicate::LLVMRealULE => LLVMRealPredicate::LLVMRealUGE,
            _ => return None,
        };
        (c1, swapped, eps)
    } else {
        return None;
    };

    let ok = if keep_on_true {
        // `select(|mul| > eps, mul, 0.0)` (eps >= 0) or `>=` (eps > 0).
        // Ordered/unordered both stay bit-exact: `NaN` stays `NaN` (if UGT/UGE -> mul)
        // or maps to `0.0` (if OGT/OGE -> 0.0) on every subsequent step!
        match norm_pred {
            LLVMRealPredicate::LLVMRealOGT | LLVMRealPredicate::LLVMRealUGT => eps >= 0.0,
            LLVMRealPredicate::LLVMRealOGE | LLVMRealPredicate::LLVMRealUGE => eps > 0.0,
            _ => false,
        }
    } else {
        // `select(|mul| <= eps, 0.0, mul)` (eps >= 0) or `<` (eps > 0).
        match norm_pred {
            LLVMRealPredicate::LLVMRealOLE | LLVMRealPredicate::LLVMRealULE => eps >= 0.0,
            LLVMRealPredicate::LLVMRealOLT | LLVMRealPredicate::LLVMRealULT => eps > 0.0,
            _ => false,
        }
    };
    ok.then_some((fabs_inst, cond))
}

/// Decouple monotone contracting FTZ clamps out of 1-pole recurrences across
/// `onda_process*` loops.
///
/// Outside `--fast-math`, gated to `block_size <= 4096` (and constant loop trip
/// counts `<= 4096`) so offline large-block rendering on non-FTZ x86-64 hosts
/// cannot trap an un-flushed decay PHI in subnormal microcode assists for tens
/// of thousands of iterations.
pub(super) unsafe fn decouple_monotone_ftz_recurrences(
    module: LLVMModuleRef,
    opt_level: LLVMCodeGenOptLevel,
    block_size: u32,
    fast_math: bool,
    unit_interval_state_offsets: &HashSet<i64>,
) -> bool {
    const MAX_STRICT_FTZ_DECOUPLE_TRIPS: u64 = 4096;
    if opt_level == LLVMCodeGenOptLevel::LLVMCodeGenLevelNone
        || (!fast_math && u64::from(block_size) > MAX_STRICT_FTZ_DECOUPLE_TRIPS)
    {
        return false;
    }
    let mut changed = false;
    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        if is_process_function(function) {
            let state_param = if LLVMCountParams(function) >= 1 {
                LLVMGetParam(function, 0)
            } else {
                std::ptr::null_mut()
            };
            let loops = find_innermost_loops(function);
            for lp in loops {
                if lp.blocks.len() == 1 && lp.header == lp.latch {
                    if !fast_math
                        && super::loop_distribute::match_canonical_iv(&lp)
                            .and_then(|iv| iv.const_trip_count())
                            .is_some_and(|tc| tc > MAX_STRICT_FTZ_DECOUPLE_TRIPS)
                    {
                        continue;
                    }
                    changed |= decouple_ftz_recurrences_in_loop(
                        &lp,
                        state_param,
                        unit_interval_state_offsets,
                    );
                }
            }
        }
        function = LLVMGetNextFunction(function);
    }
    changed
}

/// On AVX2/AVX-512 x86-64, strict (non-`reassoc`) sequential scalar `fadd`
/// reductions that extract all `W >= 8` lanes of one or more `<W x T>` vectors
/// emit 7+ Port-5 shuffles (`vmovshdup`/`vshufpd`/`vshufps`/`vextractf128`) per
/// vector, saturating the single shuffle port beyond the FP-add port optimum.
/// Storing each fully-extracted reduction vector to an aligned stack scratch
/// slot and reloading each lane lets x86 fold the loads directly into memory-
/// operand `vaddss`/`vaddsd` with zero Port-5 shuffles while preserving exact
/// IEEE-754 left-to-right addition order.
unsafe fn spill_wide_strict_vec_reductions(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    function: LLVMValueRef,
    lp: &SimpleLoop,
    tuning: TargetTuning,
) -> bool {
    if !tuning.prefers_memory_folded_strict_vec_reduction() {
        return false;
    }
    let bb = lp.header;
    let mut vec_extracts: HashMap<LLVMValueRef, Vec<(u32, LLVMValueRef)>> = HashMap::new();
    let mut vec_order: Vec<LLVMValueRef> = Vec::new();
    let mut inst = LLVMGetFirstInstruction(bb);
    while !inst.is_null() {
        if LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMExtractElement
            && is_scalar_fp_ty(LLVMTypeOf(inst))
        {
            let vec_val = LLVMGetOperand(inst, 0);
            let vec_ty = LLVMTypeOf(vec_val);
            let idx_val = LLVMGetOperand(inst, 1);
            if LLVMGetTypeKind(vec_ty) == LLVMTypeKind::LLVMVectorTypeKind
                && LLVMGetVectorSize(vec_ty) >= 8
                && LLVMGetVectorSize(vec_ty).is_power_of_two()
                && !LLVMIsAConstantInt(idx_val).is_null()
            {
                if let Some(user) = single_inst_user(inst) {
                    if LLVMGetInstructionParent(user) == bb
                        && LLVMGetInstructionOpcode(user) == LLVMOpcode::LLVMFAdd
                        && (LLVMGetFastMathFlags(user) & LLVMFastMathAllowReassoc) == 0
                    {
                        let lane = LLVMConstIntGetZExtValue(idx_val) as u32;
                        let entry = vec_extracts.entry(vec_val).or_insert_with(|| {
                            vec_order.push(vec_val);
                            Vec::new()
                        });
                        entry.push((lane, inst));
                    }
                }
            }
        }
        inst = LLVMGetNextInstruction(inst);
    }

    let mut targets: Vec<(LLVMValueRef, Vec<(u32, LLVMValueRef)>)> = Vec::new();
    let mut total_strict_lanes = 0usize;
    for vec_val in vec_order {
        let Some(exts) = vec_extracts.remove(&vec_val) else {
            continue;
        };
        let w = LLVMGetVectorSize(LLVMTypeOf(vec_val)) as usize;
        let mut seen = vec![false; w];
        for &(lane, _) in &exts {
            if (lane as usize) < w {
                seen[lane as usize] = true;
            }
        }
        if seen.iter().all(|&s| s) {
            total_strict_lanes += w;
            targets.push((vec_val, exts));
        }
    }
    // Only engage when strict cross-lane extracts reach >= 16 lanes (e.g.
    // two `<8 x float>` voice banks), where 14+ Port-5 shuffles exceed the
    // FP-add execution-port throughput bound.
    if total_strict_lanes < 16 {
        return false;
    }

    let entry_bb = LLVMGetEntryBasicBlock(function);
    let eb = LLVMCreateBuilderInContext(context);
    let b = LLVMCreateBuilderInContext(context);
    let i32_ty = LLVMInt32TypeInContext(context);
    let align = tuning.chunk_buffer_align();
    let mut changed = false;

    for (vec_val, exts) in targets {
        let vec_ty = LLVMTypeOf(vec_val);
        let elem_ty = LLVMGetElementType(vec_ty);
        let w = LLVMGetVectorSize(vec_ty);
        let elem_align = if LLVMGetTypeKind(elem_ty) == LLVMTypeKind::LLVMDoubleTypeKind {
            8
        } else {
            4
        };
        let dl = llvm_sys::target::LLVMGetModuleDataLayout(module);
        let arr_ty = LLVMArrayType2(elem_ty, u64::from(w));
        let arr_bytes = abi_byte_size(dl, arr_ty).unwrap_or(0);

        LLVMPositionBuilderBefore(eb, LLVMGetFirstInstruction(entry_bb));
        let slot = LLVMBuildAlloca(eb, arr_ty, c"sred.buf".as_ptr());
        LLVMSetAlignment(slot, align);

        // Insert `store <W x T> vec_val, ptr slot` right before the earliest
        // extract in `bb` (which is guaranteed to be dominated by `vec_val`).
        let first_ext = exts[0].1;
        LLVMPositionBuilderBefore(b, first_ext);
        emit_lifetime_marker(context, module, b, slot, arr_bytes, true);
        let st = LLVMBuildStore(b, vec_val, slot);
        LLVMSetAlignment(st, align);

        let mut last_load = st;
        for (lane, ext) in exts {
            LLVMPositionBuilderBefore(b, ext);
            let mut indices = [
                LLVMConstInt(i32_ty, 0, 0),
                LLVMConstInt(i32_ty, u64::from(lane), 0),
            ];
            let gep = LLVMBuildInBoundsGEP2(
                b,
                arr_ty,
                slot,
                indices.as_mut_ptr(),
                2,
                c"sred.gep".as_ptr(),
            );
            let ld = LLVMBuildLoad2(b, elem_ty, gep, c"sred.ld".as_ptr());
            LLVMSetAlignment(ld, elem_align);
            LLVMReplaceAllUsesWith(ext, ld);
            LLVMInstructionEraseFromParent(ext);
            last_load = ld;
        }
        let after_last = LLVMGetNextInstruction(last_load);
        if !after_last.is_null() {
            LLVMPositionBuilderBefore(b, after_last);
            emit_lifetime_marker(context, module, b, slot, arr_bytes, false);
        }
        changed = true;
    }

    LLVMDisposeBuilder(b);
    LLVMDisposeBuilder(eb);
    changed
}

/// Reassociate `reassoc`-flagged scalar and vector FP sums inside innermost
/// single-block loops of `onda_process*` functions to minimize recurrence latency.
pub(super) unsafe fn minimize_recurrence_height(
    module: LLVMModuleRef,
    opt_level: LLVMCodeGenOptLevel,
    tuning: TargetTuning,
) -> bool {
    if opt_level == LLVMCodeGenOptLevel::LLVMCodeGenLevelNone {
        return false;
    }
    let context = LLVMGetModuleContext(module);
    let mut changed = false;
    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        if is_process_function(function) {
            let loops = find_innermost_loops(function);
            for lp in loops {
                if lp.blocks.len() == 1 && lp.header == lp.latch {
                    changed |= collapse_vector_fadd_reductions(context, &lp);
                    changed |=
                        spill_wide_strict_vec_reductions(context, module, function, &lp, tuning);
                    changed |= lookahead_affine_int_recurrences(context, &lp);
                    changed |= reassociate_loop_block(context, &lp);
                    changed |= lookahead_first_order_recurrences(context, &lp);
                }
            }
        }
        function = LLVMGetNextFunction(function);
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyFunction};
    use llvm_sys::LLVMIntPredicate;

    #[test]
    fn collapse_vector_fadd_reductions_skips_dead_roots_without_uaf() {
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"reassoc_dead_root_test".as_ptr(), ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let v8f32_ty = LLVMVectorType(f32_ty, 8);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let void_ty = LLVMVoidTypeInContext(ctx);
            let mut params = [v8f32_ty, ptr_ty, i32_ty];
            let fn_ty = LLVMFunctionType(void_ty, params.as_mut_ptr(), 3, 0);
            let func = LLVMAddFunction(module, c"onda_process_test".as_ptr(), fn_ty);

            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            LLVMPositionBuilderAtEnd(b, pre);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
            let mut iv_v = [LLVMConstInt(i32_ty, 0, 0)];
            let mut iv_b = [pre];
            LLVMAddIncoming(iv, iv_v.as_mut_ptr(), iv_b.as_mut_ptr(), 1);

            let vec_arg = LLVMGetParam(func, 0);
            let out_ptr = LLVMGetParam(func, 1);
            let n_param = LLVMGetParam(func, 2);

            // Live 8-lane horizontal fadd reduction (root 1).
            let mut acc =
                LLVMBuildExtractElement(b, vec_arg, LLVMConstInt(i32_ty, 0, 0), c"e0".as_ptr());
            for lane in 1..8u64 {
                let e = LLVMBuildExtractElement(
                    b,
                    vec_arg,
                    LLVMConstInt(i32_ty, lane, 0),
                    c"el".as_ptr(),
                );
                acc = LLVMBuildFAdd(b, acc, e, c"sum".as_ptr());
                LLVMSetFastMathFlags(acc, LLVMFastMathAllowReassoc);
            }
            LLVMBuildStore(b, acc, out_ptr);

            // Dead 0-use `fadd reassoc` in the same block (previously collected in `roots`
            // and freed during root 1's sweep before being dereferenced on iteration 2).
            let dead_e0 =
                LLVMBuildExtractElement(b, vec_arg, LLVMConstInt(i32_ty, 0, 0), c"de0".as_ptr());
            let dead_e1 =
                LLVMBuildExtractElement(b, vec_arg, LLVMConstInt(i32_ty, 1, 0), c"de1".as_ptr());
            let dead_root = LLVMBuildFAdd(b, dead_e0, dead_e1, c"dead.root".as_ptr());
            LLVMSetFastMathFlags(dead_root, LLVMFastMathAllowReassoc);

            let iv_next = LLVMBuildAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());
            let mut bn_v = [iv_next];
            let mut bn_b = [body];
            LLVMAddIncoming(iv, bn_v.as_mut_ptr(), bn_b.as_mut_ptr(), 1);
            let cmp = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntSLT,
                iv_next,
                n_param,
                c"c".as_ptr(),
            );
            LLVMBuildCondBr(b, cmp, body, exit);

            LLVMPositionBuilderAtEnd(b, exit);
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            let loops = find_innermost_loops(func);
            assert_eq!(loops.len(), 1);
            let changed = collapse_vector_fadd_reductions(ctx, &loops[0]);
            assert!(changed, "expected live 8-lane fadd reduction to collapse");
            assert_eq!(
                LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0,
                "function IR must verify cleanly after skipping dead fadd root"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn decouple_monotone_ftz_recurrences_skips_onda_processor_init() {
        unsafe {
            let build_and_run = |name: &std::ffi::CStr| -> bool {
                let ctx = LLVMContextCreate();
                let module = LLVMModuleCreateWithNameInContext(c"ftz_init_guard".as_ptr(), ctx);
                let f32_ty = LLVMFloatTypeInContext(ctx);
                let i32_ty = LLVMInt32TypeInContext(ctx);
                let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
                let void_ty = LLVMVoidTypeInContext(ctx);
                let mut fn_params = [ptr_ty, ptr_ty, i32_ty];
                let fn_ty = LLVMFunctionType(void_ty, fn_params.as_mut_ptr(), 3, 0);
                let func = LLVMAddFunction(module, name.as_ptr(), fn_ty);

                let mut fabs_params = [f32_ty];
                let fabs_ty = LLVMFunctionType(f32_ty, fabs_params.as_mut_ptr(), 1, 0);
                let fabs_fn = LLVMAddFunction(module, c"llvm.fabs.f32".as_ptr(), fabs_ty);

                let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
                let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
                let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
                let b = LLVMCreateBuilderInContext(ctx);

                LLVMPositionBuilderAtEnd(b, entry);
                // Param 0 offset 0: `state_ptr` in `onda_process`, `params_ptr` in `onda_processor_init`.
                let coeff = LLVMBuildLoad2(b, f32_ty, LLVMGetParam(func, 0), c"coeff".as_ptr());
                let init_s = LLVMConstReal(f32_ty, 1.0e-30);
                LLVMBuildBr(b, body);

                LLVMPositionBuilderAtEnd(b, body);
                let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
                let s = LLVMBuildPhi(b, f32_ty, c"s".as_ptr());
                let prod = LLVMBuildFMul(b, s, coeff, c"prod".as_ptr());
                let mut fabs_args = [prod];
                let abs_p = LLVMBuildCall2(
                    b,
                    fabs_ty,
                    fabs_fn,
                    fabs_args.as_mut_ptr(),
                    1,
                    c"abs_p".as_ptr(),
                );
                let is_small = LLVMBuildFCmp(
                    b,
                    LLVMRealPredicate::LLVMRealOLE,
                    abs_p,
                    LLVMConstReal(f32_ty, 1.0e-30),
                    c"is_small".as_ptr(),
                );
                let next_s = LLVMBuildSelect(
                    b,
                    is_small,
                    LLVMConstReal(f32_ty, 0.0),
                    prod,
                    c"next_s".as_ptr(),
                );
                LLVMBuildStore(b, next_s, LLVMGetParam(func, 1));
                let iv_next = LLVMBuildAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());
                let mut iv_vals = [LLVMConstInt(i32_ty, 0, 0), iv_next];
                let mut iv_bbs = [entry, body];
                LLVMAddIncoming(iv, iv_vals.as_mut_ptr(), iv_bbs.as_mut_ptr(), 2);
                let mut s_vals = [init_s, next_s];
                let mut s_bbs = [entry, body];
                LLVMAddIncoming(s, s_vals.as_mut_ptr(), s_bbs.as_mut_ptr(), 2);
                let cmp = LLVMBuildICmp(
                    b,
                    LLVMIntPredicate::LLVMIntSLT,
                    iv_next,
                    LLVMGetParam(func, 2),
                    c"cmp".as_ptr(),
                );
                LLVMBuildCondBr(b, cmp, body, exit);

                LLVMPositionBuilderAtEnd(b, exit);
                LLVMBuildRetVoid(b);
                LLVMDisposeBuilder(b);

                let mut unit_offsets = HashSet::new();
                unit_offsets.insert(0_i64);
                let changed = decouple_monotone_ftz_recurrences(
                    module,
                    LLVMCodeGenOptLevel::LLVMCodeGenLevelAggressive,
                    512,
                    false,
                    &unit_offsets,
                );
                assert_eq!(
                    LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                    0
                );
                LLVMDisposeModule(module);
                LLVMContextDispose(ctx);
                changed
            };

            assert!(
                !build_and_run(c"onda_processor_init"),
                "onda_processor_init must not be transformed by decouple_monotone_ftz_recurrences"
            );
            assert!(
                build_and_run(c"onda_process"),
                "onda_process with unit-interval state offset 0 should still decouple"
            );
        }
    }

    #[test]
    fn match_first_order_step_rejects_non_fp_math_operator_users() {
        // Regression: `lookahead_first_order_recurrences` inspects arbitrary
        // in-block users of a float header PHI (e.g. `store`, `fptosi`, `bitcast`,
        // integer-returning `call`). `match_first_order_step` must check opcode /
        // `FPMathOperator` status before querying `LLVMGetFastMathFlags`.
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"step_non_fpmath".as_ptr(), ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let void_ty = LLVMVoidTypeInContext(ctx);

            let mut ext_params = [f32_ty];
            let ext_ty = LLVMFunctionType(i32_ty, ext_params.as_mut_ptr(), 1, 0);
            let ext_fn = LLVMAddFunction(module, c"ext_i32".as_ptr(), ext_ty);

            let mut params = [ptr_ty, ptr_ty, ptr_ty, i32_ty];
            let fn_ty = LLVMFunctionType(void_ty, params.as_mut_ptr(), 4, 0);
            let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);

            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            LLVMPositionBuilderAtEnd(b, pre);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
            let y = LLVMBuildPhi(b, f32_ty, c"y".as_ptr());

            let st = LLVMBuildStore(b, y, LLVMGetParam(func, 1));
            let f2i = LLVMBuildFPToSI(b, y, i32_ty, c"f2i".as_ptr());
            let bc = LLVMBuildBitCast(b, y, i32_ty, c"bc".as_ptr());
            let mut call_args = [y];
            let i32_call = LLVMBuildCall2(
                b,
                ext_ty,
                ext_fn,
                call_args.as_mut_ptr(),
                1,
                c"icall".as_ptr(),
            );
            let mixed_i = LLVMBuildAdd(
                b,
                LLVMBuildAdd(b, f2i, bc, c"s0".as_ptr()),
                i32_call,
                c"s1".as_ptr(),
            );
            LLVMBuildStore(b, mixed_i, LLVMGetParam(func, 2));

            let x = LLVMBuildLoad2(b, f32_ty, LLVMGetParam(func, 0), c"x".as_ptr());
            let m0 = LLVMBuildFMul(b, y, LLVMConstReal(f32_ty, 0.5), c"m0".as_ptr());
            LLVMSetFastMathFlags(m0, LLVMFastMathAllowReassoc);
            let y1 = LLVMBuildFAdd(b, m0, x, c"y1".as_ptr());
            LLVMSetFastMathFlags(y1, LLVMFastMathAllowReassoc);
            let m1 = LLVMBuildFMul(b, y1, LLVMConstReal(f32_ty, 0.5), c"m1".as_ptr());
            LLVMSetFastMathFlags(m1, LLVMFastMathAllowReassoc);
            let y2 = LLVMBuildFAdd(b, m1, x, c"y2".as_ptr());
            LLVMSetFastMathFlags(y2, LLVMFastMathAllowReassoc);

            let iv_n = LLVMBuildAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());
            let cmp = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntSLT,
                iv_n,
                LLVMGetParam(func, 3),
                c"cmp".as_ptr(),
            );
            LLVMBuildCondBr(b, cmp, body, exit);

            let mut bbs = [pre, body];
            let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), iv_n];
            LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
            let mut y_vs = [LLVMConstReal(f32_ty, 0.0), y2];
            LLVMAddIncoming(y, y_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);

            LLVMPositionBuilderAtEnd(b, exit);
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            assert_eq!(
                LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0
            );
            for non_fpmath in [st, f2i, bc, i32_call] {
                assert_eq!(LLVMCanValueUseFastMathFlags(non_fpmath), 0);
                assert!(
                    match_first_order_step(non_fpmath, y, body).is_none(),
                    "non-FPMathOperator user must return None cleanly"
                );
            }
            assert!(
                match_first_order_step(y1, y, body).is_some(),
                "positive control: valid reassoc first-order step should match"
            );

            // Also run `lookahead_first_order_recurrences` directly over the loop
            // containing those non-FPMathOperator users of `y`.
            let loops = find_innermost_loops(func);
            assert_eq!(loops.len(), 1);
            let _ = lookahead_first_order_recurrences(ctx, &loops[0]);
            assert_eq!(
                LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }
}
