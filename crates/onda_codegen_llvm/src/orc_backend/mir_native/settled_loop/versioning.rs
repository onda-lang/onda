//! Pass A1 & Pass B: Pre-sample-0 invariant-assigned loop versioning/peeling
//! and settled-smoother fixed-point loop versioning.

use std::collections::{HashMap, HashSet, VecDeque};

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::{LLVMOpcode, LLVMRealPredicate, LLVMTypeKind};

use super::cfg::{
    build_bit_eq, can_wire_exit_edge, clone_loop_blocks, clone_versioned_loop, fn_name,
    header_phis, is_comparable_scalar_or_vec, is_defined_in_loop, is_fp_scalar_or_vec,
    is_zero_fp_const, loop_instruction_count, phi_incoming_for, redirect_terminator_target,
    reduce_i1_and, replace_phi_incoming_edge, splat_fp_const, unconditional_loop_blocks,
    wire_exit_edge, SimpleLoop,
};
use super::state_promote::constant_state_offset;

/// Repair LLVM `Reassociate` on error-form smoother updates of the form
/// `((e - x) + xp)` or `((e + xp) - x)` (or protect `((xp - x) + e)` from
/// future reassociation) for invariant-assigned float pairs `(xp, x)`.
/// Without this, `--fast-math` reassociates `(xp - x) + e` into `(e - x) + xp`,
/// trapping decaying error states in a permanent `-2 * ULP(x)` limit cycle even
/// when `xp == x`.
pub(super) unsafe fn repair_error_smoother_reassoc_in_blocks(
    context: LLVMContextRef,
    blocks: &[LLVMBasicBlockRef],
    inv_pairs: &[(LLVMValueRef, LLVMValueRef)],
) {
    if inv_pairs.is_empty() {
        return;
    }
    let block_set: HashSet<LLVMBasicBlockRef> = blocks.iter().copied().collect();
    for &bb in blocks {
        let mut inst = LLVMGetFirstInstruction(bb);
        while !inst.is_null() {
            let next = LLVMGetNextInstruction(inst);
            let op = LLVMGetInstructionOpcode(inst);
            if (op == LLVMOpcode::LLVMFAdd || op == LLVMOpcode::LLVMFSub)
                && is_fp_scalar_or_vec(LLVMTypeOf(inst))
            {
                let mut rewrite: Option<(LLVMValueRef, LLVMValueRef, LLVMValueRef, LLVMValueRef)> =
                    None;
                if op == LLVMOpcode::LLVMFAdd {
                    for ai in 0..2u32 {
                        let inner = LLVMIsAInstruction(LLVMGetOperand(inst, ai));
                        let other = LLVMGetOperand(inst, 1 - ai);
                        if inner.is_null()
                            || LLVMGetInstructionOpcode(inner) != LLVMOpcode::LLVMFSub
                        {
                            continue;
                        }
                        let lhs = LLVMGetOperand(inner, 0);
                        let rhs = LLVMGetOperand(inner, 1);
                        for &(xp, x) in inv_pairs {
                            if lhs == xp && rhs == x && other != xp && other != x {
                                // Already `(xp - x) + e`: rebuild without `reassoc` if set
                                // (LLVM's `LLVMSetFastMathFlags` ORs flags onto an existing
                                // instruction and cannot clear `reassoc` in place).
                                let has_reassoc = ((LLVMGetFastMathFlags(inner)
                                    | LLVMGetFastMathFlags(inst))
                                    & llvm_sys::LLVMFastMathAllowReassoc)
                                    != 0;
                                if has_reassoc {
                                    rewrite = Some((inner, xp, x, other));
                                }
                                break;
                            }
                            if rhs == x && other == xp && lhs != xp && lhs != x {
                                // Reassociated `(e - x) + xp`: rebuild as `(xp - x) + e`
                                // only when both instructions allow reassociation.
                                let reassoc_allowed = ((LLVMGetFastMathFlags(inner)
                                    & LLVMGetFastMathFlags(inst))
                                    & llvm_sys::LLVMFastMathAllowReassoc)
                                    != 0;
                                if reassoc_allowed {
                                    rewrite = Some((inner, xp, x, lhs));
                                }
                                break;
                            }
                        }
                        if rewrite.is_some() {
                            break;
                        }
                    }
                } else {
                    // `fsub(fadd(e, xp), x)` -> `(xp - x) + e` (only when `reassoc` is allowed).
                    let inner = LLVMIsAInstruction(LLVMGetOperand(inst, 0));
                    let rhs = LLVMGetOperand(inst, 1);
                    if !inner.is_null()
                        && LLVMGetInstructionOpcode(inner) == LLVMOpcode::LLVMFAdd
                        && ((LLVMGetFastMathFlags(inner) & LLVMGetFastMathFlags(inst))
                            & llvm_sys::LLVMFastMathAllowReassoc)
                            != 0
                    {
                        let a = LLVMGetOperand(inner, 0);
                        let b = LLVMGetOperand(inner, 1);
                        for &(xp, x) in inv_pairs {
                            if rhs == x {
                                if a == xp && b != xp && b != x {
                                    rewrite = Some((inner, xp, x, b));
                                    break;
                                }
                                if b == xp && a != xp && a != x {
                                    rewrite = Some((inner, xp, x, a));
                                    break;
                                }
                            }
                        }
                    }
                }

                if let Some((inner, xp, x, e_val)) = rewrite {
                    let fmf = (LLVMGetFastMathFlags(inst) & LLVMGetFastMathFlags(inner))
                        & !llvm_sys::LLVMFastMathAllowReassoc;
                    let b = LLVMCreateBuilderInContext(context);
                    LLVMPositionBuilderBefore(b, inst);
                    let new_sub = LLVMBuildFSub(b, xp, x, c"dx_exact".as_ptr());
                    let new_add = LLVMBuildFAdd(b, new_sub, e_val, c"err_exact".as_ptr());
                    LLVMSetFastMathFlags(new_sub, fmf);
                    LLVMSetFastMathFlags(new_add, fmf);
                    LLVMDisposeBuilder(b);
                    LLVMReplaceAllUsesWith(inst, new_add);
                    LLVMInstructionEraseFromParent(inst);
                    if LLVMGetFirstUse(inner).is_null()
                        && block_set.contains(&LLVMGetInstructionParent(inner))
                    {
                        LLVMInstructionEraseFromParent(inner);
                    }
                }
            }
            inst = next;
        }
    }
}

/// Peel iteration 0 if `lp.header` has any PHI whose backedge value is
/// loop-invariant and differs from its initial value.
pub(super) unsafe fn peel_invariant_assigned_loop(
    context: LLVMContextRef,
    lp: &SimpleLoop,
) -> bool {
    if lp.exit_from != lp.latch || !can_wire_exit_edge(lp) {
        return false;
    }
    let phis = header_phis(lp.header);
    let mut inv_fp_pairs: Vec<(LLVMValueRef, LLVMValueRef)> = Vec::new();
    let mut has_inv_assign = false;
    for &phi in &phis {
        let Some(init) = phi_incoming_for(phi, lp.preheader) else {
            continue;
        };
        let Some(back) = phi_incoming_for(phi, lp.latch) else {
            continue;
        };
        if init != back && !is_defined_in_loop(back, &lp.block_set) {
            has_inv_assign = true;
            if is_fp_scalar_or_vec(LLVMTypeOf(phi)) {
                inv_fp_pairs.push((init, back));
            }
        }
    }
    if !has_inv_assign {
        return false;
    }

    let mut val_map: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    for &phi in &phis {
        if let Some(init) = phi_incoming_for(phi, lp.preheader) {
            val_map.insert(phi, init);
        }
    }

    let (peel_blocks, _) = clone_loop_blocks(
        context,
        lp,
        lp.header,
        "peel",
        &mut val_map,
        Some(lp.header),
    );
    let Some(&peel_header) = peel_blocks.first() else {
        return false;
    };
    let Some(&peel_latch) = peel_blocks.last() else {
        return false;
    };

    repair_error_smoother_reassoc_in_blocks(context, &peel_blocks, &inv_fp_pairs);

    redirect_terminator_target(lp.preheader, lp.header, peel_header);

    wire_exit_edge(context, lp, peel_latch, |v| {
        val_map.get(&v).copied().unwrap_or(v)
    });

    let updates: Vec<(LLVMValueRef, LLVMValueRef)> = phis
        .iter()
        .filter_map(|&phi| {
            let back = phi_incoming_for(phi, lp.latch)?;
            let peel_out = val_map.get(&back).copied().unwrap_or(back);
            Some((phi, peel_out))
        })
        .collect();
    for (phi, peel_out) in updates {
        let _ = replace_phi_incoming_edge(context, phi, lp.preheader, peel_out, peel_latch);
    }

    true
}

