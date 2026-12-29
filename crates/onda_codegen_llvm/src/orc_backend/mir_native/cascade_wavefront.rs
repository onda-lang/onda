//! Serial-cascade SLP cleanup and automatic wavefront SIMD vectorization for
//! cascaded IIR filters.
//!
//! 1. `break_serial_cascade_slp`: LLVM's SLP vectorizer sometimes packs the state
//!    arrays of a serial IIR filter cascade (e.g. `peq10`'s `z1[0..7]`/`z2[0..7]`)
//!    into `<W x float>` vectors. Because lane `k` of the cascade depends on lane
//!    `k - 1`, packing all `W` lanes into one vector PHI creates a false cross-stage
//!    cycle (`stage 0 -> ... -> stage W-1 -> vector state -> stage 0`), serializing
//!    what the CPU's out-of-order engine could otherwise pipeline across samples.
//!    Scalarizing such serial-cascade vector PHIs restores exact scalar stages
//!    (bit-identical in strict IEEE-754 mode).
//!
//! 2. `wavefront_vectorize_cascades`: Recognizes any homogeneous feed-forward
//!    sub-cascade of `W` (`8` or `4`) identical-shape pure-FP stateful IIR stages
//!    inside a single-block sample loop (e.g. `biquad8`, `peq10`) and rewrites it
//!    into bit-exact diagonal/wavefront `<W x T>` SIMD:
//!    - `W - 1` masked prologue steps ramp stages `0 .. W - 2` up while keeping
//!      inactive lanes at their exact initial state;
//!    - The unmasked steady-state loop runs all `W` stages simultaneously in one
//!      `<W x T>` SIMD step per sample (feeding any non-wavefront tail stages inline);
//!    - `W - 1` masked epilogue steps drain the remaining outputs while preserving
//!      each stage's exact final state at sample `N - 1`.
//!    - Strict IEEE-754 rounding and fast-math flags are preserved identically.
use std::collections::{HashMap, HashSet, VecDeque};

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target_machine::{LLVMCodeGenOptLevel, LLVMTargetMachineRef};
use llvm_sys::{LLVMIntPredicate, LLVMOpcode, LLVMTypeKind};

use super::inline_math::mark_likely_branch;
use super::llvm_ir_utils::{
    is_process_function, is_scalar_fp_ty, run_function_passes, single_inst_user,
};
use super::loop_distribute::{
    match_canonical_iv, tarjan_scc, AudioAliasGuardPlan, CanonicalLatchKind,
};
use super::settled_loop::{
    can_wire_exit_edge, find_innermost_loops, fn_name, header_phis, is_defined_in_loop,
    is_pure_math_callee_name, is_volatile_or_atomic, phi_incoming_for, redirect_terminator_target,
    replace_phi_incoming_edge, scalar_or_vec_byte_size, SimpleLoop,
};
use super::target_tuning::TargetTuning;
use crate::MirCodegenError;

unsafe fn is_fma_intrinsic_name(name: &str) -> bool {
    name.starts_with("llvm.fma.") || name.starts_with("llvm.fmuladd.")
}

unsafe fn fma_scalar_name(name: &str, elem_ty: LLVMTypeRef) -> Option<&'static str> {
    let suffix = match LLVMGetTypeKind(elem_ty) {
        LLVMTypeKind::LLVMFloatTypeKind => "f32",
        LLVMTypeKind::LLVMDoubleTypeKind => "f64",
        _ => return None,
    };
    if name.starts_with("llvm.fma.") {
        Some(if suffix == "f32" {
            "llvm.fma.f32"
        } else {
            "llvm.fma.f64"
        })
    } else if name.starts_with("llvm.fmuladd.") {
        Some(if suffix == "f32" {
            "llvm.fmuladd.f32"
        } else {
            "llvm.fmuladd.f64"
        })
    } else {
        None
    }
}

unsafe fn fma_vec_name(name: &str, vec_ty: LLVMTypeRef) -> Option<String> {
    let w = LLVMGetVectorSize(vec_ty);
    let elem_ty = LLVMGetElementType(vec_ty);
    let suffix = match LLVMGetTypeKind(elem_ty) {
        LLVMTypeKind::LLVMFloatTypeKind => "f32",
        LLVMTypeKind::LLVMDoubleTypeKind => "f64",
        _ => return None,
    };
    if name.starts_with("llvm.fma.") {
        Some(format!("llvm.fma.v{w}{suffix}"))
    } else if name.starts_with("llvm.fmuladd.") {
        Some(format!("llvm.fmuladd.v{w}{suffix}"))
    } else {
        None
    }
}

unsafe fn get_or_declare_ternary_intrinsic(
    module: LLVMModuleRef,
    name: &str,
    ty: LLVMTypeRef,
) -> Option<(LLVMValueRef, LLVMTypeRef)> {
    let c_name = std::ffi::CString::new(name).ok()?;
    let mut params = [ty, ty, ty];
    let fn_ty = LLVMFunctionType(ty, params.as_mut_ptr(), 3, 0);
    let mut f = LLVMGetNamedFunction(module, c_name.as_ptr());
    if f.is_null() {
        f = LLVMAddFunction(module, c_name.as_ptr(), fn_ty);
    }
    Some((f, fn_ty))
}

unsafe fn is_pure_fp_stage_op(inst: LLVMValueRef) -> bool {
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMFAdd
        | LLVMOpcode::LLVMFSub
        | LLVMOpcode::LLVMFMul
        | LLVMOpcode::LLVMFNeg => true,
        LLVMOpcode::LLVMCall => is_fma_intrinsic_name(&fn_name(LLVMGetCalledValue(inst))),
        _ => false,
    }
}

unsafe fn const_lane_index(v: LLVMValueRef, width: u32) -> Option<usize> {
    if LLVMIsAConstantInt(v).is_null() {
        return None;
    }
    let idx = LLVMConstIntGetZExtValue(v);
    if idx < u64::from(width) {
        Some(idx as usize)
    } else {
        None
    }
}

unsafe fn is_fp_vec_of(ty: LLVMTypeRef, elem_ty: LLVMTypeRef) -> Option<u32> {
    if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMVectorTypeKind && LLVMGetElementType(ty) == elem_ty
    {
        let width = LLVMGetVectorSize(ty);
        if (2..=16).contains(&width) {
            return Some(width);
        }
    }
    None
}

unsafe fn is_scalarizable_vec_op(inst: LLVMValueRef, elem_ty: LLVMTypeRef) -> bool {
    let Some(width) = is_fp_vec_of(LLVMTypeOf(inst), elem_ty) else {
        return false;
    };
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMPHI
        | LLVMOpcode::LLVMFAdd
        | LLVMOpcode::LLVMFSub
        | LLVMOpcode::LLVMFMul
        | LLVMOpcode::LLVMFNeg => true,
        LLVMOpcode::LLVMInsertElement => const_lane_index(LLVMGetOperand(inst, 2), width).is_some(),
        LLVMOpcode::LLVMShuffleVector => {
            let ty0 = LLVMTypeOf(LLVMGetOperand(inst, 0));
            let ty1 = LLVMTypeOf(LLVMGetOperand(inst, 1));
            LLVMGetTypeKind(ty0) == LLVMTypeKind::LLVMVectorTypeKind
                && LLVMGetElementType(ty0) == elem_ty
                && ty0 == ty1
                && LLVMGetNumMaskElements(inst) == width
        }
        LLVMOpcode::LLVMCall => is_fma_intrinsic_name(&fn_name(LLVMGetCalledValue(inst))),
        _ => false,
    }
}

