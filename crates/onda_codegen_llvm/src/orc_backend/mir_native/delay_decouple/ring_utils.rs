//! Ring-buffer pattern matching, index-chain verification, and wrap-splitting
//! `memcpy` emission shared across delay-line decoupling passes.

use std::collections::HashSet;

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::{LLVMIntPredicate, LLVMOpcode, LLVMTypeKind};

use super::super::ensure_named_function;
use super::super::inline_math::mark_likely_branch;
use super::super::llvm_ir_utils::{const_i64_val, const_u64_val};
use super::super::loop_distribute::{root_pointer, CanonicalIv};
use super::super::settled_loop::{
    constant_state_offset, is_defined_in_loop, phi_incoming_for, scalar_or_vec_byte_size,
    SimpleLoop,
};
use crate::MirCodegenError;

unsafe fn strip_int_ext(mut v: LLVMValueRef) -> LLVMValueRef {
    loop {
        let inst = LLVMIsAInstruction(v);
        if inst.is_null() {
            return v;
        }
        match LLVMGetInstructionOpcode(inst) {
            LLVMOpcode::LLVMZExt | LLVMOpcode::LLVMSExt | LLVMOpcode::LLVMTrunc => {
                v = LLVMGetOperand(inst, 0);
            }
            _ => return v,
        }
    }
}

/// Match `add(x, 1)` or `add(1, x)`.
unsafe fn is_add_one(inst: LLVMValueRef, x: LLVMValueRef) -> bool {
    if inst.is_null() || LLVMGetInstructionOpcode(inst) != LLVMOpcode::LLVMAdd {
        return false;
    }
    let a = LLVMGetOperand(inst, 0);
    let b = LLVMGetOperand(inst, 1);
    (a == x && const_i64_val(b) == Some(1)) || (b == x && const_i64_val(a) == Some(1))
}

#[derive(Clone, Copy)]
pub(super) struct WrapIndexInfo {
    pub(super) phi: LLVMValueRef,
    pub(super) ty: LLVMTypeRef,
    pub(super) init: LLVMValueRef,
    pub(super) back: LLVMValueRef,
    pub(super) period: u64,
}

