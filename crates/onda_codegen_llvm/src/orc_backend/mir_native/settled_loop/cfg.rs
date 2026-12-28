//! Shared single-exit loop discovery, CFG cloning, and SSA exit-edge wiring
//! helpers used by `settled_loop` and sibling LLVM loop passes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CString;

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::{LLVMAtomicOrdering, LLVMIntPredicate, LLVMOpcode, LLVMTypeKind};

use super::super::inline_math::mark_likely_branch;

pub(in super::super) struct SimpleLoop {
    pub(in super::super) preheader: LLVMBasicBlockRef,
    pub(in super::super) header: LLVMBasicBlockRef,
    pub(in super::super) latch: LLVMBasicBlockRef,
    /// Block inside the loop carrying the edge to `exit` (`latch` for normal
    /// loops, or `header` for 2x-unrolled loops with an unconditional latch).
    pub(in super::super) exit_from: LLVMBasicBlockRef,
    pub(in super::super) exit: LLVMBasicBlockRef,
    /// `true` if `latch` branches to `header` on true and `exit` on false
    /// (meaningful when `exit_from == latch`).
    pub(in super::super) continue_on_true: bool,
    /// Blocks in topological order from `header` to `latch`.
    pub(in super::super) blocks: Vec<LLVMBasicBlockRef>,
    pub(in super::super) block_set: HashSet<LLVMBasicBlockRef>,
    /// Whether `exit_from` is the sole predecessor of `exit`.
    pub(in super::super) exit_only_from_exit_block: bool,
}

pub(in super::super) unsafe fn is_volatile_or_atomic(inst: LLVMValueRef) -> bool {
    LLVMGetVolatile(inst) != 0
        || LLVMGetOrdering(inst) != LLVMAtomicOrdering::LLVMAtomicOrderingNotAtomic
}

pub(in super::super) unsafe fn fn_name(function: LLVMValueRef) -> String {
    let mut len = 0;
    let ptr = LLVMGetValueName2(function, &mut len);
    String::from_utf8_lossy(std::slice::from_raw_parts(ptr.cast::<u8>(), len)).into_owned()
}

type BlockEdgeMap = HashMap<LLVMBasicBlockRef, Vec<LLVMBasicBlockRef>>;

unsafe fn collect_cfg(
    function: LLVMValueRef,
) -> (Vec<LLVMBasicBlockRef>, BlockEdgeMap, BlockEdgeMap) {
    let mut blocks = Vec::new();
    let mut preds: HashMap<LLVMBasicBlockRef, Vec<LLVMBasicBlockRef>> = HashMap::new();
    let mut succs: HashMap<LLVMBasicBlockRef, Vec<LLVMBasicBlockRef>> = HashMap::new();
    let mut bb = LLVMGetFirstBasicBlock(function);
    while !bb.is_null() {
        blocks.push(bb);
        preds.entry(bb).or_default();
        let term = LLVMGetBasicBlockTerminator(bb);
        let mut s = Vec::new();
        if !term.is_null() {
            let n = LLVMGetNumSuccessors(term);
            for i in 0..n {
                let target = LLVMGetSuccessor(term, i);
                s.push(target);
                preds.entry(target).or_default().push(bb);
            }
        }
        succs.insert(bb, s);
        bb = LLVMGetNextBasicBlock(bb);
    }
    (blocks, preds, succs)
}