/// Reconstruct the per-lane scalar inputs feeding an `insertelement`/`shufflevector`
/// vector expression in `bb`.
unsafe fn trace_vec_lanes(
    v: LLVMValueRef,
    bb: LLVMBasicBlockRef,
    width: usize,
    depth: u8,
) -> Vec<Option<LLVMValueRef>> {
    let mut out = vec![None; width];
    if depth == 0 {
        return out;
    }
    let inst = LLVMIsAInstruction(v);
    if inst.is_null() || LLVMGetInstructionParent(inst) != bb {
        return out;
    }
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMInsertElement => {
            out = trace_vec_lanes(LLVMGetOperand(inst, 0), bb, width, depth - 1);
            if let Some(lane) = const_lane_index(LLVMGetOperand(inst, 2), width as u32) {
                out[lane] = Some(LLVMGetOperand(inst, 1));
            }
        }
        LLVMOpcode::LLVMShuffleVector => {
            let op0 = LLVMGetOperand(inst, 0);
            let op1 = LLVMGetOperand(inst, 1);
            if LLVMGetTypeKind(LLVMTypeOf(inst)) != LLVMTypeKind::LLVMVectorTypeKind
                || LLVMGetTypeKind(LLVMTypeOf(op0)) != LLVMTypeKind::LLVMVectorTypeKind
            {
                return out;
            }
            let op_w = LLVMGetVectorSize(LLVMTypeOf(op0)) as usize;
            let a = trace_vec_lanes(op0, bb, op_w, depth - 1);
            let b = trace_vec_lanes(op1, bb, op_w, depth - 1);
            let poison_elem = LLVMGetUndefMaskElem();
            for (i, slot) in out.iter_mut().enumerate() {
                let m = LLVMGetMaskValue(inst, i as u32);
                if m == poison_elem || m < 0 {
                    *slot = None;
                } else {
                    let mu = m as usize;
                    if mu < op_w {
                        *slot = a[mu];
                    } else if mu < 2 * op_w {
                        *slot = b[mu - op_w];
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// Part 1: Detect and scalarize SLP-packed vector PHIs whose backedges gather a
/// serial cross-lane cascade (`lane j -> lane k` for `j < k`).
unsafe fn break_serial_cascade_slp(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    lp: &SimpleLoop,
) -> bool {
    if lp.blocks.len() != 1 || lp.header != lp.latch || lp.exit_from != lp.latch {
        return false;
    }
    let bb = lp.header;
    let phis = header_phis(bb);
    let mut seed_phis: Vec<LLVMValueRef> = Vec::new();

    for &vphi in &phis {
        let vty = LLVMTypeOf(vphi);
        if LLVMGetTypeKind(vty) != LLVMTypeKind::LLVMVectorTypeKind {
            continue;
        }
        let width = LLVMGetVectorSize(vty);
        if !(2..=16).contains(&width) || !is_scalar_fp_ty(LLVMGetElementType(vty)) {
            continue;
        }
        let Some(back) = phi_incoming_for(vphi, bb) else {
            continue;
        };
        let w = width as usize;
        let elem_ty = LLVMGetElementType(vty);

        // Propagate per-lane provenance bitmasks (`bit j` = lane `j` of `vphi`)
        // through same-element FP vector ops in `bb` so SLP-packed state PHIs
        // that only feed scalar code via derived vectors (e.g. DF2T `s2` ->
        // vector `fadd` -> `extractelement` -> scalar `s1` PHI) are detected.
        let mut vec_masks: HashMap<LLVMValueRef, Vec<u16>> = HashMap::new();
        let init_masks: Vec<u16> = (0..w).map(|j| 1u16 << j).collect();
        vec_masks.insert(vphi, init_masks);
        let mut vq: VecDeque<LLVMValueRef> = VecDeque::new();
        vq.push_back(vphi);
        while let Some(cur_v) = vq.pop_front() {
            let cur_masks = vec_masks[&cur_v].clone();
            let cur_w = cur_masks.len();
            let mut u = LLVMGetFirstUse(cur_v);
            while !u.is_null() {
                let ui = LLVMIsAInstruction(LLVMGetUser(u));
                if !ui.is_null() && LLVMGetInstructionParent(ui) == bb {
                    let uop = LLVMGetInstructionOpcode(ui);
                    if uop != LLVMOpcode::LLVMPHI {
                        if let Some(uw_u32) = is_fp_vec_of(LLVMTypeOf(ui), elem_ty) {
                            let uw = uw_u32 as usize;
                            let mut delta = vec![0u16; uw];
                            match uop {
                                LLVMOpcode::LLVMFAdd
                                | LLVMOpcode::LLVMFSub
                                | LLVMOpcode::LLVMFMul
                                | LLVMOpcode::LLVMFNeg
                                | LLVMOpcode::LLVMCall
                                    if uw == cur_w
                                        && (uop != LLVMOpcode::LLVMCall
                                            || is_fma_intrinsic_name(&fn_name(
                                                LLVMGetCalledValue(ui),
                                            ))) =>
                                {
                                    delta.copy_from_slice(&cur_masks);
                                }
                                LLVMOpcode::LLVMShuffleVector => {
                                    let op0 = LLVMGetOperand(ui, 0);
                                    let op1 = LLVMGetOperand(ui, 1);
                                    let op_w = LLVMGetVectorSize(LLVMTypeOf(op0)) as usize;
                                    let poison_elem = LLVMGetUndefMaskElem();
                                    for (o, slot) in delta.iter_mut().enumerate() {
                                        let m = LLVMGetMaskValue(ui, o as u32);
                                        if m == poison_elem || m < 0 {
                                            continue;
                                        }
                                        let mu = m as usize;
                                        if mu < op_w && op0 == cur_v && mu < cur_w {
                                            *slot |= cur_masks[mu];
                                        } else if mu >= op_w
                                            && mu < 2 * op_w
                                            && op1 == cur_v
                                            && (mu - op_w) < cur_w
                                        {
                                            *slot |= cur_masks[mu - op_w];
                                        }
                                    }
                                }
                                _ => {}
                            }
                            if delta.iter().any(|&b| b != 0) {
                                let entry = vec_masks.entry(ui).or_insert_with(|| vec![0u16; uw]);
                                let mut grew = false;
                                for (dst, src) in entry.iter_mut().zip(delta.iter()) {
                                    let merged = *dst | *src;
                                    if merged != *dst {
                                        *dst = merged;
                                        grew = true;
                                    }
                                }
                                if grew {
                                    vq.push_back(ui);
                                }
                            }
                        }
                    }
                }
                u = LLVMGetNextUse(u);
            }
        }

        // Forward reachability from each extracted lane `j` of `vphi` (direct or
        // through derived vectors) over scalar instructions and scalar loop PHIs in `bb`.
        let mut reach: Vec<HashSet<LLVMValueRef>> = vec![HashSet::new(); w];
        let mut sq: Vec<VecDeque<LLVMValueRef>> = (0..w).map(|_| VecDeque::new()).collect();
        for (&vval, masks) in &vec_masks {
            let vw = masks.len() as u32;
            let mut u = LLVMGetFirstUse(vval);
            while !u.is_null() {
                let ui = LLVMIsAInstruction(LLVMGetUser(u));
                if !ui.is_null()
                    && LLVMGetInstructionParent(ui) == bb
                    && LLVMGetInstructionOpcode(ui) == LLVMOpcode::LLVMExtractElement
                    && LLVMGetOperand(ui, 0) == vval
                {
                    if let Some(lane) = const_lane_index(LLVMGetOperand(ui, 1), vw) {
                        let bm = masks[lane];
                        for j in 0..w {
                            if (bm & (1u16 << j)) != 0 && reach[j].insert(ui) {
                                sq[j].push_back(ui);
                            }
                        }
                    }
                }
                u = LLVMGetNextUse(u);
            }
        }
        for j in 0..w {
            while let Some(cur) = sq[j].pop_front() {
                let mut cu = LLVMGetFirstUse(cur);
                while !cu.is_null() {
                    let cui = LLVMIsAInstruction(LLVMGetUser(cu));
                    if !cui.is_null() && LLVMGetInstructionParent(cui) == bb {
                        let cop = LLVMGetInstructionOpcode(cui);
                        let is_vec =
                            LLVMGetTypeKind(LLVMTypeOf(cui)) == LLVMTypeKind::LLVMVectorTypeKind;
                        if !is_vec {
                            let is_scalar_phi_backedge = cop == LLVMOpcode::LLVMPHI
                                && phi_incoming_for(cui, bb) == Some(cur);
                            let is_scalar_op = cop != LLVMOpcode::LLVMPHI;
                            if (is_scalar_op || is_scalar_phi_backedge) && reach[j].insert(cui) {
                                sq[j].push_back(cui);
                            }
                        } else if cop != LLVMOpcode::LLVMPHI
                            && is_scalarizable_vec_op(cui, elem_ty)
                            && reach[j].insert(cui)
                        {
                            // Propagate reachability through intermediate small FP vector SLP
                            // islands (`insertelement -> fmul -> extractelement`) so they never
                            // hide cross-lane serial feedback dependences.
                            sq[j].push_back(cui);
                        }
                    }
                    cu = LLVMGetNextUse(cu);
                }
            }
        }

        if reach.iter().filter(|r| !r.is_empty()).count() < 2 {
            continue;
        }

        // Walk backward from `back` over `<W x T>` ops in `bb` to find `insertelement`
        // roots and check if lane `k` depends on an earlier lane `j < k`.
        let mut visited: HashSet<LLVMValueRef> = HashSet::new();
        let mut work: VecDeque<LLVMValueRef> = VecDeque::new();
        work.push_back(back);
        visited.insert(back);
        let mut cross_lanes = 0usize;
        while let Some(val) = work.pop_front() {
            let inst = LLVMIsAInstruction(val);
            if inst.is_null() || LLVMGetInstructionParent(inst) != bb {
                continue;
            }
            let op = LLVMGetInstructionOpcode(inst);
            if op == LLVMOpcode::LLVMInsertElement {
                let ity = LLVMTypeOf(inst);
                if LLVMGetTypeKind(ity) != LLVMTypeKind::LLVMVectorTypeKind {
                    continue;
                }
                let iw = LLVMGetVectorSize(ity) as usize;
                let lanes = trace_vec_lanes(inst, bb, iw, 24);
                let mut pairs = 0usize;
                for (k, lane_val) in lanes.iter().enumerate() {
                    if let Some(lv) = lane_val {
                        if (0..w).any(|j| j != k && reach[j].contains(lv)) {
                            pairs += 1;
                        }
                    }
                }
                if pairs > cross_lanes {
                    cross_lanes = pairs;
                }
                continue;
            }
            if op == LLVMOpcode::LLVMPHI {
                continue;
            }
            let ity = LLVMTypeOf(inst);
            if LLVMGetTypeKind(ity) == LLVMTypeKind::LLVMVectorTypeKind
                && LLVMGetElementType(ity) == LLVMGetElementType(vty)
            {
                let n_ops = LLVMGetNumOperands(inst) as u32;
                let lim = if op == LLVMOpcode::LLVMCall {
                    n_ops.saturating_sub(1)
                } else {
                    n_ops
                };
                for oi in 0..lim {
                    let opnd = LLVMGetOperand(inst, oi);
                    if visited.insert(opnd) {
                        work.push_back(opnd);
                    }
                }
            }
        }

        let needed = if w == 2 { 1 } else { 2 };
        if cross_lanes >= needed {
            seed_phis.push(vphi);
        }
    }

    if seed_phis.is_empty() {
        return false;
    }

    let mut changed = false;
    let mut processed_phis: HashSet<LLVMValueRef> = HashSet::new();
    let i32_ty = LLVMInt32TypeInContext(context);
    let mut split_exit_bb: Option<LLVMBasicBlockRef> = None;

    for seed in seed_phis {
        if processed_phis.contains(&seed) {
            continue;
        }
        let seed_ty = LLVMTypeOf(seed);
        let elem_ty = LLVMGetElementType(seed_ty);

        // Collect the connected closure of same-element FP vector instructions
        // and PHIs in `bb` (allowing mixed widths such as ARM64 NEON `<4 x f32>`
        // concatenated into `<8 x f32>` via `shufflevector`).
        let mut closure: HashSet<LLVMValueRef> = HashSet::new();
        let mut group_phis: Vec<LLVMValueRef> = Vec::new();
        let mut q: VecDeque<LLVMValueRef> = VecDeque::new();
        closure.insert(seed);
        q.push_back(seed);
        let mut valid = true;

        while let Some(v) = q.pop_front() {
            if !is_scalarizable_vec_op(v, elem_ty) {
                valid = false;
                break;
            }
            let v_width = LLVMGetVectorSize(LLVMTypeOf(v));
            let op = LLVMGetInstructionOpcode(v);
            if op == LLVMOpcode::LLVMPHI {
                if !group_phis.contains(&v) {
                    group_phis.push(v);
                }
                let Some(back) = phi_incoming_for(v, bb) else {
                    valid = false;
                    break;
                };
                let Some(_) = phi_incoming_for(v, lp.preheader) else {
                    valid = false;
                    break;
                };
                let bi = LLVMIsAInstruction(back);
                if !bi.is_null() && LLVMGetInstructionParent(bi) == bb && closure.insert(bi) {
                    q.push_back(bi);
                }
            } else {
                // Backward vector operands of `elem_ty` inside `bb`.
                let n_ops = LLVMGetNumOperands(v) as u32;
                let lim = if op == LLVMOpcode::LLVMCall {
                    n_ops.saturating_sub(1)
                } else {
                    n_ops
                };
                for oi in 0..lim {
                    let opnd = LLVMGetOperand(v, oi);
                    let oi_inst = LLVMIsAInstruction(opnd);
                    if !oi_inst.is_null() && LLVMGetInstructionParent(oi_inst) == bb {
                        if is_fp_vec_of(LLVMTypeOf(opnd), elem_ty).is_some() {
                            if closure.insert(oi_inst) {
                                q.push_back(oi_inst);
                            }
                        } else if LLVMGetTypeKind(LLVMTypeOf(opnd))
                            == LLVMTypeKind::LLVMVectorTypeKind
                        {
                            valid = false;
                            break;
                        }
                    }
                }
                if !valid {
                    break;
                }
            }
            // Forward users of `v` inside `bb`: either `extractelement` (const lane)
            // or another same-element vector op added to the closure.
            let mut u = LLVMGetFirstUse(v);
            while !u.is_null() {
                let ui = LLVMIsAInstruction(LLVMGetUser(u));
                if ui.is_null() {
                    valid = false;
                    break;
                }
                if LLVMGetInstructionParent(ui) == bb {
                    if LLVMGetInstructionOpcode(ui) == LLVMOpcode::LLVMExtractElement
                        && LLVMGetOperand(ui, 0) == v
                    {
                        if const_lane_index(LLVMGetOperand(ui, 1), v_width).is_none() {
                            valid = false;
                            break;
                        }
                    } else if is_fp_vec_of(LLVMTypeOf(ui), elem_ty).is_some() {
                        if closure.insert(ui) {
                            q.push_back(ui);
                        }
                    } else {
                        valid = false;
                        break;
                    }
                }
                u = LLVMGetNextUse(u);
            }
            if !valid {
                break;
            }
        }

        if !valid || group_phis.is_empty() {
            continue;
        }
        for &p in &group_phis {
            processed_phis.insert(p);
        }

        // Order closure instructions in original program order.
        let mut ordered_ops: Vec<LLVMValueRef> = Vec::new();
        let mut cur = LLVMGetFirstInstruction(bb);
        while !cur.is_null() {
            if closure.contains(&cur) && LLVMGetInstructionOpcode(cur) != LLVMOpcode::LLVMPHI {
                ordered_ops.push(cur);
            }
            cur = LLVMGetNextInstruction(cur);
        }

        let pre_b = LLVMCreateBuilderInContext(context);
        LLVMPositionBuilderBefore(pre_b, LLVMGetBasicBlockTerminator(lp.preheader));
        let phi_b = LLVMCreateBuilderInContext(context);
        LLVMPositionBuilderBefore(phi_b, LLVMGetFirstInstruction(bb));
        let op_b = LLVMCreateBuilderInContext(context);

        let mut inv_lanes: HashMap<LLVMValueRef, Vec<LLVMValueRef>> = HashMap::new();
        let mut get_lanes = |val: LLVMValueRef,
                             lanes_map: &HashMap<LLVMValueRef, Vec<LLVMValueRef>>|
         -> Vec<LLVMValueRef> {
            if let Some(l) = lanes_map.get(&val) {
                return l.clone();
            }
            if let Some(l) = inv_lanes.get(&val) {
                return l.clone();
            }
            let vw = LLVMGetVectorSize(LLVMTypeOf(val));
            if LLVMIsPoison(val) != 0 {
                return vec![LLVMGetPoison(elem_ty); vw as usize];
            }
            if LLVMIsUndef(val) != 0 {
                return vec![LLVMGetUndef(elem_ty); vw as usize];
            }
            let mut extracted = Vec::with_capacity(vw as usize);
            for lane in 0..vw {
                let e = LLVMBuildExtractElement(
                    pre_b,
                    val,
                    LLVMConstInt(i32_ty, u64::from(lane), 0),
                    c"unslp.inv".as_ptr(),
                );
                extracted.push(e);
            }
            inv_lanes.insert(val, extracted.clone());
            extracted
        };

        // Create per-lane scalar PHIs for each vector PHI in `group_phis`.
        let mut lanes_map: HashMap<LLVMValueRef, Vec<LLVMValueRef>> = HashMap::new();
        for &vphi in &group_phis {
            let vphi_ty = LLVMTypeOf(vphi);
            let init = phi_incoming_for(vphi, lp.preheader).unwrap_or(LLVMGetPoison(vphi_ty));
            let init_lanes = get_lanes(init, &lanes_map);
            let mut sphis = Vec::with_capacity(init_lanes.len());
            for &il in &init_lanes {
                let sp = LLVMBuildPhi(phi_b, elem_ty, c"unslp.phi".as_ptr());
                let mut iv = [il];
                let mut ib = [lp.preheader];
                LLVMAddIncoming(sp, iv.as_mut_ptr(), ib.as_mut_ptr(), 1);
                sphis.push(sp);
            }
            lanes_map.insert(vphi, sphis);
        }

        // Scalar-emit each vector instruction in program order.
        for &v in &ordered_ops {
            LLVMPositionBuilderBefore(op_b, v);
            let op = LLVMGetInstructionOpcode(v);
            let v_width = LLVMGetVectorSize(LLVMTypeOf(v));
            let vw = v_width as usize;
            let res_lanes = match op {
                LLVMOpcode::LLVMInsertElement => {
                    let mut base = get_lanes(LLVMGetOperand(v, 0), &lanes_map);
                    if let Some(lane) = const_lane_index(LLVMGetOperand(v, 2), v_width) {
                        base[lane] = LLVMGetOperand(v, 1);
                    }
                    base
                }
                LLVMOpcode::LLVMShuffleVector => {
                    let op0 = LLVMGetOperand(v, 0);
                    let op1 = LLVMGetOperand(v, 1);
                    let a = get_lanes(op0, &lanes_map);
                    let b = get_lanes(op1, &lanes_map);
                    let op_w = a.len();
                    let poison_elem = LLVMGetUndefMaskElem();
                    let mut res = Vec::with_capacity(vw);
                    for i in 0..v_width {
                        let m = LLVMGetMaskValue(v, i);
                        if m == poison_elem || m < 0 {
                            res.push(LLVMGetPoison(elem_ty));
                        } else {
                            let mu = m as usize;
                            if mu < op_w {
                                res.push(a[mu]);
                            } else if mu < 2 * op_w {
                                res.push(b[mu - op_w]);
                            } else {
                                res.push(LLVMGetPoison(elem_ty));
                            }
                        }
                    }
                    res
                }
                LLVMOpcode::LLVMFNeg => {
                    let a = get_lanes(LLVMGetOperand(v, 0), &lanes_map);
                    let fmf = LLVMGetFastMathFlags(v);
                    a.into_iter()
                        .map(|al| {
                            let r = LLVMBuildFNeg(op_b, al, c"unslp.neg".as_ptr());
                            LLVMSetFastMathFlags(r, fmf);
                            r
                        })
                        .collect()
                }
                LLVMOpcode::LLVMFAdd | LLVMOpcode::LLVMFSub | LLVMOpcode::LLVMFMul => {
                    let a = get_lanes(LLVMGetOperand(v, 0), &lanes_map);
                    let b = get_lanes(LLVMGetOperand(v, 1), &lanes_map);
                    let fmf = LLVMGetFastMathFlags(v);
                    (0..vw)
                        .map(|i| {
                            let r = match op {
                                LLVMOpcode::LLVMFAdd => {
                                    LLVMBuildFAdd(op_b, a[i], b[i], c"unslp.add".as_ptr())
                                }
                                LLVMOpcode::LLVMFSub => {
                                    LLVMBuildFSub(op_b, a[i], b[i], c"unslp.sub".as_ptr())
                                }
                                _ => LLVMBuildFMul(op_b, a[i], b[i], c"unslp.mul".as_ptr()),
                            };
                            LLVMSetFastMathFlags(r, fmf);
                            r
                        })
                        .collect()
                }
                LLVMOpcode::LLVMCall => {
                    let cname = fn_name(LLVMGetCalledValue(v));
                    let a = get_lanes(LLVMGetOperand(v, 0), &lanes_map);
                    let b = get_lanes(LLVMGetOperand(v, 1), &lanes_map);
                    let c = get_lanes(LLVMGetOperand(v, 2), &lanes_map);
                    let fmf = LLVMGetFastMathFlags(v);
                    if let Some(sname) = fma_scalar_name(&cname, elem_ty) {
                        if let Some((f, fty)) =
                            get_or_declare_ternary_intrinsic(module, sname, elem_ty)
                        {
                            (0..vw)
                                .map(|i| {
                                    let mut args = [a[i], b[i], c[i]];
                                    let r = LLVMBuildCall2(
                                        op_b,
                                        fty,
                                        f,
                                        args.as_mut_ptr(),
                                        3,
                                        c"unslp.fma".as_ptr(),
                                    );
                                    LLVMSetFastMathFlags(r, fmf);
                                    r
                                })
                                .collect()
                        } else {
                            vec![LLVMGetPoison(elem_ty); vw]
                        }
                    } else {
                        vec![LLVMGetPoison(elem_ty); vw]
                    }
                }
                _ => vec![LLVMGetPoison(elem_ty); vw],
            };
            lanes_map.insert(v, res_lanes);
        }

        // Wire scalar PHI backedges.
        for &vphi in &group_phis {
            if let Some(back) = phi_incoming_for(vphi, bb) {
                let back_lanes = get_lanes(back, &lanes_map);
                if let Some(sphis) = lanes_map.get(&vphi) {
                    for (i, &sp) in sphis.iter().enumerate() {
                        let mut bv = [back_lanes[i]];
                        let mut bbb = [bb];
                        LLVMAddIncoming(sp, bv.as_mut_ptr(), bbb.as_mut_ptr(), 1);
                    }
                }
            }
        }

        // Replace in-block `extractelement(v, c)` uses and collect external uses.
        let mut dead_extracts: Vec<LLVMValueRef> = Vec::new();
        let mut ext_vals: Vec<LLVMValueRef> = Vec::new();
        for &v in group_phis.iter().chain(ordered_ops.iter()) {
            let v_width = LLVMGetVectorSize(LLVMTypeOf(v));
            let mut has_ext = false;
            let mut u = LLVMGetFirstUse(v);
            while !u.is_null() {
                let next_u = LLVMGetNextUse(u);
                let ui = LLVMIsAInstruction(LLVMGetUser(u));
                if !ui.is_null() && LLVMGetInstructionParent(ui) == bb {
                    if LLVMGetInstructionOpcode(ui) == LLVMOpcode::LLVMExtractElement
                        && LLVMGetOperand(ui, 0) == v
                    {
                        if let Some(lane) = const_lane_index(LLVMGetOperand(ui, 1), v_width) {
                            if let Some(ls) = lanes_map.get(&v) {
                                LLVMReplaceAllUsesWith(ui, ls[lane]);
                                dead_extracts.push(ui);
                            }
                        }
                    }
                } else {
                    has_ext = true;
                }
                u = next_u;
            }
            if has_ext {
                ext_vals.push(v);
            }
        }

        // Rebuild live-out vectors in a dedicated exit block on `bb -> lp.exit`.
        if !ext_vals.is_empty() {
            let exit_bb = match split_exit_bb {
                Some(eb) => eb,
                None => {
                    let eb =
                        LLVMInsertBasicBlockInContext(context, lp.exit, c"unslp.exit".as_ptr());
                    redirect_terminator_target(bb, lp.exit, eb);
                    let sb = LLVMCreateBuilderInContext(context);
                    LLVMPositionBuilderAtEnd(sb, eb);
                    LLVMBuildBr(sb, lp.exit);
                    LLVMDisposeBuilder(sb);
                    let exit_phis = header_phis(lp.exit);
                    let updates: Vec<(LLVMValueRef, LLVMValueRef)> = exit_phis
                        .iter()
                        .filter_map(|&phi| Some((phi, phi_incoming_for(phi, bb)?)))
                        .collect();
                    for (phi, ival) in updates {
                        let _ = replace_phi_incoming_edge(context, phi, bb, ival, eb);
                    }
                    split_exit_bb = Some(eb);
                    eb
                }
            };
            let exit_b = LLVMCreateBuilderInContext(context);
            LLVMPositionBuilderBefore(exit_b, LLVMGetBasicBlockTerminator(exit_bb));
            for &v in &ext_vals {
                if let Some(ls) = lanes_map.get(&v) {
                    let mut packed = LLVMGetPoison(LLVMTypeOf(v));
                    for (i, &lv) in ls.iter().enumerate() {
                        packed = LLVMBuildInsertElement(
                            exit_b,
                            packed,
                            lv,
                            LLVMConstInt(i32_ty, i as u64, 0),
                            c"unslp.pk".as_ptr(),
                        );
                    }
                    // Replace only external uses (outside `bb`). Collect first so
                    // mutating multiple operands on the same user never shifts the
                    // intrusive use-list iterator onto `packed`'s use-list.
                    let mut ext_uses: Vec<(LLVMValueRef, u32)> = Vec::new();
                    let mut u = LLVMGetFirstUse(v);
                    while !u.is_null() {
                        let ui = LLVMIsAInstruction(LLVMGetUser(u));
                        if !ui.is_null() && LLVMGetInstructionParent(ui) != bb {
                            let n = LLVMGetNumOperands(ui) as u32;
                            for oi in 0..n {
                                if LLVMGetOperand(ui, oi) == v {
                                    ext_uses.push((ui, oi));
                                }
                            }
                        }
                        u = LLVMGetNextUse(u);
                    }
                    for (ui, oi) in ext_uses {
                        LLVMSetOperand(ui, oi, packed);
                    }
                }
            }
            LLVMDisposeBuilder(exit_b);
        }

        // Erase dead extracts and original vector ops/PHIs in reverse order.
        for d in dead_extracts {
            if LLVMGetFirstUse(d).is_null() {
                LLVMInstructionEraseFromParent(d);
            }
        }
        for &v in ordered_ops.iter().rev() {
            if LLVMGetFirstUse(v).is_null() {
                LLVMInstructionEraseFromParent(v);
            }
        }
        for &vphi in &group_phis {
            if LLVMGetFirstUse(vphi).is_null() {
                LLVMInstructionEraseFromParent(vphi);
            }
        }

        LLVMDisposeBuilder(pre_b);
        LLVMDisposeBuilder(phi_b);
        LLVMDisposeBuilder(op_b);
        changed = true;
    }

    changed
}

// ============================================================================
// Part 2: Wavefront / Diagonal SIMD Vectorization for Homogeneous IIR Cascades
// ============================================================================

struct StageInfo {
    nodes: Vec<LLVMValueRef>,
    node_set: HashSet<LLVMValueRef>,
    phis: Vec<LLVMValueRef>,
    input: LLVMValueRef,
    output: LLVMValueRef,
    fp_ty: LLVMTypeRef,
}

#[derive(Clone, Copy)]
enum TemplateOperand {
    Input,
    Local(usize),
    Invariant(usize),
}

struct TemplateNode {
    opcode: LLVMOpcode,
    callee_name: Option<String>,
    fmf: u32,
    operands: Vec<TemplateOperand>,
    /// For PHIs: index of the backedge node in `Template::nodes`.
    phi_back: Option<usize>,
}

struct StageTemplate {
    fp_ty: LLVMTypeRef,
    nodes: Vec<TemplateNode>,
    phi_indices: Vec<usize>,
    output_idx: usize,
    inv_count: usize,
}

/// Extract clean single-input, single-output stateful pure-FP stages in topological
/// order inside `bb`.
unsafe fn extract_iir_stages(bb: LLVMBasicBlockRef, iv_phi: LLVMValueRef) -> Vec<StageInfo> {
    let mut all_insts: Vec<LLVMValueRef> = Vec::new();
    let mut idx_of: HashMap<LLVMValueRef, usize> = HashMap::new();
    let mut cur = LLVMGetFirstInstruction(bb);
    while !cur.is_null() {
        if LLVMIsATerminatorInst(cur).is_null() {
            idx_of.insert(cur, all_insts.len());
            all_insts.push(cur);
        }
        cur = LLVMGetNextInstruction(cur);
    }
    let n = all_insts.len();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (ui, &inst) in all_insts.iter().enumerate() {
        let op = LLVMGetInstructionOpcode(inst);
        if op == LLVMOpcode::LLVMPHI {
            if inst != iv_phi {
                if let Some(back) = phi_incoming_for(inst, bb) {
                    if let Some(&bi) = idx_of.get(&back) {
                        adj[bi].push(ui);
                    }
                }
            }
            continue;
        }
        let n_ops = LLVMGetNumOperands(inst) as u32;
        let lim = if op == LLVMOpcode::LLVMCall {
            n_ops.saturating_sub(1)
        } else {
            n_ops
        };
        for oi in 0..lim {
            let opnd = LLVMGetOperand(inst, oi);
            if let Some(&src) = idx_of.get(&opnd) {
                adj[src].push(ui);
            }
        }
    }

    let sccs = tarjan_scc(n, &adj);
    let mut node_scc = vec![0usize; n];
    for (si, comp) in sccs.iter().enumerate() {
        for &u in comp {
            node_scc[u] = si;
        }
    }

    // Identify stateful pure-FP SCCs (containing 1..=4 scalar FP PHIs of one type `T`).
    let mut stage_members: Vec<Option<Vec<usize>>> = Vec::with_capacity(sccs.len());
    for comp in &sccs {
        let mut phis = Vec::new();
        let mut fp_ty: Option<LLVMTypeRef> = None;
        let mut ok = true;
        for &u in comp {
            let inst = all_insts[u];
            let ty = LLVMTypeOf(inst);
            if !is_scalar_fp_ty(ty) {
                ok = false;
                break;
            }
            if let Some(ft) = fp_ty {
                if ft != ty {
                    ok = false;
                    break;
                }
            } else {
                fp_ty = Some(ty);
            }
            let op = LLVMGetInstructionOpcode(inst);
            if op == LLVMOpcode::LLVMPHI {
                phis.push(u);
            } else if !is_pure_fp_stage_op(inst) {
                ok = false;
                break;
            }
        }
        if ok && (1..=4).contains(&phis.len()) {
            stage_members.push(Some(comp.clone()));
        } else {
            stage_members.push(None);
        }
    }

    // 1. Absorb pure-FP pre-SCC input scaling ops (e.g. `b0 * x`, `b2 * x` in DF-II/TDF-II)
    //    that take a single in-block operand (plus loop invariants), have no external uses,
    //    and feed exclusively into one stateful stage. Running this BEFORE post-SCC
    //    absorption keeps stage `k+1`'s input scaling attached to stage `k+1` instead of
    //    being pulled into stage `k`'s output.
    let mut owner_stage: Vec<Option<usize>> = vec![None; n];
    for (si, mem) in stage_members.iter().enumerate() {
        if let Some(nodes) = mem {
            for &u in nodes {
                owner_stage[u] = Some(si);
            }
        }
    }
    for (si, comp) in sccs.iter().enumerate().rev() {
        if stage_members[si].is_some() || comp.len() != 1 {
            continue;
        }
        let u = comp[0];
        if owner_stage[u].is_some() || adj[u].is_empty() {
            continue;
        }
        let inst = all_insts[u];
        if !is_pure_fp_stage_op(inst) || !is_scalar_fp_ty(LLVMTypeOf(inst)) {
            continue;
        }
        let mut has_ext = false;
        let mut u_use = LLVMGetFirstUse(inst);
        while !u_use.is_null() {
            let ui = LLVMIsAInstruction(LLVMGetUser(u_use));
            if ui.is_null() || LLVMGetInstructionParent(ui) != bb {
                has_ext = true;
                break;
            }
            u_use = LLVMGetNextUse(u_use);
        }
        if has_ext {
            continue;
        }
        let mut dst_stage: Option<usize> = None;
        let mut users_ok = true;
        for &v in &adj[u] {
            match owner_stage[v] {
                Some(st) => {
                    if let Some(prev) = dst_stage {
                        if prev != st {
                            users_ok = false;
                            break;
                        }
                    } else {
                        dst_stage = Some(st);
                    }
                }
                None => {
                    users_ok = false;
                    break;
                }
            }
        }
        if !users_ok {
            continue;
        }
        let Some(st) = dst_stage else {
            continue;
        };
        let op = LLVMGetInstructionOpcode(inst);
        let n_ops = LLVMGetNumOperands(inst) as u32;
        let lim = if op == LLVMOpcode::LLVMCall {
            n_ops.saturating_sub(1)
        } else {
            n_ops
        };
        let mut in_bb_srcs: Vec<usize> = Vec::new();
        for oi in 0..lim {
            let opnd = LLVMGetOperand(inst, oi);
            if let Some(&src) = idx_of.get(&opnd) {
                if !in_bb_srcs.contains(&src) {
                    in_bb_srcs.push(src);
                }
            }
        }
        if in_bb_srcs.len() != 1 || owner_stage[in_bb_srcs[0]] == Some(st) {
            continue;
        }
        if let Some(ref mut mem) = stage_members[st] {
            let st_ty = LLVMTypeOf(all_insts[mem[0]]);
            if LLVMTypeOf(inst) == st_ty {
                mem.push(u);
                owner_stage[u] = Some(st);
            }
        }
    }

    // 2. Absorb pure-FP post-SCC output glue (e.g. DF-II `y = (w + w2) + 2*w1` in `biquad8`)
    //    that depends solely on one stateful stage (plus loop invariants).
    for (si, comp) in sccs.iter().enumerate() {
        if stage_members[si].is_some() || comp.len() != 1 {
            continue;
        }
        let u = comp[0];
        if owner_stage[u].is_some() {
            continue;
        }
        let inst = all_insts[u];
        if !is_pure_fp_stage_op(inst) || !is_scalar_fp_ty(LLVMTypeOf(inst)) {
            continue;
        }
        let op = LLVMGetInstructionOpcode(inst);
        let n_ops = LLVMGetNumOperands(inst) as u32;
        let lim = if op == LLVMOpcode::LLVMCall {
            n_ops.saturating_sub(1)
        } else {
            n_ops
        };
        let mut dep_stage: Option<usize> = None;
        let mut valid = true;
        for oi in 0..lim {
            let opnd = LLVMGetOperand(inst, oi);
            if let Some(&src) = idx_of.get(&opnd) {
                match owner_stage[src] {
                    Some(st) => {
                        if let Some(prev) = dep_stage {
                            if prev != st {
                                valid = false;
                                break;
                            }
                        } else {
                            dep_stage = Some(st);
                        }
                    }
                    None => {
                        valid = false;
                        break;
                    }
                }
            }
        }
        if valid {
            if let Some(st) = dep_stage {
                // Only absorb if `inst` matches the stage's FP type and doesn't feed
                // multiple unrelated stages; stop before absorption merges a shared
                // external gain/output op if there are already downstream consumers of
                // `st` that aren't `u`.
                if let Some(ref mut mem) = stage_members[st] {
                    let st_ty = LLVMTypeOf(all_insts[mem[0]]);
                    if LLVMTypeOf(inst) == st_ty {
                        // Do not absorb if `u` is a pure post-stage single-operand gain
                        // multiply whose sole user is an audio store (leave tail scaling
                        // in `post_nodes` so stages stay isomorphic, e.g. `out1 = x * b0_4`),
                        // while still absorbing multi-operand output combines like DF-II
                        // `y = (w + w2) + 2*w1` on the final stage.
                        let feeds_only_store = !adj[u].is_empty()
                            && adj[u].iter().all(|&v| {
                                LLVMGetInstructionOpcode(all_insts[v]) == LLVMOpcode::LLVMStore
                            });
                        let is_tail_gain_mul = feeds_only_store && op == LLVMOpcode::LLVMFMul && {
                            let mut in_bb_srcs = 0usize;
                            for oi in 0..lim {
                                if idx_of.contains_key(&LLVMGetOperand(inst, oi)) {
                                    in_bb_srcs += 1;
                                }
                            }
                            in_bb_srcs == 1
                        };
                        if !is_tail_gain_mul {
                            mem.push(u);
                            owner_stage[u] = Some(st);
                        }
                    }
                }
            }
        }
    }

    // Build `StageInfo` for every stateful stage with exactly 1 in-loop input and 1 in-loop output.
    let mut stages = Vec::new();
    for mem in stage_members.into_iter().flatten() {
        let mut sorted = mem;
        sorted.sort_unstable();
        let node_set: HashSet<LLVMValueRef> = sorted.iter().map(|&u| all_insts[u]).collect();
        let mut inputs: Vec<LLVMValueRef> = Vec::new();
        let mut outputs: Vec<LLVMValueRef> = Vec::new();
        let mut phis: Vec<LLVMValueRef> = Vec::new();
        let fp_ty = LLVMTypeOf(all_insts[sorted[0]]);
        let mut ok = true;

        for &u in &sorted {
            let inst = all_insts[u];
            let op = LLVMGetInstructionOpcode(inst);
            if op == LLVMOpcode::LLVMPHI {
                phis.push(inst);
            } else {
                let n_ops = LLVMGetNumOperands(inst) as u32;
                let lim = if op == LLVMOpcode::LLVMCall {
                    n_ops.saturating_sub(1)
                } else {
                    n_ops
                };
                for oi in 0..lim {
                    let opnd = LLVMGetOperand(inst, oi);
                    let oi_inst = LLVMIsAInstruction(opnd);
                    if !oi_inst.is_null()
                        && LLVMGetInstructionParent(oi_inst) == bb
                        && !node_set.contains(&oi_inst)
                        && !inputs.contains(&oi_inst)
                    {
                        inputs.push(oi_inst);
                    }
                }
            }
            // Check in-block users outside `node_set`.
            let mut has_ext_in_bb = false;
            let mut u_use = LLVMGetFirstUse(inst);
            while !u_use.is_null() {
                let ui = LLVMIsAInstruction(LLVMGetUser(u_use));
                if !ui.is_null() && LLVMGetInstructionParent(ui) == bb && !node_set.contains(&ui) {
                    has_ext_in_bb = true;
                }
                u_use = LLVMGetNextUse(u_use);
            }
            if has_ext_in_bb && !outputs.contains(&inst) {
                outputs.push(inst);
            }
        }
        if inputs.len() != 1 || outputs.len() != 1 || LLVMTypeOf(inputs[0]) != fp_ty {
            ok = false;
        }
        if ok {
            stages.push(StageInfo {
                nodes: sorted.iter().map(|&u| all_insts[u]).collect(),
                node_set,
                phis,
                input: inputs[0],
                output: outputs[0],
                fp_ty,
            });
        }
    }

    stages
}

/// Build a canonical template from `stage0`, returning `(template, stage0_node_vals, stage0_invs)`.
unsafe fn build_stage_template(
    stage0: &StageInfo,
    bb: LLVMBasicBlockRef,
) -> Option<(StageTemplate, Vec<LLVMValueRef>, Vec<LLVMValueRef>)> {
    let mut node_vals: Vec<LLVMValueRef> = Vec::new();
    let mut val_to_idx: HashMap<LLVMValueRef, usize> = HashMap::new();
    let mut inv_vals: Vec<LLVMValueRef> = Vec::new();

    // Put PHIs first, then non-PHI ops in original program order (which is already
    // topological for acyclic ops within the stage).
    for &p in &stage0.phis {
        val_to_idx.insert(p, node_vals.len());
        node_vals.push(p);
    }
    for &v in &stage0.nodes {
        if LLVMGetInstructionOpcode(v) != LLVMOpcode::LLVMPHI {
            val_to_idx.insert(v, node_vals.len());
            node_vals.push(v);
        }
    }

    let mut t_nodes: Vec<TemplateNode> = Vec::with_capacity(node_vals.len());
    let mut phi_indices = Vec::new();
    for (idx, &v) in node_vals.iter().enumerate() {
        let op = LLVMGetInstructionOpcode(v);
        if op == LLVMOpcode::LLVMPHI {
            let back = phi_incoming_for(v, bb)?;
            let &back_idx = val_to_idx.get(&back)?;
            phi_indices.push(idx);
            t_nodes.push(TemplateNode {
                opcode: op,
                callee_name: None,
                fmf: 0,
                operands: Vec::new(),
                phi_back: Some(back_idx),
            });
        } else {
            let n_ops = LLVMGetNumOperands(v) as u32;
            let lim = if op == LLVMOpcode::LLVMCall {
                n_ops.saturating_sub(1)
            } else {
                n_ops
            };
            let mut operands = Vec::with_capacity(lim as usize);
            for oi in 0..lim {
                let opnd = LLVMGetOperand(v, oi);
                if opnd == stage0.input {
                    operands.push(TemplateOperand::Input);
                } else if let Some(&li) = val_to_idx.get(&opnd) {
                    operands.push(TemplateOperand::Local(li));
                } else {
                    if LLVMTypeOf(opnd) != stage0.fp_ty {
                        return None;
                    }
                    let inv_idx = inv_vals.len();
                    inv_vals.push(opnd);
                    operands.push(TemplateOperand::Invariant(inv_idx));
                }
            }
            let callee_name = if op == LLVMOpcode::LLVMCall {
                Some(fn_name(LLVMGetCalledValue(v)))
            } else {
                None
            };
            t_nodes.push(TemplateNode {
                opcode: op,
                callee_name,
                fmf: LLVMGetFastMathFlags(v),
                operands,
                phi_back: None,
            });
        }
    }

    let &output_idx = val_to_idx.get(&stage0.output)?;
    Some((
        StageTemplate {
            fp_ty: stage0.fp_ty,
            nodes: t_nodes,
            phi_indices,
            output_idx,
            inv_count: inv_vals.len(),
        },
        node_vals,
        inv_vals,
    ))
}

/// Match `stage` against `tmpl` (allowing commutative operand swaps on `fadd`/`fmul`),
/// returning `(node_mapping, inv_mapping)`.
unsafe fn match_stage_against_template(
    tmpl: &StageTemplate,
    stage: &StageInfo,
    bb: LLVMBasicBlockRef,
) -> Option<(Vec<LLVMValueRef>, Vec<LLVMValueRef>)> {
    if stage.fp_ty != tmpl.fp_ty
        || stage.nodes.len() != tmpl.nodes.len()
        || stage.phis.len() != tmpl.phi_indices.len()
    {
        return None;
    }

    #[derive(Clone)]
    struct MatchState {
        node_map: Vec<Option<LLVMValueRef>>,
        inv_map: Vec<Option<LLVMValueRef>>,
    }

    unsafe fn rec_match(
        tmpl: &StageTemplate,
        stage: &StageInfo,
        bb: LLVMBasicBlockRef,
        t_idx: usize,
        s_val: LLVMValueRef,
        st: &mut MatchState,
    ) -> bool {
        if let Some(prev) = st.node_map[t_idx] {
            return prev == s_val;
        }
        if !stage.node_set.contains(&s_val) {
            return false;
        }
        let tn = &tmpl.nodes[t_idx];
        let op = LLVMGetInstructionOpcode(s_val);
        if op != tn.opcode {
            return false;
        }
        if op == LLVMOpcode::LLVMPHI {
            st.node_map[t_idx] = Some(s_val);
            let Some(back_idx) = tn.phi_back else {
                return false;
            };
            let Some(s_back) = phi_incoming_for(s_val, bb) else {
                return false;
            };
            return rec_match(tmpl, stage, bb, back_idx, s_back, st);
        }
        if LLVMGetFastMathFlags(s_val) != tn.fmf {
            return false;
        }
        if op == LLVMOpcode::LLVMCall
            && tn.callee_name.as_deref() != Some(fn_name(LLVMGetCalledValue(s_val)).as_str())
        {
            return false;
        }

        let n_ops = LLVMGetNumOperands(s_val) as u32;
        let lim = if op == LLVMOpcode::LLVMCall {
            n_ops.saturating_sub(1)
        } else {
            n_ops
        };
        if lim as usize != tn.operands.len() {
            return false;
        }
        st.node_map[t_idx] = Some(s_val);

        let orders: &[&[usize]] = if matches!(op, LLVMOpcode::LLVMFAdd | LLVMOpcode::LLVMFMul)
            && tn.operands.len() == 2
        {
            &[&[0, 1], &[1, 0]]
        } else if tn.operands.len() == 1 {
            &[&[0]]
        } else if tn.operands.len() == 2 {
            &[&[0, 1]]
        } else if tn.operands.len() == 3 {
            &[&[0, 1, 2], &[1, 0, 2]]
        } else {
            return false;
        };

        for &ord in orders {
            let saved = st.clone();
            let mut ok = true;
            for (ti, &si) in ord.iter().enumerate() {
                let s_op = LLVMGetOperand(s_val, si as u32);
                match tn.operands[ti] {
                    TemplateOperand::Input => {
                        if s_op != stage.input {
                            ok = false;
                            break;
                        }
                    }
                    TemplateOperand::Local(child_idx) => {
                        if !rec_match(tmpl, stage, bb, child_idx, s_op, st) {
                            ok = false;
                            break;
                        }
                    }
                    TemplateOperand::Invariant(inv_idx) => {
                        let oi_inst = LLVMIsAInstruction(s_op);
                        if !oi_inst.is_null() && LLVMGetInstructionParent(oi_inst) == bb {
                            ok = false;
                            break;
                        }
                        if LLVMTypeOf(s_op) != tmpl.fp_ty {
                            ok = false;
                            break;
                        }
                        if let Some(prev) = st.inv_map[inv_idx] {
                            if prev != s_op {
                                ok = false;
                                break;
                            }
                        } else {
                            st.inv_map[inv_idx] = Some(s_op);
                        }
                    }
                }
            }
            if ok {
                return true;
            }
            *st = saved;
        }
        false
    }

    let mut st = MatchState {
        node_map: vec![None; tmpl.nodes.len()],
        inv_map: vec![None; tmpl.inv_count],
    };
    if !rec_match(tmpl, stage, bb, tmpl.output_idx, stage.output, &mut st) {
        return None;
    }
    // Ensure every node and PHI in `tmpl` was matched bijectively (for stages where
    // some state PHI doesn't feed `output` directly in one step, try matching any
    // remaining PHIs by matching their backedges).
    if st.node_map.iter().any(Option::is_none) {
        let mut used_phis: HashSet<LLVMValueRef> = st
            .node_map
            .iter()
            .flatten()
            .copied()
            .filter(|&v| LLVMGetInstructionOpcode(v) == LLVMOpcode::LLVMPHI)
            .collect();
        for &p_idx in &tmpl.phi_indices {
            if st.node_map[p_idx].is_some() {
                continue;
            }
            let mut matched = false;
            for &cand in &stage.phis {
                if used_phis.contains(&cand) {
                    continue;
                }
                let saved = st.clone();
                if rec_match(tmpl, stage, bb, p_idx, cand, &mut st) {
                    used_phis.insert(cand);
                    matched = true;
                    break;
                }
                st = saved;
            }
            if !matched {
                return None;
            }
        }
    }

    let node_map: Option<Vec<LLVMValueRef>> = st.node_map.into_iter().collect();
    let inv_map: Option<Vec<LLVMValueRef>> = st.inv_map.into_iter().collect();
    let (nm, im) = (node_map?, inv_map?);
    let distinct: HashSet<LLVMValueRef> = nm.iter().copied().collect();
    if distinct.len() != tmpl.nodes.len() {
        return None;
    }
    Some((nm, im))
}

/// Emit one `<W x T>` wavefront step using `tmpl`, given current `x_vec`, `state_vecs`,
/// preheader-packed `inv_vecs`, and pre-resolved intrinsic call targets.
/// All template nodes and phi backedges are validated before IR mutation, so emission is infallible.
unsafe fn emit_wavefront_step(
    b: LLVMBuilderRef,
    tmpl: &StageTemplate,
    resolved_calls: &[Option<(LLVMValueRef, LLVMTypeRef)>],
    x_vec: LLVMValueRef,
    state_vecs: &[LLVMValueRef],
    inv_vecs: &[LLVMValueRef],
) -> (LLVMValueRef, Vec<LLVMValueRef>) {
    let mut vals: Vec<LLVMValueRef> = vec![std::ptr::null_mut(); tmpl.nodes.len()];
    for (pi, &node_idx) in tmpl.phi_indices.iter().enumerate() {
        vals[node_idx] = state_vecs[pi];
    }
    for (idx, tn) in tmpl.nodes.iter().enumerate() {
        if tn.opcode == LLVMOpcode::LLVMPHI {
            continue;
        }
        let op_val = |o: TemplateOperand| -> LLVMValueRef {
            match o {
                TemplateOperand::Input => x_vec,
                TemplateOperand::Local(li) => vals[li],
                TemplateOperand::Invariant(ii) => inv_vecs[ii],
            }
        };
        let res = match tn.opcode {
            LLVMOpcode::LLVMFNeg => {
                let r = LLVMBuildFNeg(b, op_val(tn.operands[0]), c"wf.neg".as_ptr());
                LLVMSetFastMathFlags(r, tn.fmf);
                r
            }
            LLVMOpcode::LLVMFAdd => {
                let r = LLVMBuildFAdd(
                    b,
                    op_val(tn.operands[0]),
                    op_val(tn.operands[1]),
                    c"wf.add".as_ptr(),
                );
                LLVMSetFastMathFlags(r, tn.fmf);
                r
            }
            LLVMOpcode::LLVMFSub => {
                let r = LLVMBuildFSub(
                    b,
                    op_val(tn.operands[0]),
                    op_val(tn.operands[1]),
                    c"wf.sub".as_ptr(),
                );
                LLVMSetFastMathFlags(r, tn.fmf);
                r
            }
            LLVMOpcode::LLVMFMul => {
                let r = LLVMBuildFMul(
                    b,
                    op_val(tn.operands[0]),
                    op_val(tn.operands[1]),
                    c"wf.mul".as_ptr(),
                );
                LLVMSetFastMathFlags(r, tn.fmf);
                r
            }
            LLVMOpcode::LLVMCall => {
                let (f, fty) = resolved_calls[idx]
                    .expect("wavefront call target pre-validated before IR mutation");
                let mut args = [
                    op_val(tn.operands[0]),
                    op_val(tn.operands[1]),
                    op_val(tn.operands[2]),
                ];
                let r = LLVMBuildCall2(b, fty, f, args.as_mut_ptr(), 3, c"wf.fma".as_ptr());
                LLVMSetFastMathFlags(r, tn.fmf);
                r
            }
            other => unreachable!("wavefront opcode {other:?} pre-validated before IR mutation"),
        };
        vals[idx] = res;
    }
    let y_vec = vals[tmpl.output_idx];
    let mut next_states = Vec::with_capacity(tmpl.phi_indices.len());
    for &p_idx in &tmpl.phi_indices {
        let back_idx = tmpl.nodes[p_idx]
            .phi_back
            .expect("wavefront phi backedge pre-validated before IR mutation");
        next_states.push(vals[back_idx]);
    }
    (y_vec, next_states)
}

unsafe fn build_shift_right_one(
    context: LLVMContextRef,
    b: LLVMBuilderRef,
    y_vec: LLVMValueRef,
    vec_ty: LLVMTypeRef,
    width: u32,
) -> LLVMValueRef {
    let i32_ty = LLVMInt32TypeInContext(context);
    let zero_vec = LLVMConstNull(vec_ty);
    let mut mask_elems = Vec::with_capacity(width as usize);
    // Lane 0 becomes `0.0` (from `zero_vec` lane `width`); lane `s` becomes `y_vec[s - 1]`.
    mask_elems.push(LLVMConstInt(i32_ty, u64::from(width), 0));
    for s in 1..width {
        mask_elems.push(LLVMConstInt(i32_ty, u64::from(s - 1), 0));
    }
    let mask = LLVMConstVector(mask_elems.as_mut_ptr(), width);
    LLVMBuildShuffleVector(b, y_vec, zero_vec, mask, c"wf.sh".as_ptr())
}

unsafe fn build_const_lane_mask(
    context: LLVMContextRef,
    width: u32,
    active_lo: usize,
    active_hi: usize,
) -> LLVMValueRef {
    let i1_ty = LLVMInt1TypeInContext(context);
    let mut elems = Vec::with_capacity(width as usize);
    for s in 0..width as usize {
        let active = u64::from(s >= active_lo && s < active_hi);
        elems.push(LLVMConstInt(i1_ty, active, 0));
    }
    LLVMConstVector(elems.as_mut_ptr(), width)
}

unsafe fn clone_inst_list(
    b: LLVMBuilderRef,
    insts: &[LLVMValueRef],
    val_map: &mut HashMap<LLVMValueRef, LLVMValueRef>,
) {
    for &orig in insts {
        let cloned = LLVMInstructionClone(orig);
        let n_ops = LLVMGetNumOperands(cloned) as u32;
        for oi in 0..n_ops {
            let opnd = LLVMGetOperand(cloned, oi);
            if let Some(&mapped) = val_map.get(&opnd) {
                LLVMSetOperand(cloned, oi, mapped);
            }
        }
        LLVMInsertIntoBuilder(b, cloned);
        val_map.insert(orig, cloned);
    }
}

/// Part 2: Wavefront-vectorize any homogeneous feed-forward sub-cascade of `W`
/// (`8` or `4`) scalar FP IIR stages inside `lp`.
unsafe fn wavefront_vectorize_cascade(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    function: LLVMValueRef,
    lp: &SimpleLoop,
    tuning: TargetTuning,
) -> bool {
    if !can_wire_exit_edge(lp) {
        return false;
    }
    let Some(iv) = match_canonical_iv(lp) else {
        return false;
    };
    // Require `iv.init == 0` so sample indices `0 .. N - 1` align directly.
    if LLVMIsAConstantInt(iv.init).is_null() || LLVMConstIntGetZExtValue(iv.init) != 0 {
        return false;
    }
    let bb = lp.header;
    let ph_term = LLVMGetBasicBlockTerminator(lp.preheader);
    if ph_term.is_null()
        || LLVMGetInstructionOpcode(ph_term) != LLVMOpcode::LLVMBr
        || LLVMGetNumSuccessors(ph_term) != 1
    {
        return false;
    }

    let stages = extract_iir_stages(bb, iv.phi);
    if stages.len() < 4 {
        return false;
    }

    // Find the longest homogeneous chain `stages[start..start+len]` where
    // `stages[i].input == stages[i-1].output` and all stages match stage `start`'s template.
    type CascadeCandidate = (
        usize,
        usize,
        StageTemplate,
        Vec<Vec<LLVMValueRef>>,
        Vec<Vec<LLVMValueRef>>,
    );
    let mut best: Option<CascadeCandidate> = None;

    for start in 0..stages.len() {
        if stages.len() - start < 4 {
            break;
        }
        let Some((tmpl, nodes0, inv0)) = build_stage_template(&stages[start], bb) else {
            continue;
        };
        let mut matched_nodes = vec![nodes0];
        let mut matched_invs = vec![inv0];
        for s in (start + 1)..stages.len() {
            if stages[s].input != stages[s - 1].output {
                break;
            }
            if let Some((nm, im)) = match_stage_against_template(&tmpl, &stages[s], bb) {
                matched_nodes.push(nm);
                matched_invs.push(im);
            } else {
                break;
            }
        }
        let is_f64 = LLVMGetTypeKind(tmpl.fp_ty) == LLVMTypeKind::LLVMDoubleTypeKind;
        let allowed_widths = tuning.wavefront_widths(is_f64);
        let Some(&width_u32) = allowed_widths
            .iter()
            .find(|&&cand| matched_nodes.len() >= cand as usize)
        else {
            continue;
        };
        let w = width_u32 as usize;
        matched_nodes.truncate(w);
        matched_invs.truncate(w);
        if best.as_ref().is_none_or(|b| w > b.1) {
            best = Some((start, w, tmpl, matched_nodes, matched_invs));
            if Some(&width_u32) == allowed_widths.first() {
                break;
            }
        }
    }

    let Some((start_idx, w, tmpl, stage_nodes, stage_invs)) = best else {
        return false;
    };
    let width = w as u32;
    let cascade_in = stages[start_idx].input;
    let cascade_out = stages[start_idx + w - 1].output;

    let mut cascade_set: HashSet<LLVMValueRef> = HashSet::new();
    for nodes_s in stage_nodes.iter().take(w) {
        for &v in nodes_s {
            cascade_set.insert(v);
        }
    }

    // Partition remaining non-IV, non-terminator instructions in `bb` into:
    // - `pre_insts`: backward slice of `cascade_in` inside `bb` (must be pure / load-only,
    //   no PHIs other than `iv.phi`, no stores, no calls with side effects).
    // - `post_insts` + `tail_phis`: everything else in `bb`, executed per output sample `m`.
    let mut pre_set: HashSet<LLVMValueRef> = HashSet::new();
    let mut q: VecDeque<LLVMValueRef> = VecDeque::new();
    let ci_inst = LLVMIsAInstruction(cascade_in);
    if !ci_inst.is_null() && LLVMGetInstructionParent(ci_inst) == bb {
        pre_set.insert(ci_inst);
        q.push_back(ci_inst);
    }
    let mut read_bases: Vec<(LLVMValueRef, u64)> = Vec::new();
    while let Some(v) = q.pop_front() {
        if cascade_set.contains(&v) {
            return false;
        }
        let op = LLVMGetInstructionOpcode(v);
        if op == LLVMOpcode::LLVMPHI {
            if v == iv.phi {
                pre_set.remove(&v);
                continue;
            }
            return false;
        }
        if matches!(
            op,
            LLVMOpcode::LLVMStore
                | LLVMOpcode::LLVMCall
                | LLVMOpcode::LLVMInvoke
                | LLVMOpcode::LLVMAtomicRMW
                | LLVMOpcode::LLVMAtomicCmpXchg
                | LLVMOpcode::LLVMFence
        ) {
            return false;
        }
        if op == LLVMOpcode::LLVMLoad {
            if is_volatile_or_atomic(v) {
                return false;
            }
            let ptr = LLVMGetOperand(v, 0);
            let pinst = LLVMIsAInstruction(ptr);
            if !pinst.is_null()
                && LLVMGetInstructionParent(pinst) == bb
                && LLVMGetInstructionOpcode(pinst) == LLVMOpcode::LLVMGetElementPtr
                && LLVMGetNumOperands(pinst) == 2
                && LLVMGetOperand(pinst, 1) == iv.phi
            {
                let base = LLVMGetOperand(pinst, 0);
                let Some(gep_eb) = scalar_or_vec_byte_size(LLVMGetGEPSourceElementType(pinst))
                else {
                    return false;
                };
                let Some(load_eb) = scalar_or_vec_byte_size(LLVMTypeOf(v)) else {
                    return false;
                };
                if gep_eb != load_eb || is_defined_in_loop(base, &lp.block_set) {
                    return false;
                }
                if let Some(&(_, prev_eb)) = read_bases.iter().find(|&&(b, _)| b == base) {
                    if prev_eb != load_eb as u64 {
                        return false;
                    }
                } else {
                    read_bases.push((base, load_eb as u64));
                }
            } else {
                return false;
            }
        }
        let n_ops = LLVMGetNumOperands(v) as u32;
        for oi in 0..n_ops {
            let opnd = LLVMGetOperand(v, oi);
            let oi_inst = LLVMIsAInstruction(opnd);
            if !oi_inst.is_null()
                && LLVMGetInstructionParent(oi_inst) == bb
                && oi_inst != iv.phi
                && oi_inst != iv.back
                && pre_set.insert(oi_inst)
            {
                q.push_back(oi_inst);
            }
        }
    }

    let mut pre_insts: Vec<LLVMValueRef> = Vec::new();
    let mut post_insts: Vec<LLVMValueRef> = Vec::new();
    let mut tail_phis: Vec<(LLVMValueRef, LLVMValueRef, LLVMValueRef)> = Vec::new();
    let mut write_bases: Vec<(LLVMValueRef, u64)> = Vec::new();
    let mut saw_post_store = false;
    let mut cur = LLVMGetFirstInstruction(bb);
    while !cur.is_null() {
        if cur == iv.phi
            || cur == iv.back
            || cur == iv.latch_cmp
            || cur == iv.latch_br
            || cascade_set.contains(&cur)
        {
            cur = LLVMGetNextInstruction(cur);
            continue;
        }
        if pre_set.contains(&cur) {
            // `pre_insts` runs at sample `t = m + W - 1` ahead of `post_insts` at `m`,
            // so if an `AudioOutput` store precedes an `AudioInput` load in `bb`,
            // in-place `in == out` would observe the overwritten output in the original
            // loop rather than the pre-loop input.
            if saw_post_store && LLVMGetInstructionOpcode(cur) == LLVMOpcode::LLVMLoad {
                return false;
            }
            // `pre_insts` values must NOT also be consumed by `post_insts` (except via `cascade_out`),
            // because `pre_insts` runs at sample `t = m + W - 1` while `post_insts` runs at `m`.
            let mut u = LLVMGetFirstUse(cur);
            while !u.is_null() {
                let ui = LLVMIsAInstruction(LLVMGetUser(u));
                if ui.is_null()
                    || LLVMGetInstructionParent(ui) != bb
                    || (!pre_set.contains(&ui) && !cascade_set.contains(&ui))
                {
                    return false;
                }
                u = LLVMGetNextUse(u);
            }
            pre_insts.push(cur);
        } else if LLVMGetInstructionOpcode(cur) == LLVMOpcode::LLVMPHI {
            let Some(init) = phi_incoming_for(cur, lp.preheader) else {
                return false;
            };
            let Some(back) = phi_incoming_for(cur, bb) else {
                return false;
            };
            tail_phis.push((cur, init, back));
        } else {
            let op = LLVMGetInstructionOpcode(cur);
            if op == LLVMOpcode::LLVMStore {
                saw_post_store = true;
                if is_volatile_or_atomic(cur) {
                    return false;
                }
                let ptr = LLVMGetOperand(cur, 1);
                let pinst = LLVMIsAInstruction(ptr);
                if !pinst.is_null()
                    && LLVMGetInstructionParent(pinst) == bb
                    && LLVMGetInstructionOpcode(pinst) == LLVMOpcode::LLVMGetElementPtr
                    && LLVMGetNumOperands(pinst) == 2
                    && LLVMGetOperand(pinst, 1) == iv.phi
                {
                    let base = LLVMGetOperand(pinst, 0);
                    let Some(gep_eb) = scalar_or_vec_byte_size(LLVMGetGEPSourceElementType(pinst))
                    else {
                        return false;
                    };
                    let Some(store_eb) =
                        scalar_or_vec_byte_size(LLVMTypeOf(LLVMGetOperand(cur, 0)))
                    else {
                        return false;
                    };
                    if gep_eb != store_eb || is_defined_in_loop(base, &lp.block_set) {
                        return false;
                    }
                    if let Some(&(_, prev_eb)) = write_bases.iter().find(|&&(b, _)| b == base) {
                        if prev_eb != store_eb as u64 {
                            return false;
                        }
                    } else {
                        write_bases.push((base, store_eb as u64));
                    }
                } else {
                    return false;
                }
            } else if op == LLVMOpcode::LLVMLoad
                || matches!(
                    op,
                    LLVMOpcode::LLVMInvoke
                        | LLVMOpcode::LLVMAtomicRMW
                        | LLVMOpcode::LLVMAtomicCmpXchg
                        | LLVMOpcode::LLVMFence
                )
            {
                // Disallow arbitrary memory loads / atomics in `post_insts` to preserve read/write order.
                return false;
            } else if op == LLVMOpcode::LLVMCall
                && !is_pure_math_callee_name(&fn_name(LLVMGetCalledValue(cur)))
            {
                return false;
            }
            // Reject `post_insts` that tap intermediate values inside `cascade_set`
            // (other than `cascade_out`), since `wf.body`/`wf.epil` only expose `cascade_out`.
            let n_ops = LLVMGetNumOperands(cur) as u32;
            let lim = if op == LLVMOpcode::LLVMCall {
                n_ops.saturating_sub(1)
            } else {
                n_ops
            };
            for oi in 0..lim {
                let opnd = LLVMGetOperand(cur, oi);
                if cascade_set.contains(&opnd) && opnd != cascade_out {
                    return false;
                }
            }
            post_insts.push(cur);
        }
        cur = LLVMGetNextInstruction(cur);
    }

    // Collect every value defined in `bb` that has an external use (outside `bb`).
    // Every such value must either be a cascade state PHI backedge (whose value at
    // `m = N - 1` is `epil_states[pi][s]`) or a tail PHI / `post_inst` produced at
    // the end of the epilogue. Only insert backedge values so a PHI that is also
    // another PHI's backedge (e.g. DF-II `w1 = back(w2)`) is never overwritten.
    let mut cascade_live_out_lane: HashMap<LLVMValueRef, (usize, usize)> = HashMap::new();
    for (s, nodes_s) in stage_nodes.iter().enumerate().take(w) {
        for (pi, &p_node_idx) in tmpl.phi_indices.iter().enumerate() {
            if let Some(back_idx) = tmpl.nodes[p_node_idx].phi_back {
                let b_val = nodes_s[back_idx];
                cascade_live_out_lane.insert(b_val, (pi, s));
            }
        }
    }
    let tail_phi_set: HashSet<LLVMValueRef> = tail_phis.iter().map(|&(p, _, _)| p).collect();
    let post_set: HashSet<LLVMValueRef> = post_insts.iter().copied().collect();
    let mut live_outs: Vec<LLVMValueRef> = Vec::new();
    let mut scan = LLVMGetFirstInstruction(bb);
    while !scan.is_null() {
        let mut has_ext = false;
        let mut u = LLVMGetFirstUse(scan);
        while !u.is_null() {
            let ui = LLVMIsAInstruction(LLVMGetUser(u));
            if ui.is_null() || LLVMGetInstructionParent(ui) != bb {
                has_ext = true;
                break;
            }
            u = LLVMGetNextUse(u);
        }
        if has_ext {
            let ok_live = cascade_live_out_lane.contains_key(&scan)
                || tail_phi_set.contains(&scan)
                || post_set.contains(&scan);
            if !ok_live {
                return false;
            }
            live_outs.push(scan);
        }
        scan = LLVMGetNextInstruction(scan);
    }

    // If any live-out value has direct external users (not already mediated by an
    // existing PHI in `lp.exit`), we will insert a 2-incoming `wf.lcssa` PHI
    // `[bb, wf_epil]` in `lp.exit`, which is valid only when `bb` is `lp.exit`'s
    // sole predecessor.
    let needs_new_exit_phi = live_outs.iter().any(|&lo| {
        let mut u = LLVMGetFirstUse(lo);
        while !u.is_null() {
            let ui = LLVMIsAInstruction(LLVMGetUser(u));
            if !ui.is_null()
                && LLVMGetInstructionParent(ui) != bb
                && !(LLVMGetInstructionParent(ui) == lp.exit
                    && LLVMGetInstructionOpcode(ui) == LLVMOpcode::LLVMPHI)
            {
                return true;
            }
            u = LLVMGetNextUse(u);
        }
        false
    });
    if needs_new_exit_phi {
        let mut pred_count = 0usize;
        let mut scan_bb = LLVMGetFirstBasicBlock(function);
        while !scan_bb.is_null() {
            let term = LLVMGetBasicBlockTerminator(scan_bb);
            if !term.is_null() {
                let ns = LLVMGetNumSuccessors(term);
                for si in 0..ns {
                    if LLVMGetSuccessor(term, si) == lp.exit {
                        pred_count += 1;
                    }
                }
            }
            scan_bb = LLVMGetNextBasicBlock(scan_bb);
        }
        if pred_count != 1 {
            return false;
        }
    }

    // Also make sure every stage PHI has a preheader init value.
    let mut phi_inits: Vec<Vec<LLVMValueRef>> = Vec::with_capacity(tmpl.phi_indices.len());
    for &p_node_idx in &tmpl.phi_indices {
        let mut inits = Vec::with_capacity(w);
        for nodes_s in stage_nodes.iter().take(w) {
            let Some(iv_val) = phi_incoming_for(nodes_s[p_node_idx], lp.preheader) else {
                return false;
            };
            inits.push(iv_val);
        }
        phi_inits.push(inits);
    }

    for &(_, _, back) in &tail_phis {
        if cascade_set.contains(&back) && back != cascade_out {
            return false;
        }
    }

    // Pre-validate that every template node can be lowered to `<W x T>` and
    // pre-resolve intrinsic declarations before mutating `lp.preheader` or
    // appending wavefront blocks.
    let vec_ty = LLVMVectorType(tmpl.fp_ty, width);
    let mut resolved_calls: Vec<Option<(LLVMValueRef, LLVMTypeRef)>> =
        Vec::with_capacity(tmpl.nodes.len());
    for tn in &tmpl.nodes {
        match tn.opcode {
            LLVMOpcode::LLVMPHI
            | LLVMOpcode::LLVMFNeg
            | LLVMOpcode::LLVMFAdd
            | LLVMOpcode::LLVMFSub
            | LLVMOpcode::LLVMFMul => {
                resolved_calls.push(None);
            }
            LLVMOpcode::LLVMCall => {
                let Some(cname) = tn.callee_name.as_deref() else {
                    return false;
                };
                let Some(vname) = fma_vec_name(cname, vec_ty) else {
                    return false;
                };
                let Some(target) = get_or_declare_ternary_intrinsic(module, &vname, vec_ty) else {
                    return false;
                };
                resolved_calls.push(Some(target));
            }
            _ => return false,
        }
    }
    for &p_idx in &tmpl.phi_indices {
        if tmpl.nodes[p_idx].phi_back.is_none() {
            return false;
        }
    }

    // Validate audio read/write width compatibility before mutating `function` IR.
    let Some(audio_guard) =
        AudioAliasGuardPlan::new(&write_bases, &read_bases, &iv, Some(w as u64))
    else {
        return false;
    };

    // Build the wavefront fast path guarded by `N >= W` (+ audio disjoint/in-place guard).
    let i32_ty = LLVMInt32TypeInContext(context);
    let b = LLVMCreateBuilderInContext(context);

    let wf_pre = LLVMAppendBasicBlockInContext(context, function, c"wf.pre".as_ptr());
    let wf_body = LLVMAppendBasicBlockInContext(context, function, c"wf.body".as_ptr());
    let wf_epil = LLVMAppendBasicBlockInContext(context, function, c"wf.epil".as_ptr());

    // Guard in `lp.preheader`: `iv.end >= W` (respecting latch signedness) and
    // audio writes disjoint-or-equal to reads. Erase `ph_term` first so
    // multi-channel pairwise fallback blocks can split cleanly from `lp.preheader`.
    LLVMInstructionEraseFromParent(ph_term);
    LLVMPositionBuilderAtEnd(b, lp.preheader);
    let c_w = LLVMConstInt(iv.ty, w as u64, 0);
    let len_pred = match iv.latch_kind {
        CanonicalLatchKind::Signed => LLVMIntPredicate::LLVMIntSGE,
        CanonicalLatchKind::Unsigned | CanonicalLatchKind::Eq => LLVMIntPredicate::LLVMIntUGE,
    };
    let mut ok = LLVMBuildICmp(b, len_pred, iv.end, c_w, c"wf.lenok".as_ptr());
    if let Some(ag) = audio_guard.emit(context, module, b, &iv) {
        ok = LLVMBuildAnd(b, ok, ag, c"wf.ok".as_ptr());
    }
    let guard_exit_bb = LLVMGetInsertBlock(b);
    let gbr = LLVMBuildCondBr(b, ok, wf_pre, bb);
    mark_likely_branch(context, gbr);

    // 1. Prologue in `wf.pre`: pack `inv_vecs` & initial `state_vecs`, run `W - 1` masked steps.
    LLVMPositionBuilderAtEnd(b, wf_pre);
    let mut inv_vecs = Vec::with_capacity(tmpl.inv_count);
    for ii in 0..tmpl.inv_count {
        let first = stage_invs[0][ii];
        let all_same = stage_invs
            .iter()
            .take(w)
            .skip(1)
            .all(|invs| invs[ii] == first);
        let v = if all_same {
            let ins = LLVMBuildInsertElement(
                b,
                LLVMGetPoison(vec_ty),
                first,
                LLVMConstInt(i32_ty, 0, 0),
                c"wf.sp".as_ptr(),
            );
            let zmask = LLVMConstNull(LLVMVectorType(i32_ty, width));
            LLVMBuildShuffleVector(b, ins, LLVMGetPoison(vec_ty), zmask, c"wf.splat".as_ptr())
        } else {
            let mut acc = LLVMGetPoison(vec_ty);
            for (s, invs) in stage_invs.iter().enumerate().take(w) {
                acc = LLVMBuildInsertElement(
                    b,
                    acc,
                    invs[ii],
                    LLVMConstInt(i32_ty, s as u64, 0),
                    c"wf.c".as_ptr(),
                );
            }
            acc
        };
        inv_vecs.push(v);
    }

    let mut cur_states: Vec<LLVMValueRef> = Vec::with_capacity(phi_inits.len());
    for inits in &phi_inits {
        let mut acc = LLVMGetPoison(vec_ty);
        for (s, &init_v) in inits.iter().enumerate() {
            acc = LLVMBuildInsertElement(
                b,
                acc,
                init_v,
                LLVMConstInt(i32_ty, s as u64, 0),
                c"wf.s0".as_ptr(),
            );
        }
        cur_states.push(acc);
    }

    let mut cur_x = LLVMConstNull(vec_ty);
    for p in 0..(w - 1) {
        let mut pmap: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
        iv.insert_mapped(b, bb, LLVMConstInt(iv.ty, p as u64, 0), &mut pmap);
        clone_inst_list(b, &pre_insts, &mut pmap);
        let x0 = pmap.get(&cascade_in).copied().unwrap_or(cascade_in);
        let x_step =
            LLVMBuildInsertElement(b, cur_x, x0, LLVMConstInt(i32_ty, 0, 0), c"wf.px".as_ptr());
        let (y_step, next_s) =
            emit_wavefront_step(b, &tmpl, &resolved_calls, x_step, &cur_states, &inv_vecs);
        let mask = build_const_lane_mask(context, width, 0, p + 1);
        for (si, ns) in next_s.into_iter().enumerate() {
            cur_states[si] = LLVMBuildSelect(b, mask, ns, cur_states[si], c"wf.ps".as_ptr());
        }
        cur_x = build_shift_right_one(context, b, y_step, vec_ty, width);
    }
    LLVMBuildBr(b, wf_body);

    // 2. Steady-state loop `wf.body`: `t = W - 1 .. N - 1` (`m = t - (W - 1) = 0 .. N - W`).
    LLVMPositionBuilderAtEnd(b, wf_body);
    let t_phi = LLVMBuildPhi(b, iv.ty, c"wf.t".as_ptr());
    let mut t_iv = [LLVMConstInt(iv.ty, (w - 1) as u64, 0)];
    let mut t_ib = [wf_pre];
    LLVMAddIncoming(t_phi, t_iv.as_mut_ptr(), t_ib.as_mut_ptr(), 1);

    let m_phi = LLVMBuildPhi(b, iv.ty, c"wf.m".as_ptr());
    let mut m_iv = [LLVMConstInt(iv.ty, 0, 0)];
    let mut m_ib = [wf_pre];
    LLVMAddIncoming(m_phi, m_iv.as_mut_ptr(), m_ib.as_mut_ptr(), 1);

    let x_phi = LLVMBuildPhi(b, vec_ty, c"wf.x".as_ptr());
    let mut x_iv = [cur_x];
    let mut x_ib = [wf_pre];
    LLVMAddIncoming(x_phi, x_iv.as_mut_ptr(), x_ib.as_mut_ptr(), 1);

    let mut state_phis: Vec<LLVMValueRef> = Vec::with_capacity(cur_states.len());
    for &cs in &cur_states {
        let sp = LLVMBuildPhi(b, vec_ty, c"wf.st".as_ptr());
        let mut sv = [cs];
        let mut sb = [wf_pre];
        LLVMAddIncoming(sp, sv.as_mut_ptr(), sb.as_mut_ptr(), 1);
        state_phis.push(sp);
    }

    let mut tail_body_phis: Vec<LLVMValueRef> = Vec::with_capacity(tail_phis.len());
    for &(orig_p, init, _) in &tail_phis {
        let tp = LLVMBuildPhi(b, LLVMTypeOf(orig_p), c"wf.tp".as_ptr());
        let mut tv = [init];
        let mut tb = [wf_pre];
        LLVMAddIncoming(tp, tv.as_mut_ptr(), tb.as_mut_ptr(), 1);
        tail_body_phis.push(tp);
    }

    let mut bmap: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    iv.insert_mapped(b, bb, t_phi, &mut bmap);
    clone_inst_list(b, &pre_insts, &mut bmap);
    let x0_body = bmap.get(&cascade_in).copied().unwrap_or(cascade_in);
    let x_cur = LLVMBuildInsertElement(
        b,
        x_phi,
        x0_body,
        LLVMConstInt(i32_ty, 0, 0),
        c"wf.xin".as_ptr(),
    );
    let (y_body, next_states_body) =
        emit_wavefront_step(b, &tmpl, &resolved_calls, x_cur, &state_phis, &inv_vecs);
    let y_out_body = LLVMBuildExtractElement(
        b,
        y_body,
        LLVMConstInt(i32_ty, (w - 1) as u64, 0),
        c"wf.yout".as_ptr(),
    );
    let x_next_body = build_shift_right_one(context, b, y_body, vec_ty, width);

    // Run `post_insts` for output sample `m_phi`.
    let mut post_bmap: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    iv.insert_mapped(b, bb, m_phi, &mut post_bmap);
    post_bmap.insert(cascade_out, y_out_body);
    for (ti, &(orig_p, _, _)) in tail_phis.iter().enumerate() {
        post_bmap.insert(orig_p, tail_body_phis[ti]);
    }
    clone_inst_list(b, &post_insts, &mut post_bmap);

    let t_next = iv.build_iv_add(b, t_phi, LLVMConstInt(iv.ty, 1, 0), c"wf.tn");
    let m_next = iv.build_iv_add(b, m_phi, LLVMConstInt(iv.ty, 1, 0), c"wf.mn");
    let mut tn_v = [t_next];
    let mut tn_b = [wf_body];
    LLVMAddIncoming(t_phi, tn_v.as_mut_ptr(), tn_b.as_mut_ptr(), 1);
    let mut mn_v = [m_next];
    let mut mn_b = [wf_body];
    LLVMAddIncoming(m_phi, mn_v.as_mut_ptr(), mn_b.as_mut_ptr(), 1);
    let mut xn_v = [x_next_body];
    let mut xn_b = [wf_body];
    LLVMAddIncoming(x_phi, xn_v.as_mut_ptr(), xn_b.as_mut_ptr(), 1);
    for (si, &ns) in next_states_body.iter().enumerate() {
        let mut sv = [ns];
        let mut sb = [wf_body];
        LLVMAddIncoming(state_phis[si], sv.as_mut_ptr(), sb.as_mut_ptr(), 1);
    }
    let mut tail_after_body: Vec<LLVMValueRef> = Vec::with_capacity(tail_phis.len());
    for (ti, &(_, _, back)) in tail_phis.iter().enumerate() {
        let nb = post_bmap.get(&back).copied().unwrap_or(back);
        let mut tv = [nb];
        let mut tb = [wf_body];
        LLVMAddIncoming(tail_body_phis[ti], tv.as_mut_ptr(), tb.as_mut_ptr(), 1);
        tail_after_body.push(nb);
    }
    let body_done = LLVMBuildICmp(
        b,
        LLVMIntPredicate::LLVMIntEQ,
        t_next,
        iv.end,
        c"wf.done".as_ptr(),
    );
    LLVMBuildCondBr(b, body_done, wf_epil, wf_body);

    // 3. Epilogue in `wf.epil`: `e = 0 .. W - 2` (`m = (N - W + 1) + e`).
    LLVMPositionBuilderAtEnd(b, wf_epil);
    let mut epil_states = next_states_body;
    let mut epil_x = x_next_body;
    let mut epil_tail = tail_after_body;
    let mut epil_m = m_next;
    let mut last_post_map: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    let mut last_tail_prev: Vec<LLVMValueRef> = Vec::new();

    for e in 0..(w - 1) {
        let (y_step, next_s) =
            emit_wavefront_step(b, &tmpl, &resolved_calls, epil_x, &epil_states, &inv_vecs);
        let mask = build_const_lane_mask(context, width, e + 1, w);
        for (si, ns) in next_s.into_iter().enumerate() {
            epil_states[si] = LLVMBuildSelect(b, mask, ns, epil_states[si], c"wf.es".as_ptr());
        }
        let y_out = LLVMBuildExtractElement(
            b,
            y_step,
            LLVMConstInt(i32_ty, (w - 1) as u64, 0),
            c"wf.eout".as_ptr(),
        );
        epil_x = build_shift_right_one(context, b, y_step, vec_ty, width);

        last_tail_prev = epil_tail.clone();
        let mut emap: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
        iv.insert_mapped(b, bb, epil_m, &mut emap);
        emap.insert(cascade_out, y_out);
        for (ti, &(orig_p, _, _)) in tail_phis.iter().enumerate() {
            emap.insert(orig_p, epil_tail[ti]);
        }
        clone_inst_list(b, &post_insts, &mut emap);
        for (ti, &(_, _, back)) in tail_phis.iter().enumerate() {
            epil_tail[ti] = emap.get(&back).copied().unwrap_or(back);
        }
        if e + 1 < w - 1 {
            epil_m = iv.build_iv_add(b, epil_m, LLVMConstInt(iv.ty, 1, 0), c"wf.em");
        }
        last_post_map = emap;
    }

    // Extract final scalar live-outs in `wf.epil`.
    let mut wf_exit_vals: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    for &lo in &live_outs {
        if let Some(&(pi, lane)) = cascade_live_out_lane.get(&lo) {
            let ex = LLVMBuildExtractElement(
                b,
                epil_states[pi],
                LLVMConstInt(i32_ty, lane as u64, 0),
                c"wf.fin".as_ptr(),
            );
            wf_exit_vals.insert(lo, ex);
        } else if let Some(ti) = tail_phis.iter().position(|&(p, _, _)| p == lo) {
            wf_exit_vals.insert(lo, last_tail_prev[ti]);
        } else if let Some(&mv) = last_post_map.get(&lo) {
            wf_exit_vals.insert(lo, mv);
        }
    }

    // Wire `wf.epil -> lp.exit` and merge every live-out value via exit PHIs.
    LLVMBuildBr(b, lp.exit);
    let existing_exit_phis = header_phis(lp.exit);
    let mut patched_existing: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    for &ephi in &existing_exit_phis {
        if let Some(orig_v) = phi_incoming_for(ephi, bb) {
            if let Some(&wf_v) = wf_exit_vals.get(&orig_v) {
                let mut v = [wf_v];
                let mut eb = [wf_epil];
                LLVMAddIncoming(ephi, v.as_mut_ptr(), eb.as_mut_ptr(), 1);
                patched_existing.entry(orig_v).or_insert(ephi);
            } else {
                let mut v = [orig_v];
                let mut eb = [wf_epil];
                LLVMAddIncoming(ephi, v.as_mut_ptr(), eb.as_mut_ptr(), 1);
            }
        }
    }
    let exit_phi_b = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(exit_phi_b, LLVMGetFirstInstruction(lp.exit));
    for &lo in &live_outs {
        let Some(&wf_v) = wf_exit_vals.get(&lo) else {
            continue;
        };
        // Rewrite any direct external users outside `bb` (not already mediated
        // through an `lp.exit` PHI) to use either the patched existing PHI or a
        // newly inserted `wf.lcssa` merge PHI so SSA dominance holds.
        let mut direct_ext_users: Vec<LLVMValueRef> = Vec::new();
        let mut u = LLVMGetFirstUse(lo);
        while !u.is_null() {
            let ui = LLVMIsAInstruction(LLVMGetUser(u));
            if !ui.is_null()
                && LLVMGetInstructionParent(ui) != bb
                && !(LLVMGetInstructionParent(ui) == lp.exit
                    && LLVMGetInstructionOpcode(ui) == LLVMOpcode::LLVMPHI)
            {
                direct_ext_users.push(ui);
            }
            u = LLVMGetNextUse(u);
        }
        if !direct_ext_users.is_empty() {
            let mphi = if let Some(&ephi) = patched_existing.get(&lo) {
                ephi
            } else {
                let p = LLVMBuildPhi(exit_phi_b, LLVMTypeOf(lo), c"wf.lcssa".as_ptr());
                let mut vals = [lo, wf_v];
                let mut bbs = [bb, wf_epil];
                LLVMAddIncoming(p, vals.as_mut_ptr(), bbs.as_mut_ptr(), 2);
                p
            };
            for ui in direct_ext_users {
                let n = LLVMGetNumOperands(ui) as u32;
                for oi in 0..n {
                    if LLVMGetOperand(ui, oi) == lo {
                        LLVMSetOperand(ui, oi, mphi);
                    }
                }
            }
        }
    }
    LLVMDisposeBuilder(exit_phi_b);
    LLVMDisposeBuilder(b);
    super::settled_loop::retarget_header_phis(context, bb, lp.preheader, guard_exit_bb);
    true
}

/// Returns true if `op` is a lane-wise integer binary opcode.
fn is_lane_wise_int_binop(op: LLVMOpcode) -> bool {
    matches!(
        op,
        LLVMOpcode::LLVMAdd
            | LLVMOpcode::LLVMSub
            | LLVMOpcode::LLVMMul
            | LLVMOpcode::LLVMAnd
            | LLVMOpcode::LLVMOr
            | LLVMOpcode::LLVMXor
            | LLVMOpcode::LLVMShl
            | LLVMOpcode::LLVMLShr
            | LLVMOpcode::LLVMAShr
    )
}

/// Returns true if scalar integer value `root` feeds a `getelementptr` inside `bb`
/// within a small chain of scalar integer index arithmetic (e.g. ring-buffer /
/// delay-line pointer `((idx - tap) & mask)`).
unsafe fn feeds_gep_index_in_block(root: LLVMValueRef, bb: LLVMBasicBlockRef) -> bool {
    let mut visited: HashSet<LLVMValueRef> = HashSet::new();
    let mut q: VecDeque<(LLVMValueRef, u8)> = VecDeque::new();
    visited.insert(root);
    q.push_back((root, 0));
    while let Some((cur, depth)) = q.pop_front() {
        if depth >= 5 {
            continue;
        }
        let mut u = LLVMGetFirstUse(cur);
        while !u.is_null() {
            let ui = LLVMIsAInstruction(LLVMGetUser(u));
            if !ui.is_null() && LLVMGetInstructionParent(ui) == bb {
                let op = LLVMGetInstructionOpcode(ui);
                if op == LLVMOpcode::LLVMGetElementPtr {
                    return true;
                }
                if (is_lane_wise_int_binop(op)
                    || matches!(
                        op,
                        LLVMOpcode::LLVMZExt | LLVMOpcode::LLVMSExt | LLVMOpcode::LLVMTrunc
                    ))
                    && visited.insert(ui)
                {
                    q.push_back((ui, depth + 1));
                }
            }
            u = LLVMGetNextUse(u);
        }
    }
    false
}

/// Peel scalar-only integer lanes out of SLP-packed `<W x iN>` loop-carried PHIs
/// when a lane is only ever consumed via `extractelement` and either:
/// - undergoes a scalar->vector->scalar round-trip (`insertelement` or 2-input
///   `shufflevector` blend inside the loop), or
/// - feeds memory address computation (`getelementptr`, e.g. a delay/ring-buffer
///   write index that LLVM's SLP packed alongside oscillator phase vectors).
///
/// The peeled lane becomes an independent scalar `iN` PHI updated in GPR, while
/// the remaining vector lanes stay intact and the peeled lane is poisoned at the
/// vector PHI boundary so `instcombine` eliminates dead blends and extracts.
unsafe fn peel_scalar_integer_phi_lanes(context: LLVMContextRef, lp: &SimpleLoop) -> bool {
    if lp.blocks.len() != 1 || lp.header != lp.latch || lp.preheader == lp.header {
        return false;
    }
    let bb = lp.header;
    let pre = lp.preheader;
    let i32_ty = LLVMInt32TypeInContext(context);
    let poison_elem = LLVMGetUndefMaskElem();

    #[derive(Clone)]
    enum LaneExpr {
        Phi,
        Scalar(LLVMValueRef),
        ConstOrInv {
            vec: LLVMValueRef,
            lane: usize,
        },
        Poison,
        Copy {
            src: (LLVMValueRef, usize),
        },
        BinOp {
            op: LLVMOpcode,
            lhs: (LLVMValueRef, usize),
            rhs: (LLVMValueRef, usize),
            inst: LLVMValueRef,
        },
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn trace_back(
        v: LLVMValueRef,
        l: usize,
        vphi: LLVMValueRef,
        target_lane: usize,
        bb: LLVMBasicBlockRef,
        poison_elem: i32,
        visiting: &mut HashSet<(LLVMValueRef, usize)>,
        memo: &mut HashMap<(LLVMValueRef, usize), LaneExpr>,
        saw_insert_or_blend: &mut bool,
    ) -> bool {
        if memo.contains_key(&(v, l)) {
            return true;
        }
        if v == vphi {
            if l != target_lane {
                return false;
            }
            memo.insert((v, l), LaneExpr::Phi);
            return true;
        }
        if !visiting.insert((v, l)) {
            return false;
        }
        let ok = if LLVMIsPoison(v) != 0 || LLVMIsUndef(v) != 0 {
            memo.insert((v, l), LaneExpr::Poison);
            true
        } else {
            let inst = LLVMIsAInstruction(v);
            if inst.is_null() || LLVMGetInstructionParent(inst) != bb {
                memo.insert((v, l), LaneExpr::ConstOrInv { vec: v, lane: l });
                true
            } else {
                let op = LLVMGetInstructionOpcode(inst);
                match op {
                    LLVMOpcode::LLVMInsertElement => {
                        let w = LLVMGetVectorSize(LLVMTypeOf(inst));
                        if let Some(ins_l) = const_lane_index(LLVMGetOperand(inst, 2), w) {
                            if ins_l == l {
                                *saw_insert_or_blend = true;
                                memo.insert((v, l), LaneExpr::Scalar(LLVMGetOperand(inst, 1)));
                                true
                            } else {
                                let src = (LLVMGetOperand(inst, 0), l);
                                if trace_back(
                                    src.0,
                                    src.1,
                                    vphi,
                                    target_lane,
                                    bb,
                                    poison_elem,
                                    visiting,
                                    memo,
                                    saw_insert_or_blend,
                                ) {
                                    memo.insert((v, l), LaneExpr::Copy { src });
                                    true
                                } else {
                                    false
                                }
                            }
                        } else {
                            false
                        }
                    }
                    LLVMOpcode::LLVMShuffleVector => {
                        let op0 = LLVMGetOperand(inst, 0);
                        let op1 = LLVMGetOperand(inst, 1);
                        let w0 = LLVMGetVectorSize(LLVMTypeOf(op0)) as i32;
                        let out_w = LLVMGetVectorSize(LLVMTypeOf(inst));
                        let mut uses_op0 = false;
                        let mut uses_op1 = false;
                        for i in 0..out_w {
                            let mi = LLVMGetMaskValue(inst, i);
                            if mi != poison_elem && mi >= 0 {
                                if mi < w0 {
                                    uses_op0 = true;
                                } else {
                                    uses_op1 = true;
                                }
                            }
                        }
                        if uses_op0 && uses_op1 {
                            *saw_insert_or_blend = true;
                        }
                        let m = LLVMGetMaskValue(inst, l as u32);
                        if m == poison_elem || m < 0 {
                            memo.insert((v, l), LaneExpr::Poison);
                            true
                        } else {
                            let src = if m < w0 {
                                (op0, m as usize)
                            } else {
                                (op1, (m - w0) as usize)
                            };
                            if trace_back(
                                src.0,
                                src.1,
                                vphi,
                                target_lane,
                                bb,
                                poison_elem,
                                visiting,
                                memo,
                                saw_insert_or_blend,
                            ) {
                                memo.insert((v, l), LaneExpr::Copy { src });
                                true
                            } else {
                                false
                            }
                        }
                    }
                    _ if is_lane_wise_int_binop(op) => {
                        let lhs = (LLVMGetOperand(inst, 0), l);
                        let rhs = (LLVMGetOperand(inst, 1), l);
                        if trace_back(
                            lhs.0,
                            lhs.1,
                            vphi,
                            target_lane,
                            bb,
                            poison_elem,
                            visiting,
                            memo,
                            saw_insert_or_blend,
                        ) && trace_back(
                            rhs.0,
                            rhs.1,
                            vphi,
                            target_lane,
                            bb,
                            poison_elem,
                            visiting,
                            memo,
                            saw_insert_or_blend,
                        ) {
                            memo.insert((v, l), LaneExpr::BinOp { op, lhs, rhs, inst });
                            true
                        } else {
                            false
                        }
                    }
                    _ => false,
                }
            }
        };
        visiting.remove(&(v, l));
        ok
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn emit_lane_expr(
        key: (LLVMValueRef, usize),
        scalar_phi: LLVMValueRef,
        elem_ty: LLVMTypeRef,
        i32_ty: LLVMTypeRef,
        pre: LLVMBasicBlockRef,
        b: LLVMBuilderRef,
        memo: &HashMap<(LLVMValueRef, usize), LaneExpr>,
        emitted: &mut HashMap<(LLVMValueRef, usize), LLVMValueRef>,
    ) -> Option<LLVMValueRef> {
        if let Some(&v) = emitted.get(&key) {
            return Some(v);
        }
        let expr = memo.get(&key)?.clone();
        let val = match expr {
            LaneExpr::Phi => scalar_phi,
            LaneExpr::Scalar(s) => s,
            LaneExpr::Poison => LLVMGetPoison(elem_ty),
            LaneExpr::ConstOrInv { vec, lane } => {
                let term = LLVMGetBasicBlockTerminator(pre);
                LLVMPositionBuilderBefore(b, term);
                LLVMBuildExtractElement(
                    b,
                    vec,
                    LLVMConstInt(i32_ty, lane as u64, 0),
                    c"peel.inv".as_ptr(),
                )
            }
            LaneExpr::Copy { src } => {
                emit_lane_expr(src, scalar_phi, elem_ty, i32_ty, pre, b, memo, emitted)?
            }
            LaneExpr::BinOp { op, lhs, rhs, inst } => {
                let lv = emit_lane_expr(lhs, scalar_phi, elem_ty, i32_ty, pre, b, memo, emitted)?;
                let rv = emit_lane_expr(rhs, scalar_phi, elem_ty, i32_ty, pre, b, memo, emitted)?;
                LLVMPositionBuilderBefore(b, inst);
                match op {
                    LLVMOpcode::LLVMAdd => LLVMBuildAdd(b, lv, rv, c"peel.add".as_ptr()),
                    LLVMOpcode::LLVMSub => LLVMBuildSub(b, lv, rv, c"peel.sub".as_ptr()),
                    LLVMOpcode::LLVMMul => LLVMBuildMul(b, lv, rv, c"peel.mul".as_ptr()),
                    LLVMOpcode::LLVMAnd => LLVMBuildAnd(b, lv, rv, c"peel.and".as_ptr()),
                    LLVMOpcode::LLVMOr => LLVMBuildOr(b, lv, rv, c"peel.or".as_ptr()),
                    LLVMOpcode::LLVMXor => LLVMBuildXor(b, lv, rv, c"peel.xor".as_ptr()),
                    LLVMOpcode::LLVMShl => LLVMBuildShl(b, lv, rv, c"peel.shl".as_ptr()),
                    LLVMOpcode::LLVMLShr => LLVMBuildLShr(b, lv, rv, c"peel.lshr".as_ptr()),
                    _ => LLVMBuildAShr(b, lv, rv, c"peel.ashr".as_ptr()),
                }
            }
        };
        emitted.insert(key, val);
        Some(val)
    }

    let phis = header_phis(bb);
    let b = LLVMCreateBuilderInContext(context);
    let mut changed_any = false;

    for vphi in phis {
        if LLVMCountIncoming(vphi) != 2 {
            continue;
        }
        let vty = LLVMTypeOf(vphi);
        if LLVMGetTypeKind(vty) != LLVMTypeKind::LLVMVectorTypeKind {
            continue;
        }
        let width = LLVMGetVectorSize(vty);
        let elem_ty = LLVMGetElementType(vty);
        if !(2..=8).contains(&width)
            || LLVMGetTypeKind(elem_ty) != LLVMTypeKind::LLVMIntegerTypeKind
        {
            continue;
        }

        for k in 0..(width as usize) {
            let (mut pre_idx, mut back_idx) = (None, None);
            for i in 0..2u32 {
                let ib = LLVMGetIncomingBlock(vphi, i);
                if ib == pre {
                    pre_idx = Some(i);
                } else if ib == bb {
                    back_idx = Some(i);
                }
            }
            let (Some(pre_idx), Some(back_idx)) = (pre_idx, back_idx) else {
                continue;
            };
            let init = LLVMGetIncomingValue(vphi, pre_idx);
            let back = LLVMGetIncomingValue(vphi, back_idx);
            if back == vphi {
                continue;
            }
            let back_inst = LLVMIsAInstruction(back);
            if back_inst.is_null() || LLVMGetInstructionParent(back_inst) != bb {
                continue;
            }

            // Trace backward from `(back, k)` to reconstruct lane `k`'s recurrence.
            let mut visiting: HashSet<(LLVMValueRef, usize)> = HashSet::new();
            let mut memo: HashMap<(LLVMValueRef, usize), LaneExpr> = HashMap::new();
            let mut saw_insert_or_blend = false;
            if !trace_back(
                back,
                k,
                vphi,
                k,
                bb,
                poison_elem,
                &mut visiting,
                &mut memo,
                &mut saw_insert_or_blend,
            ) {
                continue;
            }
            if matches!(memo.get(&(back, k)), Some(LaneExpr::Poison) | None) {
                continue;
            }
            // Ensure `(vphi, k)` is in `memo` even when an `insertelement` overwrote lane `k`
            // (so any `extractelement(vphi, k)` can still be mapped to `scalar_phi`).
            memo.entry((vphi, k)).or_insert(LaneExpr::Phi);

            // Forward safety check: verify every user of `(vphi, k)` and every in-block
            // `(v, l)` in `memo` that reads lane `l` is either:
            // - another node in `memo`,
            // - `vphi`'s backedge (when `v == back && l == k`),
            // - an `extractelement(v, l)` (which we will replace with the scalar value), or
            // - an in-block vector op whose affected lane eventually dies without escaping.
            let mut fwd_seen: HashSet<(LLVMValueRef, usize)> = HashSet::new();
            let mut fwd_q: VecDeque<(LLVMValueRef, usize)> = VecDeque::new();
            for &(v, l) in memo.keys() {
                let vi = LLVMIsAInstruction(v);
                if !vi.is_null() && LLVMGetInstructionParent(vi) == bb && fwd_seen.insert((v, l)) {
                    fwd_q.push_back((v, l));
                }
            }
            let mut extracts_to_replace: Vec<(LLVMValueRef, (LLVMValueRef, usize))> = Vec::new();
            let mut has_in_loop_extract = false;
            let mut feeds_gep = false;
            let mut safe = true;

            while let Some((v, l)) = fwd_q.pop_front() {
                let v_w = LLVMGetVectorSize(LLVMTypeOf(v));
                let mut u = LLVMGetFirstUse(v);
                while !u.is_null() {
                    let ui = LLVMIsAInstruction(LLVMGetUser(u));
                    if ui.is_null() {
                        safe = false;
                        break;
                    }
                    let uop = LLVMGetInstructionOpcode(ui);
                    if ui == vphi && v == back && l == k {
                        // Backedge into `vphi`: we poison lane `k` on this edge.
                        u = LLVMGetNextUse(u);
                        continue;
                    }
                    if uop == LLVMOpcode::LLVMExtractElement && LLVMGetOperand(ui, 0) == v {
                        let Some(el) = const_lane_index(LLVMGetOperand(ui, 1), v_w) else {
                            safe = false;
                            break;
                        };
                        if el == l {
                            if !memo.contains_key(&(v, l)) {
                                // An extract reads a side vector op derived from `(vphi, k)`
                                // that wasn't part of `memo`; stay conservative.
                                safe = false;
                                break;
                            }
                            if LLVMGetInstructionParent(ui) == bb {
                                has_in_loop_extract = true;
                                if feeds_gep_index_in_block(ui, bb) {
                                    feeds_gep = true;
                                }
                            }
                            extracts_to_replace.push((ui, (v, l)));
                        }
                        u = LLVMGetNextUse(u);
                        continue;
                    }
                    if LLVMGetInstructionParent(ui) != bb {
                        // Non-extract external user (e.g. LCSSA vector PHI or store): bail.
                        safe = false;
                        break;
                    }
                    match uop {
                        LLVMOpcode::LLVMInsertElement if LLVMGetOperand(ui, 0) == v => {
                            let Some(ins_l) = const_lane_index(LLVMGetOperand(ui, 2), v_w) else {
                                safe = false;
                                break;
                            };
                            if ins_l != l && fwd_seen.insert((ui, l)) {
                                fwd_q.push_back((ui, l));
                            }
                        }
                        LLVMOpcode::LLVMShuffleVector => {
                            let op0 = LLVMGetOperand(ui, 0);
                            let op1 = LLVMGetOperand(ui, 1);
                            let w0 = LLVMGetVectorSize(LLVMTypeOf(op0)) as i32;
                            let out_w = LLVMGetVectorSize(LLVMTypeOf(ui));
                            for out_i in 0..out_w {
                                let m = LLVMGetMaskValue(ui, out_i);
                                if m == poison_elem || m < 0 {
                                    continue;
                                }
                                let reads_v_l =
                                    (op0 == v && m == l as i32) || (op1 == v && m == w0 + l as i32);
                                if reads_v_l && fwd_seen.insert((ui, out_i as usize)) {
                                    fwd_q.push_back((ui, out_i as usize));
                                }
                            }
                        }
                        _ if is_lane_wise_int_binop(uop) => {
                            if fwd_seen.insert((ui, l)) {
                                fwd_q.push_back((ui, l));
                            }
                        }
                        _ => {
                            // Genuine vector consumer (e.g. `lshr -> uitofp`, `store`,
                            // `call`, or another PHI): lane `k` is used as a vector!
                            safe = false;
                            break;
                        }
                    }
                    u = LLVMGetNextUse(u);
                }
                if !safe {
                    break;
                }
            }

            if !safe || !has_in_loop_extract || !(saw_insert_or_blend || feeds_gep) {
                continue;
            }

            // Build scalar init in preheader, scalar PHI in `bb`, and scalar recurrence.
            let pre_term = LLVMGetBasicBlockTerminator(pre);
            LLVMPositionBuilderBefore(b, pre_term);
            let lane_c = LLVMConstInt(i32_ty, k as u64, 0);
            let scalar_init = LLVMBuildExtractElement(b, init, lane_c, c"peel.init".as_ptr());
            let poisoned_init = LLVMBuildInsertElement(
                b,
                init,
                LLVMGetPoison(elem_ty),
                lane_c,
                c"peel.pinit".as_ptr(),
            );

            LLVMPositionBuilderBefore(b, vphi);
            let scalar_phi = LLVMBuildPhi(b, elem_ty, c"peel.phi".as_ptr());

            let mut emitted: HashMap<(LLVMValueRef, usize), LLVMValueRef> = HashMap::new();
            let Some(scalar_back) = emit_lane_expr(
                (back, k),
                scalar_phi,
                elem_ty,
                i32_ty,
                pre,
                b,
                &memo,
                &mut emitted,
            ) else {
                LLVMInstructionEraseFromParent(scalar_phi);
                if !LLVMIsAInstruction(poisoned_init).is_null() {
                    LLVMInstructionEraseFromParent(poisoned_init);
                }
                if !LLVMIsAInstruction(scalar_init).is_null() {
                    LLVMInstructionEraseFromParent(scalar_init);
                }
                continue;
            };
            // Ensure every extracted `(v, l)` is materialized (e.g. `(vphi, k)`).
            let mut extract_repls: Vec<(LLVMValueRef, LLVMValueRef)> =
                Vec::with_capacity(extracts_to_replace.len());
            let mut emit_ok = true;
            for (ex_inst, key) in extracts_to_replace {
                if let Some(sv) = emit_lane_expr(
                    key,
                    scalar_phi,
                    elem_ty,
                    i32_ty,
                    pre,
                    b,
                    &memo,
                    &mut emitted,
                ) {
                    extract_repls.push((ex_inst, sv));
                } else {
                    emit_ok = false;
                    break;
                }
            }
            if !emit_ok {
                LLVMInstructionEraseFromParent(scalar_phi);
                if !LLVMIsAInstruction(poisoned_init).is_null() {
                    LLVMInstructionEraseFromParent(poisoned_init);
                }
                if !LLVMIsAInstruction(scalar_init).is_null() {
                    LLVMInstructionEraseFromParent(scalar_init);
                }
                continue;
            }

            // Resolve transitive replacements when an extracted scalar feeds an
            // `insertelement` whose lane is extracted again (e.g. `e0 -> scalar_phi`
            // and `ex2 -> e0`) so no `LLVMReplaceAllUsesWith` sees a freed instruction.
            let repl_map: HashMap<LLVMValueRef, LLVMValueRef> =
                extract_repls.iter().copied().collect();
            let resolve_repl = |mut v: LLVMValueRef| -> LLVMValueRef {
                for _ in 0..=repl_map.len() {
                    if let Some(&next_v) = repl_map.get(&v) {
                        if next_v == v {
                            break;
                        }
                        v = next_v;
                    } else {
                        break;
                    }
                }
                v
            };

            let resolved_back = resolve_repl(scalar_back);
            let mut in_vals = [scalar_init, resolved_back];
            let mut in_bbs = [pre, bb];
            LLVMAddIncoming(scalar_phi, in_vals.as_mut_ptr(), in_bbs.as_mut_ptr(), 2);

            for &(ex_inst, sv) in &extract_repls {
                let target = resolve_repl(sv);
                if target != ex_inst {
                    LLVMReplaceAllUsesWith(ex_inst, target);
                }
            }
            for &(ex_inst, _) in &extract_repls {
                if LLVMGetFirstUse(ex_inst).is_null() {
                    LLVMInstructionEraseFromParent(ex_inst);
                }
            }

            // Poison lane `k` on `vphi`'s preheader and backedge inputs so
            // `instcombine` eliminates dead blends/packs on the vector PHI.
            let mut mask_vals: Vec<LLVMValueRef> = Vec::with_capacity(width as usize);
            for i in 0..width {
                if i as usize == k {
                    mask_vals.push(LLVMGetPoison(i32_ty));
                } else {
                    mask_vals.push(LLVMConstInt(i32_ty, u64::from(i), 0));
                }
            }
            let mask_c = LLVMConstVector(mask_vals.as_mut_ptr(), mask_vals.len() as u32);
            let bb_term = LLVMGetBasicBlockTerminator(bb);
            LLVMPositionBuilderBefore(b, bb_term);
            let poisoned_back =
                LLVMBuildShuffleVector(b, back, LLVMGetPoison(vty), mask_c, c"peel.pback".as_ptr());
            LLVMSetOperand(vphi, pre_idx, poisoned_init);
            LLVMSetOperand(vphi, back_idx, poisoned_back);

            changed_any = true;
        }
    }

    LLVMDisposeBuilder(b);
    changed_any
}

/// Demote lane-wise vector instructions inside a single-block loop whose uses
/// across the function only ever read a single constant lane `k` (e.g. LLVM's
/// `SLPVectorizer` AltOp blending a scalar LCG `seed * 1103515245 + 12345` or
/// scalar IIR lane with unrelated vector lanes via `poison`-masked `mul`/`add`/
/// `sitofp`/`fadd` + `shufflevector`). Replaces the W-wide vector op with one
/// scalar op on lane `k` and rewrites blend shuffles into `insertelement`,
/// strictly reducing latency, register pressure, and XMM/GPR domain crossings
/// on every target.
unsafe fn scalarize_single_lane_vector_ops(context: LLVMContextRef, lp: &SimpleLoop) -> bool {
    if lp.blocks.len() != 1 || lp.header != lp.latch || lp.preheader == lp.header {
        return false;
    }
    let bb = lp.header;
    let i32_ty = LLVMInt32TypeInContext(context);
    let poison_elem = LLVMGetUndefMaskElem();
    let b = LLVMCreateBuilderInContext(context);
    let mut changed_any = false;

    for _ in 0..8 {
        let mut changed = false;
        let mut inst = LLVMGetFirstInstruction(bb);
        while !inst.is_null() {
            let next = LLVMGetNextInstruction(inst);
            let op = LLVMGetInstructionOpcode(inst);
            let is_binary_int = matches!(
                op,
                LLVMOpcode::LLVMAdd
                    | LLVMOpcode::LLVMSub
                    | LLVMOpcode::LLVMMul
                    | LLVMOpcode::LLVMAnd
                    | LLVMOpcode::LLVMOr
                    | LLVMOpcode::LLVMXor
                    | LLVMOpcode::LLVMShl
                    | LLVMOpcode::LLVMLShr
                    | LLVMOpcode::LLVMAShr
            );
            let is_binary_fp = matches!(
                op,
                LLVMOpcode::LLVMFAdd | LLVMOpcode::LLVMFSub | LLVMOpcode::LLVMFMul
            );
            let is_unary_fp = op == LLVMOpcode::LLVMFNeg;
            let is_cast = matches!(
                op,
                LLVMOpcode::LLVMSIToFP
                    | LLVMOpcode::LLVMUIToFP
                    | LLVMOpcode::LLVMFPToSI
                    | LLVMOpcode::LLVMFPToUI
                    | LLVMOpcode::LLVMZExt
                    | LLVMOpcode::LLVMSExt
                    | LLVMOpcode::LLVMTrunc
                    | LLVMOpcode::LLVMFPExt
                    | LLVMOpcode::LLVMFPTrunc
            );
            if !(is_binary_int || is_binary_fp || is_unary_fp || is_cast) {
                inst = next;
                continue;
            }
            let ty = LLVMTypeOf(inst);
            if LLVMGetTypeKind(ty) != LLVMTypeKind::LLVMVectorTypeKind {
                inst = next;
                continue;
            }
            let width = LLVMGetVectorSize(ty);
            if width < 2 {
                inst = next;
                continue;
            }
            let elem_ty = LLVMGetElementType(ty);

            // Verify every use reads at most one unique constant lane `target_lane`.
            enum LaneUse {
                Extract(LLVMValueRef),
                Shuffle {
                    user: LLVMValueRef,
                    other: LLVMValueRef,
                    is_lhs: bool,
                },
            }
            let mut target_lane: Option<usize> = None;
            let mut lane_uses: Vec<LaneUse> = Vec::new();
            let mut ok = true;
            let mut u = LLVMGetFirstUse(inst);
            while !u.is_null() {
                let ui = LLVMIsAInstruction(LLVMGetUser(u));
                if ui.is_null() {
                    ok = false;
                    break;
                }
                match LLVMGetInstructionOpcode(ui) {
                    LLVMOpcode::LLVMExtractElement if LLVMGetOperand(ui, 0) == inst => {
                        let Some(lane) = const_lane_index(LLVMGetOperand(ui, 1), width) else {
                            ok = false;
                            break;
                        };
                        if let Some(prev) = target_lane {
                            if prev != lane {
                                ok = false;
                                break;
                            }
                        } else {
                            target_lane = Some(lane);
                        }
                        lane_uses.push(LaneUse::Extract(ui));
                    }
                    LLVMOpcode::LLVMShuffleVector => {
                        let op0 = LLVMGetOperand(ui, 0);
                        let op1 = LLVMGetOperand(ui, 1);
                        if op0 == op1 {
                            ok = false;
                            break;
                        }
                        let is_lhs = op0 == inst;
                        let other = if is_lhs { op1 } else { op0 };
                        let out_w = LLVMGetVectorSize(LLVMTypeOf(ui));
                        let lo = if is_lhs { 0 } else { width as i32 };
                        let hi = lo + width as i32;
                        for i in 0..out_w {
                            let m = LLVMGetMaskValue(ui, i);
                            if m != poison_elem && m >= lo && m < hi {
                                let lane = (m - lo) as usize;
                                if let Some(prev) = target_lane {
                                    if prev != lane {
                                        ok = false;
                                        break;
                                    }
                                } else {
                                    target_lane = Some(lane);
                                }
                            }
                        }
                        if !ok {
                            break;
                        }
                        lane_uses.push(LaneUse::Shuffle {
                            user: ui,
                            other,
                            is_lhs,
                        });
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
                u = LLVMGetNextUse(u);
            }

            let Some(lane) = target_lane else {
                inst = next;
                continue;
            };
            if !ok || lane_uses.is_empty() {
                inst = next;
                continue;
            }
            // Do not scalarize a vector FP arithmetic op whose operands are
            // live multi-use vectors (e.g. complex/quadrature rotation
            // `fsub`/`fadd` AltOps consumed by a blend shuffle and an output
            // store). Scalarizing in that case adds lane extracts and an
            // insert without eliminating any vector arithmetic.
            if is_binary_fp || is_unary_fp {
                let n_ops = if is_unary_fp { 1 } else { 2 };
                let mut all_non_const_single_use = true;
                let mut has_poison_or_insert_op = false;
                for oi in 0..n_ops {
                    let opnd = LLVMGetOperand(inst, oi);
                    if !LLVMIsAConstant(opnd).is_null() {
                        if !LLVMIsAConstantAggregateZero(opnd).is_null() {
                            continue;
                        }
                        for l in 0..width {
                            if l as usize != lane {
                                let elt = LLVMGetAggregateElement(opnd, l);
                                if !elt.is_null()
                                    && (LLVMIsPoison(elt) != 0 || LLVMIsUndef(elt) != 0)
                                {
                                    has_poison_or_insert_op = true;
                                    break;
                                }
                            }
                        }
                    } else {
                        let op_inst = LLVMIsAInstruction(opnd);
                        if op_inst.is_null() || single_inst_user(op_inst) != Some(inst) {
                            all_non_const_single_use = false;
                            break;
                        }
                        if LLVMGetInstructionOpcode(op_inst) == LLVMOpcode::LLVMInsertElement {
                            has_poison_or_insert_op = true;
                        }
                    }
                }
                if !all_non_const_single_use || !has_poison_or_insert_op {
                    inst = next;
                    continue;
                }
            }

            LLVMPositionBuilderBefore(b, inst);
            let lane_c = LLVMConstInt(i32_ty, lane as u64, 0);
            let op0_s =
                LLVMBuildExtractElement(b, LLVMGetOperand(inst, 0), lane_c, c"sl.a".as_ptr());
            let scalar_res = if is_unary_fp {
                let r = LLVMBuildFNeg(b, op0_s, c"sl.neg".as_ptr());
                LLVMSetFastMathFlags(r, LLVMGetFastMathFlags(inst));
                r
            } else if is_cast {
                match op {
                    LLVMOpcode::LLVMSIToFP => {
                        LLVMBuildSIToFP(b, op0_s, elem_ty, c"sl.sitofp".as_ptr())
                    }
                    LLVMOpcode::LLVMUIToFP => {
                        LLVMBuildUIToFP(b, op0_s, elem_ty, c"sl.uitofp".as_ptr())
                    }
                    LLVMOpcode::LLVMFPToSI => {
                        LLVMBuildFPToSI(b, op0_s, elem_ty, c"sl.fptosi".as_ptr())
                    }
                    LLVMOpcode::LLVMFPToUI => {
                        LLVMBuildFPToUI(b, op0_s, elem_ty, c"sl.fptoui".as_ptr())
                    }
                    LLVMOpcode::LLVMZExt => LLVMBuildZExt(b, op0_s, elem_ty, c"sl.zext".as_ptr()),
                    LLVMOpcode::LLVMSExt => LLVMBuildSExt(b, op0_s, elem_ty, c"sl.sext".as_ptr()),
                    LLVMOpcode::LLVMTrunc => {
                        LLVMBuildTrunc(b, op0_s, elem_ty, c"sl.trunc".as_ptr())
                    }
                    LLVMOpcode::LLVMFPExt => {
                        LLVMBuildFPExt(b, op0_s, elem_ty, c"sl.fpext".as_ptr())
                    }
                    _ => LLVMBuildFPTrunc(b, op0_s, elem_ty, c"sl.fptrunc".as_ptr()),
                }
            } else {
                let op1_s =
                    LLVMBuildExtractElement(b, LLVMGetOperand(inst, 1), lane_c, c"sl.b".as_ptr());
                let r = match op {
                    LLVMOpcode::LLVMAdd => LLVMBuildAdd(b, op0_s, op1_s, c"sl.add".as_ptr()),
                    LLVMOpcode::LLVMSub => LLVMBuildSub(b, op0_s, op1_s, c"sl.sub".as_ptr()),
                    LLVMOpcode::LLVMMul => LLVMBuildMul(b, op0_s, op1_s, c"sl.mul".as_ptr()),
                    LLVMOpcode::LLVMAnd => LLVMBuildAnd(b, op0_s, op1_s, c"sl.and".as_ptr()),
                    LLVMOpcode::LLVMOr => LLVMBuildOr(b, op0_s, op1_s, c"sl.or".as_ptr()),
                    LLVMOpcode::LLVMXor => LLVMBuildXor(b, op0_s, op1_s, c"sl.xor".as_ptr()),
                    LLVMOpcode::LLVMShl => LLVMBuildShl(b, op0_s, op1_s, c"sl.shl".as_ptr()),
                    LLVMOpcode::LLVMLShr => LLVMBuildLShr(b, op0_s, op1_s, c"sl.lshr".as_ptr()),
                    LLVMOpcode::LLVMAShr => LLVMBuildAShr(b, op0_s, op1_s, c"sl.ashr".as_ptr()),
                    LLVMOpcode::LLVMFAdd => LLVMBuildFAdd(b, op0_s, op1_s, c"sl.fadd".as_ptr()),
                    LLVMOpcode::LLVMFSub => LLVMBuildFSub(b, op0_s, op1_s, c"sl.fsub".as_ptr()),
                    _ => LLVMBuildFMul(b, op0_s, op1_s, c"sl.fmul".as_ptr()),
                };
                if is_binary_fp {
                    LLVMSetFastMathFlags(r, LLVMGetFastMathFlags(inst));
                }
                r
            };

            let mut to_erase: Vec<LLVMValueRef> = Vec::new();
            for lu in lane_uses {
                match lu {
                    LaneUse::Extract(ui) => {
                        LLVMReplaceAllUsesWith(ui, scalar_res);
                        to_erase.push(ui);
                    }
                    LaneUse::Shuffle {
                        user: ui,
                        other,
                        is_lhs,
                    } => {
                        let out_ty = LLVMTypeOf(ui);
                        let out_w = LLVMGetVectorSize(out_ty);
                        let lo = if is_lhs { 0 } else { width as i32 };
                        let hi = lo + width as i32;
                        let other_lo = if is_lhs { width as i32 } else { 0 };
                        let mut insert_pos: Vec<u32> = Vec::new();
                        let mut other_mask: Vec<LLVMValueRef> = Vec::with_capacity(out_w as usize);
                        let mut any_other = false;
                        let mut is_identity_other = out_w == width;
                        for i in 0..out_w {
                            let m = LLVMGetMaskValue(ui, i);
                            if m == poison_elem || m < 0 {
                                other_mask.push(LLVMGetPoison(i32_ty));
                            } else if m >= lo && m < hi {
                                insert_pos.push(i);
                                other_mask.push(LLVMGetPoison(i32_ty));
                            } else {
                                any_other = true;
                                let om = m - other_lo;
                                if om != i as i32 {
                                    is_identity_other = false;
                                }
                                other_mask.push(LLVMConstInt(i32_ty, om as u64, 0));
                            }
                        }
                        LLVMPositionBuilderBefore(b, ui);
                        let mut cur = if !any_other {
                            LLVMGetPoison(out_ty)
                        } else if is_identity_other {
                            other
                        } else {
                            let mask_c =
                                LLVMConstVector(other_mask.as_mut_ptr(), other_mask.len() as u32);
                            LLVMBuildShuffleVector(
                                b,
                                other,
                                LLVMGetPoison(ty),
                                mask_c,
                                c"sl.shuf".as_ptr(),
                            )
                        };
                        for pos in insert_pos {
                            cur = LLVMBuildInsertElement(
                                b,
                                cur,
                                scalar_res,
                                LLVMConstInt(i32_ty, u64::from(pos), 0),
                                c"sl.ins".as_ptr(),
                            );
                        }
                        LLVMReplaceAllUsesWith(ui, cur);
                        to_erase.push(ui);
                    }
                }
            }
            for dead in to_erase {
                LLVMInstructionEraseFromParent(dead);
            }
            if LLVMGetFirstUse(inst).is_null() {
                LLVMInstructionEraseFromParent(inst);
            }
            changed = true;
            changed_any = true;
            // Restart scan after modifying users in the same block so `next` is never stale.
            break;
        }
        if !changed {
            break;
        }
    }

    LLVMDisposeBuilder(b);
    changed_any
}

/// Scalarize pure `<2 x T>` SLP islands (`insertelement -> fmul/fadd/fsub -> extractelement`)
/// inside single-block loops when one inserted scalar depends on the other inside `bb`.
/// Packing dependent scalars into `<2 x T>` (e.g. `diode_ladder` feedback) delays the earlier
/// lane until the later lane finishes and adds `vinsertps`/`vextractps` latency directly onto
/// the loop-carried critical path.
unsafe fn scalarize_dependent_slp_islands(context: LLVMContextRef, lp: &SimpleLoop) -> bool {
    if lp.blocks.len() != 1 || lp.header != lp.latch {
        return false;
    }
    let bb = lp.header;
    let i32_ty = LLVMInt32TypeInContext(context);
    let b = LLVMCreateBuilderInContext(context);
    let mut changed_any = false;

    unsafe fn reaches_in_block(
        src: LLVMValueRef,
        dst: LLVMValueRef,
        bb: LLVMBasicBlockRef,
    ) -> bool {
        if src == dst {
            return true;
        }
        let mut seen: HashSet<LLVMValueRef> = HashSet::new();
        let mut q: VecDeque<LLVMValueRef> = VecDeque::new();
        seen.insert(src);
        q.push_back(src);
        let mut budget = 64usize;
        while let Some(cur) = q.pop_front() {
            if budget == 0 {
                break;
            }
            budget -= 1;
            let mut u = LLVMGetFirstUse(cur);
            while !u.is_null() {
                let ui = LLVMIsAInstruction(LLVMGetUser(u));
                if !ui.is_null()
                    && LLVMGetInstructionParent(ui) == bb
                    && LLVMGetInstructionOpcode(ui) != LLVMOpcode::LLVMPHI
                {
                    if ui == dst {
                        return true;
                    }
                    if seen.insert(ui) {
                        q.push_back(ui);
                    }
                }
                u = LLVMGetNextUse(u);
            }
        }
        false
    }

    loop {
        let mut changed = false;
        let mut cur = LLVMGetFirstInstruction(bb);
        while !cur.is_null() {
            let inst = cur;
            cur = LLVMGetNextInstruction(cur);
            let op = LLVMGetInstructionOpcode(inst);
            if !matches!(
                op,
                LLVMOpcode::LLVMFAdd | LLVMOpcode::LLVMFSub | LLVMOpcode::LLVMFMul
            ) {
                continue;
            }
            let ty = LLVMTypeOf(inst);
            if LLVMGetTypeKind(ty) != LLVMTypeKind::LLVMVectorTypeKind
                || LLVMGetVectorSize(ty) != 2
                || !is_scalar_fp_ty(LLVMGetElementType(ty))
            {
                continue;
            }
            let mut extracts: Vec<(LLVMValueRef, usize)> = Vec::new();
            let mut all_extracts = true;
            let mut u = LLVMGetFirstUse(inst);
            while !u.is_null() {
                let ui = LLVMIsAInstruction(LLVMGetUser(u));
                if ui.is_null()
                    || LLVMGetInstructionParent(ui) != bb
                    || LLVMGetInstructionOpcode(ui) != LLVMOpcode::LLVMExtractElement
                    || LLVMGetOperand(ui, 0) != inst
                {
                    all_extracts = false;
                    break;
                }
                let Some(lane) = const_lane_index(LLVMGetOperand(ui, 1), 2) else {
                    all_extracts = false;
                    break;
                };
                extracts.push((ui, lane));
                u = LLVMGetNextUse(u);
            }
            if !all_extracts || extracts.is_empty() {
                continue;
            }
            let op0 = LLVMGetOperand(inst, 0);
            let op1 = LLVMGetOperand(inst, 1);
            let lanes0 = trace_vec_lanes(op0, bb, 2, 4);
            let lanes1 = trace_vec_lanes(op1, bb, 2, 4);
            let op0_is_ins = !LLVMIsAInstruction(op0).is_null()
                && LLVMGetInstructionParent(op0) == bb
                && LLVMGetInstructionOpcode(op0) == LLVMOpcode::LLVMInsertElement;
            let op1_is_ins = !LLVMIsAInstruction(op1).is_null()
                && LLVMGetInstructionParent(op1) == bb
                && LLVMGetInstructionOpcode(op1) == LLVMOpcode::LLVMInsertElement;
            if !op0_is_ins && !op1_is_ins {
                continue;
            }
            let dependent = (op0_is_ins
                && matches!(
                    (lanes0[0], lanes0[1]),
                    (Some(a), Some(b))
                        if reaches_in_block(a, b, bb) || reaches_in_block(b, a, bb)
                ))
                || (op1_is_ins
                    && matches!(
                        (lanes1[0], lanes1[1]),
                        (Some(a), Some(b))
                            if reaches_in_block(a, b, bb) || reaches_in_block(b, a, bb)
                    ));
            if !dependent {
                continue;
            }
            let fmf = LLVMGetFastMathFlags(inst);
            let mut scalar_pair: [Option<LLVMValueRef>; 2] = [None, None];
            let mut needed_lanes = [false; 2];
            for &(_, lane) in &extracts {
                needed_lanes[lane] = true;
            }
            LLVMPositionBuilderBefore(b, inst);
            for lane in 0..2usize {
                if !needed_lanes[lane] {
                    continue;
                }
                let lc = LLVMConstInt(i32_ty, lane as u64, 0);
                let a = lanes0[lane]
                    .unwrap_or_else(|| LLVMBuildExtractElement(b, op0, lc, c"unslp.l".as_ptr()));
                let rhs = lanes1[lane]
                    .unwrap_or_else(|| LLVMBuildExtractElement(b, op1, lc, c"unslp.r".as_ptr()));
                let r = match op {
                    LLVMOpcode::LLVMFAdd => LLVMBuildFAdd(b, a, rhs, c"unslp.add".as_ptr()),
                    LLVMOpcode::LLVMFSub => LLVMBuildFSub(b, a, rhs, c"unslp.sub".as_ptr()),
                    _ => LLVMBuildFMul(b, a, rhs, c"unslp.mul".as_ptr()),
                };
                LLVMSetFastMathFlags(r, fmf);
                scalar_pair[lane] = Some(r);
            }
            for (ex, lane) in extracts {
                if let Some(r) = scalar_pair[lane] {
                    LLVMReplaceAllUsesWith(ex, r);
                    LLVMInstructionEraseFromParent(ex);
                }
            }
            if LLVMGetFirstUse(inst).is_null() {
                LLVMInstructionEraseFromParent(inst);
            }
            changed = true;
            changed_any = true;
            break;
        }
        if !changed {
            break;
        }
    }

    LLVMDisposeBuilder(b);
    changed_any
}

/// Run serial-cascade SLP cleanup and automatic wavefront SIMD vectorization
/// across all `onda_process*` functions.
pub(super) unsafe fn optimize_cascades(
    module: LLVMModuleRef,
    target_machine: LLVMTargetMachineRef,
    opt_level: LLVMCodeGenOptLevel,
    tuning: TargetTuning,
) -> Result<bool, MirCodegenError> {
    if opt_level == LLVMCodeGenOptLevel::LLVMCodeGenLevelNone {
        return Ok(false);
    }
    let context = LLVMGetModuleContext(module);
    let mut changed_any = false;
    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        if is_process_function(function) {
            let mut fn_changed = false;
            // Run up to 3 rounds so breaking inner narrow `<4 x float>` SLP PHIs
            // (e.g. ARM64 NEON) exposes widening concat `<8 x float>` PHIs for
            // scalarization in the next round.
            for _ in 0..3 {
                let mut round_changed = false;
                let loops = find_innermost_loops(function);
                for lp in &loops {
                    round_changed |= break_serial_cascade_slp(context, module, lp);
                    round_changed |= peel_scalar_integer_phi_lanes(context, lp);
                    round_changed |= scalarize_single_lane_vector_ops(context, lp);
                    round_changed |= scalarize_dependent_slp_islands(context, lp);
                }
                if !round_changed {
                    break;
                }
                fn_changed = true;
            }
            let run_cleanup = |func: LLVMValueRef| -> Result<(), MirCodegenError> {
                run_function_passes(
                    func,
                    c"instcombine<no-verify-fixpoint>,simplifycfg,loop-simplify,lcssa,loop-mssa(licm),dce",
                    target_machine,
                    "failed to simplify wavefront cascade loop",
                )
            };
            if fn_changed {
                // Erase dead vector pack/extract glue left by `break_serial_cascade_slp`
                // before extracting scalar cascade stages (so `outputs.len() == 1` holds).
                run_cleanup(function)?;
            }
            // Re-discover loops (in case `break_serial_cascade_slp` split an exit edge)
            // and attempt wavefront SIMD vectorization on each single-block cascade.
            let loops2 = find_innermost_loops(function);
            let mut wf_changed = false;
            for lp in &loops2 {
                wf_changed |= wavefront_vectorize_cascade(context, module, function, lp, tuning);
            }
            if fn_changed || wf_changed {
                changed_any = true;
            }
            if wf_changed {
                // Clean up constant guards (`256 >= 8`), simplify CFG, and fold vector
                // shuffles without re-running SLP (which would re-pack serial cascades).
                run_cleanup(function)?;
            }
        }
        function = LLVMGetNextFunction(function);
    }
    Ok(changed_any)
}

#[cfg(test)]
mod tests {
    use super::*;
    use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyFunction};

    #[test]
    fn peel_scalar_integer_phi_lanes_handles_chained_extract_insert_extract() {
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"peel_chain_test".as_ptr(), ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let v2i32_ty = LLVMVectorType(i32_ty, 2);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let void_ty = LLVMVoidTypeInContext(ctx);
            let mut params = [v2i32_ty, ptr_ty, i32_ty];
            let fn_ty = LLVMFunctionType(void_ty, params.as_mut_ptr(), 3, 0);
            let func = LLVMAddFunction(module, c"onda_process_peel".as_ptr(), fn_ty);

            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            LLVMPositionBuilderAtEnd(b, pre);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let init_vec = LLVMGetParam(func, 0);
            let base_ptr = LLVMGetParam(func, 1);
            let n_param = LLVMGetParam(func, 2);

            let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
            let mut iv_v = [LLVMConstInt(i32_ty, 0, 0)];
            let mut iv_b = [pre];
            LLVMAddIncoming(iv, iv_v.as_mut_ptr(), iv_b.as_mut_ptr(), 1);

            let vphi = LLVMBuildPhi(b, v2i32_ty, c"vphi".as_ptr());
            let mut vp_v = [init_vec];
            let mut vp_b = [pre];
            LLVMAddIncoming(vphi, vp_v.as_mut_ptr(), vp_b.as_mut_ptr(), 1);

            // `%e0 = extractelement %vphi, 0`
            // `%back = insertelement %vphi, %e0, 0` (identity re-insert of `%e0`)
            // `%ex2 = extractelement %back, 0` (feeds GEP, maps to `%e0` in `extract_repls`)
            let c0 = LLVMConstInt(i32_ty, 0, 0);
            let e0 = LLVMBuildExtractElement(b, vphi, c0, c"e0".as_ptr());
            let back = LLVMBuildInsertElement(b, vphi, e0, c0, c"back".as_ptr());
            let mut b_v = [back];
            let mut b_b = [body];
            LLVMAddIncoming(vphi, b_v.as_mut_ptr(), b_b.as_mut_ptr(), 1);

            let ex2 = LLVMBuildExtractElement(b, back, c0, c"ex2".as_ptr());
            let mut gep_idx = [ex2];
            let p = LLVMBuildGEP2(b, i32_ty, base_ptr, gep_idx.as_mut_ptr(), 1, c"p".as_ptr());
            LLVMBuildStore(b, e0, p);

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
            let changed = peel_scalar_integer_phi_lanes(ctx, &loops[0]);
            assert!(changed, "expected chained lane 0 to peel cleanly");
            assert_eq!(
                LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0,
                "function IR must verify cleanly after peeling chained extract/insert/extract"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn wavefront_vectorize_cascade_declines_output_store_before_input_load() {
        // Regression: `wavefront_vectorize_cascade` runs `pre_insts` (`load in[t]`)
        // ahead of `post_insts` (`store out[m]`). If an `AudioOutput` store precedes
        // an `AudioInput` load in `bb`, in-place `in == out` would observe the
        // overwritten output in the original loop rather than the pre-loop input.
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"wf_order_test".as_ptr(), ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let void_ty = LLVMVoidTypeInContext(ctx);
            let mut params = [ptr_ty, ptr_ty, i32_ty];
            let fn_ty = LLVMFunctionType(void_ty, params.as_mut_ptr(), 3, 0);
            let func = LLVMAddFunction(module, c"onda_process_wf_ord".as_ptr(), fn_ty);

            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let in_p = LLVMGetParam(func, 0);
            let out_p = LLVMGetParam(func, 1);
            let n_param = LLVMGetParam(func, 2);

            LLVMPositionBuilderAtEnd(b, pre);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
            let y_prev = LLVMBuildPhi(b, f32_ty, c"y.prev".as_ptr());
            let mut s_phis = Vec::new();
            for s in 0..4 {
                let sp = LLVMBuildPhi(b, f32_ty, c"st".as_ptr());
                let mut sv = [LLVMConstReal(f32_ty, 0.0)];
                let mut sb = [pre];
                LLVMAddIncoming(sp, sv.as_mut_ptr(), sb.as_mut_ptr(), 1);
                s_phis.push(sp);
                let _ = s;
            }

            // Store `out[iv] = y_prev` BEFORE loading `in[iv]` into the 4-stage cascade.
            let mut out_idx = [iv];
            let out_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idx.as_mut_ptr(), 1, c"op".as_ptr());
            LLVMBuildStore(b, y_prev, out_gep);

            let mut in_idx = [iv];
            let in_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, in_p, in_idx.as_mut_ptr(), 1, c"ip".as_ptr());
            let mut sig = LLVMBuildLoad2(b, f32_ty, in_gep, c"x".as_ptr());
            let c_a = LLVMConstReal(f32_ty, 0.25);
            let c_b = LLVMConstReal(f32_ty, 0.75);
            for &sp in &s_phis {
                let t0 = LLVMBuildFMul(b, sig, c_a, c"t0".as_ptr());
                let t1 = LLVMBuildFMul(b, sp, c_b, c"t1".as_ptr());
                let y = LLVMBuildFAdd(b, t0, t1, c"y".as_ptr());
                let mut bv = [y];
                let mut bb_in = [body];
                LLVMAddIncoming(sp, bv.as_mut_ptr(), bb_in.as_mut_ptr(), 1);
                sig = y;
            }

            let iv_next = LLVMBuildAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());
            let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), iv_next];
            let mut iv_bs = [pre, body];
            LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
            let mut yp_vs = [LLVMConstReal(f32_ty, 0.0), sig];
            let mut yp_bs = [pre, body];
            LLVMAddIncoming(y_prev, yp_vs.as_mut_ptr(), yp_bs.as_mut_ptr(), 2);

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
            let tuning = TargetTuning::from_hardware(16, 16, 16, false, false);
            let changed = wavefront_vectorize_cascade(ctx, module, func, &loops[0], tuning);
            assert!(
                !changed,
                "must decline wavefront vectorization when AudioOutput store precedes AudioInput load"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn wavefront_vectorize_cascade_wrapping_eq_iv_omits_nsw_and_verifies() {
        use llvm_sys::core::{LLVMDisposeMessage, LLVMPrintValueToString};

        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"wf_eq_iv_test".as_ptr(), ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let void_ty = LLVMVoidTypeInContext(ctx);
            let mut params = [ptr_ty, ptr_ty, i32_ty];
            let fn_ty = LLVMFunctionType(void_ty, params.as_mut_ptr(), 3, 0);
            let func = LLVMAddFunction(module, c"onda_process_wf_eq".as_ptr(), fn_ty);

            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let in_p = LLVMGetParam(func, 0);
            let out_p = LLVMGetParam(func, 1);
            let n_param = LLVMGetParam(func, 2);

            LLVMPositionBuilderAtEnd(b, pre);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
            let mut s_phis = Vec::new();
            for _ in 0..4 {
                let sp = LLVMBuildPhi(b, f32_ty, c"st".as_ptr());
                let mut sv = [LLVMConstReal(f32_ty, 0.0)];
                let mut sb = [pre];
                LLVMAddIncoming(sp, sv.as_mut_ptr(), sb.as_mut_ptr(), 1);
                s_phis.push(sp);
            }

            let mut in_idx = [iv];
            let in_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, in_p, in_idx.as_mut_ptr(), 1, c"ip".as_ptr());
            let mut sig = LLVMBuildLoad2(b, f32_ty, in_gep, c"x".as_ptr());
            let c_a = LLVMConstReal(f32_ty, 0.25);
            let c_b = LLVMConstReal(f32_ty, 0.75);
            for &sp in &s_phis {
                let t0 = LLVMBuildFMul(b, sig, c_a, c"t0".as_ptr());
                let t1 = LLVMBuildFMul(b, sp, c_b, c"t1".as_ptr());
                let y = LLVMBuildFAdd(b, t0, t1, c"y".as_ptr());
                let mut bv = [y];
                let mut bb_in = [body];
                LLVMAddIncoming(sp, bv.as_mut_ptr(), bb_in.as_mut_ptr(), 1);
                sig = y;
            }
            let mut out_idx = [iv];
            let out_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idx.as_mut_ptr(), 1, c"op".as_ptr());
            LLVMBuildStore(b, sig, out_gep);

            // Wrapping `add` + `icmp eq` (`CanonicalLatchKind::Eq`).
            let iv_next = LLVMBuildAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());
            let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), iv_next];
            let mut iv_bs = [pre, body];
            LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
            let done = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntEQ,
                iv_next,
                n_param,
                c"done".as_ptr(),
            );
            LLVMBuildCondBr(b, done, exit, body);

            LLVMPositionBuilderAtEnd(b, exit);
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            let loops = find_innermost_loops(func);
            assert_eq!(loops.len(), 1);
            let tuning = TargetTuning::from_hardware(16, 16, 16, false, false);
            let changed = wavefront_vectorize_cascade(ctx, module, func, &loops[0], tuning);
            assert!(changed, "expected 4-stage cascade to wavefront-vectorize");
            assert_eq!(
                LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0,
                "function IR must verify cleanly after wavefront vectorization"
            );

            let ir_ptr = LLVMPrintValueToString(func);
            let ir = std::ffi::CStr::from_ptr(ir_ptr)
                .to_string_lossy()
                .into_owned();
            LLVMDisposeMessage(ir_ptr);
            assert!(
                !ir.contains("%wf.tn = add nsw")
                    && !ir.contains("%wf.mn = add nsw")
                    && !ir.contains("%wf.em = add nsw"),
                "wrapping Eq IV must not emit `add nsw` in wavefront counters:\n{ir}"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn wavefront_vectorize_cascade_maps_iv_back_in_pre_and_post() {
        // Regression: when `iv.back` (`iv + 1`) is referenced in `pre_insts`
        // and/or `post_insts`, `wavefront_vectorize_cascade` must remap `iv.back`
        // in prologue, body, and epilogue blocks so SSA dominance holds.
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"wf_ivb_test".as_ptr(), ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let void_ty = LLVMVoidTypeInContext(ctx);
            let mut params = [ptr_ty, ptr_ty, i32_ty];
            let fn_ty = LLVMFunctionType(void_ty, params.as_mut_ptr(), 3, 0);
            let func = LLVMAddFunction(module, c"onda_process_wf_ivb".as_ptr(), fn_ty);

            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let in_p = LLVMGetParam(func, 0);
            let out_p = LLVMGetParam(func, 1);
            let n_param = LLVMGetParam(func, 2);

            LLVMPositionBuilderAtEnd(b, pre);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
            let mut s_phis = Vec::new();
            for _ in 0..4 {
                let sp = LLVMBuildPhi(b, f32_ty, c"st".as_ptr());
                let mut sv = [LLVMConstReal(f32_ty, 0.0)];
                let mut sb = [pre];
                LLVMAddIncoming(sp, sv.as_mut_ptr(), sb.as_mut_ptr(), 1);
                s_phis.push(sp);
            }
            let iv_next = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());

            // `pre_insts` uses `iv.back`.
            let mut in_idx = [iv];
            let in_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, in_p, in_idx.as_mut_ptr(), 1, c"ip".as_ptr());
            let x_raw = LLVMBuildLoad2(b, f32_ty, in_gep, c"x".as_ptr());
            let pre_ivb = LLVMBuildSIToFP(b, iv_next, f32_ty, c"pre.ivb".as_ptr());
            let mut sig = LLVMBuildFAdd(b, x_raw, pre_ivb, c"xin".as_ptr());

            let c_a = LLVMConstReal(f32_ty, 0.25);
            let c_b = LLVMConstReal(f32_ty, 0.75);
            for &sp in &s_phis {
                let t0 = LLVMBuildFMul(b, sig, c_a, c"t0".as_ptr());
                let t1 = LLVMBuildFMul(b, sp, c_b, c"t1".as_ptr());
                let y = LLVMBuildFAdd(b, t0, t1, c"y".as_ptr());
                let mut bv = [y];
                let mut bb_in = [body];
                LLVMAddIncoming(sp, bv.as_mut_ptr(), bb_in.as_mut_ptr(), 1);
                sig = y;
            }

            // `post_insts` also uses `iv.back`.
            let post_ivb = LLVMBuildSIToFP(b, iv_next, f32_ty, c"post.ivb".as_ptr());
            let out_v = LLVMBuildFAdd(b, sig, post_ivb, c"outv".as_ptr());
            let mut out_idx = [iv];
            let out_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idx.as_mut_ptr(), 1, c"op".as_ptr());
            LLVMBuildStore(b, out_v, out_gep);

            let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), iv_next];
            let mut iv_bs = [pre, body];
            LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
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
            let tuning = TargetTuning::from_hardware(16, 16, 16, false, false);
            let changed = wavefront_vectorize_cascade(ctx, module, func, &loops[0], tuning);
            assert!(
                changed,
                "expected 4-stage cascade using iv.back to wavefront-vectorize"
            );
            assert_eq!(
                LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0,
                "wavefront function IR must verify cleanly when pre/post use iv.back"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn break_serial_cascade_slp_replaces_all_external_uses_with_multi_operand_user() {
        use llvm_sys::core::{LLVMDisposeMessage, LLVMPrintValueToString};

        // Regression: replacing external uses of a scalarized vector value while
        // walking its intrusive use-list would jump onto `packed`'s use-list when
        // an external user referenced `v` in multiple operands, leaving subsequent
        // external users (and thus the original vector cascade) attached.
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"unslp_ext_test".as_ptr(), ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let v2f32_ty = LLVMVectorType(f32_ty, 2);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let mut params = [v2f32_ty, i32_ty];
            let fn_ty = LLVMFunctionType(v2f32_ty, params.as_mut_ptr(), 2, 0);
            let func = LLVMAddFunction(module, c"onda_process_unslp_ext".as_ptr(), fn_ty);

            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let init_v = LLVMGetParam(func, 0);
            let n_param = LLVMGetParam(func, 1);

            LLVMPositionBuilderAtEnd(b, pre);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
            let vphi = LLVMBuildPhi(b, v2f32_ty, c"vphi".as_ptr());

            let c0 = LLVMConstInt(i32_ty, 0, 0);
            let c1 = LLVMConstInt(i32_ty, 1, 0);
            let e0 = LLVMBuildExtractElement(b, vphi, c0, c"e0".as_ptr());
            let e1 = LLVMBuildExtractElement(b, vphi, c1, c"e1".as_ptr());
            let s0 = LLVMBuildFAdd(b, e0, LLVMConstReal(f32_ty, 1.0), c"s0".as_ptr());
            let s1 = LLVMBuildFAdd(b, e1, s0, c"s1".as_ptr());
            let ins0 = LLVMBuildInsertElement(b, LLVMGetPoison(v2f32_ty), s0, c0, c"ins0".as_ptr());
            let back = LLVMBuildInsertElement(b, ins0, s1, c1, c"back".as_ptr());

            let iv_next = LLVMBuildAdd(b, iv, c1, c"iv.n".as_ptr());
            let mut iv_vs = [c0, iv_next];
            let mut iv_bs = [pre, body];
            LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
            let mut vp_vs = [init_v, back];
            let mut vp_bs = [pre, body];
            LLVMAddIncoming(vphi, vp_vs.as_mut_ptr(), vp_bs.as_mut_ptr(), 2);

            let cmp = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntSLT,
                iv_next,
                n_param,
                c"c".as_ptr(),
            );
            LLVMBuildCondBr(b, cmp, body, exit);

            // Two external users of `back`: create the single-operand user first and
            // the duplicate-operand user second so LLVM's LIFO use-list puts both
            // uses of `ext_dup` ahead of `ext_other`.
            LLVMPositionBuilderAtEnd(b, exit);
            let two_v = LLVMConstVector(
                [LLVMConstReal(f32_ty, 2.0), LLVMConstReal(f32_ty, 2.0)].as_mut_ptr(),
                2,
            );
            let ext_other = LLVMBuildFMul(b, back, two_v, c"ext.other".as_ptr());
            let ext_dup = LLVMBuildFAdd(b, back, back, c"ext.dup".as_ptr());
            let sum = LLVMBuildFAdd(b, ext_dup, ext_other, c"ext.sum".as_ptr());
            LLVMBuildRet(b, sum);
            LLVMDisposeBuilder(b);

            let loops = find_innermost_loops(func);
            assert_eq!(loops.len(), 1);
            let changed = break_serial_cascade_slp(ctx, module, &loops[0]);
            assert!(changed, "expected serial cascade vector PHI to scalarize");
            assert_eq!(
                LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0,
                "function IR must verify cleanly after scalarizing live-out cascade"
            );

            let ir_ptr = LLVMPrintValueToString(func);
            let ir = std::ffi::CStr::from_ptr(ir_ptr)
                .to_string_lossy()
                .into_owned();
            LLVMDisposeMessage(ir_ptr);
            assert!(
                !ir.contains("phi <2 x float>"),
                "original vector PHI must be fully detached and erased:\n{ir}"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }
}