/// Match a wrapping counter PHI `idx_next = (idx + 1) mod M` (`M >= 2`).
pub(super) unsafe fn match_wrapping_index_phi(
    phi: LLVMValueRef,
    lp: &SimpleLoop,
) -> Option<WrapIndexInfo> {
    let ty = LLVMTypeOf(phi);
    if LLVMGetTypeKind(ty) != LLVMTypeKind::LLVMIntegerTypeKind {
        return None;
    }
    let bits = LLVMGetIntTypeWidth(ty);
    if bits != 32 && bits != 64 {
        return None;
    }
    let init = phi_incoming_for(phi, lp.preheader)?;
    let back = phi_incoming_for(phi, lp.header)?;
    let back_inst = LLVMIsAInstruction(back);
    if back_inst.is_null() || LLVMGetInstructionParent(back_inst) != lp.header {
        return None;
    }
    match LLVMGetInstructionOpcode(back_inst) {
        // Form 1: `(idx + 1) & (M - 1)` for power-of-two `M`.
        LLVMOpcode::LLVMAnd => {
            let a = LLVMGetOperand(back_inst, 0);
            let b = LLVMGetOperand(back_inst, 1);
            let (inc_val, mask) = if let Some(m) = const_u64_val(b) {
                (a, m)
            } else {
                let m = const_u64_val(a)?;
                (b, m)
            };
            let period = mask.checked_add(1)?;
            if period >= 2
                && period.is_power_of_two()
                && is_add_one(LLVMIsAInstruction(inc_val), phi)
            {
                return Some(WrapIndexInfo {
                    phi,
                    ty,
                    init,
                    back,
                    period,
                });
            }
            None
        }
        // Form 2: `select cmp, 0, (idx + 1)` or `select cmp, (idx + 1), 0`.
        LLVMOpcode::LLVMSelect => {
            let cond = LLVMIsAInstruction(LLVMGetOperand(back_inst, 0));
            if cond.is_null()
                || LLVMGetInstructionParent(cond) != lp.header
                || LLVMGetInstructionOpcode(cond) != LLVMOpcode::LLVMICmp
            {
                return None;
            }
            let t_val = LLVMGetOperand(back_inst, 1);
            let f_val = LLVMGetOperand(back_inst, 2);
            let (wrap_when_true, inc_val) = if const_u64_val(t_val) == Some(0)
                && is_add_one(LLVMIsAInstruction(f_val), phi)
            {
                (true, f_val)
            } else if const_u64_val(f_val) == Some(0) && is_add_one(LLVMIsAInstruction(t_val), phi)
            {
                (false, t_val)
            } else {
                return None;
            };
            let mut pred = LLVMGetICmpPredicate(cond);
            let mut c0 = LLVMGetOperand(cond, 0);
            let mut c1 = LLVMGetOperand(cond, 1);
            if const_u64_val(c0).is_some() && const_u64_val(c1).is_none() {
                std::mem::swap(&mut c0, &mut c1);
                pred = match pred {
                    LLVMIntPredicate::LLVMIntULT => LLVMIntPredicate::LLVMIntUGT,
                    LLVMIntPredicate::LLVMIntULE => LLVMIntPredicate::LLVMIntUGE,
                    LLVMIntPredicate::LLVMIntUGT => LLVMIntPredicate::LLVMIntULT,
                    LLVMIntPredicate::LLVMIntUGE => LLVMIntPredicate::LLVMIntULE,
                    LLVMIntPredicate::LLVMIntSLT => LLVMIntPredicate::LLVMIntSGT,
                    LLVMIntPredicate::LLVMIntSLE => LLVMIntPredicate::LLVMIntSGE,
                    LLVMIntPredicate::LLVMIntSGT => LLVMIntPredicate::LLVMIntSLT,
                    LLVMIntPredicate::LLVMIntSGE => LLVMIntPredicate::LLVMIntSLE,
                    other => other,
                };
            }
            let bound = const_u64_val(c1)?;
            let period = if c0 == inc_val {
                match (wrap_when_true, pred) {
                    (true, LLVMIntPredicate::LLVMIntEQ)
                    | (true, LLVMIntPredicate::LLVMIntUGE)
                    | (true, LLVMIntPredicate::LLVMIntSGE)
                    | (false, LLVMIntPredicate::LLVMIntNE)
                    | (false, LLVMIntPredicate::LLVMIntULT)
                    | (false, LLVMIntPredicate::LLVMIntSLT) => Some(bound),
                    _ => None,
                }
            } else if c0 == phi {
                match (wrap_when_true, pred) {
                    (true, LLVMIntPredicate::LLVMIntEQ)
                    | (true, LLVMIntPredicate::LLVMIntUGE)
                    | (true, LLVMIntPredicate::LLVMIntSGE)
                    | (false, LLVMIntPredicate::LLVMIntNE)
                    | (false, LLVMIntPredicate::LLVMIntULT)
                    | (false, LLVMIntPredicate::LLVMIntSLT) => bound.checked_add(1),
                    (true, LLVMIntPredicate::LLVMIntUGT)
                    | (true, LLVMIntPredicate::LLVMIntSGT)
                    | (false, LLVMIntPredicate::LLVMIntULE)
                    | (false, LLVMIntPredicate::LLVMIntSLE) => bound.checked_add(2),
                    _ => None,
                }
            } else {
                None
            }?;
            if period >= 2 {
                Some(WrapIndexInfo {
                    phi,
                    ty,
                    init,
                    back,
                    period,
                })
            } else {
                None
            }
        }
        // Form 3: `add(phi, select(cmp, -(M - 1), 1))` (canonical LLVM InstCombine
        // form of `select(cmp, 0, phi + 1)` emitted for `{M, wrap}` indices).
        LLVMOpcode::LLVMAdd => {
            let a = LLVMGetOperand(back_inst, 0);
            let b = LLVMGetOperand(back_inst, 1);
            let sel_val = if a == phi {
                b
            } else if b == phi {
                a
            } else {
                return None;
            };
            let sel = LLVMIsAInstruction(sel_val);
            if sel.is_null()
                || LLVMGetInstructionParent(sel) != lp.header
                || LLVMGetInstructionOpcode(sel) != LLVMOpcode::LLVMSelect
            {
                return None;
            }
            let cond = LLVMIsAInstruction(LLVMGetOperand(sel, 0));
            if cond.is_null()
                || LLVMGetInstructionParent(cond) != lp.header
                || LLVMGetInstructionOpcode(cond) != LLVMOpcode::LLVMICmp
            {
                return None;
            }
            let t_c = const_i64_val(LLVMGetOperand(sel, 1))?;
            let f_c = const_i64_val(LLVMGetOperand(sel, 2))?;
            let (wrap_when_true, wrap_delta) = if f_c == 1 && t_c < 0 {
                (true, t_c)
            } else if t_c == 1 && f_c < 0 {
                (false, f_c)
            } else {
                return None;
            };
            let period_i64 = 1i64.checked_sub(wrap_delta)?;
            if period_i64 < 2 {
                return None;
            }
            let period = period_i64 as u64;
            let mut pred = LLVMGetICmpPredicate(cond);
            let mut c0 = LLVMGetOperand(cond, 0);
            let mut c1 = LLVMGetOperand(cond, 1);
            if const_u64_val(c0).is_some() && const_u64_val(c1).is_none() {
                std::mem::swap(&mut c0, &mut c1);
                pred = match pred {
                    LLVMIntPredicate::LLVMIntULT => LLVMIntPredicate::LLVMIntUGT,
                    LLVMIntPredicate::LLVMIntULE => LLVMIntPredicate::LLVMIntUGE,
                    LLVMIntPredicate::LLVMIntUGT => LLVMIntPredicate::LLVMIntULT,
                    LLVMIntPredicate::LLVMIntUGE => LLVMIntPredicate::LLVMIntULE,
                    LLVMIntPredicate::LLVMIntSLT => LLVMIntPredicate::LLVMIntSGT,
                    LLVMIntPredicate::LLVMIntSLE => LLVMIntPredicate::LLVMIntSGE,
                    LLVMIntPredicate::LLVMIntSGT => LLVMIntPredicate::LLVMIntSLT,
                    LLVMIntPredicate::LLVMIntSGE => LLVMIntPredicate::LLVMIntSLE,
                    other => other,
                };
            }
            if c0 != phi {
                return None;
            }
            let bound = const_u64_val(c1)?;
            let expected = match (wrap_when_true, pred) {
                (true, LLVMIntPredicate::LLVMIntEQ)
                | (true, LLVMIntPredicate::LLVMIntUGE)
                | (true, LLVMIntPredicate::LLVMIntSGE)
                | (false, LLVMIntPredicate::LLVMIntNE)
                | (false, LLVMIntPredicate::LLVMIntULT)
                | (false, LLVMIntPredicate::LLVMIntSLT) => bound.checked_add(1),
                (true, LLVMIntPredicate::LLVMIntUGT)
                | (true, LLVMIntPredicate::LLVMIntSGT)
                | (false, LLVMIntPredicate::LLVMIntULE)
                | (false, LLVMIntPredicate::LLVMIntSLE) => bound.checked_add(2),
                _ => None,
            }?;
            if expected == period {
                Some(WrapIndexInfo {
                    phi,
                    ty,
                    init,
                    back,
                    period,
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub(super) struct StateArrayGep {
    pub(super) base_ptr: LLVMValueRef,
    pub(super) state_off: i64,
    pub(super) arr_len: u64,
    pub(super) elem_ty: LLVMTypeRef,
    pub(super) elem_bytes: u64,
    pub(super) idx_val: LLVMValueRef,
}

/// Match `gep [M x T], state_base_ptr, 0, dyn_idx` where `T` is `f32`/`f64`.
pub(super) unsafe fn match_state_array_gep(
    ptr: LLVMValueRef,
    state_param: LLVMValueRef,
) -> Option<StateArrayGep> {
    let gep = LLVMIsAInstruction(ptr);
    if gep.is_null()
        || LLVMGetInstructionOpcode(gep) != LLVMOpcode::LLVMGetElementPtr
        || LLVMGetNumOperands(gep) != 3
    {
        return None;
    }
    let base_ptr = LLVMGetOperand(gep, 0);
    let state_off = constant_state_offset(base_ptr, state_param)?;
    if const_u64_val(LLVMGetOperand(gep, 1)) != Some(0) {
        return None;
    }
    let src_ty = LLVMGetGEPSourceElementType(gep);
    if LLVMGetTypeKind(src_ty) != LLVMTypeKind::LLVMArrayTypeKind {
        return None;
    }
    let arr_len = LLVMGetArrayLength2(src_ty);
    let elem_ty = LLVMGetElementType(src_ty);
    if !matches!(
        LLVMGetTypeKind(elem_ty),
        LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind
    ) {
        return None;
    }
    let elem_bytes = scalar_or_vec_byte_size(elem_ty)? as u64;
    let idx_val = strip_int_ext(LLVMGetOperand(gep, 2));
    Some(StateArrayGep {
        base_ptr,
        state_off,
        arr_len,
        elem_ty,
        elem_bytes,
        idx_val,
    })
}

/// Emit `llvm.memcpy.p0.p0.i64(dst, src, bytes, false)`.
pub(super) unsafe fn emit_memcpy(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    b: LLVMBuilderRef,
    dst: LLVMValueRef,
    src: LLVMValueRef,
    bytes: LLVMValueRef,
) -> Result<(), MirCodegenError> {
    let ptr_ty = LLVMPointerTypeInContext(context, 0);
    let i64_ty = LLVMInt64TypeInContext(context);
    let i1_ty = LLVMInt1TypeInContext(context);
    let void_ty = LLVMVoidTypeInContext(context);
    let mut params = [ptr_ty, ptr_ty, i64_ty, i1_ty];
    let fn_ty = LLVMFunctionType(void_ty, params.as_mut_ptr(), 4, 0);
    let callee = ensure_named_function(module, "llvm.memcpy.p0.p0.i64", fn_ty)?;
    let mut args = [dst, src, bytes, LLVMConstInt(i1_ty, 0, 0)];
    LLVMBuildCall2(b, fn_ty, callee, args.as_mut_ptr(), 4, c"".as_ptr());
    Ok(())
}

/// Copy `count` elements (`1 <= count <= arr_len`, `i64`) between a wrapping
/// ring buffer `ring_base` (`[arr_len x elem_ty]`) starting at `pos` (`0 <= pos < arr_len`, `i64`)
/// and a contiguous linear buffer `lin_ptr`, splitting at most once on wraparound.
/// Returns the continuation basic block where the builder is positioned.
#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn emit_ring_slice_copy(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    function: LLVMValueRef,
    b: LLVMBuilderRef,
    ring_base: LLVMValueRef,
    arr_len: u64,
    elem_ty: LLVMTypeRef,
    elem_bytes: u64,
    pos_i64: LLVMValueRef,
    count_i64: LLVMValueRef,
    lin_ptr: LLVMValueRef,
    ring_to_linear: bool,
) -> Result<LLVMBasicBlockRef, MirCodegenError> {
    let i64_ty = LLVMInt64TypeInContext(context);
    let c_len = LLVMConstInt(i64_ty, arr_len, 0);
    let c_eb = LLVMConstInt(i64_ty, elem_bytes, 0);

    let fast_bb = LLVMAppendBasicBlockInContext(context, function, c"rcopy.fast".as_ptr());
    let wrap_bb = LLVMAppendBasicBlockInContext(context, function, c"rcopy.wrap".as_ptr());
    let done_bb = LLVMAppendBasicBlockInContext(context, function, c"rcopy.done".as_ptr());

    let rem = LLVMBuildSub(b, c_len, pos_i64, c"rc.rem".as_ptr());
    let fits = LLVMBuildICmp(
        b,
        LLVMIntPredicate::LLVMIntUGE,
        rem,
        count_i64,
        c"rc.fits".as_ptr(),
    );
    let br = LLVMBuildCondBr(b, fits, fast_bb, wrap_bb);
    mark_likely_branch(context, br);

    // Fast path (no wrap): single contiguous `memcpy`.
    LLVMPositionBuilderAtEnd(b, fast_bb);
    let mut p_idx = [pos_i64];
    let ring_pos = LLVMBuildInBoundsGEP2(
        b,
        elem_ty,
        ring_base,
        p_idx.as_mut_ptr(),
        1,
        c"rc.rp".as_ptr(),
    );
    let total_bytes = LLVMBuildMul(b, count_i64, c_eb, c"rc.tb".as_ptr());
    if ring_to_linear {
        emit_memcpy(context, module, b, lin_ptr, ring_pos, total_bytes)?;
    } else {
        emit_memcpy(context, module, b, ring_pos, lin_ptr, total_bytes)?;
    }
    LLVMBuildBr(b, done_bb);

    // Wrap path: `rem` elements from `ring_base[pos..arr_len]` + `count - rem` from `ring_base[0..]`.
    LLVMPositionBuilderAtEnd(b, wrap_bb);
    let mut p_idx2 = [pos_i64];
    let ring_pos2 = LLVMBuildInBoundsGEP2(
        b,
        elem_ty,
        ring_base,
        p_idx2.as_mut_ptr(),
        1,
        c"rc.rp2".as_ptr(),
    );
    let bytes1 = LLVMBuildMul(b, rem, c_eb, c"rc.b1".as_ptr());
    let tail = LLVMBuildSub(b, count_i64, rem, c"rc.tail".as_ptr());
    let bytes2 = LLVMBuildMul(b, tail, c_eb, c"rc.b2".as_ptr());
    let mut l_idx = [rem];
    let lin_mid = LLVMBuildInBoundsGEP2(
        b,
        elem_ty,
        lin_ptr,
        l_idx.as_mut_ptr(),
        1,
        c"rc.lm".as_ptr(),
    );
    if ring_to_linear {
        emit_memcpy(context, module, b, lin_ptr, ring_pos2, bytes1)?;
        emit_memcpy(context, module, b, lin_mid, ring_base, bytes2)?;
    } else {
        emit_memcpy(context, module, b, ring_pos2, lin_ptr, bytes1)?;
        emit_memcpy(context, module, b, ring_base, lin_mid, bytes2)?;
    }
    LLVMBuildBr(b, done_bb);

    LLVMPositionBuilderAtEnd(b, done_bb);
    Ok(done_bb)
}

/// Match a pure audio input load `load T, gep T, base, iv_or_iv_plus_start`.
/// Returns `(base, start_offset_i64_or_null, elem_bytes)`.
pub(super) unsafe fn match_linear_audio_load(
    val: LLVMValueRef,
    iv: &CanonicalIv,
    lp: &SimpleLoop,
    state_param: LLVMValueRef,
    param_param: LLVMValueRef,
) -> Option<(LLVMValueRef, Option<LLVMValueRef>, u64)> {
    let inst = LLVMIsAInstruction(val);
    if inst.is_null()
        || LLVMGetInstructionParent(inst) != lp.header
        || LLVMGetInstructionOpcode(inst) != LLVMOpcode::LLVMLoad
    {
        return None;
    }
    let ptr = LLVMGetOperand(inst, 0);
    let root = root_pointer(ptr);
    if root == state_param
        || root == param_param
        || !LLVMIsAAllocaInst(root).is_null()
        || !LLVMIsAGlobalVariable(root).is_null()
    {
        return None;
    }
    let elem_bytes = scalar_or_vec_byte_size(LLVMTypeOf(inst))? as u64;
    let gep = LLVMIsAInstruction(ptr);
    if gep.is_null()
        || LLVMGetInstructionOpcode(gep) != LLVMOpcode::LLVMGetElementPtr
        || LLVMGetNumOperands(gep) != 2
    {
        return None;
    }
    let base = LLVMGetOperand(gep, 0);
    if is_defined_in_loop(base, &lp.block_set) {
        return None;
    }
    if scalar_or_vec_byte_size(LLVMGetGEPSourceElementType(gep))? as u64 != elem_bytes {
        return None;
    }
    let idx = LLVMGetOperand(gep, 1);
    if idx == iv.phi {
        return Some((base, None, elem_bytes));
    }
    // `.segmented` uses `gep float, base, add(iv, start_off)`.
    let idx_inst = LLVMIsAInstruction(idx);
    if !idx_inst.is_null()
        && LLVMGetInstructionParent(idx_inst) == lp.header
        && LLVMGetInstructionOpcode(idx_inst) == LLVMOpcode::LLVMAdd
    {
        let a = LLVMGetOperand(idx_inst, 0);
        let b = LLVMGetOperand(idx_inst, 1);
        if a == iv.phi && !is_defined_in_loop(b, &lp.block_set) {
            return Some((base, Some(b), elem_bytes));
        }
        if b == iv.phi && !is_defined_in_loop(a, &lp.block_set) {
            return Some((base, Some(a), elem_bytes));
        }
    }
    None
}

/// Match constant lag `c` in `0..M` from an index expression on power-of-2 ring
/// buffer of length `M` (`mask = M - 1`):
/// - `idx` -> lag `0`
/// - `xor(idx, M / 2)` (LLVM InstCombine form of `(idx +/- M/2) & mask`) -> lag `M / 2`
/// - `and(xor(idx, M / 2), mask)` -> lag `M / 2`
/// - `and(add(idx, K), mask)` -> lag `(M - (K & mask)) & mask`
/// - `and(sub(idx, K), mask)` -> lag `K & mask`
pub(super) unsafe fn match_const_ring_lag(
    idx_val: LLVMValueRef,
    idx_phi: LLVMValueRef,
    period: u64,
    bb: LLVMBasicBlockRef,
) -> Option<u64> {
    let mask = period - 1;
    let half = period / 2;
    if idx_val == idx_phi {
        return Some(0);
    }
    let inst = LLVMIsAInstruction(idx_val);
    if inst.is_null() || LLVMGetInstructionParent(inst) != bb {
        return None;
    }
    // `xor(idx, M / 2)` is exact for `0 <= idx < M` when `M` is a power of two.
    if LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMXor {
        let a = LLVMGetOperand(inst, 0);
        let b = LLVMGetOperand(inst, 1);
        if (a == idx_phi && const_u64_val(b) == Some(half))
            || (b == idx_phi && const_u64_val(a) == Some(half))
        {
            return Some(half);
        }
        return None;
    }
    if LLVMGetInstructionOpcode(inst) != LLVMOpcode::LLVMAnd {
        return None;
    }
    let a = LLVMGetOperand(inst, 0);
    let b = LLVMGetOperand(inst, 1);
    let inner = if const_u64_val(b) == Some(mask) {
        a
    } else if const_u64_val(a) == Some(mask) {
        b
    } else {
        return None;
    };
    let inner_inst = LLVMIsAInstruction(inner);
    if inner_inst.is_null() || LLVMGetInstructionParent(inner_inst) != bb {
        return None;
    }
    match LLVMGetInstructionOpcode(inner_inst) {
        LLVMOpcode::LLVMAdd => {
            let x = LLVMGetOperand(inner_inst, 0);
            let y = LLVMGetOperand(inner_inst, 1);
            let k = if x == idx_phi {
                const_i64_val(y)?
            } else if y == idx_phi {
                const_i64_val(x)?
            } else {
                return None;
            };
            let k_mod = (k as u64) & mask;
            Some((period - k_mod) & mask)
        }
        LLVMOpcode::LLVMSub => {
            if LLVMGetOperand(inner_inst, 0) != idx_phi {
                return None;
            }
            let k = const_i64_val(LLVMGetOperand(inner_inst, 1))?;
            Some((k as u64) & mask)
        }
        LLVMOpcode::LLVMXor => {
            let x = LLVMGetOperand(inner_inst, 0);
            let y = LLVMGetOperand(inner_inst, 1);
            if (x == idx_phi && const_u64_val(y) == Some(half))
                || (y == idx_phi && const_u64_val(x) == Some(half))
            {
                Some(half)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Match `and(sub(w, k_del), mask)` where `k_del` is loop-invariant (or `and(add(w, neg_k), mask)`).
/// Returns `Some(k_del)` in `i32`/`i64` (same type as `w`).
pub(super) unsafe fn match_invariant_ring_sub(
    idx_val: LLVMValueRef,
    w_phi: LLVMValueRef,
    period: u64,
    lp: &SimpleLoop,
) -> Option<LLVMValueRef> {
    let mask = period - 1;
    let inst = LLVMIsAInstruction(idx_val);
    if inst.is_null()
        || LLVMGetInstructionParent(inst) != lp.header
        || LLVMGetInstructionOpcode(inst) != LLVMOpcode::LLVMAnd
    {
        return None;
    }
    let a = LLVMGetOperand(inst, 0);
    let b = LLVMGetOperand(inst, 1);
    let inner = if const_u64_val(b) == Some(mask) {
        a
    } else if const_u64_val(a) == Some(mask) {
        b
    } else {
        return None;
    };
    let inner_inst = LLVMIsAInstruction(inner);
    if inner_inst.is_null() || LLVMGetInstructionParent(inner_inst) != lp.header {
        return None;
    }
    if LLVMGetInstructionOpcode(inner_inst) == LLVMOpcode::LLVMSub
        && LLVMGetOperand(inner_inst, 0) == w_phi
    {
        let k = LLVMGetOperand(inner_inst, 1);
        if !is_defined_in_loop(k, &lp.block_set) {
            return Some(k);
        }
    }
    None
}

/// Collect all index-update / delay-GEP instructions in `bb` reachable from
/// `winfo.phi` and verify that no instruction outside the chain uses any value
/// in the chain (except `winfo.phi`'s backedge, `allowed_mem_insts`, or
/// external exit uses of `winfo.back`).
pub(super) unsafe fn collect_clean_wrap_index_chain(
    bb: LLVMBasicBlockRef,
    iv_latch_br: LLVMValueRef,
    winfo: &WrapIndexInfo,
    allowed_mem_insts: &HashSet<LLVMValueRef>,
) -> Option<HashSet<LLVMValueRef>> {
    let mut chain: HashSet<LLVMValueRef> = HashSet::new();
    chain.insert(winfo.phi);
    let mut changed = true;
    while changed {
        changed = false;
        let mut cur = LLVMGetFirstInstruction(bb);
        while !cur.is_null() {
            if !chain.contains(&cur)
                && cur != iv_latch_br
                && LLVMGetInstructionOpcode(cur) != LLVMOpcode::LLVMPHI
            {
                let op = LLVMGetInstructionOpcode(cur);
                let is_idx_op = matches!(
                    op,
                    LLVMOpcode::LLVMAdd
                        | LLVMOpcode::LLVMSub
                        | LLVMOpcode::LLVMAnd
                        | LLVMOpcode::LLVMXor
                        | LLVMOpcode::LLVMICmp
                        | LLVMOpcode::LLVMSelect
                        | LLVMOpcode::LLVMZExt
                        | LLVMOpcode::LLVMSExt
                        | LLVMOpcode::LLVMTrunc
                        | LLVMOpcode::LLVMGetElementPtr
                );
                if is_idx_op {
                    let nops = LLVMGetNumOperands(cur) as u32;
                    let uses_chain = (0..nops).any(|oi| chain.contains(&LLVMGetOperand(cur, oi)));
                    if uses_chain {
                        chain.insert(cur);
                        changed = true;
                    }
                }
            }
            cur = LLVMGetNextInstruction(cur);
        }
    }
    for &ci in &chain {
        let mut u = LLVMGetFirstUse(ci);
        while !u.is_null() {
            let uinst = LLVMIsAInstruction(LLVMGetUser(u));
            if !uinst.is_null() {
                if LLVMGetInstructionParent(uinst) != bb {
                    if ci != winfo.back {
                        return None;
                    }
                } else if !chain.contains(&uinst) && !allowed_mem_insts.contains(&uinst) {
                    return None;
                }
            }
            u = LLVMGetNextUse(u);
        }
    }
    Some(chain)
}