pub(in super::super) unsafe fn find_innermost_loops(function: LLVMValueRef) -> Vec<SimpleLoop> {
    let (all_blocks, preds, succs) = collect_cfg(function);
    let mut found = Vec::new();
    let mut used_headers = HashSet::new();

    for &latch in &all_blocks {
        let term = LLVMGetBasicBlockTerminator(latch);
        if term.is_null() || LLVMGetInstructionOpcode(term) != LLVMOpcode::LLVMBr {
            continue;
        }
        let n_succ = LLVMGetNumSuccessors(term);
        // Candidate `(header, exit_from, exit, continue_on_true)` tuples:
        // - Latch-exiting loop: conditional `br` at `latch` (`n_succ == 2`).
        // - 2x-unrolled header-exiting loop: unconditional `br label %header`
        //   at `latch` (`n_succ == 1`) with conditional exit `br` at `header`.
        let mut candidates: Vec<(
            LLVMBasicBlockRef,
            LLVMBasicBlockRef,
            LLVMBasicBlockRef,
            bool,
        )> = Vec::new();
        if n_succ == 2 {
            let s0 = LLVMGetSuccessor(term, 0);
            let s1 = LLVMGetSuccessor(term, 1);
            if s0 != s1 {
                candidates.push((s0, latch, s1, true));
                candidates.push((s1, latch, s0, false));
            }
        } else if n_succ == 1 {
            let header = LLVMGetSuccessor(term, 0);
            if header != latch {
                let h_term = LLVMGetBasicBlockTerminator(header);
                if !h_term.is_null()
                    && LLVMGetInstructionOpcode(h_term) == LLVMOpcode::LLVMBr
                    && LLVMGetNumSuccessors(h_term) == 2
                {
                    let hs0 = LLVMGetSuccessor(h_term, 0);
                    let hs1 = LLVMGetSuccessor(h_term, 1);
                    if hs0 != hs1 {
                        candidates.push((header, header, hs0, false));
                        candidates.push((header, header, hs1, true));
                    }
                }
            }
        }

        for (header, exit_from, exit, continue_on_true) in candidates {
            if used_headers.contains(&header) {
                continue;
            }
            let mut body_set = HashSet::new();
            body_set.insert(header);
            if latch != header {
                body_set.insert(latch);
                let mut q = VecDeque::new();
                q.push_back(latch);
                while let Some(cur) = q.pop_front() {
                    if let Some(ps) = preds.get(&cur) {
                        for &p in ps {
                            if body_set.insert(p) {
                                q.push_back(p);
                            }
                        }
                    }
                }
            }
            if body_set.len() > 128 || body_set.contains(&exit) {
                continue;
            }
            let Some(h_preds) = preds.get(&header) else {
                continue;
            };
            if h_preds.len() != 2 {
                continue;
            }
            let preheader = if h_preds[0] == latch && !body_set.contains(&h_preds[1]) {
                h_preds[1]
            } else if h_preds[1] == latch && !body_set.contains(&h_preds[0]) {
                h_preds[0]
            } else {
                continue;
            };
            let mut valid = true;
            for &b in &body_set {
                let b_term = LLVMGetBasicBlockTerminator(b);
                if b_term.is_null()
                    || !matches!(
                        LLVMGetInstructionOpcode(b_term),
                        LLVMOpcode::LLVMBr | LLVMOpcode::LLVMSwitch
                    )
                {
                    valid = false;
                    break;
                }
                if b != header
                    && preds
                        .get(&b)
                        .is_none_or(|ps| ps.is_empty() || ps.iter().any(|p| !body_set.contains(p)))
                {
                    valid = false;
                    break;
                }
                if b != latch {
                    let Some(ss) = succs.get(&b) else {
                        valid = false;
                        break;
                    };
                    if ss.is_empty() {
                        valid = false;
                        break;
                    }
                    if b == exit_from {
                        // Header-exiting loop: allow only the single `exit` edge
                        // outside `body_set`, and require all other successors inside.
                        if ss.iter().any(|&s| s != exit && !body_set.contains(&s))
                            || !ss.iter().any(|&s| body_set.contains(&s))
                        {
                            valid = false;
                            break;
                        }
                    } else if ss.iter().any(|s| !body_set.contains(s)) {
                        valid = false;
                        break;
                    }
                }
            }
            if !valid {
                continue;
            }
            let mut indeg: HashMap<LLVMBasicBlockRef, usize> =
                body_set.iter().map(|&b| (b, 0usize)).collect();
            for &b in &body_set {
                if b == latch {
                    continue;
                }
                if let Some(ss) = succs.get(&b) {
                    for &s in ss {
                        if let Some(d) = indeg.get_mut(&s) {
                            *d += 1;
                        }
                    }
                }
            }
            let mut q = VecDeque::new();
            if indeg.get(&header) == Some(&0) {
                q.push_back(header);
            }
            let mut topo = Vec::with_capacity(body_set.len());
            while let Some(u) = q.pop_front() {
                topo.push(u);
                if u == latch {
                    continue;
                }
                if let Some(ss) = succs.get(&u) {
                    for &v in ss {
                        if let Some(d) = indeg.get_mut(&v) {
                            *d -= 1;
                            if *d == 0 {
                                q.push_back(v);
                            }
                        }
                    }
                }
            }
            if topo.len() != body_set.len()
                || topo.first() != Some(&header)
                || topo.last() != Some(&latch)
            {
                continue;
            }
            let exit_only_from_exit_block = preds
                .get(&exit)
                .is_some_and(|ps| ps.len() == 1 && ps[0] == exit_from);
            used_headers.insert(header);
            found.push(SimpleLoop {
                preheader,
                header,
                latch,
                exit_from,
                exit,
                continue_on_true,
                blocks: topo,
                block_set: body_set,
                exit_only_from_exit_block,
            });
            break;
        }
    }
    found
}

