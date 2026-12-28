//! Pass A0: Large-loop constant-offset state-slot promotion and state-pointer
//! alias/math-purity helpers.

use std::collections::{HashMap, HashSet};

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::{LLVMOpcode, LLVMTypeKind};

use super::super::llvm_ir_utils::{
    abi_byte_size, module_data_layout_from_param, state_array_byte_range,
};
use super::cfg::{
    fn_name, header_phis, is_defined_in_loop, is_volatile_or_atomic, phi_incoming_for,
    redirect_terminator_target, replace_phi_incoming_edge, SimpleLoop,
};

/// Resolve `ptr` as constant byte offset from `state_param` via constant-offset
/// `getelementptr` instructions, using the module's DataLayout ABI element stride.
pub(in super::super) unsafe fn constant_state_offset(
    ptr: LLVMValueRef,
    state_param: LLVMValueRef,
) -> Option<i64> {
    let dl = module_data_layout_from_param(state_param);
    let mut cur = ptr;
    let mut total: i64 = 0;
    for _ in 0..16 {
        if cur == state_param {
            return Some(total);
        }
        let inst = LLVMIsAInstruction(cur);
        if inst.is_null() || LLVMGetInstructionOpcode(inst) != LLVMOpcode::LLVMGetElementPtr {
            return None;
        }
        if LLVMGetNumOperands(inst) != 2 {
            return None;
        }
        let idx = LLVMGetOperand(inst, 1);
        if LLVMIsAConstantInt(idx).is_null() {
            return None;
        }
        let elem_ty = LLVMGetGEPSourceElementType(inst);
        let elem_size: i64 = if !dl.is_null() {
            i64::try_from(abi_byte_size(dl, elem_ty)?).ok()?
        } else {
            match LLVMGetTypeKind(elem_ty) {
                LLVMTypeKind::LLVMIntegerTypeKind => {
                    let w = LLVMGetIntTypeWidth(elem_ty);
                    if matches!(w, 8 | 16 | 32 | 64) {
                        i64::from(w / 8)
                    } else {
                        return None;
                    }
                }
                LLVMTypeKind::LLVMFloatTypeKind => 4,
                LLVMTypeKind::LLVMDoubleTypeKind => 8,
                _ => return None,
            }
        };
        let step = LLVMConstIntGetSExtValue(idx).checked_mul(elem_size)?;
        total = total.checked_add(step)?;
        cur = LLVMGetOperand(inst, 0);
    }
    None
}

/// Byte size for tightly packed scalar or power-of-two vector types where
/// `LLVMStoreSizeOfType == LLVMABISizeOfType == elem * lanes`.
pub(in super::super) unsafe fn scalar_or_vec_byte_size(ty: LLVMTypeRef) -> Option<i64> {
    match LLVMGetTypeKind(ty) {
        LLVMTypeKind::LLVMFloatTypeKind => Some(4),
        LLVMTypeKind::LLVMDoubleTypeKind => Some(8),
        LLVMTypeKind::LLVMIntegerTypeKind => {
            let w = LLVMGetIntTypeWidth(ty);
            if matches!(w, 8 | 16 | 32 | 64) {
                Some(i64::from(w / 8))
            } else {
                None
            }
        }
        LLVMTypeKind::LLVMVectorTypeKind => {
            let lanes = LLVMGetVectorSize(ty);
            if !lanes.is_power_of_two() {
                return None;
            }
            let elem = scalar_or_vec_byte_size(LLVMGetElementType(ty))?;
            elem.checked_mul(i64::from(lanes))
        }
        _ => None,
    }
}

pub(in super::super) fn is_pure_math_callee_name(name: &str) -> bool {
    name.starts_with("llvm.fma.")
        || name.starts_with("llvm.fmuladd.")
        || name.starts_with("llvm.fabs.")
        || name.starts_with("llvm.rint.")
        || name.starts_with("llvm.floor.")
        || name.starts_with("llvm.ceil.")
        || name.starts_with("llvm.round.")
        || name.starts_with("llvm.trunc.")
        || name.starts_with("llvm.minnum.")
        || name.starts_with("llvm.maxnum.")
        || name.starts_with("llvm.minimum.")
        || name.starts_with("llvm.maximum.")
        || name.starts_with("llvm.smax.")
        || name.starts_with("llvm.smin.")
        || name.starts_with("llvm.umax.")
        || name.starts_with("llvm.umin.")
        || name.starts_with("llvm.abs.")
        || name.starts_with("llvm.copysign.")
        || name.starts_with("llvm.sqrt.")
        || name.starts_with("llvm.sin.")
        || name.starts_with("llvm.cos.")
        || name.starts_with("llvm.tan.")
        || name.starts_with("llvm.atan.")
        || name.starts_with("llvm.atan2.")
        || name.starts_with("llvm.asin.")
        || name.starts_with("llvm.acos.")
        || name.starts_with("llvm.exp.")
        || name.starts_with("llvm.exp2.")
        || name.starts_with("llvm.log.")
        || name.starts_with("llvm.log2.")
        || name.starts_with("llvm.log10.")
        || name.starts_with("llvm.pow.")
        || name.starts_with("llvm.powi.")
        || name.starts_with("llvm.tanh.")
        || name.starts_with("llvm.vector.reduce.")
        || name.starts_with("llvm.fptosi.sat.")
        || name.starts_with("Sleef_")
        || name.starts_with("__onda_fast_")
        || matches!(
            name,
            "sinf"
                | "cosf"
                | "tanf"
                | "tanhf"
                | "expf"
                | "exp2f"
                | "logf"
                | "log2f"
                | "log10f"
                | "powf"
                | "atan2f"
                | "atanf"
                | "asinf"
                | "acosf"
                | "sqrtf"
                | "fabsf"
                | "floorf"
                | "ceilf"
                | "roundf"
                | "truncf"
                | "rintf"
                | "sin"
                | "cos"
                | "tan"
                | "tanh"
                | "exp"
                | "exp2"
                | "log"
                | "log2"
                | "log10"
                | "pow"
                | "atan2"
                | "sqrt"
        )
}