/// Phase 1 (Pre-Sample-0 Invariant-Assigned Versioning):
/// When `lp.header` has comparable invariant-assigned PHIs (`Smooth.xp`,
/// `iVec0`, cached control snapshots), test `init(phi) == back(phi)` BEFORE
/// sample 0:
/// - True (`inv.*`, full `0..N` trip count): replace every `inv_phi` directly
///   by its loop-invariant `back(phi)`. This avoids sample-0 `(e - x) + xp`
///   reassociation limit cycles under `--fast-math`, eliminates duplicate
///   sample-0 + preheader transcendentals, and preserves power-of-2 trip counts.
/// - False (`lp`, parameter changed on this block): keeps the original loop
///   (and peels iteration 0 if compact) without duplicating settled code.
pub(super) unsafe fn version_invariant_assigned_loop(
    context: LLVMContextRef,
    lp: &SimpleLoop,
) -> Option<(LLVMBasicBlockRef, LLVMBasicBlockRef)> {
    if lp.blocks.is_empty() || !can_wire_exit_edge(lp) {
        return None;
    }
    let phis = header_phis(lp.header);
    let mut phi_init: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    let mut phi_back: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    let mut inv_phis: Vec<LLVMValueRef> = Vec::new();
    for &phi in &phis {
        let init = phi_incoming_for(phi, lp.preheader)?;
        let back = phi_incoming_for(phi, lp.latch)?;
        phi_init.insert(phi, init);
        phi_back.insert(phi, back);
        if init != back
            && !is_defined_in_loop(back, &lp.block_set)
            && is_comparable_scalar_or_vec(LLVMTypeOf(phi))
        {
            inv_phis.push(phi);
        }
    }
    if inv_phis.is_empty() {
        return None;
    }

    // For large multi-block loops (e.g. `DualWindow` pitch shifter with 21
    // blocks and per-sample `expf`/`cosf` calls), cloning the entire loop into
    // `inv.*` plus keeping the unpeeled fallback triples code size and doubles
    // callee-saved spills without unlocking vectorization or settled-loop
    // passes. Only version large multi-block loops when replacing `inv_phis`
    // directly feeds a Pass B smoother candidate; otherwise leave peeling to
    // LLVM's cost-modeled `LoopPeel`.
    let compact_or_single = lp.blocks.len() == 1
        || (lp.blocks.len() <= 4 && loop_instruction_count(lp) <= 350)
        || (lp.blocks.len() <= 8 && inv_phi_controls_loop_branch(lp));
    if !compact_or_single && !inv_phis_feed_smoother(lp, &phis, &phi_back, &inv_phis) {
        return None;
    }

    let guard_bb = LLVMInsertBasicBlockInContext(context, lp.header, c"inv.guard".as_ptr());
    redirect_terminator_target(lp.preheader, lp.header, guard_bb);
    let gb = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderAtEnd(gb, guard_bb);

    let i1_ty = LLVMInt1TypeInContext(context);
    let mut all_eq = LLVMConstInt(i1_ty, 1, 0);
    let mut fixed_phis: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    for &phi in &inv_phis {
        let init = phi_init[&phi];
        let back = phi_back[&phi];
        let eq = build_bit_eq(context, gb, init, back);
        all_eq = LLVMBuildAnd(gb, all_eq, eq, c"inveq".as_ptr());
        fixed_phis.insert(phi, back);
    }

    let empty_overrides = HashMap::new();
    let new_header = clone_versioned_loop(
        context,
        lp,
        guard_bb,
        gb,
        all_eq,
        "inv",
        &phis,
        &phi_init,
        &phi_back,
        &fixed_phis,
        &empty_overrides,
    );
    LLVMDisposeBuilder(gb);
    Some((new_header, lp.header))
}

/// Returns `true` if any non-`inv_phi` FP header PHI in `lp` has a pure
/// unconditional smoother step cone (with `inv_phis` allowed as leaves) that
/// actually depends on an `inv_phi` and is not a wrapping phasor.
unsafe fn inv_phis_feed_smoother(
    lp: &SimpleLoop,
    phis: &[LLVMValueRef],
    phi_back: &HashMap<LLVMValueRef, LLVMValueRef>,
    inv_phis: &[LLVMValueRef],
) -> bool {
    let inv_set: HashSet<LLVMValueRef> = inv_phis.iter().copied().collect();
    let mut cands: HashSet<LLVMValueRef> = phis
        .iter()
        .copied()
        .filter(|&p| {
            !inv_set.contains(&p)
                && is_fp_scalar_or_vec(LLVMTypeOf(p))
                && is_defined_in_loop(phi_back[&p], &lp.block_set)
        })
        .collect();
    if cands.is_empty() {
        return false;
    }
    // For header-exiting loops (`lp.exit_from != lp.latch`, e.g. 2x-unrolled),
    // only `lp.header` is guaranteed to execute on iteration 0 before exit.
    let must_exec = if lp.exit_from == lp.latch {
        unconditional_loop_blocks(lp)
    } else {
        HashSet::from([lp.header])
    };
    let mut allowed: HashSet<LLVMValueRef> = cands.union(&inv_set).copied().collect();
    loop {
        let mut to_remove = Vec::new();
        for &phi in &cands {
            let mut visited = HashSet::new();
            let mut order = Vec::new();
            if !collect_step_cone(
                phi_back[&phi],
                lp,
                &must_exec,
                &allowed,
                &mut visited,
                &mut order,
            ) {
                to_remove.push(phi);
            }
        }
        if to_remove.is_empty() {
            break;
        }
        for p in to_remove {
            cands.remove(&p);
            allowed.remove(&p);
        }
    }
    for &phi in &cands {
        let back = phi_back[&phi];
        if is_wrapping_or_linear_phasor(phi, back, lp) {
            continue;
        }
        let mut visited = HashSet::new();
        let mut order = Vec::new();
        if !collect_step_cone(back, lp, &must_exec, &allowed, &mut visited, &mut order) {
            continue;
        }
        if inv_set.contains(&back) {
            return true;
        }
        for inst in order {
            let n_ops = LLVMGetNumOperands(inst) as u32;
            let lim = if LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMCall {
                n_ops.saturating_sub(1)
            } else {
                n_ops
            };
            for oi in 0..lim {
                if inv_set.contains(&LLVMGetOperand(inst, oi)) {
                    return true;
                }
            }
        }
    }
    false
}

/// Check if an instruction inside `lp` is pure & eligible to belong to a
/// settled smoother recurrence DAG (excluding wrapping phasor ops like `floor`).
unsafe fn is_smoother_step_inst(inst: LLVMValueRef) -> bool {
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMFAdd
        | LLVMOpcode::LLVMFSub
        | LLVMOpcode::LLVMFMul
        | LLVMOpcode::LLVMFDiv
        | LLVMOpcode::LLVMFNeg
        | LLVMOpcode::LLVMFCmp
        | LLVMOpcode::LLVMSelect
        | LLVMOpcode::LLVMUIToFP
        | LLVMOpcode::LLVMSIToFP
        | LLVMOpcode::LLVMShuffleVector
        | LLVMOpcode::LLVMExtractElement
        | LLVMOpcode::LLVMInsertElement
        | LLVMOpcode::LLVMBitCast => true,
        LLVMOpcode::LLVMCall => {
            let callee = LLVMGetCalledValue(inst);
            if LLVMGetIntrinsicID(callee) == 0 {
                return false;
            }
            let name = fn_name(callee);
            name.starts_with("llvm.fma.")
                || name.starts_with("llvm.fmuladd.")
                || name.starts_with("llvm.fabs.")
                || name.starts_with("llvm.minimum.")
                || name.starts_with("llvm.maximum.")
                || name.starts_with("llvm.minnum.")
                || name.starts_with("llvm.maxnum.")
        }
        _ => false,
    }
}

/// Collect the dependency cone inside unconditionally-executed blocks of `lp`
/// for `root`, returning `false` if it depends on anything disallowed or
/// outside `candidate_phis`.
unsafe fn collect_step_cone(
    root: LLVMValueRef,
    lp: &SimpleLoop,
    must_exec: &HashSet<LLVMBasicBlockRef>,
    candidate_phis: &HashSet<LLVMValueRef>,
    visited: &mut HashSet<LLVMValueRef>,
    order: &mut Vec<LLVMValueRef>,
) -> bool {
    if !is_defined_in_loop(root, &lp.block_set) {
        return true;
    }
    let inst = LLVMIsAInstruction(root);
    if LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMPHI {
        return candidate_phis.contains(&inst);
    }
    if !must_exec.contains(&LLVMGetInstructionParent(inst)) {
        return false;
    }
    if !is_smoother_step_inst(inst) {
        return false;
    }
    if !visited.insert(inst) {
        return true;
    }
    let n_ops = LLVMGetNumOperands(inst) as u32;
    let limit = if LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMCall {
        n_ops.saturating_sub(1)
    } else {
        n_ops
    };
    for oi in 0..limit {
        let op = LLVMGetOperand(inst, oi);
        if !collect_step_cone(op, lp, must_exec, candidate_phis, visited, order) {
            return false;
        }
    }
    order.push(inst);
    true
}