/// Return all blocks in `lp` that execute unconditionally on every iteration
/// (i.e., every dominator of `lp.latch` inside `lp.blocks`, always including
/// `lp.header` and `lp.latch`).
pub(super) unsafe fn unconditional_loop_blocks(lp: &SimpleLoop) -> HashSet<LLVMBasicBlockRef> {
    let mut must = HashSet::new();
    must.insert(lp.header);
    must.insert(lp.latch);
    if lp.blocks.len() <= 2 {
        return must;
    }
    // In this single-entry/single-exit acyclic DAG, a block `skip` executes
    // unconditionally iff removing `skip` disconnects `header` from `latch`.
    for &skip in &lp.blocks {
        if skip == lp.header || skip == lp.latch {
            continue;
        }
        let mut seen = HashSet::new();
        let mut q = VecDeque::new();
        seen.insert(lp.header);
        q.push_back(lp.header);
        let mut reaches_latch = false;
        while let Some(u) = q.pop_front() {
            if u == lp.latch {
                reaches_latch = true;
                break;
            }
            let term = LLVMGetBasicBlockTerminator(u);
            if term.is_null() {
                continue;
            }
            let n = LLVMGetNumSuccessors(term);
            for i in 0..n {
                let v = LLVMGetSuccessor(term, i);
                if v != skip && lp.block_set.contains(&v) && seen.insert(v) {
                    q.push_back(v);
                }
            }
        }
        if !reaches_latch {
            must.insert(skip);
        }
    }
    must
}

pub(super) unsafe fn loop_instruction_count(lp: &SimpleLoop) -> usize {
    let mut count = 0usize;
    for &bb in &lp.blocks {
        let mut inst = LLVMGetFirstInstruction(bb);
        while !inst.is_null() {
            count += 1;
            inst = LLVMGetNextInstruction(inst);
        }
    }
    count
}

pub(in super::super) unsafe fn header_phis(header: LLVMBasicBlockRef) -> Vec<LLVMValueRef> {
    let mut phis = Vec::new();
    let mut inst = LLVMGetFirstInstruction(header);
    while !inst.is_null() && LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMPHI {
        phis.push(inst);
        inst = LLVMGetNextInstruction(inst);
    }
    phis
}

pub(in super::super) unsafe fn phi_incoming_for(
    phi: LLVMValueRef,
    bb: LLVMBasicBlockRef,
) -> Option<LLVMValueRef> {
    let n = LLVMCountIncoming(phi);
    for i in 0..n {
        if LLVMGetIncomingBlock(phi, i) == bb {
            return Some(LLVMGetIncomingValue(phi, i));
        }
    }
    None
}

pub(super) unsafe fn is_zero_fp_const(val: LLVMValueRef) -> bool {
    if LLVMIsAConstantFP(val).is_null() && LLVMIsAConstantAggregateZero(val).is_null() {
        if LLVMIsAConstantVector(val).is_null() && LLVMIsAConstantDataVector(val).is_null() {
            return false;
        }
        let n = LLVMGetVectorSize(LLVMTypeOf(val));
        for i in 0..n {
            let el = LLVMGetAggregateElement(val, i);
            if el.is_null() || !is_zero_fp_const(el) {
                return false;
            }
        }
        return true;
    }
    if !LLVMIsAConstantAggregateZero(val).is_null() {
        return true;
    }
    let mut loses = 0;
    LLVMConstRealGetDouble(val, &mut loses) == 0.0
}