/// Conservatively returns `true` if `ptr` could derive from `state_param`
/// (including through `GEP`, `BitCast`, `AddrSpaceCast`, `Select`, `PHI`, or
/// unproven pointer loads/calls). Returns `false` only when every provenance
/// root is proven disjoint from `state_param` (stack allocas, global variables,
/// non-state function parameters, or pointer loads from non-state parameters).
unsafe fn pointer_may_alias_state(
    ptr: LLVMValueRef,
    state_param: LLVMValueRef,
    function: LLVMValueRef,
) -> bool {
    let mut visited: HashSet<LLVMValueRef> = HashSet::new();
    let mut work: Vec<LLVMValueRef> = vec![ptr];
    while let Some(cur) = work.pop() {
        if !visited.insert(cur) {
            continue;
        }
        if visited.len() > 64 {
            return true;
        }
        if cur == state_param {
            return true;
        }
        if !LLVMIsAAllocaInst(cur).is_null() || !LLVMIsAGlobalVariable(cur).is_null() {
            continue;
        }
        if !LLVMIsAArgument(cur).is_null() {
            // Only `state_param` (param 0) aliases state storage; all other
            // `onda_process` parameters (params, audio I/O tables, buffers) are
            // ABI-disjoint from `state_param`.
            if cur == state_param {
                return true;
            }
            continue;
        }
        if !LLVMIsAConstantPointerNull(cur).is_null()
            || LLVMIsUndef(cur) != 0
            || LLVMIsPoison(cur) != 0
        {
            continue;
        }
        let inst = LLVMIsAInstruction(cur);
        if inst.is_null() {
            // Constant expressions (e.g. GEP/bitcast of global) do not reference `state_param`.
            if !LLVMIsAConstant(cur).is_null() {
                continue;
            }
            return true;
        }
        match LLVMGetInstructionOpcode(inst) {
            LLVMOpcode::LLVMGetElementPtr
            | LLVMOpcode::LLVMBitCast
            | LLVMOpcode::LLVMAddrSpaceCast => {
                work.push(LLVMGetOperand(inst, 0));
            }
            LLVMOpcode::LLVMSelect => {
                work.push(LLVMGetOperand(inst, 1));
                work.push(LLVMGetOperand(inst, 2));
            }
            LLVMOpcode::LLVMPHI => {
                let n = LLVMCountIncoming(inst);
                for i in 0..n {
                    work.push(LLVMGetIncomingValue(inst, i));
                }
            }
            LLVMOpcode::LLVMLoad => {
                // Loading a channel/buffer pointer from a host pointer table
                // (`ins`/`outs`/`buffers` parameters, param index >= 1) never
                // yields a pointer into `state_param`. Any other pointer load
                // (e.g. from stack/memory) is conservatively treated as aliasing.
                let mut src = LLVMGetOperand(inst, 0);
                for _ in 0..8 {
                    let sinst = LLVMIsAInstruction(src);
                    if sinst.is_null() {
                        break;
                    }
                    if matches!(
                        LLVMGetInstructionOpcode(sinst),
                        LLVMOpcode::LLVMGetElementPtr
                            | LLVMOpcode::LLVMBitCast
                            | LLVMOpcode::LLVMAddrSpaceCast
                    ) {
                        src = LLVMGetOperand(sinst, 0);
                    } else {
                        break;
                    }
                }
                let is_non_state_param = !LLVMIsAArgument(src).is_null()
                    && src != state_param
                    && LLVMGetParamParent(src) == function;
                if !is_non_state_param {
                    return true;
                }
            }
            _ => return true,
        }
    }
    false
}

/// If `inst` is `@llvm.masked.gather.*` reading solely from a constant global or
/// constant byte offsets into `state_param`, return the list of read state intervals
/// `(lo, hi)` (empty for constant globals). Returns `None` if memory targets are unknown.
unsafe fn const_state_gather_ranges(
    inst: LLVMValueRef,
    state_param: LLVMValueRef,
) -> Option<Vec<(i64, i64)>> {
    let ret_ty = LLVMTypeOf(inst);
    if LLVMGetTypeKind(ret_ty) != LLVMTypeKind::LLVMVectorTypeKind {
        return None;
    }
    let elem_sz = scalar_or_vec_byte_size(LLVMGetElementType(ret_ty))?;
    let lanes = LLVMGetVectorSize(ret_ty);
    if lanes == 0 || LLVMGetNumOperands(inst) < 1 {
        return None;
    }
    let ptrs = LLVMGetOperand(inst, 0);
    let p_inst = LLVMIsAInstruction(ptrs);
    if p_inst.is_null() || LLVMGetInstructionOpcode(p_inst) != LLVMOpcode::LLVMGetElementPtr {
        return None;
    }
    let base = LLVMGetOperand(p_inst, 0);
    if !LLVMIsAGlobalVariable(base).is_null() && LLVMIsGlobalConstant(base) != 0 {
        return Some(Vec::new());
    }
    let base_off = constant_state_offset(base, state_param)?;
    if LLVMGetNumOperands(p_inst) != 2 {
        return None;
    }
    let idx_vec = LLVMGetOperand(p_inst, 1);
    if LLVMIsAConstant(idx_vec).is_null()
        || LLVMGetTypeKind(LLVMTypeOf(idx_vec)) != LLVMTypeKind::LLVMVectorTypeKind
        || LLVMGetVectorSize(LLVMTypeOf(idx_vec)) != lanes
    {
        return None;
    }
    let src_ty = LLVMGetGEPSourceElementType(p_inst);
    let scale = scalar_or_vec_byte_size(src_ty)?;
    let mut ranges = Vec::with_capacity(lanes as usize);
    for lane in 0..lanes {
        let el = LLVMGetAggregateElement(idx_vec, lane);
        if el.is_null() || LLVMIsAConstantInt(el).is_null() {
            return None;
        }
        let idx = LLVMConstIntGetSExtValue(el);
        let lo = base_off.checked_add(idx.checked_mul(scale)?)?;
        let hi = lo.checked_add(elem_sz)?;
        ranges.push((lo, hi));
    }
    Some(ranges)
}