/// An anchor condition proving that a decaying error term `e` has zero effect
/// on its consumer: `base_inv (+/-) (scale * lane(e)) == base_inv`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct DecayAnchor {
    lane: Option<u32>,
    scale: Option<LLVMValueRef>,
    base: LLVMValueRef,
    is_sub: bool,
}

/// Unwrap optional `fadd %v, 0.0` (strict IEEE mode without `nsz`).
unsafe fn unwrap_add_zero(
    v: LLVMValueRef,
    target: LLVMValueRef,
) -> (LLVMValueRef, Option<LLVMValueRef>) {
    let inst = LLVMIsAInstruction(v);
    if !inst.is_null() && LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMFAdd {
        let a = LLVMGetOperand(inst, 0);
        let b = LLVMGetOperand(inst, 1);
        if a == target && is_zero_fp_const(b) {
            return (target, Some(inst));
        }
        if b == target && is_zero_fp_const(a) {
            return (target, Some(inst));
        }
    }
    (v, None)
}

/// Classify all uses of `val` (possibly extracted at `lane`) inside `lp` as
/// exact additive anchors against loop-invariant bases.
/// Find a loop-invariant additive anchor term inside `expr`: either `expr`
/// itself if it is loop-invariant, or an invariant leaf reachable through a
/// short `reassoc` `fadd`/`fsub` chain (handling LLVM `Reassociate` reordering
/// `loop_val + (inv_base - e)` into `(loop_val + inv_base) - e`). Returns
/// `(base, base_is_negated)`.
pub(super) unsafe fn find_invariant_anchor_base(
    expr: LLVMValueRef,
    outer_fmf: u32,
    lp: &SimpleLoop,
) -> Option<(LLVMValueRef, bool)> {
    if !is_defined_in_loop(expr, &lp.block_set) {
        return Some((expr, false));
    }
    if (outer_fmf & llvm_sys::LLVMFastMathAllowReassoc) == 0 {
        return None;
    }
    let mut cur = expr;
    for _ in 0..4 {
        let inst = LLVMIsAInstruction(cur);
        if inst.is_null() || !lp.block_set.contains(&LLVMGetInstructionParent(inst)) {
            return None;
        }
        let op = LLVMGetInstructionOpcode(inst);
        if !matches!(op, LLVMOpcode::LLVMFAdd | LLVMOpcode::LLVMFSub) {
            return None;
        }
        if (super::super::llvm_ir_utils::get_fast_math_flags(inst)
            & llvm_sys::LLVMFastMathAllowReassoc)
            == 0
        {
            return None;
        }
        match op {
            LLVMOpcode::LLVMFAdd => {
                let a = LLVMGetOperand(inst, 0);
                let b = LLVMGetOperand(inst, 1);
                if !is_defined_in_loop(b, &lp.block_set) {
                    return Some((b, false));
                }
                if !is_defined_in_loop(a, &lp.block_set) {
                    return Some((a, false));
                }
                cur = a;
            }
            LLVMOpcode::LLVMFSub => {
                let a = LLVMGetOperand(inst, 0);
                let b = LLVMGetOperand(inst, 1);
                if !is_defined_in_loop(b, &lp.block_set) {
                    return Some((b, true));
                }
                if !is_defined_in_loop(a, &lp.block_set) {
                    return Some((a, false));
                }
                cur = a;
            }
            _ => return None,
        }
    }
    None
}