/// Replace a PHI in `bb` with an identical PHI whose incoming `(old_bb)` edge
/// becomes `(new_val, new_bb)`.
#[must_use]
pub(in super::super) unsafe fn replace_phi_incoming_edge(
    context: LLVMContextRef,
    phi: LLVMValueRef,
    old_bb: LLVMBasicBlockRef,
    new_val: LLVMValueRef,
    new_bb: LLVMBasicBlockRef,
) -> LLVMValueRef {
    let b = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(b, phi);
    let ty = LLVMTypeOf(phi);
    let mut name_len = 0;
    let name_ptr = LLVMGetValueName2(phi, &mut name_len);
    let name = CString::new(std::slice::from_raw_parts(name_ptr.cast::<u8>(), name_len))
        .unwrap_or_else(|_| CString::default());
    let fresh = LLVMBuildPhi(b, ty, name.as_ptr());
    let n = LLVMCountIncoming(phi);
    let mut vals = Vec::with_capacity(n as usize);
    let mut bbs = Vec::with_capacity(n as usize);
    for i in 0..n {
        let ibb = LLVMGetIncomingBlock(phi, i);
        let ival = LLVMGetIncomingValue(phi, i);
        if ibb == old_bb {
            vals.push(new_val);
            bbs.push(new_bb);
        } else {
            vals.push(ival);
            bbs.push(ibb);
        }
    }
    LLVMAddIncoming(fresh, vals.as_mut_ptr(), bbs.as_mut_ptr(), n);
    LLVMReplaceAllUsesWith(phi, fresh);
    LLVMInstructionEraseFromParent(phi);
    LLVMDisposeBuilder(b);
    fresh
}

/// Retarget every header PHI incoming edge from `old_preheader` to `new_preheader`
/// after splitting a preheader guard (no-op when `new_preheader == old_preheader`).
/// Call only after the pass has finished referencing the original PHI handles.
pub(in super::super) unsafe fn retarget_header_phis(
    context: LLVMContextRef,
    header: LLVMBasicBlockRef,
    old_preheader: LLVMBasicBlockRef,
    new_preheader: LLVMBasicBlockRef,
) {
    if new_preheader == old_preheader {
        return;
    }
    for orig_phi in header_phis(header) {
        if let Some(init) = phi_incoming_for(orig_phi, old_preheader) {
            let _ =
                replace_phi_incoming_edge(context, orig_phi, old_preheader, init, new_preheader);
        }
    }
}

pub(in super::super) unsafe fn redirect_terminator_target(
    from_bb: LLVMBasicBlockRef,
    old_target: LLVMBasicBlockRef,
    new_target: LLVMBasicBlockRef,
) {
    let term = LLVMGetBasicBlockTerminator(from_bb);
    let n = LLVMGetNumSuccessors(term);
    for i in 0..n {
        if LLVMGetSuccessor(term, i) == old_target {
            LLVMSetSuccessor(term, i, new_target);
        }
    }
}

pub(in super::super) unsafe fn is_defined_in_loop(
    val: LLVMValueRef,
    body: &HashSet<LLVMBasicBlockRef>,
) -> bool {
    let inst = LLVMIsAInstruction(val);
    if inst.is_null() {
        return false;
    }
    body.contains(&LLVMGetInstructionParent(inst))
}

pub(super) unsafe fn is_fp_scalar_or_vec(ty: LLVMTypeRef) -> bool {
    match LLVMGetTypeKind(ty) {
        LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind => true,
        LLVMTypeKind::LLVMVectorTypeKind => matches!(
            LLVMGetTypeKind(LLVMGetElementType(ty)),
            LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind
        ),
        _ => false,
    }
}

pub(super) unsafe fn is_comparable_scalar_or_vec(ty: LLVMTypeRef) -> bool {
    match LLVMGetTypeKind(ty) {
        LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind => true,
        LLVMTypeKind::LLVMIntegerTypeKind => {
            matches!(LLVMGetIntTypeWidth(ty), 1 | 8 | 16 | 32 | 64)
        }
        LLVMTypeKind::LLVMVectorTypeKind => {
            let el = LLVMGetElementType(ty);
            match LLVMGetTypeKind(el) {
                LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind => true,
                LLVMTypeKind::LLVMIntegerTypeKind => {
                    matches!(LLVMGetIntTypeWidth(el), 1 | 8 | 16 | 32 | 64)
                }
                _ => false,
            }
        }
        _ => false,
    }
}