/// Phase 0: Promote constant-offset scalar state slots in huge single-block
/// loops (like `filter_bank` with 114 stores, which exceeds LLVM LICM's
/// default MemorySSA cap) when the loop has no dynamic state memory accesses.
pub(super) unsafe fn promote_constant_state_slots(
    context: LLVMContextRef,
    function: LLVMValueRef,
    lp: &SimpleLoop,
) -> bool {
    if lp.blocks.len() != 1 {
        return false;
    }
    let pre_term = LLVMGetBasicBlockTerminator(lp.preheader);
    if pre_term.is_null() || LLVMGetNumSuccessors(pre_term) != 1 {
        return false;
    }
    let state_param = LLVMGetParam(function, 0);
    let bb = lp.header;
    let tbaa_kind = LLVMGetMDKindIDInContext(context, c"tbaa".as_ptr(), 4);

    #[derive(Clone)]
    struct SlotAcc {
        ty: LLVMTypeRef,
        size: i64,
        has_store: bool,
        align: u32,
    }
    let mut slots: HashMap<i64, SlotAcc> = HashMap::new();
    let mut bad_offsets: HashSet<i64> = HashSet::new();
    let mut forbidden_ranges: Vec<(i64, i64)> = Vec::new();
    let mut state_gathers: Vec<(LLVMValueRef, Vec<(i64, i64)>)> = Vec::new();

    for attempt in 0..2 {
        let mut state_accesses: Vec<(i64, i64, LLVMTypeRef, bool, LLVMValueRef)> = Vec::new();
        forbidden_ranges.clear();
        state_gathers.clear();
        let mut gather_read_ranges: Vec<(i64, i64)> = Vec::new();
        let mut store_count = 0usize;
        let mut inst = LLVMGetFirstInstruction(bb);
        while !inst.is_null() {
            match LLVMGetInstructionOpcode(inst) {
                LLVMOpcode::LLVMLoad => {
                    if is_volatile_or_atomic(inst) {
                        return false;
                    }
                    let ptr = LLVMGetOperand(inst, 0);
                    if let Some(off) = constant_state_offset(ptr, state_param) {
                        let ty = LLVMTypeOf(inst);
                        let Some(sz) = scalar_or_vec_byte_size(ty) else {
                            return false;
                        };
                        state_accesses.push((off, sz, ty, false, inst));
                    } else if let Some(range) = scalar_or_vec_byte_size(LLVMTypeOf(inst))
                        .and_then(|sz| state_array_byte_range(ptr, state_param, sz))
                    {
                        // Proven bounded `[N x T]` delay/state array inside `state_param`:
                        // forbid promoting any overlapping slot, while allowing disjoint
                        // scalar smoother slots (e.g. `greyhole` `y0..y23`) to promote.
                        forbidden_ranges.push(range);
                    } else {
                        // Reject loops with any load whose pointer may derive from `state_param`
                        // (including through `select`/`phi`/dynamic GEP), which could alias
                        // promoted constant-offset state stores.
                        if pointer_may_alias_state(ptr, state_param, function) {
                            return false;
                        }
                    }
                }
                LLVMOpcode::LLVMStore => {
                    if is_volatile_or_atomic(inst) {
                        return false;
                    }
                    store_count += 1;
                    let val = LLVMGetOperand(inst, 0);
                    let ptr = LLVMGetOperand(inst, 1);
                    if let Some(off) = constant_state_offset(ptr, state_param) {
                        let ty = LLVMTypeOf(val);
                        let Some(sz) = scalar_or_vec_byte_size(ty) else {
                            return false;
                        };
                        state_accesses.push((off, sz, ty, true, inst));
                    } else if let Some(range) = scalar_or_vec_byte_size(LLVMTypeOf(val))
                        .and_then(|sz| state_array_byte_range(ptr, state_param, sz))
                    {
                        forbidden_ranges.push(range);
                    } else {
                        if LLVMGetMetadata(inst, tbaa_kind).is_null()
                            || pointer_may_alias_state(ptr, state_param, function)
                        {
                            return false;
                        }
                    }
                }
                LLVMOpcode::LLVMCall => {
                    let callee = LLVMGetCalledValue(inst);
                    let name = fn_name(callee);
                    if name.starts_with("llvm.masked.gather.") {
                        if let Some(ranges) = const_state_gather_ranges(inst, state_param) {
                            gather_read_ranges.extend_from_slice(&ranges);
                            state_gathers.push((inst, ranges));
                        } else {
                            return false;
                        }
                    } else if !is_pure_math_callee_name(&name) {
                        return false;
                    }
                }
                LLVMOpcode::LLVMInvoke
                | LLVMOpcode::LLVMAtomicRMW
                | LLVMOpcode::LLVMAtomicCmpXchg
                | LLVMOpcode::LLVMFence => {
                    return false;
                }
                _ => {}
            }
            inst = LLVMGetNextInstruction(inst);
        }
        if store_count < 16 || state_accesses.is_empty() {
            return false;
        }

        slots.clear();
        bad_offsets.clear();
        for &(off, sz, ty, is_store, _) in &state_accesses {
            slots
                .entry(off)
                .and_modify(|s| {
                    if s.ty != ty || s.size != sz {
                        bad_offsets.insert(off);
                    }
                    s.size = s.size.max(sz);
                    s.has_store |= is_store;
                })
                .or_insert(SlotAcc {
                    ty,
                    size: sz,
                    has_store: is_store,
                    align: 0,
                });
        }
        // Mark any slot overlapping a dynamic `[N x T]` state array or a written slot
        // read by a constant-offset `masked.gather` as non-promotable.
        for (&off, acc) in &slots {
            let end = off.saturating_add(acc.size);
            if forbidden_ranges
                .iter()
                .any(|&(lo, hi)| off < hi && lo < end)
                || (acc.has_store
                    && gather_read_ranges
                        .iter()
                        .any(|&(lo, hi)| off < hi && lo < end))
            {
                bad_offsets.insert(off);
            }
        }
        // Sweep all `[off, off + max_sz)` intervals by start offset. Tracking the
        // running maximum end marks both endpoints of every overlapping pair, even
        // across non-adjacent or nested vector/scalar accesses.
        let mut sorted: Vec<(i64, i64)> = slots.iter().map(|(&o, s)| (o, o + s.size)).collect();
        sorted.sort_by_key(|&(start, _)| start);
        let mut max_end = i64::MIN;
        let mut max_end_off = 0i64;
        for &(start, end) in &sorted {
            if start < max_end {
                bad_offsets.insert(start);
                bad_offsets.insert(max_end_off);
            }
            if end > max_end {
                max_end = end;
                max_end_off = start;
            }
        }

        // If Stage 1 SLP merged e.g. two scalar state loads into `load <2 x float>`
        // while leaving matching scalar stores (as in `filter_bank`'s `xq8..9`),
        // split ONLY those overlapping constant-offset vector accesses into scalar
        // element accesses so every slot promotes cleanly without overlap.
        if attempt == 0 && !bad_offsets.is_empty() {
            let mut split_any = false;
            let i8_ty = LLVMInt8TypeInContext(context);
            let i32_ty = LLVMInt32TypeInContext(context);
            let i64_ty = LLVMInt64TypeInContext(context);
            let sb = LLVMCreateBuilderInContext(context);
            for &(off, sz, ty, is_store, acc_inst) in &state_accesses {
                if !bad_offsets.contains(&off)
                    || LLVMGetTypeKind(ty) != LLVMTypeKind::LLVMVectorTypeKind
                {
                    continue;
                }
                let elem_ty = LLVMGetElementType(ty);
                let lanes = LLVMGetVectorSize(ty);
                let Some(elem_sz) = scalar_or_vec_byte_size(elem_ty) else {
                    continue;
                };
                if lanes == 0 || elem_sz * i64::from(lanes) != sz {
                    continue;
                }
                let orig_align = LLVMGetAlignment(acc_inst).max(1);
                let elem_pow2 = 1u32
                    .checked_shl(elem_sz.trailing_zeros())
                    .unwrap_or(1u32 << 31);
                let elem_align = orig_align.min(elem_pow2).max(1);
                let tbaa = LLVMGetMetadata(acc_inst, tbaa_kind);
                LLVMPositionBuilderBefore(sb, acc_inst);
                if is_store {
                    let vec_val = LLVMGetOperand(acc_inst, 0);
                    for lane in 0..lanes {
                        let ev = LLVMBuildExtractElement(
                            sb,
                            vec_val,
                            LLVMConstInt(i32_ty, u64::from(lane), 0),
                            c"vsp.ext".as_ptr(),
                        );
                        let lane_off = off + i64::from(lane) * elem_sz;
                        let lane_ptr = if lane_off == 0 {
                            state_param
                        } else {
                            let mut idx = [LLVMConstInt(i64_ty, lane_off as u64, 1)];
                            LLVMBuildGEP2(
                                sb,
                                i8_ty,
                                state_param,
                                idx.as_mut_ptr(),
                                1,
                                c"vsp.p".as_ptr(),
                            )
                        };
                        let st = LLVMBuildStore(sb, ev, lane_ptr);
                        LLVMSetAlignment(st, elem_align);
                        if !tbaa.is_null() {
                            LLVMSetMetadata(st, tbaa_kind, tbaa);
                        }
                    }
                    LLVMInstructionEraseFromParent(acc_inst);
                } else {
                    let mut vec_val = LLVMGetPoison(ty);
                    for lane in 0..lanes {
                        let lane_off = off + i64::from(lane) * elem_sz;
                        let lane_ptr = if lane_off == 0 {
                            state_param
                        } else {
                            let mut idx = [LLVMConstInt(i64_ty, lane_off as u64, 1)];
                            LLVMBuildGEP2(
                                sb,
                                i8_ty,
                                state_param,
                                idx.as_mut_ptr(),
                                1,
                                c"vsp.p".as_ptr(),
                            )
                        };
                        let lv = LLVMBuildLoad2(sb, elem_ty, lane_ptr, c"vsp.ld".as_ptr());
                        LLVMSetAlignment(lv, elem_align);
                        if !tbaa.is_null() {
                            LLVMSetMetadata(lv, tbaa_kind, tbaa);
                        }
                        vec_val = LLVMBuildInsertElement(
                            sb,
                            vec_val,
                            lv,
                            LLVMConstInt(i32_ty, u64::from(lane), 0),
                            c"vsp.ins".as_ptr(),
                        );
                    }
                    LLVMReplaceAllUsesWith(acc_inst, vec_val);
                    LLVMInstructionEraseFromParent(acc_inst);
                }
                split_any = true;
            }
            // Also expand any all-true constant-offset `llvm.masked.gather.*`
            // reading written state slots (e.g. Stage 1/MIR-gathered filter states
            // in `filter_bank` FM) into scalar loads so downstream `loop_distribute`
            // can partition the loop cleanly without unknown-memory call barriers.
            for &(g_inst, ref ranges) in &state_gathers {
                if ranges.is_empty() {
                    continue;
                }
                let overlaps_bad = ranges.iter().any(|&(lo, hi)| {
                    slots.iter().any(|(&off, acc)| {
                        (acc.has_store || bad_offsets.contains(&off))
                            && lo < off.saturating_add(acc.size)
                            && off < hi
                    })
                });
                if !overlaps_bad || LLVMGetNumOperands(g_inst) < 4 {
                    continue;
                }
                let ret_ty = LLVMTypeOf(g_inst);
                let elem_ty = LLVMGetElementType(ret_ty);
                let lanes = LLVMGetVectorSize(ret_ty);
                let Some(elem_sz) = scalar_or_vec_byte_size(elem_ty) else {
                    continue;
                };
                if ranges.len() != lanes as usize {
                    continue;
                }
                let mask = LLVMGetOperand(g_inst, 2);
                let all_true = !LLVMIsAConstant(mask).is_null()
                    && LLVMGetTypeKind(LLVMTypeOf(mask)) == LLVMTypeKind::LLVMVectorTypeKind
                    && LLVMGetVectorSize(LLVMTypeOf(mask)) == lanes
                    && (0..lanes).all(|lane| {
                        let m = LLVMGetAggregateElement(mask, lane);
                        !m.is_null()
                            && !LLVMIsAConstantInt(m).is_null()
                            && LLVMConstIntGetZExtValue(m) != 0
                    });
                if !all_true {
                    continue;
                }
                let align_op = LLVMGetOperand(g_inst, 1);
                let orig_align = if !LLVMIsAConstantInt(align_op).is_null() {
                    (LLVMConstIntGetZExtValue(align_op) as u32).max(1)
                } else {
                    1
                };
                let elem_pow2 = 1u32
                    .checked_shl(elem_sz.trailing_zeros())
                    .unwrap_or(1u32 << 31);
                let elem_align = orig_align.min(elem_pow2).max(1);
                let tbaa = LLVMGetMetadata(g_inst, tbaa_kind);
                LLVMPositionBuilderBefore(sb, g_inst);
                let mut vec_val = LLVMGetPoison(ret_ty);
                for (lane, &(lane_off, _)) in ranges.iter().enumerate() {
                    let lane_ptr = if lane_off == 0 {
                        state_param
                    } else {
                        let mut idx = [LLVMConstInt(i64_ty, lane_off as u64, 1)];
                        LLVMBuildGEP2(
                            sb,
                            i8_ty,
                            state_param,
                            idx.as_mut_ptr(),
                            1,
                            c"gsp.p".as_ptr(),
                        )
                    };
                    let lv = LLVMBuildLoad2(sb, elem_ty, lane_ptr, c"gsp.ld".as_ptr());
                    LLVMSetAlignment(lv, elem_align);
                    if !tbaa.is_null() {
                        LLVMSetMetadata(lv, tbaa_kind, tbaa);
                    }
                    vec_val = LLVMBuildInsertElement(
                        sb,
                        vec_val,
                        lv,
                        LLVMConstInt(i32_ty, lane as u64, 0),
                        c"gsp.ins".as_ptr(),
                    );
                }
                LLVMReplaceAllUsesWith(g_inst, vec_val);
                LLVMInstructionEraseFromParent(g_inst);
                split_any = true;
            }
            LLVMDisposeBuilder(sb);
            if split_any {
                continue;
            }
        }
        break;
    }
    // Collect clean read-only constant-offset state slots (`!has_store`) so we
    // also hoist invariant parameter/coefficient loads (e.g. `band1..band10`
    // in `filter_bank`) directly into `lp.preheader`, bypassing LICM's MSSA cap.
    let mut readonly_slots: HashMap<i64, SlotAcc> = slots
        .iter()
        .filter(|(off, acc)| !acc.has_store && !bad_offsets.contains(off))
        .map(|(&off, acc)| (off, acc.clone()))
        .collect();
    let all_written_offsets: HashSet<i64> = slots
        .iter()
        .filter(|(off, acc)| acc.has_store || bad_offsets.contains(off))
        .map(|(&off, _)| off)
        .collect();
    let mut written_intervals: Vec<(i64, i64)> = forbidden_ranges;
    for (&off, acc) in &slots {
        if acc.has_store || bad_offsets.contains(&off) {
            written_intervals.push((off, off.saturating_add(acc.size)));
        }
    }
    let mut promote: HashMap<i64, SlotAcc> = slots
        .into_iter()
        .filter(|(off, acc)| acc.has_store && !bad_offsets.contains(off))
        .collect();
    if promote.is_empty() {
        return false;
    }

    // In huge loops (`> 32` written state slots, e.g. `filter_bank` with 104
    // filter states + 20 smoother states), promoting every audio filter state
    // to a live-across-the-loop PHI causes severe register spilling. Restrict
    // promotion to control/smoother slots whose updates do not depend on
    // non-state (audio input) loads; those PHIs collapse completely in Pass B.
    if promote.len() > 32 {
        let mut slot_stores: HashMap<i64, Vec<LLVMValueRef>> = HashMap::new();
        let mut scan = LLVMGetFirstInstruction(bb);
        while !scan.is_null() {
            if LLVMGetInstructionOpcode(scan) == LLVMOpcode::LLVMStore {
                let val = LLVMGetOperand(scan, 0);
                let ptr = LLVMGetOperand(scan, 1);
                if let Some(off) = constant_state_offset(ptr, state_param) {
                    if promote.contains_key(&off) {
                        slot_stores.entry(off).or_default().push(val);
                    }
                }
            }
            scan = LLVMGetNextInstruction(scan);
        }

        let written_offsets: HashSet<i64> = all_written_offsets;
        let mut control_slots: HashSet<i64> = promote.keys().copied().collect();
        unsafe fn is_control_val(
            v: LLVMValueRef,
            bb: LLVMBasicBlockRef,
            state_param: LLVMValueRef,
            written_offsets: &HashSet<i64>,
            control_slots: &HashSet<i64>,
            seen: &mut HashSet<LLVMValueRef>,
        ) -> bool {
            let inst = LLVMIsAInstruction(v);
            if inst.is_null() || LLVMGetInstructionParent(inst) != bb {
                return true;
            }
            if !seen.insert(inst) {
                return true;
            }
            match LLVMGetInstructionOpcode(inst) {
                LLVMOpcode::LLVMPHI => {
                    // An already-promoted invariant-assigned or control/smoother PHI
                    // (e.g. `xq`, `imp`, `sdi`) is audio-independent; any audio-data PHI
                    // reaches an audio/array load and returns `false`.
                    phi_incoming_for(inst, bb).is_some_and(|back| {
                        is_control_val(back, bb, state_param, written_offsets, control_slots, seen)
                    })
                }
                LLVMOpcode::LLVMLoad => {
                    let ptr = LLVMGetOperand(inst, 0);
                    // Read-only state slots (e.g. `smoo` pole) are loop-invariant;
                    // written state slots are control iff still in `control_slots`.
                    constant_state_offset(ptr, state_param).is_some_and(|off| {
                        !written_offsets.contains(&off) || control_slots.contains(&off)
                    })
                }
                LLVMOpcode::LLVMCall => {
                    let n = LLVMGetNumOperands(inst) as u32;
                    let limit = n.saturating_sub(1);
                    for oi in 0..limit {
                        if !is_control_val(
                            LLVMGetOperand(inst, oi),
                            bb,
                            state_param,
                            written_offsets,
                            control_slots,
                            seen,
                        ) {
                            return false;
                        }
                    }
                    true
                }
                _ => {
                    let n = LLVMGetNumOperands(inst) as u32;
                    for oi in 0..n {
                        if !is_control_val(
                            LLVMGetOperand(inst, oi),
                            bb,
                            state_param,
                            written_offsets,
                            control_slots,
                            seen,
                        ) {
                            return false;
                        }
                    }
                    true
                }
            }
        }

        loop {
            let mut drop_slots = Vec::new();
            for &off in &control_slots {
                let ok = slot_stores.get(&off).is_some_and(|vals| {
                    vals.iter().all(|&v| {
                        let mut seen = HashSet::new();
                        is_control_val(
                            v,
                            bb,
                            state_param,
                            &written_offsets,
                            &control_slots,
                            &mut seen,
                        )
                    })
                });
                if !ok {
                    drop_slots.push(off);
                }
            }
            if drop_slots.is_empty() {
                break;
            }
            for off in drop_slots {
                control_slots.remove(&off);
            }
        }
        promote.retain(|off, _| control_slots.contains(off));
        if promote.is_empty() {
            return false;
        }
    }

    let mut inst = LLVMGetFirstInstruction(bb);
    while !inst.is_null() {
        let op = LLVMGetInstructionOpcode(inst);
        if op == LLVMOpcode::LLVMLoad || op == LLVMOpcode::LLVMStore {
            let ptr = LLVMGetOperand(inst, if op == LLVMOpcode::LLVMLoad { 0 } else { 1 });
            if let Some(off) = constant_state_offset(ptr, state_param) {
                let inst_align = LLVMGetAlignment(inst).max(1);
                if let Some(acc) = promote.get_mut(&off) {
                    acc.align = if acc.align == 0 {
                        inst_align
                    } else {
                        acc.align.min(inst_align)
                    };
                } else if let Some(acc) = readonly_slots.get_mut(&off) {
                    acc.align = if acc.align == 0 {
                        inst_align
                    } else {
                        acc.align.min(inst_align)
                    };
                }
            }
        }
        inst = LLVMGetNextInstruction(inst);
    }
    for acc in promote.values_mut().chain(readonly_slots.values_mut()) {
        if acc.align == 0 {
            acc.align = 1;
        }
    }

    // Ensure a dedicated exit block for the promoted exit stores.
    let store_exit_bb = if lp.exit_only_from_exit_block {
        lp.exit
    } else {
        let split_bb = LLVMInsertBasicBlockInContext(context, lp.exit, c"state.exit".as_ptr());
        redirect_terminator_target(lp.exit_from, lp.exit, split_bb);
        let sb = LLVMCreateBuilderInContext(context);
        LLVMPositionBuilderAtEnd(sb, split_bb);
        LLVMBuildBr(sb, lp.exit);
        LLVMDisposeBuilder(sb);
        // Update existing PHIs in `lp.exit`: incoming block `lp.exit_from` -> `split_bb`.
        let exit_phis = header_phis(lp.exit);
        let exit_updates: Vec<(LLVMValueRef, LLVMValueRef)> = exit_phis
            .iter()
            .filter_map(|&phi| Some((phi, phi_incoming_for(phi, lp.exit_from)?)))
            .collect();
        for (phi, ival) in exit_updates {
            let _ = replace_phi_incoming_edge(context, phi, lp.exit_from, ival, split_bb);
        }
        split_bb
    };

    let i8_ty = LLVMInt8TypeInContext(context);
    let i64_ty = LLVMInt64TypeInContext(context);
    let pre_b = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(pre_b, LLVMGetBasicBlockTerminator(lp.preheader));
    let phi_b = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(phi_b, LLVMGetFirstInstruction(bb));
    let exit_b = LLVMCreateBuilderInContext(context);
    let mut exit_insert = LLVMGetFirstInstruction(store_exit_bb);
    while !exit_insert.is_null() && LLVMGetInstructionOpcode(exit_insert) == LLVMOpcode::LLVMPHI {
        exit_insert = LLVMGetNextInstruction(exit_insert);
    }
    LLVMPositionBuilderBefore(exit_b, exit_insert);

    let mut ordered_offsets: Vec<i64> = promote.keys().copied().collect();
    ordered_offsets.sort();
    let mut state_phis: HashMap<i64, (LLVMValueRef, LLVMValueRef, LLVMValueRef, u32)> =
        HashMap::new();
    for &off in &ordered_offsets {
        let acc = &promote[&off];
        let pre_ptr = if off == 0 {
            state_param
        } else {
            let mut idx = [LLVMConstInt(i64_ty, off as u64, 1)];
            LLVMBuildGEP2(
                pre_b,
                i8_ty,
                state_param,
                idx.as_mut_ptr(),
                1,
                c"sp".as_ptr(),
            )
        };
        let init_val = LLVMBuildLoad2(pre_b, acc.ty, pre_ptr, c"sinit".as_ptr());
        LLVMSetAlignment(init_val, acc.align);
        let phi = LLVMBuildPhi(phi_b, acc.ty, c"sphi".as_ptr());
        let mut ivals = [init_val];
        let mut ibbs = [lp.preheader];
        LLVMAddIncoming(phi, ivals.as_mut_ptr(), ibbs.as_mut_ptr(), 1);
        state_phis.insert(off, (phi, phi, pre_ptr, acc.align));
    }

    // Hoist read-only constant-offset state loads into `lp.preheader`.
    let mut readonly_vals: HashMap<i64, LLVMValueRef> = HashMap::new();
    let mut ordered_ro: Vec<i64> = readonly_slots.keys().copied().collect();
    ordered_ro.sort();
    for off in ordered_ro {
        let acc = &readonly_slots[&off];
        let pre_ptr = if off == 0 {
            state_param
        } else {
            let mut idx = [LLVMConstInt(i64_ty, off as u64, 1)];
            LLVMBuildGEP2(
                pre_b,
                i8_ty,
                state_param,
                idx.as_mut_ptr(),
                1,
                c"srop".as_ptr(),
            )
        };
        let ro_val = LLVMBuildLoad2(pre_b, acc.ty, pre_ptr, c"sro".as_ptr());
        LLVMSetAlignment(ro_val, acc.align);
        readonly_vals.insert(off, ro_val);
    }

    let mut to_erase = Vec::new();
    // Hoist read-only constant-offset `llvm.masked.gather.*` calls (e.g.
    // Stage 1 SLP-gathered biquad coefficients in `filter_bank` FM) directly
    // into `lp.preheader` so downstream passes like `loop_distribute` see no
    // memory-reading calls inside the loop.
    for (g_inst, ranges) in state_gathers {
        let overlaps_written = ranges.iter().any(|&(lo, hi)| {
            written_intervals
                .iter()
                .any(|&(wlo, whi)| lo < whi && wlo < hi)
        });
        if overlaps_written {
            continue;
        }
        let n_ops = LLVMGetNumOperands(g_inst) as u32;
        if n_ops < 2 {
            continue;
        }
        let args_inv =
            (1..n_ops - 1).all(|oi| !is_defined_in_loop(LLVMGetOperand(g_inst, oi), &lp.block_set));
        if !args_inv {
            continue;
        }
        let ptrs = LLVMGetOperand(g_inst, 0);
        let pre_ptrs = if !is_defined_in_loop(ptrs, &lp.block_set) {
            ptrs
        } else {
            let p_inst = LLVMIsAInstruction(ptrs);
            if p_inst.is_null()
                || LLVMGetInstructionParent(p_inst) != bb
                || LLVMGetInstructionOpcode(p_inst) != LLVMOpcode::LLVMGetElementPtr
                || !(0..LLVMGetNumOperands(p_inst) as u32)
                    .all(|oi| !is_defined_in_loop(LLVMGetOperand(p_inst, oi), &lp.block_set))
            {
                continue;
            }
            let cloned_p = LLVMInstructionClone(p_inst);
            LLVMInsertIntoBuilder(pre_b, cloned_p);
            cloned_p
        };
        let cloned_g = LLVMInstructionClone(g_inst);
        LLVMSetOperand(cloned_g, 0, pre_ptrs);
        LLVMInsertIntoBuilder(pre_b, cloned_g);
        LLVMReplaceAllUsesWith(g_inst, cloned_g);
        to_erase.push(g_inst);
    }
    let mut inst = LLVMGetFirstInstruction(bb);
    while !inst.is_null() {
        let next = LLVMGetNextInstruction(inst);
        match LLVMGetInstructionOpcode(inst) {
            LLVMOpcode::LLVMLoad => {
                let ptr = LLVMGetOperand(inst, 0);
                if let Some(off) = constant_state_offset(ptr, state_param) {
                    if let Some(&(_, cur_val, _, _)) = state_phis.get(&off) {
                        LLVMReplaceAllUsesWith(inst, cur_val);
                        to_erase.push(inst);
                    } else if let Some(&ro_val) = readonly_vals.get(&off) {
                        LLVMReplaceAllUsesWith(inst, ro_val);
                        to_erase.push(inst);
                    }
                }
            }
            LLVMOpcode::LLVMStore => {
                let val = LLVMGetOperand(inst, 0);
                let ptr = LLVMGetOperand(inst, 1);
                if let Some(off) = constant_state_offset(ptr, state_param) {
                    if let Some(entry) = state_phis.get_mut(&off) {
                        entry.1 = val;
                        to_erase.push(inst);
                    }
                }
            }
            _ => {}
        }
        inst = next;
    }
    for dead in to_erase {
        LLVMInstructionEraseFromParent(dead);
    }

    for off in ordered_offsets {
        let (phi, final_val, pre_ptr, align) = state_phis[&off];
        let mut bvals = [final_val];
        let mut bbbs = [bb];
        LLVMAddIncoming(phi, bvals.as_mut_ptr(), bbbs.as_mut_ptr(), 1);
        let st = LLVMBuildStore(exit_b, final_val, pre_ptr);
        LLVMSetAlignment(st, align);
    }

    LLVMDisposeBuilder(pre_b);
    LLVMDisposeBuilder(phi_b);
    LLVMDisposeBuilder(exit_b);
    true
}

