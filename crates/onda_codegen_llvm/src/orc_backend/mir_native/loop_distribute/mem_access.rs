//! Memory-access classification and aliasing helpers for sample loops.

use std::collections::{HashMap, HashSet};

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::{LLVMOpcode, LLVMTypeKind};

use super::super::llvm_ir_utils::{has_external_uses_outside_blocks, state_array_byte_range};
use super::super::settled_loop::{
    constant_state_offset, is_defined_in_loop, is_volatile_or_atomic, scalar_or_vec_byte_size,
    SimpleLoop,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in super::super) enum MemAccess {
    ReadOnly,
    AudioInput {
        base: LLVMValueRef,
        elem_bytes: u64,
        offset: Option<LLVMValueRef>,
    },
    AudioOutput {
        base: LLVMValueRef,
        elem_bytes: u64,
        offset: Option<LLVMValueRef>,
    },
    StateRegion {
        root_off: i64,
        byte_len: i64,
    },
    LocalAlloca(LLVMValueRef),
    Unknown,
}

pub(super) unsafe fn is_bufferable_type(ty: LLVMTypeRef) -> bool {
    match LLVMGetTypeKind(ty) {
        LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind => true,
        LLVMTypeKind::LLVMIntegerTypeKind => matches!(LLVMGetIntTypeWidth(ty), 8 | 16 | 32 | 64),
        LLVMTypeKind::LLVMVectorTypeKind => {
            let elem = LLVMGetElementType(ty);
            matches!(
                LLVMGetTypeKind(elem),
                LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind
            ) || (LLVMGetTypeKind(elem) == LLVMTypeKind::LLVMIntegerTypeKind
                && matches!(LLVMGetIntTypeWidth(elem), 8 | 16 | 32 | 64))
        }
        _ => false,
    }
}

pub(in super::super) unsafe fn root_pointer(mut ptr: LLVMValueRef) -> LLVMValueRef {
    for _ in 0..16 {
        let inst = LLVMIsAInstruction(ptr);
        if inst.is_null() {
            return ptr;
        }
        match LLVMGetInstructionOpcode(inst) {
            LLVMOpcode::LLVMGetElementPtr
            | LLVMOpcode::LLVMBitCast
            | LLVMOpcode::LLVMAddrSpaceCast => {
                ptr = LLVMGetOperand(inst, 0);
            }
            _ => return ptr,
        }
    }
    ptr
}