/// Returns `true` iff adding a new exit edge `alt_exit_from -> lp.exit` via
/// `wire_exit_edge` preserves SSA dominance for every value defined in `lp`:
/// either `lp.exit` is reached solely from `lp.exit_from` (so `wire_exit_edge`
/// inserts LCSSA PHIs in `lp.exit`), or every external use of every value
/// defined inside `lp` is already a PHI in `lp.exit`.
pub(in super::super) unsafe fn can_wire_exit_edge(lp: &SimpleLoop) -> bool {
    if lp.exit_only_from_exit_block {
        return true;
    }
    let mut exit_phis = HashSet::new();
    let mut inst = LLVMGetFirstInstruction(lp.exit);
    while !inst.is_null() && LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMPHI {
        exit_phis.insert(inst);
        inst = LLVMGetNextInstruction(inst);
    }
    for &bb in &lp.blocks {
        let mut def = LLVMGetFirstInstruction(bb);
        while !def.is_null() {
            let mut usage = LLVMGetFirstUse(def);
            while !usage.is_null() {
                let uinst = LLVMIsAInstruction(LLVMGetUser(usage));
                if !uinst.is_null()
                    && !lp.block_set.contains(&LLVMGetInstructionParent(uinst))
                    && !exit_phis.contains(&uinst)
                {
                    return false;
                }
                usage = LLVMGetNextUse(usage);
            }
            def = LLVMGetNextInstruction(def);
        }
    }
    true
}

/// Wire every live-out value of `lp` from an added exit edge `alt_latch -> lp.exit`.
/// If `lp.exit_only_from_latch`, any value defined in `lp` and used outside `lp`
/// gets an LCSSA PHI inserted at the start of `lp.exit`.
pub(in super::super) unsafe fn wire_exit_edge(
    context: LLVMContextRef,
    lp: &SimpleLoop,
    alt_exit_from: LLVMBasicBlockRef,
    map_val: impl Fn(LLVMValueRef) -> LLVMValueRef,
) {
    let mut existing_exit_phis = HashSet::new();
    let mut inst = LLVMGetFirstInstruction(lp.exit);
    while !inst.is_null() && LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMPHI {
        existing_exit_phis.insert(inst);
        if let Some(ival) = phi_incoming_for(inst, lp.exit_from) {
            let mapped = map_val(ival);
            let mut vals = [mapped];
            let mut bbs = [alt_exit_from];
            LLVMAddIncoming(inst, vals.as_mut_ptr(), bbs.as_mut_ptr(), 1);
        }
        inst = LLVMGetNextInstruction(inst);
    }
    if !lp.exit_only_from_exit_block {
        return;
    }
    let b = LLVMCreateBuilderInContext(context);
    for &bb in &lp.blocks {
        let mut def = LLVMGetFirstInstruction(bb);
        while !def.is_null() {
            let mut external_uses: Vec<(LLVMValueRef, u32)> = Vec::new();
            let mut usage = LLVMGetFirstUse(def);
            while !usage.is_null() {
                let user = LLVMGetUser(usage);
                let user_inst = LLVMIsAInstruction(user);
                if !user_inst.is_null()
                    && !lp.block_set.contains(&LLVMGetInstructionParent(user_inst))
                    && !existing_exit_phis.contains(&user_inst)
                {
                    let n_ops = LLVMGetNumOperands(user_inst) as u32;
                    for op_i in 0..n_ops {
                        if LLVMGetOperand(user_inst, op_i) == def {
                            external_uses.push((user_inst, op_i));
                        }
                    }
                }
                usage = LLVMGetNextUse(usage);
            }
            if !external_uses.is_empty() {
                LLVMPositionBuilderBefore(b, LLVMGetFirstInstruction(lp.exit));
                let lcssa = LLVMBuildPhi(b, LLVMTypeOf(def), c"lcssa".as_ptr());
                existing_exit_phis.insert(lcssa);
                let mapped = map_val(def);
                let mut vals = [def, mapped];
                let mut bbs = [lp.exit_from, alt_exit_from];
                LLVMAddIncoming(lcssa, vals.as_mut_ptr(), bbs.as_mut_ptr(), 2);
                for (user_inst, op_i) in external_uses {
                    LLVMSetOperand(user_inst, op_i, lcssa);
                }
            }
            def = LLVMGetNextInstruction(def);
        }
    }
    LLVMDisposeBuilder(b);
}