unsafe fn flag_scalar_byte_size(ty: LLVMTypeRef) -> Option<i64> {
    match LLVMGetTypeKind(ty) {
        LLVMTypeKind::LLVMIntegerTypeKind => {
            let w = LLVMGetIntTypeWidth(ty);
            if matches!(w, 1 | 8 | 16 | 32 | 64) {
                Some((i64::from(w) + 7) / 8)
            } else {
                None
            }
        }
        LLVMTypeKind::LLVMFloatTypeKind => Some(4),
        LLVMTypeKind::LLVMDoubleTypeKind => Some(8),
        _ => None,
    }
}

/// Multi-block counterpart to `promote_constant_state_slots` for large stateful
/// loops (e.g. `bubble`, which exceeds LICM's MemorySSA cap before Stage 3 SLP
/// shrinks its memory access count): promotes any constant-offset scalar state
/// flag that controls an internal loop branch and is unconditionally overwritten
/// with a loop-invariant value on every iteration (e.g. `if started: ...; started = true`).
/// Promoting that single slot to a header PHI unlocks Pass A1 versioning/peeling,
/// collapsing the loop into a single block for `delay_decouple` and `loop_distribute`.
pub(super) unsafe fn promote_invariant_branch_state_flags(
    context: LLVMContextRef,
    function: LLVMValueRef,
    lp: &SimpleLoop,
) -> bool {
    if lp.blocks.len() < 2 || lp.blocks.len() > 8 || lp.exit_from != lp.latch {
        return false;
    }
    let pre_term = LLVMGetBasicBlockTerminator(lp.preheader);
    if pre_term.is_null() || LLVMGetNumSuccessors(pre_term) != 1 {
        return false;
    }
    let state_param = LLVMGetParam(function, 0);
    let must_exec = super::cfg::unconditional_loop_blocks(lp);
    let mut block_order: HashMap<LLVMBasicBlockRef, usize> = HashMap::new();
    for (idx, &bb) in lp.blocks.iter().enumerate() {
        block_order.insert(bb, idx);
    }

    // 1. Find constant-offset state loads driving an internal conditional branch.
    let mut branch_offsets: HashSet<i64> = HashSet::new();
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
        let mut inspect_load = |val: LLVMValueRef| {
            let inst = LLVMIsAInstruction(val);
            if !inst.is_null()
                && lp.block_set.contains(&LLVMGetInstructionParent(inst))
                && LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMLoad
                && !is_volatile_or_atomic(inst)
            {
                if let Some(off) = constant_state_offset(LLVMGetOperand(inst, 0), state_param) {
                    if flag_scalar_byte_size(LLVMTypeOf(inst)).is_some() {
                        branch_offsets.insert(off);
                    }
                }
            }
        };
        let cond = LLVMGetOperand(term, 0);
        inspect_load(cond);
        let cinst = LLVMIsAInstruction(cond);
        if !cinst.is_null()
            && lp.block_set.contains(&LLVMGetInstructionParent(cinst))
            && matches!(
                LLVMGetInstructionOpcode(cinst),
                LLVMOpcode::LLVMICmp | LLVMOpcode::LLVMFCmp | LLVMOpcode::LLVMXor
            )
        {
            for oi in 0..LLVMGetNumOperands(cinst) as u32 {
                inspect_load(LLVMGetOperand(cinst, oi));
            }
        }
    }
    if branch_offsets.is_empty() {
        return false;
    }

    // 2. Scan all memory ops across `lp` to ensure soundness and gather
    //    exact loads/stores for each candidate offset.
    struct FlagSlot {
        ty: LLVMTypeRef,
        size: i64,
        align: u32,
        loads: Vec<(LLVMBasicBlockRef, usize, LLVMValueRef)>,
        stores: Vec<(LLVMBasicBlockRef, usize, LLVMValueRef, LLVMValueRef)>,
        valid: bool,
    }
    let mut cands: HashMap<i64, FlagSlot> = HashMap::new();
    let mut other_state_intervals: Vec<(i64, i64)> = Vec::new();
    let mut other_store_intervals: Vec<(i64, i64)> = Vec::new();

    for &bb in &lp.blocks {
        let mut inst_idx = 0usize;
        let mut inst = LLVMGetFirstInstruction(bb);
        while !inst.is_null() {
            match LLVMGetInstructionOpcode(inst) {
                LLVMOpcode::LLVMLoad => {
                    if is_volatile_or_atomic(inst) {
                        return false;
                    }
                    let ptr = LLVMGetOperand(inst, 0);
                    if let Some(off) = constant_state_offset(ptr, state_param) {
                        let ty = LLVMTypeOf(inst);
                        let sz = flag_scalar_byte_size(ty).or_else(|| scalar_or_vec_byte_size(ty));
                        if branch_offsets.contains(&off) {
                            if let Some(sz) = sz {
                                let align = LLVMGetAlignment(inst).max(1);
                                let entry = cands.entry(off).or_insert_with(|| FlagSlot {
                                    ty,
                                    size: sz,
                                    align,
                                    loads: Vec::new(),
                                    stores: Vec::new(),
                                    valid: true,
                                });
                                if entry.ty != ty || entry.size != sz {
                                    entry.valid = false;
                                }
                                entry.align = entry.align.min(align);
                                entry.loads.push((bb, inst_idx, inst));
                            } else {
                                return false;
                            }
                        } else if let Some(sz) = sz {
                            other_state_intervals.push((off, off.saturating_add(sz)));
                        } else {
                            return false;
                        }
                    } else if let Some(range) = flag_scalar_byte_size(LLVMTypeOf(inst))
                        .or_else(|| scalar_or_vec_byte_size(LLVMTypeOf(inst)))
                        .and_then(|sz| state_array_byte_range(ptr, state_param, sz))
                    {
                        other_state_intervals.push(range);
                    } else if pointer_may_alias_state(ptr, state_param, function) {
                        return false;
                    }
                }
                LLVMOpcode::LLVMStore => {
                    if is_volatile_or_atomic(inst) {
                        return false;
                    }
                    let val = LLVMGetOperand(inst, 0);
                    let ptr = LLVMGetOperand(inst, 1);
                    if let Some(off) = constant_state_offset(ptr, state_param) {
                        let ty = LLVMTypeOf(val);
                        let sz = flag_scalar_byte_size(ty).or_else(|| scalar_or_vec_byte_size(ty));
                        if branch_offsets.contains(&off) {
                            if let Some(sz) = sz {
                                let align = LLVMGetAlignment(inst).max(1);
                                let entry = cands.entry(off).or_insert_with(|| FlagSlot {
                                    ty,
                                    size: sz,
                                    align,
                                    loads: Vec::new(),
                                    stores: Vec::new(),
                                    valid: true,
                                });
                                if entry.ty != ty || entry.size != sz {
                                    entry.valid = false;
                                }
                                entry.align = entry.align.min(align);
                                entry.stores.push((bb, inst_idx, inst, val));
                            } else {
                                return false;
                            }
                        } else if let Some(sz) = sz {
                            let range = (off, off.saturating_add(sz));
                            other_state_intervals.push(range);
                            other_store_intervals.push(range);
                        } else {
                            return false;
                        }
                    } else if let Some(range) = flag_scalar_byte_size(LLVMTypeOf(val))
                        .or_else(|| scalar_or_vec_byte_size(LLVMTypeOf(val)))
                        .and_then(|sz| state_array_byte_range(ptr, state_param, sz))
                    {
                        other_state_intervals.push(range);
                        other_store_intervals.push(range);
                    } else if pointer_may_alias_state(ptr, state_param, function) {
                        return false;
                    }
                }
                LLVMOpcode::LLVMCall => {
                    let name = fn_name(LLVMGetCalledValue(inst));
                    if !is_pure_math_callee_name(&name) {
                        return false;
                    }
                }
                LLVMOpcode::LLVMInvoke
                | LLVMOpcode::LLVMAtomicRMW
                | LLVMOpcode::LLVMAtomicCmpXchg
                | LLVMOpcode::LLVMFence => {
                    return false;
                }
                _ => {}
            }
            inst_idx += 1;
            inst = LLVMGetNextInstruction(inst);
        }
    }

    // 3. Filter to candidates that have NO overlapping other state access,
    //    exactly ONE unconditional store writing a loop-invariant value, and
    //    every load strictly preceding that store in loop topological order.
    let mut promote: Vec<(
        i64,
        LLVMTypeRef,
        u32,
        LLVMValueRef,
        LLVMValueRef,
        Vec<LLVMValueRef>,
    )> = Vec::new();
    let mut sorted_offs: Vec<i64> = cands.keys().copied().collect();
    sorted_offs.sort();
    let cand_intervals: Vec<(i64, i64)> = sorted_offs
        .iter()
        .map(|&off| (off, off.saturating_add(cands[&off].size)))
        .collect();
    for (cand_idx, &off) in sorted_offs.iter().enumerate() {
        let slot = &cands[&off];
        if !slot.valid || slot.loads.is_empty() || slot.stores.len() != 1 {
            continue;
        }
        let end = off.saturating_add(slot.size);
        let overlaps_other = other_state_intervals
            .iter()
            .chain(other_store_intervals.iter())
            .any(|&(lo, hi)| off < hi && lo < end);
        let overlaps_cand = cand_intervals
            .iter()
            .enumerate()
            .any(|(j, &(lo, hi))| j != cand_idx && off < hi && lo < end);
        if overlaps_other || overlaps_cand {
            continue;
        }
        let (st_bb, st_idx, st_inst, st_val) = slot.stores[0];
        if !must_exec.contains(&st_bb) || is_defined_in_loop(st_val, &lp.block_set) {
            continue;
        }
        let Some(&st_ord) = block_order.get(&st_bb) else {
            continue;
        };
        let all_loads_before = slot.loads.iter().all(|&(ld_bb, ld_idx, _)| {
            block_order
                .get(&ld_bb)
                .is_some_and(|&ld_ord| ld_ord < st_ord || (ld_ord == st_ord && ld_idx < st_idx))
        });
        if !all_loads_before {
            continue;
        }
        let ld_insts = slot.loads.iter().map(|&(_, _, li)| li).collect();
        promote.push((off, slot.ty, slot.align.max(1), st_inst, st_val, ld_insts));
    }
    if promote.is_empty() {
        return false;
    }

    // Ensure a dedicated exit block for the promoted exit store(s).
    let store_exit_bb = if lp.exit_only_from_exit_block {
        lp.exit
    } else {
        let split_bb = LLVMInsertBasicBlockInContext(context, lp.exit, c"flag.exit".as_ptr());
        redirect_terminator_target(lp.exit_from, lp.exit, split_bb);
        let sb = LLVMCreateBuilderInContext(context);
        LLVMPositionBuilderAtEnd(sb, split_bb);
        LLVMBuildBr(sb, lp.exit);
        LLVMDisposeBuilder(sb);
        let exit_phis = header_phis(lp.exit);
        let exit_updates: Vec<(LLVMValueRef, LLVMValueRef)> = exit_phis
            .iter()
            .filter_map(|&phi| Some((phi, phi_incoming_for(phi, lp.exit_from)?)))
            .collect();
        for (phi, ival) in exit_updates {
            let _ = replace_phi_incoming_edge(context, phi, lp.exit_from, ival, split_bb);
        }
        split_bb
    };

    let i8_ty = LLVMInt8TypeInContext(context);
    let i64_ty = LLVMInt64TypeInContext(context);
    let pre_b = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(pre_b, pre_term);
    let phi_b = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(phi_b, LLVMGetFirstInstruction(lp.header));
    let exit_b = LLVMCreateBuilderInContext(context);
    let mut exit_insert = LLVMGetFirstInstruction(store_exit_bb);
    while !exit_insert.is_null() && LLVMGetInstructionOpcode(exit_insert) == LLVMOpcode::LLVMPHI {
        exit_insert = LLVMGetNextInstruction(exit_insert);
    }
    LLVMPositionBuilderBefore(exit_b, exit_insert);

    for (off, ty, align, st_inst, st_val, ld_insts) in promote {
        let pre_ptr = if off == 0 {
            state_param
        } else {
            let mut idx = [LLVMConstInt(i64_ty, off as u64, 1)];
            LLVMBuildGEP2(
                pre_b,
                i8_ty,
                state_param,
                idx.as_mut_ptr(),
                1,
                c"fp".as_ptr(),
            )
        };
        let init_val = LLVMBuildLoad2(pre_b, ty, pre_ptr, c"finit".as_ptr());
        LLVMSetAlignment(init_val, align);
        let phi = LLVMBuildPhi(phi_b, ty, c"fphi".as_ptr());
        let mut vals = [init_val, st_val];
        let mut bbs = [lp.preheader, lp.latch];
        LLVMAddIncoming(phi, vals.as_mut_ptr(), bbs.as_mut_ptr(), 2);
        for ld in ld_insts {
            LLVMReplaceAllUsesWith(ld, phi);
            LLVMInstructionEraseFromParent(ld);
        }
        LLVMInstructionEraseFromParent(st_inst);
        let exit_st = LLVMBuildStore(exit_b, st_val, pre_ptr);
        LLVMSetAlignment(exit_st, align);
    }

    LLVMDisposeBuilder(pre_b);
    LLVMDisposeBuilder(phi_b);
    LLVMDisposeBuilder(exit_b);
    true
}