unsafe fn collect_anchor_uses(
    val: LLVMValueRef,
    lane: Option<u32>,
    lp: &SimpleLoop,
    chain_insts: &HashSet<LLVMValueRef>,
    anchors: &mut Vec<DecayAnchor>,
    extracts: &mut Vec<LLVMValueRef>,
) -> bool {
    let mut usage = LLVMGetFirstUse(val);
    while !usage.is_null() {
        let user = LLVMGetUser(usage);
        let uinst = LLVMIsAInstruction(user);
        if uinst.is_null() {
            return false;
        }
        if !lp.block_set.contains(&LLVMGetInstructionParent(uinst)) {
            // External uses of `chain_vals` and recorded `extracts` are validated
            // centrally by `external_uses_are_state_writeback_only`.
            usage = LLVMGetNextUse(usage);
            continue;
        }
        if !chain_insts.contains(&uinst) {
            match LLVMGetInstructionOpcode(uinst) {
                LLVMOpcode::LLVMFAdd => {
                    let a = LLVMGetOperand(uinst, 0);
                    let b = LLVMGetOperand(uinst, 1);
                    let other = if a == val { b } else { a };
                    let Some((base, base_neg)) =
                        find_invariant_anchor_base(other, LLVMGetFastMathFlags(uinst), lp)
                    else {
                        return false;
                    };
                    let anchor = DecayAnchor {
                        lane,
                        scale: None,
                        base,
                        is_sub: base_neg,
                    };
                    if !anchors.contains(&anchor) {
                        anchors.push(anchor);
                    }
                }
                LLVMOpcode::LLVMFSub => {
                    let a = LLVMGetOperand(uinst, 0);
                    let b = LLVMGetOperand(uinst, 1);
                    let fmf = LLVMGetFastMathFlags(uinst);
                    if b == val {
                        let Some((base, base_neg)) = find_invariant_anchor_base(a, fmf, lp) else {
                            return false;
                        };
                        let anchor = DecayAnchor {
                            lane,
                            scale: None,
                            base,
                            is_sub: !base_neg,
                        };
                        if !anchors.contains(&anchor) {
                            anchors.push(anchor);
                        }
                    } else if a == val {
                        // `val - base == -base` iff `-(base - val) == -base` iff `base - val == base`.
                        let Some((base, base_neg)) = find_invariant_anchor_base(b, fmf, lp) else {
                            return false;
                        };
                        let anchor = DecayAnchor {
                            lane,
                            scale: None,
                            base,
                            is_sub: !base_neg,
                        };
                        if !anchors.contains(&anchor) {
                            anchors.push(anchor);
                        }
                    } else {
                        return false;
                    }
                }
                LLVMOpcode::LLVMFMul => {
                    let a = LLVMGetOperand(uinst, 0);
                    let b = LLVMGetOperand(uinst, 1);
                    let scale = if a == val { b } else { a };
                    if is_defined_in_loop(scale, &lp.block_set) {
                        return false;
                    }
                    // Every use of `scale * val` must stay inside `lp` and be
                    // `fadd`/`fsub` with an invariant base (`scale * val` is not in
                    // `chain_vals`, so external uses cannot be safely zero-snapped).
                    let mut sub_usage = LLVMGetFirstUse(uinst);
                    let mut saw_use = false;
                    while !sub_usage.is_null() {
                        let su = LLVMIsAInstruction(LLVMGetUser(sub_usage));
                        if su.is_null() || !lp.block_set.contains(&LLVMGetInstructionParent(su)) {
                            return false;
                        }
                        saw_use = true;
                        match LLVMGetInstructionOpcode(su) {
                            LLVMOpcode::LLVMFAdd => {
                                let sa = LLVMGetOperand(su, 0);
                                let sb = LLVMGetOperand(su, 1);
                                let base = if sa == uinst { sb } else { sa };
                                if is_defined_in_loop(base, &lp.block_set) {
                                    return false;
                                }
                                let anchor = DecayAnchor {
                                    lane,
                                    scale: Some(scale),
                                    base,
                                    is_sub: false,
                                };
                                if !anchors.contains(&anchor) {
                                    anchors.push(anchor);
                                }
                            }
                            LLVMOpcode::LLVMFSub => {
                                let sa = LLVMGetOperand(su, 0);
                                let sb = LLVMGetOperand(su, 1);
                                // Both `base - scale*e` and `scale*e - base` require
                                // `base - delta == base` (ULP below `base`).
                                let base = if sb == uinst { sa } else { sb };
                                if is_defined_in_loop(base, &lp.block_set) {
                                    return false;
                                }
                                let anchor = DecayAnchor {
                                    lane,
                                    scale: Some(scale),
                                    base,
                                    is_sub: true,
                                };
                                if !anchors.contains(&anchor) {
                                    anchors.push(anchor);
                                }
                            }
                            _ => return false,
                        }
                        sub_usage = LLVMGetNextUse(sub_usage);
                    }
                    if !saw_use {
                        return false;
                    }
                }
                LLVMOpcode::LLVMCall => {
                    let callee = LLVMGetCalledValue(uinst);
                    let name = fn_name(callee);
                    if (name.starts_with("llvm.fma.") || name.starts_with("llvm.fmuladd."))
                        && LLVMGetNumOperands(uinst) >= 4
                    {
                        let op0 = LLVMGetOperand(uinst, 0);
                        let op1 = LLVMGetOperand(uinst, 1);
                        let op2 = LLVMGetOperand(uinst, 2);
                        let scale = if op0 == val {
                            op1
                        } else if op1 == val {
                            op0
                        } else {
                            return false;
                        };
                        if is_defined_in_loop(scale, &lp.block_set)
                            || is_defined_in_loop(op2, &lp.block_set)
                        {
                            return false;
                        }
                        let anchor = DecayAnchor {
                            lane,
                            scale: Some(scale),
                            base: op2,
                            is_sub: false,
                        };
                        if !anchors.contains(&anchor) {
                            anchors.push(anchor);
                        }
                    } else {
                        return false;
                    }
                }
                LLVMOpcode::LLVMExtractElement if lane.is_none() => {
                    let idx_v = LLVMGetOperand(uinst, 1);
                    if LLVMIsAConstantInt(idx_v).is_null() {
                        return false;
                    }
                    let idx = LLVMConstIntGetZExtValue(idx_v) as u32;
                    extracts.push(uinst);
                    if !collect_anchor_uses(uinst, Some(idx), lp, chain_insts, anchors, extracts) {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        usage = LLVMGetNextUse(usage);
    }
    true
}

/// Detect 1..4-step error-form `Smooth` decay (supporting unrolled loops!):
/// `v_0 = phi`, `v_i = pole_i * unwrap_add_zero(v_{i-1})`, `v_k = back`, with
/// every `pole_i` loop-invariant and every non-chain use of `v_0..=v_k` inside
/// `lp` being an exact additive anchor against a loop-invariant base.
pub(super) unsafe fn detect_error_decay(
    phi: LLVMValueRef,
    back: LLVMValueRef,
    lp: &SimpleLoop,
) -> Option<(Vec<LLVMValueRef>, Vec<DecayAnchor>, Vec<LLVMValueRef>)> {
    // Trace backwards from `back` to `phi` up to 4 `fmul` steps.
    let mut cur = back;
    let mut chain_vals = vec![back];
    let mut chain_insts = HashSet::new();
    chain_insts.insert(phi);
    let mut poles: Vec<LLVMValueRef> = Vec::new();
    let mut reached_phi = false;

    for _ in 0..4 {
        let inst = LLVMIsAInstruction(cur);
        if inst.is_null() || LLVMGetInstructionOpcode(inst) != LLVMOpcode::LLVMFMul {
            return None;
        }
        chain_insts.insert(inst);
        let op0 = LLVMGetOperand(inst, 0);
        let op1 = LLVMGetOperand(inst, 1);

        // Try direct or `fadd(prev, 0.0)` link to `phi` first, else link to loop-defined prev.
        let (u0_phi, z0_phi) = unwrap_add_zero(op0, phi);
        let (u1_phi, z1_phi) = unwrap_add_zero(op1, phi);
        if u0_phi == phi && !is_defined_in_loop(op1, &lp.block_set) {
            if let Some(z) = z0_phi {
                chain_insts.insert(z);
            }
            if !poles.contains(&op1) {
                poles.push(op1);
            }
            reached_phi = true;
            break;
        }
        if u1_phi == phi && !is_defined_in_loop(op0, &lp.block_set) {
            if let Some(z) = z1_phi {
                chain_insts.insert(z);
            }
            if !poles.contains(&op0) {
                poles.push(op0);
            }
            reached_phi = true;
            break;
        }
        // Otherwise step backwards through an intermediate loop-defined `fmul`.
        let (next_val, pole) = if is_defined_in_loop(op0, &lp.block_set)
            && !is_defined_in_loop(op1, &lp.block_set)
        {
            (op0, op1)
        } else if is_defined_in_loop(op1, &lp.block_set) && !is_defined_in_loop(op0, &lp.block_set)
        {
            (op1, op0)
        } else {
            return None;
        };
        if !poles.contains(&pole) {
            poles.push(pole);
        }
        // Unwrap optional `fadd(inner, 0.0)` around intermediate node too.
        let next_inst = LLVMIsAInstruction(next_val);
        let stepped = if !next_inst.is_null()
            && LLVMGetInstructionOpcode(next_inst) == LLVMOpcode::LLVMFAdd
        {
            let a = LLVMGetOperand(next_inst, 0);
            let b = LLVMGetOperand(next_inst, 1);
            if is_zero_fp_const(b) {
                chain_insts.insert(next_inst);
                a
            } else if is_zero_fp_const(a) {
                chain_insts.insert(next_inst);
                b
            } else {
                return None;
            }
        } else {
            next_val
        };
        chain_vals.push(stepped);
        cur = stepped;
    }
    if !reached_phi {
        return None;
    }
    chain_vals.push(phi);

    let mut anchors = Vec::new();
    let mut extracts = Vec::new();
    for &val in &chain_vals {
        if !collect_anchor_uses(val, None, lp, &chain_insts, &mut anchors, &mut extracts) {
            return None;
        }
    }
    let func = LLVMGetBasicBlockParent(lp.header);
    let state_param = if !func.is_null() && LLVMCountParams(func) >= 1 {
        LLVMGetParam(func, 0)
    } else {
        std::ptr::null_mut()
    };
    if anchors.is_empty()
        || !external_uses_are_state_writeback_only(&chain_vals, &extracts, lp, state_param)
    {
        return None;
    }
    Some((poles, anchors, chain_vals))
}

/// Verify that every use of `chain_vals` (and any in-loop lane `extracts`)
/// outside `lp.block_set` is solely a state writeback store (possibly via LCSSA
/// PHIs or lane extracts), with at most one store per lane, so zero-snapping
/// cannot alter unanchored post-loop reads.
unsafe fn external_uses_are_state_writeback_only(
    chain_vals: &[LLVMValueRef],
    extracts: &[LLVMValueRef],
    lp: &SimpleLoop,
    state_param: LLVMValueRef,
) -> bool {
    let ty = LLVMTypeOf(chain_vals[0]);
    let max_stores = if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMVectorTypeKind {
        LLVMGetVectorSize(ty) as usize
    } else {
        1
    };
    let mut work: VecDeque<LLVMValueRef> = VecDeque::new();
    let mut seen: HashSet<LLVMValueRef> = HashSet::new();
    let mut store_ptrs: Vec<LLVMValueRef> = Vec::new();
    for &v in chain_vals.iter().chain(extracts.iter()) {
        work.push_back(v);
    }
    while let Some(v) = work.pop_front() {
        if !seen.insert(v) {
            continue;
        }
        let mut usage = LLVMGetFirstUse(v);
        while !usage.is_null() {
            let uinst = LLVMIsAInstruction(LLVMGetUser(usage));
            if uinst.is_null() {
                return false;
            }
            if !lp.block_set.contains(&LLVMGetInstructionParent(uinst)) {
                match LLVMGetInstructionOpcode(uinst) {
                    LLVMOpcode::LLVMStore if LLVMGetOperand(uinst, 0) == v => {
                        let ptr = LLVMGetOperand(uinst, 1);
                        if state_param.is_null()
                            || constant_state_offset(ptr, state_param).is_none()
                        {
                            return false;
                        }
                        if !store_ptrs.contains(&ptr) {
                            store_ptrs.push(ptr);
                            if store_ptrs.len() > max_stores {
                                return false;
                            }
                        }
                    }
                    LLVMOpcode::LLVMPHI
                    | LLVMOpcode::LLVMExtractElement
                    | LLVMOpcode::LLVMShuffleVector => {
                        work.push_back(uinst);
                    }
                    _ => return false,
                }
            }
            usage = LLVMGetNextUse(usage);
        }
    }
    true
}

/// Find the pointer where `phi` (or `back`) is stored after exiting `lp`.
unsafe fn find_phi_exit_store_ptr(
    phi: LLVMValueRef,
    back: LLVMValueRef,
    lp: &SimpleLoop,
) -> Option<LLVMValueRef> {
    let mut work: VecDeque<LLVMValueRef> = VecDeque::new();
    let mut seen: HashSet<LLVMValueRef> = HashSet::new();
    work.push_back(phi);
    work.push_back(back);
    while let Some(v) = work.pop_front() {
        if !seen.insert(v) {
            continue;
        }
        let mut usage = LLVMGetFirstUse(v);
        while !usage.is_null() {
            let uinst = LLVMIsAInstruction(LLVMGetUser(usage));
            if !uinst.is_null() && !lp.block_set.contains(&LLVMGetInstructionParent(uinst)) {
                match LLVMGetInstructionOpcode(uinst) {
                    LLVMOpcode::LLVMStore if LLVMGetOperand(uinst, 0) == v => {
                        return Some(LLVMGetOperand(uinst, 1));
                    }
                    LLVMOpcode::LLVMPHI => work.push_back(uinst),
                    _ => {}
                }
            }
            usage = LLVMGetNextUse(usage);
        }
    }
    None
}

/// Find a state pointer where `target_val` is stored after exiting `lp`.
unsafe fn find_val_exit_store_ptr(
    target_val: LLVMValueRef,
    lp: &SimpleLoop,
) -> Option<LLVMValueRef> {
    let mut usage = LLVMGetFirstUse(target_val);
    while !usage.is_null() {
        let uinst = LLVMIsAInstruction(LLVMGetUser(usage));
        if !uinst.is_null()
            && !lp.block_set.contains(&LLVMGetInstructionParent(uinst))
            && LLVMGetInstructionOpcode(uinst) == LLVMOpcode::LLVMStore
            && LLVMGetOperand(uinst, 0) == target_val
        {
            return Some(LLVMGetOperand(uinst, 1));
        }
        usage = LLVMGetNextUse(usage);
    }
    None
}

/// If LLVM's `LoopPeel` + `Reassociate` turned (or could turn) a pre-peeled
/// error smoother's sample-0 update `pole * ((xp_old - x) + e_old)` into
/// `pole * ((e_old - x) + xp_old)` or `pole * ((e_old + xp_old) - x)`,
/// floating-point rounding traps `e` in a permanent `-2 * ULP(x)` limit cycle
/// even when `xp_old == x`. Rebuild the pair right before the outer add/sub as
/// `(xp_old - x) + e_old` with `reassoc` cleared so `xp_old - x` cancels to
/// exact `0.0`.
pub(super) unsafe fn repair_prepeeled_error_reassoc(
    context: LLVMContextRef,
    function: LLVMValueRef,
    phi: LLVMValueRef,
    back: LLVMValueRef,
    init: LLVMValueRef,
    anchors: &[DecayAnchor],
    lp: &SimpleLoop,
) {
    let mul = LLVMIsAInstruction(init);
    if mul.is_null() || LLVMGetInstructionOpcode(mul) != LLVMOpcode::LLVMFMul {
        return;
    }
    let state_param = LLVMGetParam(function, 0);
    let e_store_ptr = find_phi_exit_store_ptr(phi, back, lp);
    let e_store_off = e_store_ptr.and_then(|p| constant_state_offset(p, state_param));

    let is_load_at = |v: LLVMValueRef, ptr: Option<LLVMValueRef>, off: Option<i64>| -> bool {
        let li = LLVMIsAInstruction(v);
        if li.is_null() || LLVMGetInstructionOpcode(li) != LLVMOpcode::LLVMLoad {
            return false;
        }
        let lptr = LLVMGetOperand(li, 0);
        if ptr == Some(lptr) {
            return true;
        }
        if let Some(o) = off {
            return constant_state_offset(lptr, state_param) == Some(o);
        }
        false
    };

    for mi in 0..2u32 {
        let outer = LLVMIsAInstruction(LLVMGetOperand(mul, mi));
        if outer.is_null() {
            continue;
        }
        let outer_op = LLVMGetInstructionOpcode(outer);
        let mut matched: Option<(LLVMValueRef, LLVMValueRef, LLVMValueRef, LLVMValueRef)> = None;
        if outer_op == LLVMOpcode::LLVMFAdd {
            for ai in 0..2u32 {
                let inner = LLVMIsAInstruction(LLVMGetOperand(outer, ai));
                let other = LLVMGetOperand(outer, 1 - ai);
                if inner.is_null() || LLVMGetInstructionOpcode(inner) != LLVMOpcode::LLVMFSub {
                    continue;
                }
                let lhs = LLVMGetOperand(inner, 0);
                let x_inv = LLVMGetOperand(inner, 1);
                if lhs == other || lhs == x_inv || other == x_inv {
                    continue;
                }
                if anchors.iter().any(|a| a.base == x_inv) {
                    matched = Some((inner, lhs, other, x_inv));
                    break;
                }
            }
        } else if outer_op == LLVMOpcode::LLVMFSub {
            let inner = LLVMIsAInstruction(LLVMGetOperand(outer, 0));
            let x_inv = LLVMGetOperand(outer, 1);
            if !inner.is_null()
                && LLVMGetInstructionOpcode(inner) == LLVMOpcode::LLVMFAdd
                && anchors.iter().any(|a| a.base == x_inv)
            {
                let a = LLVMGetOperand(inner, 0);
                let b = LLVMGetOperand(inner, 1);
                if a != b && a != x_inv && b != x_inv {
                    matched = Some((inner, a, b, x_inv));
                }
            }
        }
        let Some((inner, cand_a, cand_b, x_inv)) = matched else {
            continue;
        };
        if ((LLVMGetFastMathFlags(outer) & LLVMGetFastMathFlags(inner))
            & llvm_sys::LLVMFastMathAllowReassoc)
            == 0
        {
            continue;
        }
        let xp_store_ptr = find_val_exit_store_ptr(x_inv, lp);
        let xp_store_off = xp_store_ptr.and_then(|p| constant_state_offset(p, state_param));
        let a_is_e = is_load_at(cand_a, e_store_ptr, e_store_off);
        let b_is_e = is_load_at(cand_b, e_store_ptr, e_store_off);
        let a_is_xp = is_load_at(cand_a, xp_store_ptr, xp_store_off);
        let b_is_xp = is_load_at(cand_b, xp_store_ptr, xp_store_off);

        let (xp_val, e_val) = if (a_is_e || b_is_xp) && !a_is_xp && !b_is_e {
            (cand_b, cand_a)
        } else if (b_is_e || a_is_xp) && !b_is_xp && !a_is_e {
            (cand_a, cand_b)
        } else {
            continue;
        };

        // Rebuild `(xp_val - x_inv) + e_val` right before `outer`, where all
        // three operands already dominate `outer`, with `reassoc` cleared.
        let b = LLVMCreateBuilderInContext(context);
        LLVMPositionBuilderBefore(b, outer);
        let new_sub = LLVMBuildFSub(b, xp_val, x_inv, c"dx_exact".as_ptr());
        let new_add = LLVMBuildFAdd(b, new_sub, e_val, c"err_exact".as_ptr());
        let fmf = (LLVMGetFastMathFlags(outer) & LLVMGetFastMathFlags(inner))
            & !llvm_sys::LLVMFastMathAllowReassoc;
        LLVMSetFastMathFlags(new_sub, fmf);
        LLVMSetFastMathFlags(new_add, fmf);
        LLVMDisposeBuilder(b);

        LLVMReplaceAllUsesWith(outer, new_add);
        LLVMInstructionEraseFromParent(outer);
        if LLVMGetFirstUse(inner).is_null() {
            LLVMInstructionEraseFromParent(inner);
        }
        return;
    }
}

/// Phase 2: Version `lp` into `settled` (all smoother PHIs replaced by their
/// loop-invariant fixed points) and `unsettled` (original loop).
/// Returns `(changed, pure_pointwise_header)`.
pub(super) unsafe fn version_settled_loop(
    context: LLVMContextRef,
    function: LLVMValueRef,
    lp: &SimpleLoop,
    fast_math: bool,
    error_decay_only: bool,
) -> (bool, Option<LLVMBasicBlockRef>) {
    if lp.blocks.is_empty() {
        return (false, None);
    }
    let phis = header_phis(lp.header);
    let mut candidates: HashSet<LLVMValueRef> = HashSet::new();
    let mut phi_init: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    let mut phi_back: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();

    for &phi in &phis {
        let Some(init) = phi_incoming_for(phi, lp.preheader) else {
            return (false, None);
        };
        let Some(back) = phi_incoming_for(phi, lp.latch) else {
            return (false, None);
        };
        phi_init.insert(phi, init);
        phi_back.insert(phi, back);
        if is_fp_scalar_or_vec(LLVMTypeOf(phi)) && is_defined_in_loop(back, &lp.block_set) {
            candidates.insert(phi);
        }
    }
    if candidates.is_empty() {
        return (false, None);
    }

    // For header-exiting loops (`lp.exit_from != lp.latch`, e.g. 2x-unrolled),
    // only `lp.header` is guaranteed to execute on iteration 0 before exit.
    let must_exec = if lp.exit_from == lp.latch {
        unconditional_loop_blocks(lp)
    } else {
        HashSet::from([lp.header])
    };
    loop {
        let mut to_remove = Vec::new();
        for &phi in &candidates {
            let back = phi_back[&phi];
            let mut visited = HashSet::new();
            let mut order = Vec::new();
            if !collect_step_cone(back, lp, &must_exec, &candidates, &mut visited, &mut order) {
                to_remove.push(phi);
            }
        }
        if to_remove.is_empty() {
            break;
        }
        for p in to_remove {
            candidates.remove(&p);
        }
    }
    if candidates.is_empty() {
        return (false, None);
    }

    // Exclude coupled multi-PHI linear oscillators (e.g. coupled-form sine/cosine
    // LFO `(oscS, oscC)` in `greyhole`, `flanger`, `phaser`) from `candidates` so
    // an active LFO never forces `all_settled` false and blocks co-located
    // parameter smoothers (e.g. `greyhole`'s 24 allpass delay smoothers) from
    // settling. Piecewise-constant state machines (`de.sdelay`) use `fcmp`/`select`
    // or `min`/`max` and stay eligible.
    {
        let cand_list: Vec<LLVMValueRef> = phis
            .iter()
            .copied()
            .filter(|p| candidates.contains(p))
            .collect();
        let cand_idx: HashMap<LLVMValueRef, usize> =
            cand_list.iter().enumerate().map(|(i, &p)| (p, i)).collect();
        let nc = cand_list.len();
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); nc];
        let mut arith_deps: Vec<HashSet<usize>> = vec![HashSet::new(); nc];
        let mut has_nonlinear = vec![false; nc];
        for (ci, &phi) in cand_list.iter().enumerate() {
            let mut visited = HashSet::new();
            let mut order = Vec::new();
            let _ = collect_step_cone(
                phi_back[&phi],
                lp,
                &must_exec,
                &candidates,
                &mut visited,
                &mut order,
            );
            let mut val_data: HashMap<LLVMValueRef, HashSet<usize>> = HashMap::new();
            let mut val_arith: HashMap<LLVMValueRef, HashSet<usize>> = HashMap::new();
            for (j, &cand_phi) in cand_list.iter().enumerate() {
                let mut ds = HashSet::new();
                ds.insert(j);
                val_data.insert(cand_phi, ds);
                val_arith.insert(cand_phi, HashSet::new());
            }
            for &inst in &order {
                let op = LLVMGetInstructionOpcode(inst);
                if matches!(op, LLVMOpcode::LLVMFCmp | LLVMOpcode::LLVMSelect) {
                    has_nonlinear[ci] = true;
                } else if op == LLVMOpcode::LLVMCall {
                    let name = fn_name(LLVMGetCalledValue(inst));
                    if name.starts_with("llvm.min") || name.starts_with("llvm.max") {
                        has_nonlinear[ci] = true;
                    }
                }
                let n_ops = LLVMGetNumOperands(inst) as u32;
                let lim = if op == LLVMOpcode::LLVMCall {
                    n_ops.saturating_sub(1)
                } else {
                    n_ops
                };
                for oi in 0..lim {
                    let opnd = LLVMGetOperand(inst, oi);
                    if let Some(&dep) = cand_idx.get(&opnd) {
                        if !adj[ci].contains(&dep) {
                            adj[ci].push(dep);
                        }
                    }
                }
                // Propagate dataflow & arithmetic-coupling dependencies (ignoring
                // control predicates on `fcmp` and `select` operand 0).
                if op == LLVMOpcode::LLVMFCmp {
                    val_data.insert(inst, HashSet::new());
                    val_arith.insert(inst, HashSet::new());
                } else {
                    let start_oi = if op == LLVMOpcode::LLVMSelect { 1 } else { 0 };
                    let is_arith = matches!(
                        op,
                        LLVMOpcode::LLVMFAdd
                            | LLVMOpcode::LLVMFSub
                            | LLVMOpcode::LLVMFMul
                            | LLVMOpcode::LLVMFDiv
                            | LLVMOpcode::LLVMFNeg
                    ) || (op == LLVMOpcode::LLVMCall && {
                        let name = fn_name(LLVMGetCalledValue(inst));
                        name.starts_with("llvm.fma.")
                            || name.starts_with("llvm.fmuladd.")
                            || name.starts_with("llvm.fabs.")
                    });
                    let mut d = HashSet::new();
                    let mut a = HashSet::new();
                    for oi in start_oi..lim {
                        let opnd = LLVMGetOperand(inst, oi);
                        if let Some(od) = val_data.get(&opnd) {
                            d.extend(od.iter().copied());
                        }
                        if let Some(oa) = val_arith.get(&opnd) {
                            a.extend(oa.iter().copied());
                        }
                    }
                    if is_arith {
                        a.extend(d.iter().copied());
                    }
                    val_data.insert(inst, d);
                    val_arith.insert(inst, a);
                }
            }
            if let Some(&dep) = cand_idx.get(&phi_back[&phi]) {
                if !adj[ci].contains(&dep) {
                    adj[ci].push(dep);
                }
            }
            if let Some(a) = val_arith.get(&phi_back[&phi]) {
                arith_deps[ci] = a.clone();
            }
        }
        // Compute reachability (small N <= 64) to find mutually-recursive candidate SCCs.
        let mut reach = vec![vec![false; nc]; nc];
        for (i, reach_i) in reach.iter_mut().enumerate().take(nc) {
            let mut stack = vec![i];
            reach_i[i] = true;
            while let Some(u) = stack.pop() {
                for &v in &adj[u] {
                    if !reach_i[v] {
                        reach_i[v] = true;
                        stack.push(v);
                    }
                }
            }
        }
        let mut osc_remove = Vec::new();
        for i in 0..nc {
            let scc: Vec<usize> = (0..nc).filter(|&j| reach[i][j] && reach[j][i]).collect();
            let is_coupled_osc = scc.len() >= 2
                && (scc.iter().all(|&j| !has_nonlinear[j])
                    || scc
                        .iter()
                        .any(|&u| scc.iter().any(|&v| v != u && arith_deps[u].contains(&v))));
            if is_coupled_osc
                || is_wrapping_or_linear_phasor(cand_list[i], phi_back[&cand_list[i]], lp)
            {
                osc_remove.push(cand_list[i]);
            }
        }
        if !osc_remove.is_empty() {
            for p in osc_remove {
                candidates.remove(&p);
            }
            loop {
                let mut to_remove = Vec::new();
                for &phi in &candidates {
                    let mut visited = HashSet::new();
                    let mut order = Vec::new();
                    if !collect_step_cone(
                        phi_back[&phi],
                        lp,
                        &must_exec,
                        &candidates,
                        &mut visited,
                        &mut order,
                    ) {
                        to_remove.push(phi);
                    }
                }
                if to_remove.is_empty() {
                    break;
                }
                for p in to_remove {
                    candidates.remove(&p);
                }
            }
            if candidates.is_empty() {
                return (false, None);
            }
        }
    }

    let ordered_candidates: Vec<LLVMValueRef> = phis
        .iter()
        .copied()
        .filter(|p| candidates.contains(p))
        .collect();
    if error_decay_only
        && !(fast_math
            && lp.exit_from == lp.latch
            && ordered_candidates
                .iter()
                .any(|&phi| detect_error_decay(phi, phi_back[&phi], lp).is_some()))
    {
        return (false, None);
    }
    let mut cone_set = HashSet::new();
    let mut cone_order = Vec::new();
    for &phi in &ordered_candidates {
        if !collect_step_cone(
            phi_back[&phi],
            lp,
            &must_exec,
            &candidates,
            &mut cone_set,
            &mut cone_order,
        ) {
            return (false, None);
        }
    }
    let has_external_loop_use = ordered_candidates.iter().any(|&phi| {
        [phi, phi_back[&phi]].into_iter().any(|val| {
            let mut usage = LLVMGetFirstUse(val);
            while !usage.is_null() {
                let uinst = LLVMIsAInstruction(LLVMGetUser(usage));
                if !uinst.is_null()
                    && lp.block_set.contains(&LLVMGetInstructionParent(uinst))
                    && !cone_set.contains(&uinst)
                    && !candidates.contains(&uinst)
                {
                    return true;
                }
                usage = LLVMGetNextUse(usage);
            }
            false
        })
    });
    if !has_external_loop_use || !can_wire_exit_edge(lp) {
        return (false, None);
    }

    // Repair any pre-peeled reassociated error sums in the preheader BEFORE
    // capturing `step_map` / cloning `cone_order` / emitting guards, because
    // `repair_prepeeled_error_reassoc` erases replaced preheader instructions.
    // Re-sync `phi_init` and `phi_back` afterward so no cached `LLVMValueRef`
    // can reference an erased instruction when sibling PHIs share `outer`.
    if fast_math && lp.exit_from == lp.latch {
        for &phi in &ordered_candidates {
            if let (Some(init), Some(back)) = (
                phi_incoming_for(phi, lp.preheader),
                phi_incoming_for(phi, lp.latch),
            ) {
                if let Some((_poles, anchors, _chain_vals)) = detect_error_decay(phi, back, lp) {
                    repair_prepeeled_error_reassoc(
                        context, function, phi, back, init, &anchors, lp,
                    );
                }
            }
        }
        for &phi in &phis {
            if let Some(init) = phi_incoming_for(phi, lp.preheader) {
                phi_init.insert(phi, init);
            }
            if let Some(back) = phi_incoming_for(phi, lp.latch) {
                phi_back.insert(phi, back);
            }
        }
    }

    let guard_bb = LLVMInsertBasicBlockInContext(context, lp.header, c"settled.guard".as_ptr());
    redirect_terminator_target(lp.preheader, lp.header, guard_bb);
    let gb = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderAtEnd(gb, guard_bb);

    let mut step_map: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    for &phi in &ordered_candidates {
        step_map.insert(phi, phi_init[&phi]);
    }
    for &inst in &cone_order {
        let cloned = super::super::llvm_ir_utils::clone_speculative_inst_without_poison_flags(
            gb, inst, &step_map,
        );
        step_map.insert(inst, cloned);
    }

    let i1_ty = LLVMInt1TypeInContext(context);
    let i32_ty = LLVMInt32TypeInContext(context);
    let mut all_settled = LLVMConstInt(i1_ty, 1, 0);
    let mut settled_vals: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();

    let mut exit_overrides: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();

    for &phi in &ordered_candidates {
        let init = phi_init[&phi];
        let back = phi_back[&phi];
        let step = step_map.get(&back).copied().unwrap_or(back);
        let eq_fixed = build_bit_eq(context, gb, step, init);
        if fast_math && lp.exit_from == lp.latch {
            if let Some((poles, anchors, chain_vals)) = detect_error_decay(phi, back, lp) {
                let ty = LLVMTypeOf(phi);
                let zero = splat_fp_const(ty, 0.0);
                let one = splat_fp_const(ty, 1.0);
                // Require `|init| <= 0.5 ULP(1.0)` in addition to anchor absorption so
                // huge anchors (e.g. `1e30`) or tiny nonzero scales (e.g. `1e-30`)
                // cannot snap a macroscopically large error state to `0.0`.
                let one_plus_init = LLVMBuildFAdd(gb, one, init, c"uadd".as_ptr());
                let mut zero_eff = reduce_i1_and(
                    context,
                    gb,
                    LLVMBuildFCmp(
                        gb,
                        LLVMRealPredicate::LLVMRealOEQ,
                        one_plus_init,
                        one,
                        c"ueq".as_ptr(),
                    ),
                );
                for pole in poles {
                    let ge0 = reduce_i1_and(
                        context,
                        gb,
                        LLVMBuildFCmp(
                            gb,
                            LLVMRealPredicate::LLVMRealOGE,
                            pole,
                            zero,
                            c"pge0".as_ptr(),
                        ),
                    );
                    let lt1 = reduce_i1_and(
                        context,
                        gb,
                        LLVMBuildFCmp(
                            gb,
                            LLVMRealPredicate::LLVMRealOLT,
                            pole,
                            one,
                            c"plt1".as_ptr(),
                        ),
                    );
                    let pdec = LLVMBuildAnd(gb, ge0, lt1, c"pdec".as_ptr());
                    zero_eff = LLVMBuildAnd(gb, zero_eff, pdec, c"zeffp".as_ptr());
                }
                for anchor in anchors {
                    let err_val = match anchor.lane {
                        Some(idx) => LLVMBuildExtractElement(
                            gb,
                            init,
                            LLVMConstInt(i32_ty, u64::from(idx), 0),
                            c"elan".as_ptr(),
                        ),
                        None => init,
                    };
                    let delta = match anchor.scale {
                        Some(c) => {
                            let scale_zero = splat_fp_const(LLVMTypeOf(c), 0.0);
                            let scale_nz = reduce_i1_and(
                                context,
                                gb,
                                LLVMBuildFCmp(
                                    gb,
                                    LLVMRealPredicate::LLVMRealONE,
                                    c,
                                    scale_zero,
                                    c"scnz".as_ptr(),
                                ),
                            );
                            zero_eff = LLVMBuildAnd(gb, zero_eff, scale_nz, c"zeffs".as_ptr());
                            LLVMBuildFMul(gb, c, err_val, c"sc".as_ptr())
                        }
                        None => err_val,
                    };
                    let base_ty = LLVMTypeOf(anchor.base);
                    let base_zero = splat_fp_const(base_ty, 0.0);
                    let x_diff = LLVMBuildFSub(gb, anchor.base, anchor.base, c"xfin".as_ptr());
                    let x_finite = reduce_i1_and(
                        context,
                        gb,
                        LLVMBuildFCmp(
                            gb,
                            LLVMRealPredicate::LLVMRealOEQ,
                            x_diff,
                            base_zero,
                            c"isfin".as_ptr(),
                        ),
                    );
                    let combined = if anchor.is_sub {
                        LLVMBuildFSub(gb, anchor.base, delta, c"xme".as_ptr())
                    } else {
                        LLVMBuildFAdd(gb, anchor.base, delta, c"xpe".as_ptr())
                    };
                    let same = reduce_i1_and(
                        context,
                        gb,
                        LLVMBuildFCmp(
                            gb,
                            LLVMRealPredicate::LLVMRealOEQ,
                            combined,
                            anchor.base,
                            c"xeq".as_ptr(),
                        ),
                    );
                    let tok = LLVMBuildAnd(gb, x_finite, same, c"tok".as_ptr());
                    zero_eff = LLVMBuildAnd(gb, zero_eff, tok, c"zeff".as_ptr());
                }
                let phi_ok = LLVMBuildOr(gb, eq_fixed, zero_eff, c"sok".as_ptr());
                all_settled = LLVMBuildAnd(gb, all_settled, phi_ok, c"alls".as_ptr());
                let sval = LLVMBuildSelect(gb, zero_eff, zero, init, c"sval".as_ptr());
                settled_vals.insert(phi, sval);
                for v in chain_vals {
                    exit_overrides.insert(v, sval);
                }
                continue;
            }
        }
        all_settled = LLVMBuildAnd(gb, all_settled, eq_fixed, c"alls".as_ptr());
        settled_vals.insert(phi, init);
        exit_overrides.insert(phi, init);
        exit_overrides.insert(back, init);
    }

    let settled_header = clone_versioned_loop(
        context,
        lp,
        guard_bb,
        gb,
        all_settled,
        "settled",
        &phis,
        &phi_init,
        &phi_back,
        &settled_vals,
        &exit_overrides,
    );
    let remaining_phis = phis
        .iter()
        .filter(|p| !settled_vals.contains_key(p))
        .count();
    let pure_pointwise_header = if remaining_phis == 1 && lp.blocks.len() == 1 {
        Some(settled_header)
    } else {
        None
    };
    LLVMDisposeBuilder(gb);
    (true, pure_pointwise_header)
}

/// Returns `true` if `back` updates `phi` purely by a loop-invariant additive
/// shift (optionally wrapped modulo a loop-invariant period via `fsub`/`fadd`,
/// `frem`, `llvm.floor`, or `select` where both arms stay shifted).
///
/// Such single-variable floating-point wrapping/unbounded phasors (scalar or
/// vector, e.g. `phase = (phase + inc) % P`, `if p >= P { p -= P }`) never
/// converge to a fixed point while running and must not trigger settled-loop
/// versioning. Genuine smoothers (exponential decay `x + (t - x) * k` or
/// clamped linear ramps `select(x + s >= t, t, x + s)`) return `false`.
unsafe fn is_wrapping_or_linear_phasor(
    phi: LLVMValueRef,
    back: LLVMValueRef,
    lp: &SimpleLoop,
) -> bool {
    match_affine_wrap_expr(back, phi, lp, 0) == Some(true)
}

unsafe fn match_affine_wrap_expr(
    val: LLVMValueRef,
    phi: LLVMValueRef,
    lp: &SimpleLoop,
    depth: usize,
) -> Option<bool> {
    if depth > 16 {
        return None;
    }
    if val == phi {
        return Some(false);
    }
    let inst = LLVMIsAInstruction(val);
    if inst.is_null() || !lp.block_set.contains(&LLVMGetInstructionParent(inst)) {
        return None;
    }
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMFAdd => {
            let a = LLVMGetOperand(inst, 0);
            let b = LLVMGetOperand(inst, 1);
            if !is_defined_in_loop(b, &lp.block_set) {
                match_affine_wrap_expr(a, phi, lp, depth + 1).map(|_| true)
            } else if !is_defined_in_loop(a, &lp.block_set) {
                match_affine_wrap_expr(b, phi, lp, depth + 1).map(|_| true)
            } else {
                None
            }
        }
        LLVMOpcode::LLVMFSub => {
            let a = LLVMGetOperand(inst, 0);
            let b = LLVMGetOperand(inst, 1);
            if !is_defined_in_loop(b, &lp.block_set) || is_floor_wrap_term(b, lp) {
                match_affine_wrap_expr(a, phi, lp, depth + 1).map(|_| true)
            } else {
                None
            }
        }
        LLVMOpcode::LLVMFRem => {
            let a = LLVMGetOperand(inst, 0);
            let b = LLVMGetOperand(inst, 1);
            if !is_defined_in_loop(b, &lp.block_set) {
                match_affine_wrap_expr(a, phi, lp, depth + 1).map(|_| true)
            } else {
                None
            }
        }
        LLVMOpcode::LLVMSelect => {
            let t = LLVMGetOperand(inst, 1);
            let f = LLVMGetOperand(inst, 2);
            if match_affine_wrap_expr(t, phi, lp, depth + 1) == Some(true)
                && match_affine_wrap_expr(f, phi, lp, depth + 1) == Some(true)
            {
                Some(true)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Returns `true` if `lp` has a loop-invariant-assigned header PHI (`init != back`
/// with loop-invariant `back`) that controls an internal conditional branch inside `lp`
/// (e.g. a one-shot startup flag `if !started: ...; started = true` inside a large
/// multi-block reverb loop like `bubble`). Peeling iteration 0 folds that branch to a
/// constant without duplicating the loop body.
pub(super) unsafe fn inv_phi_controls_loop_branch(lp: &SimpleLoop) -> bool {
    if lp.blocks.len() < 2 {
        return false;
    }
    let mut inv_phis: HashSet<LLVMValueRef> = HashSet::new();
    for phi in header_phis(lp.header) {
        let Some(init) = phi_incoming_for(phi, lp.preheader) else {
            continue;
        };
        let Some(back) = phi_incoming_for(phi, lp.latch) else {
            continue;
        };
        if init != back && !is_defined_in_loop(back, &lp.block_set) {
            inv_phis.insert(phi);
        }
    }
    if inv_phis.is_empty() {
        return false;
    }
    for &bb in &lp.blocks {
        let term = LLVMGetBasicBlockTerminator(bb);
        if term.is_null()
            || LLVMGetInstructionOpcode(term) != LLVMOpcode::LLVMBr
            || LLVMGetNumSuccessors(term) != 2
        {
            continue;
        }
        let s0 = LLVMGetSuccessor(term, 0);
        let s1 = LLVMGetSuccessor(term, 1);
        if !lp.block_set.contains(&s0) || !lp.block_set.contains(&s1) {
            continue;
        }
        let cond = LLVMGetOperand(term, 0);
        if inv_phis.contains(&cond) {
            return true;
        }
        let cinst = LLVMIsAInstruction(cond);
        if !cinst.is_null()
            && lp.block_set.contains(&LLVMGetInstructionParent(cinst))
            && matches!(
                LLVMGetInstructionOpcode(cinst),
                LLVMOpcode::LLVMICmp | LLVMOpcode::LLVMFCmp | LLVMOpcode::LLVMXor
            )
            && (0..LLVMGetNumOperands(cinst) as u32)
                .any(|oi| inv_phis.contains(&LLVMGetOperand(cinst, oi)))
        {
            return true;
        }
    }
    false
}

unsafe fn block_has_expensive_bypass_call(bb: LLVMBasicBlockRef) -> bool {
    let mut inst = LLVMGetFirstInstruction(bb);
    while !inst.is_null() {
        if LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMCall {
            let name = fn_name(LLVMGetCalledValue(inst));
            if matches!(
                name.as_str(),
                "tanhf"
                    | "tanh"
                    | "sinf"
                    | "sin"
                    | "cosf"
                    | "cos"
                    | "tanf"
                    | "tan"
                    | "expf"
                    | "exp"
                    | "exp2f"
                    | "exp2"
                    | "logf"
                    | "log"
                    | "log2f"
                    | "log2"
                    | "log10f"
                    | "log10"
                    | "powf"
                    | "pow"
                    | "atanf"
                    | "atan"
                    | "atan2f"
                    | "atan2"
            ) || name.starts_with("__onda_fast_")
                || name.starts_with("__onda_exact_")
                || name.starts_with("Sleef_")
            {
                return true;
            }
        }
        inst = LLVMGetNextInstruction(inst);
    }
    false
}

/// Specializes a multi-block innermost loop whose internal branches are all
/// loop-invariant diamonds guarding expensive math calls (e.g. `if sh != 0.0: tanh(...)`
/// and `if !phase_settled: cos/sin(...)` in `autopan`). Emits ONE preheader guard
/// checking that every invariant guard takes its bypass arm, cloning a single-block
/// branchless fast path without triggering $2^k$ unswitch code bloat.
pub(super) unsafe fn specialize_invariant_bypass_loop(
    context: LLVMContextRef,
    lp: &SimpleLoop,
) -> Option<LLVMBasicBlockRef> {
    if lp.blocks.len() < 2
        || lp.blocks.len() > 16
        || lp.exit_from != lp.latch
        || loop_instruction_count(lp) > 240
        || !can_wire_exit_edge(lp)
    {
        return None;
    }
    let pre_term = LLVMGetBasicBlockTerminator(lp.preheader);
    if pre_term.is_null()
        || LLVMGetInstructionOpcode(pre_term) != LLVMOpcode::LLVMBr
        || LLVMGetNumSuccessors(pre_term) != 1
    {
        return None;
    }

    // For header-exiting loops (`lp.exit_from != lp.latch`, e.g. 2x-unrolled),
    // only `lp.header` is guaranteed to execute on iteration 0 before exit.
    let must_exec = if lp.exit_from == lp.latch {
        unconditional_loop_blocks(lp)
    } else {
        HashSet::from([lp.header])
    };
    let mut desired_order: Vec<(LLVMValueRef, bool)> = Vec::new();
    let mut desired_map: HashMap<LLVMValueRef, bool> = HashMap::new();
    let mut skipped_arms: HashSet<LLVMBasicBlockRef> = HashSet::new();
    for &bb in &lp.blocks {
        let term = LLVMGetBasicBlockTerminator(bb);
        if term.is_null() || LLVMGetInstructionOpcode(term) != LLVMOpcode::LLVMBr {
            // Reject `switch` / non-branch terminators so conditionally-reachable
            // diamonds cannot have conditionally-poison predicates hoisted.
            return None;
        }
        if LLVMGetNumSuccessors(term) != 2 {
            continue;
        }
        let t_bb = LLVMGetSuccessor(term, 0);
        let f_bb = LLVMGetSuccessor(term, 1);
        if !lp.block_set.contains(&t_bb) || !lp.block_set.contains(&f_bb) {
            // Loop exit branch.
            continue;
        }
        if t_bb == f_bb {
            continue;
        }
        // Only hoist conditions from blocks guaranteed to execute unconditionally
        // on every loop iteration; hoisting a conditionally-reachable `cond` into
        // `unsw.guard` could branch on `poison`.
        if !must_exec.contains(&bb) {
            return None;
        }
        let cond = LLVMGetOperand(term, 0);
        if is_defined_in_loop(cond, &lp.block_set) {
            return None;
        }
        let is_single_arm_to = |arm: LLVMBasicBlockRef, merge: LLVMBasicBlockRef| -> bool {
            let at = LLVMGetBasicBlockTerminator(arm);
            !at.is_null()
                && LLVMGetInstructionOpcode(at) == LLVMOpcode::LLVMBr
                && LLVMGetNumSuccessors(at) == 1
                && LLVMGetSuccessor(at, 0) == merge
                && block_has_expensive_bypass_call(arm)
        };
        let want_true = if is_single_arm_to(t_bb, f_bb) {
            skipped_arms.insert(t_bb);
            false
        } else if is_single_arm_to(f_bb, t_bb) {
            skipped_arms.insert(f_bb);
            true
        } else {
            return None;
        };
        if let Some(&prev) = desired_map.get(&cond) {
            if prev != want_true {
                return None;
            }
        } else {
            desired_map.insert(cond, want_true);
            desired_order.push((cond, want_true));
        }
    }
    if desired_order.is_empty() || desired_order.len() > 4 || skipped_arms.is_empty() {
        return None;
    }

    let phis = header_phis(lp.header);
    let mut phi_init = HashMap::with_capacity(phis.len());
    let mut phi_back = HashMap::with_capacity(phis.len());
    for &p in &phis {
        phi_init.insert(p, phi_incoming_for(p, lp.preheader)?);
        phi_back.insert(p, phi_incoming_for(p, lp.latch)?);
    }

    let guard_bb = LLVMInsertBasicBlockInContext(context, lp.header, c"unsw.guard".as_ptr());
    redirect_terminator_target(lp.preheader, lp.header, guard_bb);
    let gb = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderAtEnd(gb, guard_bb);
    let i1_ty = LLVMInt1TypeInContext(context);
    let mut all_cheap: Option<LLVMValueRef> = None;
    let mut fixed_conds: HashMap<LLVMValueRef, LLVMValueRef> =
        HashMap::with_capacity(desired_order.len());
    for &(cond, want_true) in &desired_order {
        let term = if want_true {
            cond
        } else {
            LLVMBuildNot(gb, cond, c"unsw.not".as_ptr())
        };
        all_cheap = Some(match all_cheap {
            None => term,
            Some(acc) => LLVMBuildAnd(gb, acc, term, c"unsw.and".as_ptr()),
        });
        fixed_conds.insert(cond, LLVMConstInt(i1_ty, u64::from(want_true), 0));
    }
    let guard_cond = all_cheap?;
    let empty_overrides = HashMap::new();
    let new_header = clone_versioned_loop(
        context,
        lp,
        guard_bb,
        gb,
        guard_cond,
        "unsw",
        &phis,
        &phi_init,
        &phi_back,
        &fixed_conds,
        &empty_overrides,
    );
    LLVMDisposeBuilder(gb);
    Some(new_header)
}

unsafe fn is_floor_wrap_term(val: LLVMValueRef, lp: &SimpleLoop) -> bool {
    let inst = LLVMIsAInstruction(val);
    if inst.is_null() || !lp.block_set.contains(&LLVMGetInstructionParent(inst)) {
        return false;
    }
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMCall => fn_name(LLVMGetCalledValue(inst)).starts_with("llvm.floor."),
        LLVMOpcode::LLVMFMul => {
            let a = LLVMGetOperand(inst, 0);
            let b = LLVMGetOperand(inst, 1);
            (!is_defined_in_loop(b, &lp.block_set) && is_floor_wrap_term(a, lp))
                || (!is_defined_in_loop(a, &lp.block_set) && is_floor_wrap_term(b, lp))
        }
        _ => false,
    }
}