/// Clone all blocks of `lp` (except `header` PHIs which are supplied by `val_map`)
/// into new blocks inserted before `insert_before`.
pub(super) unsafe fn clone_loop_blocks(
    context: LLVMContextRef,
    lp: &SimpleLoop,
    insert_before: LLVMBasicBlockRef,
    suffix: &str,
    val_map: &mut HashMap<LLVMValueRef, LLVMValueRef>,
    latch_continue_target: Option<LLVMBasicBlockRef>,
) -> (
    Vec<LLVMBasicBlockRef>,
    HashMap<LLVMBasicBlockRef, LLVMBasicBlockRef>,
) {
    let mut bb_map: HashMap<LLVMBasicBlockRef, LLVMBasicBlockRef> = HashMap::new();
    let mut new_blocks = Vec::with_capacity(lp.blocks.len());
    for (i, &orig_bb) in lp.blocks.iter().enumerate() {
        let cname = CString::new(format!("{suffix}.{i}")).unwrap_or_else(|_| CString::default());
        let new_bb = LLVMInsertBasicBlockInContext(context, insert_before, cname.as_ptr());
        bb_map.insert(orig_bb, new_bb);
        new_blocks.push(new_bb);
    }

    let b = LLVMCreateBuilderInContext(context);
    let mut non_header_phis: Vec<(LLVMValueRef, LLVMValueRef)> = Vec::new();
    for (&orig_bb, &new_bb) in lp.blocks.iter().zip(&new_blocks) {
        LLVMPositionBuilderAtEnd(b, new_bb);
        let mut inst = LLVMGetFirstInstruction(orig_bb);
        while !inst.is_null() {
            let op = LLVMGetInstructionOpcode(inst);
            if op == LLVMOpcode::LLVMPHI {
                if orig_bb != lp.header {
                    let cloned = LLVMBuildPhi(b, LLVMTypeOf(inst), c"cphi".as_ptr());
                    val_map.insert(inst, cloned);
                    non_header_phis.push((inst, cloned));
                }
            } else if orig_bb == lp.latch && inst == LLVMGetBasicBlockTerminator(orig_bb) {
                let cond = LLVMGetCondition(inst);
                let mapped_cond = val_map.get(&cond).copied().unwrap_or(cond);
                let cont_bb = latch_continue_target.unwrap_or(bb_map[&lp.header]);
                if lp.continue_on_true {
                    LLVMBuildCondBr(b, mapped_cond, cont_bb, lp.exit);
                } else {
                    LLVMBuildCondBr(b, mapped_cond, lp.exit, cont_bb);
                }
            } else {
                let cloned = LLVMInstructionClone(inst);
                LLVMInsertIntoBuilder(b, cloned);
                val_map.insert(inst, cloned);
                if !LLVMIsATerminatorInst(cloned).is_null() {
                    let n = LLVMGetNumSuccessors(cloned);
                    for si in 0..n {
                        let s = LLVMGetSuccessor(cloned, si);
                        if let Some(&ns) = bb_map.get(&s) {
                            LLVMSetSuccessor(cloned, si, ns);
                        }
                    }
                }
                let n_ops = LLVMGetNumOperands(cloned) as u32;
                for oi in 0..n_ops {
                    let operand = LLVMGetOperand(cloned, oi);
                    if let Some(&mapped) = val_map.get(&operand) {
                        LLVMSetOperand(cloned, oi, mapped);
                    }
                }
            }
            inst = LLVMGetNextInstruction(inst);
        }
    }
    for (orig_phi, cloned_phi) in non_header_phis {
        let n = LLVMCountIncoming(orig_phi);
        let mut vals = Vec::with_capacity(n as usize);
        let mut bbs = Vec::with_capacity(n as usize);
        for i in 0..n {
            let ival = LLVMGetIncomingValue(orig_phi, i);
            let ibb = LLVMGetIncomingBlock(orig_phi, i);
            vals.push(val_map.get(&ival).copied().unwrap_or(ival));
            bbs.push(bb_map.get(&ibb).copied().unwrap_or(ibb));
        }
        LLVMAddIncoming(cloned_phi, vals.as_mut_ptr(), bbs.as_mut_ptr(), n);
    }
    LLVMDisposeBuilder(b);
    (new_blocks, bb_map)
}