pub(in super::super) unsafe fn classify_mem_access(
    inst: LLVMValueRef,
    is_store: bool,
    iv: LLVMValueRef,
    lp: &SimpleLoop,
    state_param: LLVMValueRef,
    param_param: LLVMValueRef,
) -> Option<MemAccess> {
    if is_volatile_or_atomic(inst) {
        return None;
    }
    let ptr = LLVMGetOperand(inst, if is_store { 1 } else { 0 });
    let val_ty = if is_store {
        LLVMTypeOf(LLVMGetOperand(inst, 0))
    } else {
        LLVMTypeOf(inst)
    };
    let elem_bytes = scalar_or_vec_byte_size(val_ty)? as u64;

    // 1. Constant global or read-only parameter storage.
    let root = root_pointer(ptr);
    if !is_store {
        if !LLVMIsAGlobalVariable(root).is_null() && LLVMIsGlobalConstant(root) != 0 {
            return Some(MemAccess::ReadOnly);
        }
        if !param_param.is_null() && root == param_param {
            return Some(MemAccess::ReadOnly);
        }
    }

    // 2. State storage (`state_param` + constant offset, scalar or fixed array).
    if root == state_param {
        if let Some(off) = constant_state_offset(ptr, state_param) {
            return Some(MemAccess::StateRegion {
                root_off: off,
                byte_len: elem_bytes as i64,
            });
        }
        // Check `gep [N x T], base_state_ptr, 0, proven_in_range_idx` (e.g. delay line).
        if let Some((lo, hi)) = state_array_byte_range(ptr, state_param, elem_bytes as i64) {
            return Some(MemAccess::StateRegion {
                root_off: lo,
                byte_len: hi - lo,
            });
        }
        return Some(MemAccess::Unknown);
    }

    // 3. Stack `alloca`.
    if !LLVMIsAAllocaInst(root).is_null() {
        return Some(MemAccess::LocalAlloca(root));
    }

    // 4. Linearly-indexed loop-invariant channel pointer (`gep T, base, iv` or `gep T, base, add(inv, iv)`).
    //    Ensure `base` cannot alias `state_param` or a local stack `alloca`
    //    (e.g. a hoisted `select`/`phi` between local arrays or a slice pointer loaded from an alloca).
    let gep = LLVMIsAInstruction(ptr);
    if !gep.is_null()
        && LLVMGetInstructionOpcode(gep) == LLVMOpcode::LLVMGetElementPtr
        && LLVMGetNumOperands(gep) == 2
    {
        let base = LLVMGetOperand(gep, 0);
        let idx = LLVMGetOperand(gep, 1);
        let idx_offset = if idx == iv {
            Some(None)
        } else {
            let idx_inst = LLVMIsAInstruction(idx);
            if !idx_inst.is_null()
                && LLVMGetInstructionParent(idx_inst) == lp.header
                && LLVMGetInstructionOpcode(idx_inst) == LLVMOpcode::LLVMAdd
            {
                let a = LLVMGetOperand(idx_inst, 0);
                let b = LLVMGetOperand(idx_inst, 1);
                if a == iv && !is_defined_in_loop(b, &lp.block_set) {
                    Some(Some(b))
                } else if b == iv && !is_defined_in_loop(a, &lp.block_set) {
                    Some(Some(a))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(offset) = idx_offset {
            if !is_defined_in_loop(base, &lp.block_set)
                && !pointer_may_alias_state_or_alloca(base, state_param, 8)
            {
                if let Some(gep_bytes) = scalar_or_vec_byte_size(LLVMGetGEPSourceElementType(gep)) {
                    if gep_bytes as u64 == elem_bytes {
                        return Some(if is_store {
                            MemAccess::AudioOutput {
                                base,
                                elem_bytes,
                                offset,
                            }
                        } else {
                            MemAccess::AudioInput {
                                base,
                                elem_bytes,
                                offset,
                            }
                        });
                    }
                }
            }
        }
    }

    Some(MemAccess::Unknown)
}

/// Conservatively returns `true` when `ptr` might derive from `state_param` or
/// any local stack `alloca` (directly, through `select`/`phi`, or loaded from
/// state/alloca storage such as a slice descriptor).
unsafe fn pointer_may_alias_state_or_alloca(
    ptr: LLVMValueRef,
    state_param: LLVMValueRef,
    depth: u8,
) -> bool {
    let root = root_pointer(ptr);
    if (!state_param.is_null() && root == state_param) || !LLVMIsAAllocaInst(root).is_null() {
        return true;
    }
    let inst = LLVMIsAInstruction(root);
    if inst.is_null() {
        return false;
    }
    if depth == 0 {
        return true;
    }
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMSelect => {
            pointer_may_alias_state_or_alloca(LLVMGetOperand(inst, 1), state_param, depth - 1)
                || pointer_may_alias_state_or_alloca(
                    LLVMGetOperand(inst, 2),
                    state_param,
                    depth - 1,
                )
        }
        LLVMOpcode::LLVMPHI => {
            let count = LLVMCountIncoming(inst);
            (0..count).any(|i| {
                pointer_may_alias_state_or_alloca(
                    LLVMGetIncomingValue(inst, i),
                    state_param,
                    depth - 1,
                )
            })
        }
        LLVMOpcode::LLVMLoad => {
            pointer_may_alias_state_or_alloca(LLVMGetOperand(inst, 0), state_param, depth - 1)
        }
        _ => true,
    }
}

pub(super) fn state_regions_overlap(a_off: i64, a_len: i64, b_off: i64, b_len: i64) -> bool {
    a_off < b_off.saturating_add(b_len) && b_off < a_off.saturating_add(a_len)
}

pub(super) unsafe fn is_rematerializable_iv_expr(
    inst: LLVMValueRef,
    iv: LLVMValueRef,
    remat_set: &HashSet<LLVMValueRef>,
    written_local_allocas: &HashMap<LLVMValueRef, usize>,
    has_unknown_store: bool,
    body: &HashSet<LLVMBasicBlockRef>,
) -> bool {
    if has_external_uses_outside_blocks(inst, body) {
        return false;
    }
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMAdd | LLVMOpcode::LLVMAnd => {
            let a = LLVMGetOperand(inst, 0);
            let b = LLVMGetOperand(inst, 1);
            let a_ok = a == iv || remat_set.contains(&a);
            let b_ok = b == iv || remat_set.contains(&b);
            (a_ok && !is_defined_in_loop(b, body)) || (b_ok && !is_defined_in_loop(a, body))
        }
        LLVMOpcode::LLVMZExt | LLVMOpcode::LLVMSExt | LLVMOpcode::LLVMTrunc => {
            let src = LLVMGetOperand(inst, 0);
            src == iv || remat_set.contains(&src)
        }
        LLVMOpcode::LLVMGetElementPtr => {
            let n = LLVMGetNumOperands(inst) as u32;
            let mut uses_iv_or_remat = false;
            for oi in 0..n {
                let op = LLVMGetOperand(inst, oi);
                if op == iv || remat_set.contains(&op) {
                    uses_iv_or_remat = true;
                } else if is_defined_in_loop(op, body) {
                    return false;
                }
            }
            uses_iv_or_remat
        }
        // Read-only IV-indexed stack buffer load (e.g. delay-decouple `dd.rd[k]`):
        // already resident in an immutable `[64 x T]` L1 array, so rematerializing
        // avoids allocating redundant inter-stage `dist.buf` copies.
        LLVMOpcode::LLVMLoad => {
            if has_unknown_store || is_volatile_or_atomic(inst) {
                return false;
            }
            let ptr = LLVMGetOperand(inst, 0);
            if !remat_set.contains(&ptr) {
                return false;
            }
            let root = root_pointer(ptr);
            !LLVMIsAAllocaInst(root).is_null() && !written_local_allocas.contains_key(&root)
        }
        _ => false,
    }
}

/// Returns `true` when `ptr` is a provably injective affine GEP into `alloca`
/// indexed by `iv` (no bitwise masking or constant-slot overwrite), ensuring
/// distinct loop iterations write disjoint elements of `alloca`.
pub(super) unsafe fn is_injective_iv_alloca_gep(
    ptr: LLVMValueRef,
    alloca: LLVMValueRef,
    iv: LLVMValueRef,
    body: &HashSet<LLVMBasicBlockRef>,
) -> bool {
    let gep = LLVMIsAInstruction(ptr);
    if gep.is_null() || LLVMGetInstructionOpcode(gep) != LLVMOpcode::LLVMGetElementPtr {
        return false;
    }
    let n = LLVMGetNumOperands(gep) as u32;
    if n < 2 {
        return false;
    }
    // Base pointer must be `alloca` itself or a loop-invariant GEP from `alloca`.
    let base = LLVMGetOperand(gep, 0);
    if base != alloca && (is_defined_in_loop(base, body) || root_pointer(base) != alloca) {
        return false;
    }
    // All leading indices (if any) must be loop-invariant; the final index must
    // be an injective unit-stride function of `iv` (`iv`, `zext/sext(iv)`, or
    // `add(iv_or_ext, invariant)`).
    for oi in 1..n - 1 {
        if is_defined_in_loop(LLVMGetOperand(gep, oi), body) {
            return false;
        }
    }
    let mut idx = LLVMGetOperand(gep, n - 1);
    let mut depth = 0u8;
    while depth < 4 {
        if idx == iv {
            return true;
        }
        let inst = LLVMIsAInstruction(idx);
        if inst.is_null() {
            return false;
        }
        match LLVMGetInstructionOpcode(inst) {
            LLVMOpcode::LLVMZExt | LLVMOpcode::LLVMSExt => {
                idx = LLVMGetOperand(inst, 0);
            }
            LLVMOpcode::LLVMAdd => {
                let a = LLVMGetOperand(inst, 0);
                let b = LLVMGetOperand(inst, 1);
                if !is_defined_in_loop(b, body) {
                    idx = a;
                } else if !is_defined_in_loop(a, body) {
                    idx = b;
                } else {
                    return false;
                }
            }
            _ => return false,
        }
        depth += 1;
    }
    false
}