/// Shared versioning helper: given `guard_bb` (already redirected from
/// `lp.preheader`) and `guard_cond`, clones `lp` into a specialized loop where
/// `fixed_phis` are replaced by loop-invariant values, branches
/// `guard_cond ? new_header : lp.header` (weighted likely toward `new_header`),
/// wires `lp.exit`, and updates `lp.header` PHIs from `lp.preheader` to `guard_bb`.
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn clone_versioned_loop(
    context: LLVMContextRef,
    lp: &SimpleLoop,
    guard_bb: LLVMBasicBlockRef,
    guard_builder: LLVMBuilderRef,
    guard_cond: LLVMValueRef,
    suffix: &str,
    phis: &[LLVMValueRef],
    phi_init: &HashMap<LLVMValueRef, LLVMValueRef>,
    phi_back: &HashMap<LLVMValueRef, LLVMValueRef>,
    fixed_phis: &HashMap<LLVMValueRef, LLVMValueRef>,
    exit_overrides: &HashMap<LLVMValueRef, LLVMValueRef>,
) -> LLVMBasicBlockRef {
    assert!(
        !lp.blocks.is_empty(),
        "SimpleLoop must contain at least one block"
    );
    let mut bb_map: HashMap<LLVMBasicBlockRef, LLVMBasicBlockRef> = HashMap::new();
    let mut new_blocks = Vec::with_capacity(lp.blocks.len());
    for (i, &orig_bb) in lp.blocks.iter().enumerate() {
        let cname = CString::new(format!("{suffix}.{i}")).unwrap_or_else(|_| CString::default());
        let new_bb = LLVMInsertBasicBlockInContext(context, lp.header, cname.as_ptr());
        bb_map.insert(orig_bb, new_bb);
        new_blocks.push(new_bb);
    }
    let new_header = new_blocks[0];
    let new_latch = new_blocks[new_blocks.len() - 1];

    let mut val_map: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    for (&phi, &fval) in fixed_phis {
        val_map.insert(phi, fval);
    }

    let b = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderAtEnd(b, new_header);
    let mut cloned_header_phis: Vec<(LLVMValueRef, LLVMValueRef)> = Vec::new();
    for &phi in phis {
        if !fixed_phis.contains_key(&phi) {
            let init = phi_init[&phi];
            let fresh = LLVMBuildPhi(b, LLVMTypeOf(phi), c"vphi".as_ptr());
            let mut vals = [init];
            let mut bbs = [guard_bb];
            LLVMAddIncoming(fresh, vals.as_mut_ptr(), bbs.as_mut_ptr(), 1);
            val_map.insert(phi, fresh);
            cloned_header_phis.push((phi, fresh));
        }
    }

    let mut non_header_phis: Vec<(LLVMValueRef, LLVMValueRef)> = Vec::new();
    for (&orig_bb, &new_bb) in lp.blocks.iter().zip(&new_blocks) {
        LLVMPositionBuilderAtEnd(b, new_bb);
        let mut inst = LLVMGetFirstInstruction(orig_bb);
        while !inst.is_null() {
            let op = LLVMGetInstructionOpcode(inst);
            if op == LLVMOpcode::LLVMPHI {
                if orig_bb != lp.header {
                    let cloned = LLVMBuildPhi(b, LLVMTypeOf(inst), c"cphi".as_ptr());
                    val_map.insert(inst, cloned);
                    non_header_phis.push((inst, cloned));
                }
            } else {
                let cloned = LLVMInstructionClone(inst);
                LLVMInsertIntoBuilder(b, cloned);
                val_map.insert(inst, cloned);
                if !LLVMIsATerminatorInst(cloned).is_null() {
                    let n = LLVMGetNumSuccessors(cloned);
                    for si in 0..n {
                        let s = LLVMGetSuccessor(cloned, si);
                        if let Some(&ns) = bb_map.get(&s) {
                            LLVMSetSuccessor(cloned, si, ns);
                        }
                    }
                }
                let n_ops = LLVMGetNumOperands(cloned) as u32;
                for oi in 0..n_ops {
                    let operand = LLVMGetOperand(cloned, oi);
                    if let Some(&mapped) = val_map.get(&operand) {
                        LLVMSetOperand(cloned, oi, mapped);
                    }
                }
            }
            inst = LLVMGetNextInstruction(inst);
        }
    }

    for (orig_phi, fresh_phi) in cloned_header_phis {
        let back = phi_back[&orig_phi];
        let mapped_back = val_map.get(&back).copied().unwrap_or(back);
        let mut vals = [mapped_back];
        let mut bbs = [new_latch];
        LLVMAddIncoming(fresh_phi, vals.as_mut_ptr(), bbs.as_mut_ptr(), 1);
    }
    for (orig_phi, cloned_phi) in non_header_phis {
        let n = LLVMCountIncoming(orig_phi);
        let mut vals = Vec::with_capacity(n as usize);
        let mut bbs = Vec::with_capacity(n as usize);
        for i in 0..n {
            let ival = LLVMGetIncomingValue(orig_phi, i);
            let ibb = LLVMGetIncomingBlock(orig_phi, i);
            vals.push(val_map.get(&ival).copied().unwrap_or(ival));
            bbs.push(bb_map.get(&ibb).copied().unwrap_or(ibb));
        }
        LLVMAddIncoming(cloned_phi, vals.as_mut_ptr(), bbs.as_mut_ptr(), n);
    }
    LLVMDisposeBuilder(b);

    let guard_br = LLVMBuildCondBr(guard_builder, guard_cond, new_header, lp.header);
    mark_likely_branch(context, guard_br);

    let new_exit_from = bb_map[&lp.exit_from];
    wire_exit_edge(context, lp, new_exit_from, |v| {
        if let Some(&ov) = exit_overrides.get(&v) {
            ov
        } else {
            val_map.get(&v).copied().unwrap_or(v)
        }
    });
    for &phi in phis {
        let init = phi_init[&phi];
        let _ = replace_phi_incoming_edge(context, phi, lp.preheader, init, guard_bb);
    }

    new_header
}

/// Build an `i1` expression checking bit-for-bit equality of `a` and `b`
/// (scalar or vector integer/float).
pub(super) unsafe fn build_bit_eq(
    context: LLVMContextRef,
    builder: LLVMBuilderRef,
    a: LLVMValueRef,
    b: LLVMValueRef,
) -> LLVMValueRef {
    let ty = LLVMTypeOf(a);
    let is_int = match LLVMGetTypeKind(ty) {
        LLVMTypeKind::LLVMIntegerTypeKind => true,
        LLVMTypeKind::LLVMVectorTypeKind => {
            LLVMGetTypeKind(LLVMGetElementType(ty)) == LLVMTypeKind::LLVMIntegerTypeKind
        }
        _ => false,
    };
    let (lhs, rhs) = if is_int {
        (a, b)
    } else {
        let int_ty = match LLVMGetTypeKind(ty) {
            LLVMTypeKind::LLVMFloatTypeKind => LLVMInt32TypeInContext(context),
            LLVMTypeKind::LLVMDoubleTypeKind => LLVMInt64TypeInContext(context),
            LLVMTypeKind::LLVMVectorTypeKind => {
                let lanes = LLVMGetVectorSize(ty);
                let elem = match LLVMGetTypeKind(LLVMGetElementType(ty)) {
                    LLVMTypeKind::LLVMFloatTypeKind => LLVMInt32TypeInContext(context),
                    _ => LLVMInt64TypeInContext(context),
                };
                LLVMVectorType(elem, lanes)
            }
            _ => LLVMInt32TypeInContext(context),
        };
        (
            LLVMBuildBitCast(builder, a, int_ty, c"ba".as_ptr()),
            LLVMBuildBitCast(builder, b, int_ty, c"bb".as_ptr()),
        )
    };
    let cmp = LLVMBuildICmp(
        builder,
        LLVMIntPredicate::LLVMIntEQ,
        lhs,
        rhs,
        c"beq".as_ptr(),
    );
    reduce_i1_and(context, builder, cmp)
}

pub(super) unsafe fn reduce_i1_and(
    context: LLVMContextRef,
    builder: LLVMBuilderRef,
    val: LLVMValueRef,
) -> LLVMValueRef {
    let ty = LLVMTypeOf(val);
    if LLVMGetTypeKind(ty) != LLVMTypeKind::LLVMVectorTypeKind {
        return val;
    }
    let lanes = LLVMGetVectorSize(ty);
    let i32_ty = LLVMInt32TypeInContext(context);
    let mut acc =
        LLVMBuildExtractElement(builder, val, LLVMConstInt(i32_ty, 0, 0), c"el0".as_ptr());
    for i in 1..lanes {
        let el = LLVMBuildExtractElement(
            builder,
            val,
            LLVMConstInt(i32_ty, u64::from(i), 0),
            c"el".as_ptr(),
        );
        acc = LLVMBuildAnd(builder, acc, el, c"and".as_ptr());
    }
    acc
}

pub(super) unsafe fn splat_fp_const(ty: LLVMTypeRef, v: f64) -> LLVMValueRef {
    match LLVMGetTypeKind(ty) {
        LLVMTypeKind::LLVMVectorTypeKind => {
            let elem = LLVMGetElementType(ty);
            let lanes = LLVMGetVectorSize(ty) as usize;
            let mut elems = vec![LLVMConstReal(elem, v); lanes];
            LLVMConstVector(elems.as_mut_ptr(), lanes as u32)
        }
        _ => LLVMConstReal(ty, v),
    }
}
