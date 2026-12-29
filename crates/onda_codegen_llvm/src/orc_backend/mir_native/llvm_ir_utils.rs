//! Shared low-level LLVM C-API helpers used across `mir_native` IR passes.

use std::collections::{HashMap, HashSet};
use std::ffi::CStr;

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target::{
    LLVMABIAlignmentOfType, LLVMABISizeOfType, LLVMGetModuleDataLayout, LLVMPointerSize,
    LLVMStoreSizeOfType, LLVMTargetDataRef,
};
use llvm_sys::target_machine::LLVMTargetMachineRef;
use llvm_sys::transforms::pass_builder::*;
use llvm_sys::{LLVMIntPredicate, LLVMOpcode, LLVMTypeKind};

use super::codegen_diagnostic;
use super::loop_metadata::ParallelLoop;
use super::settled_loop::{constant_state_offset, scalar_or_vec_byte_size};
use crate::MirCodegenError;

/// Returns `true` when `function` is a defined `onda_process` function or one
/// of its `.full`/`.segmented` process-ABI helpers (plus `onda_process_*`
/// synthetic unit-test functions under `#[cfg(test)]`).
///
/// Explicitly excludes `onda_processor_init`, whose parameter ABI swaps
/// `params_ptr` (param 0) and `state_ptr` (param 1) relative to `onda_process`,
/// and excludes internal `onda_process.*` clones whose parameter list was
/// altered by LLVM IPO passes (e.g. dead-argument elimination).
pub(super) unsafe fn is_process_function(function: LLVMValueRef) -> bool {
    if LLVMIsDeclaration(function) != 0 {
        return false;
    }
    let name = super::settled_loop::fn_name(function);
    if name == "onda_process" {
        return true;
    }
    if name.starts_with("onda_process.") {
        return LLVMCountParams(function) == 12
            && (0..4).all(|i| {
                LLVMGetTypeKind(LLVMTypeOf(LLVMGetParam(function, i)))
                    == LLVMTypeKind::LLVMPointerTypeKind
            });
    }
    cfg!(test) && name.starts_with("onda_process_")
}

/// Safely reads fast-math flags from `v`, returning `0` whenever `v` is null or
/// not an `FPMathOperator` (preserving LLVM's `isa<FPMathOperator>` C-API
/// precondition on assertions-enabled builds).
pub(super) unsafe fn get_fast_math_flags(v: LLVMValueRef) -> u32 {
    if !v.is_null() && LLVMCanValueUseFastMathFlags(v) != 0 {
        LLVMGetFastMathFlags(v)
    } else {
        0
    }
}

/// Clone or rebuild `orig` at `builder` with operands remapped via `map`,
/// stripping all poison-generating flags (`nsw`/`nuw` on integer ops and
/// `trunc`, `exact` on divisions/shifts, `disjoint` on `or`, `nneg` on
/// `zext`/`uitofp`, `inbounds`/`nusw`/`nuw` on `gep`, and `nnan`/`ninf` on
/// `FPMathOperator` instructions).
///
/// Rebuilds FP instructions carrying `nnan` or `ninf` from scratch because
/// LLVM's `LLVMSetFastMathFlags` bitwise-ORs onto existing flags and cannot
/// clear bits in place on an `LLVMInstructionClone`d instruction; similarly
/// rebuilds `trunc`/`zext`/`uitofp` from scratch so `trunc nsw/nuw` and
/// `zext`/`uitofp nneg` are always cleared without relying on narrow C-API
/// setter preconditions.
pub(super) unsafe fn clone_speculative_inst_without_poison_flags(
    builder: LLVMBuilderRef,
    orig: LLVMValueRef,
    map: &HashMap<LLVMValueRef, LLVMValueRef>,
) -> LLVMValueRef {
    let op = LLVMGetInstructionOpcode(orig);
    let map_op = |idx: u32| -> LLVMValueRef {
        let v = LLVMGetOperand(orig, idx);
        map.get(&v).copied().unwrap_or(v)
    };
    match op {
        LLVMOpcode::LLVMTrunc => {
            return LLVMBuildTrunc(builder, map_op(0), LLVMTypeOf(orig), c"sp.trunc".as_ptr());
        }
        LLVMOpcode::LLVMZExt => {
            return LLVMBuildZExt(builder, map_op(0), LLVMTypeOf(orig), c"sp.zext".as_ptr());
        }
        LLVMOpcode::LLVMUIToFP => {
            return LLVMBuildUIToFP(builder, map_op(0), LLVMTypeOf(orig), c"sp.uitofp".as_ptr());
        }
        _ => {}
    }
    let fmf = get_fast_math_flags(orig);
    let poison_fmf = llvm_sys::LLVMFastMathNoNaNs | llvm_sys::LLVMFastMathNoInfs;
    if (fmf & poison_fmf) != 0 {
        let safe_fmf = fmf & !poison_fmf;
        let rebuilt = match op {
            LLVMOpcode::LLVMFAdd => Some(LLVMBuildFAdd(
                builder,
                map_op(0),
                map_op(1),
                c"sp.fadd".as_ptr(),
            )),
            LLVMOpcode::LLVMFSub => Some(LLVMBuildFSub(
                builder,
                map_op(0),
                map_op(1),
                c"sp.fsub".as_ptr(),
            )),
            LLVMOpcode::LLVMFMul => Some(LLVMBuildFMul(
                builder,
                map_op(0),
                map_op(1),
                c"sp.fmul".as_ptr(),
            )),
            LLVMOpcode::LLVMFDiv => Some(LLVMBuildFDiv(
                builder,
                map_op(0),
                map_op(1),
                c"sp.fdiv".as_ptr(),
            )),
            LLVMOpcode::LLVMFRem => Some(LLVMBuildFRem(
                builder,
                map_op(0),
                map_op(1),
                c"sp.frem".as_ptr(),
            )),
            LLVMOpcode::LLVMFNeg => Some(LLVMBuildFNeg(builder, map_op(0), c"sp.fneg".as_ptr())),
            LLVMOpcode::LLVMFCmp => Some(LLVMBuildFCmp(
                builder,
                LLVMGetFCmpPredicate(orig),
                map_op(0),
                map_op(1),
                c"sp.fcmp".as_ptr(),
            )),
            LLVMOpcode::LLVMSelect => Some(LLVMBuildSelect(
                builder,
                map_op(0),
                map_op(1),
                map_op(2),
                c"sp.sel".as_ptr(),
            )),
            LLVMOpcode::LLVMFPTrunc => Some(LLVMBuildFPTrunc(
                builder,
                map_op(0),
                LLVMTypeOf(orig),
                c"sp.fpt".as_ptr(),
            )),
            LLVMOpcode::LLVMFPExt => Some(LLVMBuildFPExt(
                builder,
                map_op(0),
                LLVMTypeOf(orig),
                c"sp.fpe".as_ptr(),
            )),
            LLVMOpcode::LLVMCall => {
                let fn_ty = LLVMGetCalledFunctionType(orig);
                let callee = LLVMGetCalledValue(orig);
                let n_args = LLVMGetNumArgOperands(orig) as u32;
                let mut args: Vec<LLVMValueRef> = (0..n_args).map(map_op).collect();
                Some(LLVMBuildCall2(
                    builder,
                    fn_ty,
                    callee,
                    args.as_mut_ptr(),
                    n_args,
                    c"sp.call".as_ptr(),
                ))
            }
            _ => None,
        };
        if let Some(fresh) = rebuilt {
            if safe_fmf != 0 && LLVMCanValueUseFastMathFlags(fresh) != 0 {
                LLVMSetFastMathFlags(fresh, safe_fmf);
            }
            return fresh;
        }
    }

    let cloned = LLVMInstructionClone(orig);
    let n_ops = LLVMGetNumOperands(cloned) as u32;
    let lim = if op == LLVMOpcode::LLVMCall {
        LLVMGetNumArgOperands(cloned) as u32
    } else {
        n_ops
    };
    for oi in 0..lim {
        let opnd = LLVMGetOperand(cloned, oi);
        if let Some(&mapped) = map.get(&opnd) {
            LLVMSetOperand(cloned, oi, mapped);
        }
    }
    match op {
        LLVMOpcode::LLVMAdd | LLVMOpcode::LLVMSub | LLVMOpcode::LLVMMul | LLVMOpcode::LLVMShl => {
            LLVMSetNSW(cloned, 0);
            LLVMSetNUW(cloned, 0);
        }
        LLVMOpcode::LLVMUDiv
        | LLVMOpcode::LLVMSDiv
        | LLVMOpcode::LLVMLShr
        | LLVMOpcode::LLVMAShr => {
            LLVMSetExact(cloned, 0);
        }
        LLVMOpcode::LLVMOr => {
            LLVMSetIsDisjoint(cloned, 0);
        }
        LLVMOpcode::LLVMGetElementPtr => {
            LLVMGEPSetNoWrapFlags(cloned, 0);
        }
        _ => {}
    }
    LLVMInsertIntoBuilder(builder, cloned);
    cloned
}

/// Returns `true` when `ty` is scalar `float` or `double`.
pub(super) unsafe fn is_scalar_fp_ty(ty: LLVMTypeRef) -> bool {
    matches!(
        LLVMGetTypeKind(ty),
        LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind
    )
}

/// Extract a signed `i64` constant integer value from `v`, if any.
pub(super) unsafe fn const_i64_val(v: LLVMValueRef) -> Option<i64> {
    if !LLVMIsAConstantInt(v).is_null() {
        Some(LLVMConstIntGetSExtValue(v))
    } else {
        None
    }
}

/// Extract an unsigned `u64` constant integer value from `v`, if any.
pub(super) unsafe fn const_u64_val(v: LLVMValueRef) -> Option<u64> {
    if !LLVMIsAConstantInt(v).is_null() {
        Some(LLVMConstIntGetZExtValue(v))
    } else {
        None
    }
}

/// Extract a finite scalar floating-point constant from `v`, if any.
pub(super) unsafe fn const_scalar_fp_val(v: LLVMValueRef) -> Option<f64> {
    if !LLVMIsAConstantFP(v).is_null() {
        let mut loses = 0;
        let c = LLVMConstRealGetDouble(v, &mut loses);
        return c.is_finite().then_some(c);
    }
    None
}

/// Returns `true` when `v` has exactly one LLVM IR use.
pub(super) unsafe fn has_single_use(v: LLVMValueRef) -> bool {
    let first = LLVMGetFirstUse(v);
    !first.is_null() && LLVMGetNextUse(first).is_null()
}

/// If `v` has exactly one LLVM IR use and that user is an instruction, return it.
pub(super) unsafe fn single_inst_user(v: LLVMValueRef) -> Option<LLVMValueRef> {
    let first = LLVMGetFirstUse(v);
    if first.is_null() || !LLVMGetNextUse(first).is_null() {
        return None;
    }
    let user = LLVMIsAInstruction(LLVMGetUser(first));
    (!user.is_null()).then_some(user)
}

/// Returns `true` if `inst` has any instruction user in a basic block other than `bb`.
pub(super) unsafe fn has_external_use_in_other_block(
    inst: LLVMValueRef,
    bb: LLVMBasicBlockRef,
) -> bool {
    let mut u = LLVMGetFirstUse(inst);
    while !u.is_null() {
        let user_inst = LLVMIsAInstruction(LLVMGetUser(u));
        if !user_inst.is_null() && LLVMGetInstructionParent(user_inst) != bb {
            return true;
        }
        u = LLVMGetNextUse(u);
    }
    false
}

/// Returns `true` if `inst` has any instruction user outside `body`.
pub(super) unsafe fn has_external_uses_outside_blocks(
    inst: LLVMValueRef,
    body: &HashSet<LLVMBasicBlockRef>,
) -> bool {
    let mut u = LLVMGetFirstUse(inst);
    while !u.is_null() {
        let user_inst = LLVMIsAInstruction(LLVMGetUser(u));
        if !user_inst.is_null() && !body.contains(&LLVMGetInstructionParent(user_inst)) {
            return true;
        }
        u = LLVMGetNextUse(u);
    }
    false
}

/// Returns `true` if `ty` is a scalable vector (`<vscale x N x T>`) or an
/// aggregate (array or struct) containing one.
///
/// LLVM's `LLVMTypeIsSized` returns `1` for scalable vectors, yet
/// `LLVMABISizeOfType` / `LLVMStoreSizeOfType` abort the process with
/// `LLVM ERROR: Invalid size request on a scalable vector.`.
pub(super) unsafe fn type_is_scalable(ty: LLVMTypeRef) -> bool {
    if ty.is_null() {
        return false;
    }
    match LLVMGetTypeKind(ty) {
        LLVMTypeKind::LLVMScalableVectorTypeKind => true,
        LLVMTypeKind::LLVMArrayTypeKind => type_is_scalable(LLVMGetElementType(ty)),
        LLVMTypeKind::LLVMStructTypeKind => {
            if LLVMIsOpaqueStruct(ty) != 0 {
                return false;
            }
            let n = LLVMCountStructElementTypes(ty);
            (0..n).any(|i| type_is_scalable(LLVMStructGetTypeAtIndex(ty, i)))
        }
        _ => false,
    }
}

/// ABI allocation byte size (also GEP element stride and array element pitch)
/// of a fixed-size LLVM type under `data_layout`.
///
/// Uses `LLVMABISizeOfType` so non-power-of-two vectors (`<3 x float>` = 16B),
/// non-byte-aligned integers (`i24` = 4B), pointers (4B on 32-bit, 8B on 64-bit),
/// and nested arrays match LLVM DataLayout stride semantics exactly. Returns
/// `None` for unsized or scalable-vector types.
pub(super) unsafe fn abi_byte_size(data_layout: LLVMTargetDataRef, ty: LLVMTypeRef) -> Option<u64> {
    if data_layout.is_null() || ty.is_null() || LLVMTypeIsSized(ty) == 0 || type_is_scalable(ty) {
        return None;
    }
    Some(LLVMABISizeOfType(data_layout, ty))
}

/// Exact number of bytes accessed in memory by a `load` or `store` of a
/// fixed-size `ty` under `data_layout` (`<3 x float>` = 12B, `i24` = 3B,
/// `ptr` = 4B/8B). Returns `None` for unsized or scalable-vector types.
pub(super) unsafe fn store_byte_size(
    data_layout: LLVMTargetDataRef,
    ty: LLVMTypeRef,
) -> Option<u64> {
    if data_layout.is_null() || ty.is_null() || LLVMTypeIsSized(ty) == 0 || type_is_scalable(ty) {
        return None;
    }
    Some(LLVMStoreSizeOfType(data_layout, ty))
}

/// Guaranteed power-of-two ABI alignment of a fixed-size `ty` under
/// `data_layout`. Returns `None` for unsized or scalable-vector types.
pub(super) unsafe fn abi_alignment(data_layout: LLVMTargetDataRef, ty: LLVMTypeRef) -> Option<u32> {
    if data_layout.is_null() || ty.is_null() || LLVMTypeIsSized(ty) == 0 || type_is_scalable(ty) {
        return None;
    }
    Some(LLVMABIAlignmentOfType(data_layout, ty).max(1))
}

/// Recover the owning module's `LLVMTargetDataRef` from a function parameter
/// (e.g. `state_param`), returning `null` if `param` is not a function argument.
pub(super) unsafe fn module_data_layout_from_param(param: LLVMValueRef) -> LLVMTargetDataRef {
    if param.is_null() || LLVMIsAArgument(param).is_null() {
        return std::ptr::null_mut();
    }
    let func = LLVMGetParamParent(param);
    if func.is_null() {
        return std::ptr::null_mut();
    }
    let module = LLVMGetGlobalParent(func);
    if module.is_null() {
        return std::ptr::null_mut();
    }
    LLVMGetModuleDataLayout(module)
}

/// Strip transparent pointer casts and `getelementptr` instructions to recover
/// the underlying base pointer.
pub(super) unsafe fn strip_casts_and_geps(mut ptr: LLVMValueRef) -> LLVMValueRef {
    for _ in 0..32 {
        if ptr.is_null() || LLVMIsAInstruction(ptr).is_null() {
            break;
        }
        match LLVMGetInstructionOpcode(ptr) {
            LLVMOpcode::LLVMGetElementPtr
            | LLVMOpcode::LLVMBitCast
            | LLVMOpcode::LLVMAddrSpaceCast => {
                ptr = LLVMGetOperand(ptr, 0);
            }
            _ => break,
        }
    }
    ptr
}

/// Resolve `ptr` as `(base, constant_byte_offset)` across chains of pointer
/// casts and single-index constant-offset `getelementptr` instructions.
pub(super) unsafe fn resolve_const_base_offset(
    data_layout: LLVMTargetDataRef,
    mut ptr: LLVMValueRef,
) -> Option<(LLVMValueRef, i64)> {
    let mut total_offset = 0i64;
    for _ in 0..32 {
        if ptr.is_null() || LLVMIsAInstruction(ptr).is_null() {
            return Some((ptr, total_offset));
        }
        match LLVMGetInstructionOpcode(ptr) {
            LLVMOpcode::LLVMBitCast | LLVMOpcode::LLVMAddrSpaceCast => {
                ptr = LLVMGetOperand(ptr, 0);
            }
            LLVMOpcode::LLVMGetElementPtr => {
                if LLVMGetNumOperands(ptr) != 2 {
                    return None;
                }
                let idx = LLVMGetOperand(ptr, 1);
                if LLVMIsAConstantInt(idx).is_null() {
                    return None;
                }
                let elem_bytes = i64::try_from(abi_byte_size(
                    data_layout,
                    LLVMGetGEPSourceElementType(ptr),
                )?)
                .ok()?;
                let step = LLVMConstIntGetSExtValue(idx).checked_mul(elem_bytes)?;
                total_offset = total_offset.checked_add(step)?;
                ptr = LLVMGetOperand(ptr, 0);
            }
            _ => return Some((ptr, total_offset)),
        }
    }
    None
}

/// If `ptr` is a dynamic-index GEP `getelementptr [N x T], ptr %base, i64 0, i64 %idx`
/// at a constant offset inside `state_param` whose index `%idx` is statically proven to
/// satisfy `0 <= idx < N`, return its exact byte interval `[lo, hi)` covering an access
/// of `access_bytes` bytes (without relying on LLVM `inbounds` sub-object assumptions).
pub(super) unsafe fn state_array_byte_range(
    ptr: LLVMValueRef,
    state_param: LLVMValueRef,
    access_bytes: i64,
) -> Option<(i64, i64)> {
    if access_bytes <= 0 {
        return None;
    }
    let gep = LLVMIsAInstruction(ptr);
    if gep.is_null()
        || LLVMGetInstructionOpcode(gep) != LLVMOpcode::LLVMGetElementPtr
        || LLVMGetNumOperands(gep) != 3
    {
        return None;
    }
    let idx0 = LLVMGetOperand(gep, 1);
    if LLVMIsAConstantInt(idx0).is_null() || LLVMConstIntGetSExtValue(idx0) != 0 {
        return None;
    }
    let base = LLVMGetOperand(gep, 0);
    let base_off = constant_state_offset(base, state_param)?;
    let src_ty = LLVMGetGEPSourceElementType(gep);
    if LLVMGetTypeKind(src_ty) != LLVMTypeKind::LLVMArrayTypeKind {
        return None;
    }
    let arr_len = LLVMGetArrayLength2(src_ty);
    if arr_len == 0 {
        return None;
    }
    let elem_ty = LLVMGetElementType(src_ty);
    let dl = module_data_layout_from_param(state_param);
    let elem_bytes = if !dl.is_null() {
        i64::try_from(abi_byte_size(dl, elem_ty)?).ok()?
    } else {
        scalar_or_vec_byte_size(elem_ty)?
    };
    if elem_bytes <= 0 {
        return None;
    }
    let idx = LLVMGetOperand(gep, 2);
    let idx_ty = LLVMTypeOf(idx);
    if LLVMGetTypeKind(idx_ty) != LLVMTypeKind::LLVMIntegerTypeKind {
        return None;
    }
    let idx_bits = LLVMGetIntTypeWidth(idx_ty);
    if idx_bits == 0 || idx_bits > 64 {
        return None;
    }
    // LLVM GEP sign-extends integer indices narrower than the pointer index
    // width (e.g. `i8 200` becomes `i64 -56`), and truncates indices wider than
    // the pointer width on 32-bit targets. Clamp the proven upper bound to the
    // non-negative signed range of both the index type and target pointer width.
    let mut effective_limit = arr_len.min(int_signed_positive_limit(idx_bits));
    if !dl.is_null() {
        let ptr_bits = LLVMPointerSize(dl).saturating_mul(8);
        if ptr_bits > 0 && ptr_bits <= 64 {
            effective_limit = effective_limit.min(int_signed_positive_limit(ptr_bits));
        }
    }
    let ctx = LLVMGetTypeContext(src_ty);
    let range_kind = LLVMGetMDKindIDInContext(ctx, c"range".as_ptr(), 5);
    let mut visiting = HashMap::new();
    if !index_proven_in_range(idx, effective_limit, range_kind, &mut visiting, 0) {
        return None;
    }
    let last_elem_off = i64::try_from(arr_len - 1).ok()?.checked_mul(elem_bytes)?;
    let end = base_off
        .checked_add(last_elem_off)?
        .checked_add(access_bytes.max(elem_bytes))?;
    Some((base_off, end))
}

unsafe fn int_signed_positive_limit(bits: u32) -> u64 {
    if bits <= 1 {
        1
    } else if bits >= 64 {
        1u64 << 63
    } else {
        1u64 << (bits - 1)
    }
}

unsafe fn load_range_md_proven_lt(load: LLVMValueRef, limit: u64, range_kind: u32) -> bool {
    let md = LLVMGetMetadata(load, range_kind);
    if md.is_null() {
        return false;
    }
    let n = LLVMGetMDNodeNumOperands(md);
    if n < 2 || !n.is_multiple_of(2) {
        return false;
    }
    let mut ops = vec![std::ptr::null_mut(); n as usize];
    LLVMGetMDNodeOperands(md, ops.as_mut_ptr());
    for &[lo, hi] in ops.as_chunks::<2>().0 {
        if LLVMIsAConstantInt(lo).is_null() || LLVMIsAConstantInt(hi).is_null() {
            return false;
        }
        let lo_u = LLVMConstIntGetZExtValue(lo);
        let hi_u = LLVMConstIntGetZExtValue(hi);
        // Require non-wrapping `[lo, hi)` strictly inside `[0, limit)`.
        if lo_u >= hi_u || hi_u > limit {
            return false;
        }
    }
    true
}

/// Returns `true` if `val` is statically proven to satisfy `0 <= u64(val) < limit`
/// as an unsigned integer (matching LLVM GEP index semantics when non-negative).
unsafe fn index_proven_in_range(
    val: LLVMValueRef,
    limit: u64,
    range_kind: u32,
    visiting: &mut HashMap<LLVMValueRef, u64>,
    depth: u32,
) -> bool {
    if limit == 0 || depth > 8 || val.is_null() {
        return false;
    }
    let ty = LLVMTypeOf(val);
    if LLVMGetTypeKind(ty) != LLVMTypeKind::LLVMIntegerTypeKind {
        return false;
    }
    let bits = LLVMGetIntTypeWidth(ty);
    if bits == 0 || bits > 64 {
        return false;
    }
    if !LLVMIsAConstantInt(val).is_null() {
        return LLVMConstIntGetZExtValue(val) < limit;
    }
    let inst = LLVMIsAInstruction(val);
    if inst.is_null() {
        return false;
    }
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMZExt => {
            let src = LLVMGetOperand(inst, 0);
            let src_ty = LLVMTypeOf(src);
            if LLVMGetTypeKind(src_ty) != LLVMTypeKind::LLVMIntegerTypeKind {
                return false;
            }
            let src_bits = LLVMGetIntTypeWidth(src_ty);
            if src_bits == 0 || src_bits > 64 {
                return false;
            }
            if src_bits < 64 && (1u64 << src_bits) <= limit {
                return true;
            }
            index_proven_in_range(src, limit, range_kind, visiting, depth + 1)
        }
        LLVMOpcode::LLVMSExt => {
            let src = LLVMGetOperand(inst, 0);
            let src_ty = LLVMTypeOf(src);
            if LLVMGetTypeKind(src_ty) != LLVMTypeKind::LLVMIntegerTypeKind {
                return false;
            }
            let src_bits = LLVMGetIntTypeWidth(src_ty);
            if src_bits == 0 || src_bits > 64 {
                return false;
            }
            let safe_limit = limit.min(int_signed_positive_limit(src_bits));
            index_proven_in_range(src, safe_limit, range_kind, visiting, depth + 1)
        }
        LLVMOpcode::LLVMAnd => {
            let a = LLVMGetOperand(inst, 0);
            let b = LLVMGetOperand(inst, 1);
            index_proven_in_range(a, limit, range_kind, visiting, depth + 1)
                || index_proven_in_range(b, limit, range_kind, visiting, depth + 1)
        }
        LLVMOpcode::LLVMURem => {
            let rhs = LLVMGetOperand(inst, 1);
            if !LLVMIsAConstantInt(rhs).is_null() {
                let d = LLVMConstIntGetZExtValue(rhs);
                d >= 1 && d <= limit
            } else {
                false
            }
        }
        LLVMOpcode::LLVMCall => {
            let callee = LLVMGetCalledValue(inst);
            if !callee.is_null()
                && super::settled_loop::fn_name(callee).starts_with("llvm.umin.")
                && LLVMGetNumArgOperands(inst) == 2
            {
                let a = LLVMGetOperand(inst, 0);
                let b = LLVMGetOperand(inst, 1);
                index_proven_in_range(a, limit, range_kind, visiting, depth + 1)
                    || index_proven_in_range(b, limit, range_kind, visiting, depth + 1)
            } else {
                false
            }
        }
        LLVMOpcode::LLVMLoad => load_range_md_proven_lt(inst, limit, range_kind),
        LLVMOpcode::LLVMSelect => {
            let cond = LLVMGetOperand(inst, 0);
            let t_val = LLVMGetOperand(inst, 1);
            let f_val = LLVMGetOperand(inst, 2);
            if index_proven_in_range(t_val, limit, range_kind, visiting, depth + 1)
                && index_proven_in_range(f_val, limit, range_kind, visiting, depth + 1)
            {
                return true;
            }
            select_icmp_proven_in_range(cond, t_val, f_val, limit, range_kind, visiting, depth + 1)
        }
        LLVMOpcode::LLVMPHI => {
            // A coinductive PHI cycle hit is sound only when the assumed upper
            // bound under which we entered `inst` implies the currently queried
            // bound (`0 <= phi < assumed_limit <= limit`). Rejecting stricter
            // recursive queries (`assumed_limit > limit`) prevents proving an
            // unsound bound via a tighter inner wrap check (e.g. `eq %t, 8`
            // inside an assumed `< 16` bound with `init = 10`).
            if let Some(&assumed_limit) = visiting.get(&inst) {
                return assumed_limit <= limit;
            }
            let n = LLVMCountIncoming(inst);
            if n == 0 {
                return false;
            }
            visiting.insert(inst, limit);
            let mut all_ok = true;
            for i in 0..n {
                let iv = LLVMGetIncomingValue(inst, i);
                if iv == inst || !index_proven_in_range(iv, limit, range_kind, visiting, depth + 1)
                {
                    all_ok = false;
                    break;
                }
            }
            visiting.remove(&inst);
            all_ok
        }
        _ => false,
    }
}

/// Checks `select(icmp pred lhs, C, t_val, f_val)` clamps and wrapping counters.
unsafe fn select_icmp_proven_in_range(
    cond: LLVMValueRef,
    t_val: LLVMValueRef,
    f_val: LLVMValueRef,
    limit: u64,
    range_kind: u32,
    visiting: &mut HashMap<LLVMValueRef, u64>,
    depth: u32,
) -> bool {
    let cmp = LLVMIsAInstruction(cond);
    if cmp.is_null() || LLVMGetInstructionOpcode(cmp) != LLVMOpcode::LLVMICmp {
        return false;
    }
    let lhs = LLVMGetOperand(cmp, 0);
    let rhs = LLVMGetOperand(cmp, 1);
    if LLVMIsAConstantInt(rhs).is_null() {
        return false;
    }
    let bits = LLVMGetIntTypeWidth(LLVMTypeOf(lhs));
    if bits == 0 || bits > 64 {
        return false;
    }
    let pred = LLVMGetICmpPredicate(cmp);
    let c_u = LLVMConstIntGetZExtValue(rhs);
    let c_s = LLVMConstIntGetSExtValue(rhs);
    match pred {
        LLVMIntPredicate::LLVMIntULT => {
            t_val == lhs
                && c_u <= limit
                && index_proven_in_range(f_val, limit, range_kind, visiting, depth + 1)
        }
        LLVMIntPredicate::LLVMIntULE => {
            t_val == lhs
                && c_u < limit
                && index_proven_in_range(f_val, limit, range_kind, visiting, depth + 1)
        }
        LLVMIntPredicate::LLVMIntUGE => {
            f_val == lhs
                && c_u <= limit
                && index_proven_in_range(t_val, limit, range_kind, visiting, depth + 1)
        }
        LLVMIntPredicate::LLVMIntUGT => {
            f_val == lhs
                && c_u < limit
                && index_proven_in_range(t_val, limit, range_kind, visiting, depth + 1)
        }
        LLVMIntPredicate::LLVMIntSGT => {
            f_val == lhs
                && c_s >= 0
                && (c_s as u64) < limit
                && index_proven_in_range(t_val, limit, range_kind, visiting, depth + 1)
                && is_proven_non_negative(lhs, limit, bits, range_kind, visiting, depth + 1)
        }
        LLVMIntPredicate::LLVMIntSGE => {
            f_val == lhs
                && c_s >= 1
                && (c_s as u64) <= limit
                && index_proven_in_range(t_val, limit, range_kind, visiting, depth + 1)
                && is_proven_non_negative(lhs, limit, bits, range_kind, visiting, depth + 1)
        }
        LLVMIntPredicate::LLVMIntSLT => {
            t_val == lhs
                && c_s >= 1
                && (c_s as u64) <= limit
                && index_proven_in_range(f_val, limit, range_kind, visiting, depth + 1)
                && is_proven_non_negative(lhs, limit, bits, range_kind, visiting, depth + 1)
        }
        LLVMIntPredicate::LLVMIntSLE => {
            t_val == lhs
                && c_s >= 0
                && (c_s as u64) < limit
                && index_proven_in_range(f_val, limit, range_kind, visiting, depth + 1)
                && is_proven_non_negative(lhs, limit, bits, range_kind, visiting, depth + 1)
        }
        LLVMIntPredicate::LLVMIntEQ => {
            f_val == lhs
                && c_u >= 1
                && c_u <= limit
                && index_proven_in_range(t_val, limit, range_kind, visiting, depth + 1)
                && is_unit_increment_of_in_range(lhs, c_u, bits, range_kind, visiting, depth + 1)
        }
        LLVMIntPredicate::LLVMIntNE => {
            t_val == lhs
                && c_u >= 1
                && c_u <= limit
                && index_proven_in_range(f_val, limit, range_kind, visiting, depth + 1)
                && is_unit_increment_of_in_range(lhs, c_u, bits, range_kind, visiting, depth + 1)
        }
    }
}

/// Proves `0 <= s_int(val)` (no negative value / signed overflow) for signed
/// upper-bound select patterns such as Onda's `range_wrap` (`add(idx, 1)`).
unsafe fn is_proven_non_negative(
    val: LLVMValueRef,
    limit: u64,
    bits: u32,
    range_kind: u32,
    visiting: &mut HashMap<LLVMValueRef, u64>,
    depth: u32,
) -> bool {
    let signed_pos = int_signed_positive_limit(bits);
    if index_proven_in_range(val, signed_pos, range_kind, visiting, depth + 1) {
        return true;
    }
    let inst = LLVMIsAInstruction(val);
    if inst.is_null() || LLVMGetInstructionOpcode(inst) != LLVMOpcode::LLVMAdd {
        return false;
    }
    let a = LLVMGetOperand(inst, 0);
    let b = LLVMGetOperand(inst, 1);
    let (base, k) = if !LLVMIsAConstantInt(b).is_null() {
        (a, LLVMConstIntGetZExtValue(b))
    } else if !LLVMIsAConstantInt(a).is_null() {
        (b, LLVMConstIntGetZExtValue(a))
    } else {
        return false;
    };
    let Some(max_sum) = limit.checked_add(k) else {
        return false;
    };
    max_sum <= signed_pos && index_proven_in_range(base, limit, range_kind, visiting, depth + 1)
}

/// Proves `val == base + 1` with `0 <= base < bound`, so `1 <= val <= bound`.
unsafe fn is_unit_increment_of_in_range(
    val: LLVMValueRef,
    bound: u64,
    bits: u32,
    range_kind: u32,
    visiting: &mut HashMap<LLVMValueRef, u64>,
    depth: u32,
) -> bool {
    if bits < 64 && bound >= (1u64 << bits) {
        return false;
    }
    let inst = LLVMIsAInstruction(val);
    if inst.is_null() || LLVMGetInstructionOpcode(inst) != LLVMOpcode::LLVMAdd {
        return false;
    }
    let a = LLVMGetOperand(inst, 0);
    let b = LLVMGetOperand(inst, 1);
    let base = if !LLVMIsAConstantInt(b).is_null() && LLVMConstIntGetZExtValue(b) == 1 {
        a
    } else if !LLVMIsAConstantInt(a).is_null() && LLVMConstIntGetZExtValue(a) == 1 {
        b
    } else {
        return false;
    };
    index_proven_in_range(base, bound, range_kind, visiting, depth + 1)
}

/// Safely erase a dead basic block and all of its instructions.
///
/// `LLVMDeleteBasicBlock` calls `BasicBlock::eraseFromParent()`, which destroys
/// instructions in reverse without first dropping internal references; cyclic
/// PHI/backedge uses inside `bb` trip `Value::~Value()` assertions in
/// assertions-enabled LLVM builds. Guarding `LLVMReplaceAllUsesWith` with
/// `!LLVMGetFirstUse(inst).is_null()` also avoids materializing an illegal
/// `UndefValue` of `void` type for stores/terminators.
pub(super) unsafe fn erase_basic_block_safely(bb: LLVMBasicBlockRef) {
    let mut inst = LLVMGetFirstInstruction(bb);
    while !inst.is_null() {
        let next = LLVMGetNextInstruction(inst);
        if !LLVMGetFirstUse(inst).is_null() {
            LLVMReplaceAllUsesWith(inst, LLVMGetUndef(LLVMTypeOf(inst)));
        }
        LLVMInstructionEraseFromParent(inst);
        inst = next;
    }
    LLVMDeleteBasicBlock(bb);
}

/// Attach fresh `llvm.access.group` + `llvm.loop` parallel-loop metadata to all
/// loads and stores in `bb` and to `latch_br` (if non-null).
pub(super) unsafe fn attach_parallel_loop_metadata(
    context: LLVMContextRef,
    bb: LLVMBasicBlockRef,
    latch_br: LLVMValueRef,
) -> Result<(), MirCodegenError> {
    let parallel = ParallelLoop::new(context)?;
    let access_kind = LLVMGetMDKindIDInContext(context, c"llvm.access.group".as_ptr(), 17);
    let loop_kind = LLVMGetMDKindIDInContext(context, c"llvm.loop".as_ptr(), 9);
    let access_val = LLVMMetadataAsValue(context, parallel.accesses);
    let loop_val = LLVMMetadataAsValue(context, parallel.id);
    let mut cur = LLVMGetFirstInstruction(bb);
    while !cur.is_null() {
        let op = LLVMGetInstructionOpcode(cur);
        if op == LLVMOpcode::LLVMLoad || op == LLVMOpcode::LLVMStore {
            LLVMSetMetadata(cur, access_kind, access_val);
        }
        cur = LLVMGetNextInstruction(cur);
    }
    if !latch_br.is_null() {
        LLVMSetMetadata(latch_br, loop_kind, loop_val);
    }
    Ok(())
}

/// Emit `@llvm.lifetime.start.p0(i64 bytes, ptr alloca)` or
/// `@llvm.lifetime.end.p0(i64 bytes, ptr alloca)` at the current builder
/// position so LLVM's `StackColoring` can merge non-overlapping scratch slots
/// across stages/loops and `ShrinkWrap` can skip stack allocation on cold exits.
pub(super) unsafe fn emit_lifetime_marker(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    b: LLVMBuilderRef,
    alloca: LLVMValueRef,
    bytes: u64,
    is_start: bool,
) {
    if bytes == 0 {
        return;
    }
    let name = if is_start {
        "llvm.lifetime.start"
    } else {
        "llvm.lifetime.end"
    };
    let id = LLVMLookupIntrinsicID(name.as_ptr().cast(), name.len());
    if id == 0 {
        return;
    }
    let ptr_ty = LLVMPointerTypeInContext(context, 0);
    let mut param_tys = [ptr_ty];
    let decl = LLVMGetIntrinsicDeclaration(module, id, param_tys.as_mut_ptr(), 1);
    let fn_ty = LLVMIntrinsicGetType(context, id, param_tys.as_mut_ptr(), 1);
    let i64_ty = LLVMInt64TypeInContext(context);
    let mut args = [LLVMConstInt(i64_ty, bytes, 0), alloca];
    LLVMBuildCall2(b, fn_ty, decl, args.as_mut_ptr(), 2, c"".as_ptr());
}

/// Run an LLVM NewPM function pass pipeline with default pass-builder options.
pub(super) unsafe fn run_function_passes(
    func: LLVMValueRef,
    pipeline: &CStr,
    target_machine: LLVMTargetMachineRef,
    error_context: &str,
) -> Result<(), MirCodegenError> {
    let options = LLVMCreatePassBuilderOptions();
    let error = LLVMRunPassesOnFunction(func, pipeline.as_ptr(), target_machine, options);
    LLVMDisposePassBuilderOptions(options);
    if !error.is_null() {
        return Err(codegen_diagnostic(
            super::super::jit_utils::llvm_error_to_diag(error_context, error),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyFunction};
    use llvm_sys::LLVMIntPredicate;

    #[test]
    fn erase_basic_block_safely_tears_down_cyclic_loop_with_void_insts() {
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"erase_bb_test".as_ptr(), ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let void_ty = LLVMVoidTypeInContext(ctx);
            let mut params = [ptr_ty, i32_ty];
            let fn_ty = LLVMFunctionType(void_ty, params.as_mut_ptr(), 2, 0);
            let func = LLVMAddFunction(module, c"test_fn".as_ptr(), fn_ty);

            let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
            let dead_loop = LLVMAppendBasicBlockInContext(ctx, func, c"dead.loop".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            // `entry` bypasses `dead_loop` directly to `exit`.
            LLVMPositionBuilderAtEnd(b, entry);
            LLVMBuildBr(b, exit);

            // `dead_loop` contains a self-referencing PHI cycle and `void` instructions (`store`, `br`).
            LLVMPositionBuilderAtEnd(b, dead_loop);
            let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
            let mut idxs = [iv];
            let p = LLVMBuildInBoundsGEP2(
                b,
                i32_ty,
                LLVMGetParam(func, 0),
                idxs.as_mut_ptr(),
                1,
                c"p".as_ptr(),
            );
            LLVMBuildStore(b, iv, p);
            let next = LLVMBuildAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"next".as_ptr());
            let mut vals = [LLVMConstInt(i32_ty, 0, 0), next];
            let mut bbs = [entry, dead_loop];
            LLVMAddIncoming(iv, vals.as_mut_ptr(), bbs.as_mut_ptr(), 2);
            let cmp = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntEQ,
                next,
                LLVMGetParam(func, 1),
                c"cmp".as_ptr(),
            );
            LLVMBuildCondBr(b, cmp, exit, dead_loop);

            LLVMPositionBuilderAtEnd(b, exit);
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            erase_basic_block_safely(dead_loop);

            assert_eq!(LLVMCountBasicBlocks(func), 2);
            assert_eq!(
                LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn is_process_function_accepts_process_clones_and_rejects_init() {
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"proc_filter_test".as_ptr(), ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let mut full_args = [
                ptr_ty, ptr_ty, ptr_ty, ptr_ty, i32_ty, i32_ty, i32_ty, ptr_ty, ptr_ty, ptr_ty,
                ptr_ty, ptr_ty,
            ];
            let full_ty = LLVMFunctionType(i32_ty, full_args.as_mut_ptr(), 12, 0);
            let mut short_args = [ptr_ty, ptr_ty];
            let short_ty = LLVMFunctionType(i32_ty, short_args.as_mut_ptr(), 2, 0);

            let add_defined = |name: &CStr, ty: LLVMTypeRef| {
                let f = LLVMAddFunction(module, name.as_ptr(), ty);
                let bb = LLVMAppendBasicBlockInContext(ctx, f, c"entry".as_ptr());
                let b = LLVMCreateBuilderInContext(ctx);
                LLVMPositionBuilderAtEnd(b, bb);
                LLVMBuildRet(b, LLVMConstInt(i32_ty, 0, 0));
                LLVMDisposeBuilder(b);
                f
            };

            let proc_decl = LLVMAddFunction(module, c"onda_process".as_ptr(), full_ty);
            assert!(
                !is_process_function(proc_decl),
                "declaration must not match"
            );
            let proc_bb = LLVMAppendBasicBlockInContext(ctx, proc_decl, c"entry".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);
            LLVMPositionBuilderAtEnd(b, proc_bb);
            LLVMBuildRet(b, LLVMConstInt(i32_ty, 0, 0));
            LLVMDisposeBuilder(b);
            assert!(is_process_function(proc_decl));

            let proc_full = add_defined(c"onda_process.full", full_ty);
            let proc_seg = add_defined(c"onda_process.segmented", full_ty);
            let proc_seg_short = add_defined(c"onda_process.segmented.dae", short_ty);
            let proc_test = add_defined(c"onda_process_unit_test", short_ty);
            let init_fn = add_defined(c"onda_processor_init", full_ty);
            let user_fn = add_defined(c"__onda_mir_fn_0", short_ty);

            assert!(is_process_function(proc_full));
            assert!(is_process_function(proc_seg));
            assert!(
                !is_process_function(proc_seg_short),
                "internal clone with altered parameter count must not match"
            );
            assert!(is_process_function(proc_test));
            assert!(
                !is_process_function(init_fn),
                "onda_processor_init must never match process-ABI passes"
            );
            assert!(!is_process_function(user_fn));

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn value_byte_size_and_offset_respect_32bit_and_64bit_pointer_widths() {
        use llvm_sys::target::{LLVMCreateTargetData, LLVMDisposeTargetData};

        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"ptr_width_test".as_ptr(), ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let i24_ty = LLVMIntTypeInContext(ctx, 24);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let v3f32_ty = LLVMVectorType(f32_ty, 3);
            let mut params = [ptr_ty];
            let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), params.as_mut_ptr(), 1, 0);
            let func = LLVMAddFunction(module, c"test_gep".as_ptr(), fn_ty);
            let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);
            LLVMPositionBuilderAtEnd(b, entry);
            let base = LLVMGetParam(func, 0);
            let mut idx3 = [LLVMConstInt(i32_ty, 3, 0)];
            let gep = LLVMBuildGEP2(b, ptr_ty, base, idx3.as_mut_ptr(), 1, c"p3".as_ptr());
            let mut idx1 = [LLVMConstInt(i32_ty, 1, 0)];
            let v3_gep = LLVMBuildGEP2(b, v3f32_ty, base, idx1.as_mut_ptr(), 1, c"v3".as_ptr());
            let i24_gep = LLVMBuildGEP2(b, i24_ty, base, idx1.as_mut_ptr(), 1, c"i24".as_ptr());
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            let td32 = LLVMCreateTargetData(c"e-m:e-p:32:32-i64:64-n32:64-S128".as_ptr());
            assert_eq!(abi_byte_size(td32, ptr_ty), Some(4));
            assert_eq!(store_byte_size(td32, ptr_ty), Some(4));
            assert_eq!(resolve_const_base_offset(td32, gep), Some((base, 12)));
            assert_eq!(store_byte_size(td32, v3f32_ty), Some(12));
            assert_eq!(abi_byte_size(td32, v3f32_ty), Some(16));
            assert_eq!(resolve_const_base_offset(td32, v3_gep), Some((base, 16)));
            assert_eq!(store_byte_size(td32, i24_ty), Some(3));
            assert_eq!(abi_byte_size(td32, i24_ty), Some(4));
            assert_eq!(resolve_const_base_offset(td32, i24_gep), Some((base, 4)));
            LLVMDisposeTargetData(td32);

            let td64 = LLVMCreateTargetData(
                c"e-m:e-p270:32:32-p271:32:32-p272:64:64-i64:64-f80:128-n8:16:32:64-S128".as_ptr(),
            );
            assert_eq!(abi_byte_size(td64, ptr_ty), Some(8));
            assert_eq!(store_byte_size(td64, ptr_ty), Some(8));
            assert_eq!(resolve_const_base_offset(td64, gep), Some((base, 24)));
            assert_eq!(resolve_const_base_offset(td64, v3_gep), Some((base, 16)));
            assert_eq!(resolve_const_base_offset(td64, i24_gep), Some((base, 4)));
            LLVMDisposeTargetData(td64);

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn state_array_byte_range_requires_proven_index_bound_and_accounts_for_access_width() {
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"arr_range_test".as_ptr(), ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let i8_ty = LLVMInt8TypeInContext(ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let i64_ty = LLVMInt64TypeInContext(ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let arr_ty = LLVMArrayType2(f32_ty, 8);
            let mut params = [ptr_ty, i64_ty];
            let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), params.as_mut_ptr(), 2, 0);
            let func = LLVMAddFunction(module, c"test_arr_range".as_ptr(), fn_ty);
            let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
            let loop_bb = LLVMAppendBasicBlockInContext(ctx, func, c"loop".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let state_p = LLVMGetParam(func, 0);
            let dyn_idx = LLVMGetParam(func, 1);

            LLVMPositionBuilderAtEnd(b, entry);
            let mut off64 = [LLVMConstInt(i64_ty, 64, 0)];
            let arr_base =
                LLVMBuildInBoundsGEP2(b, i8_ty, state_p, off64.as_mut_ptr(), 1, c"base".as_ptr());
            let zero64 = LLVMConstInt(i64_ty, 0, 0);

            // 1. Unbounded `inbounds` dynamic GEP must be rejected (LLVM LangRef `inbounds`
            //    is allocation-level, not sub-object array-level).
            let mut unb_idx = [zero64, dyn_idx];
            let unb_gep = LLVMBuildInBoundsGEP2(
                b,
                arr_ty,
                arr_base,
                unb_idx.as_mut_ptr(),
                2,
                c"unb".as_ptr(),
            );
            assert_eq!(state_array_byte_range(unb_gep, state_p, 4), None);

            // 2. Masked index in `[0, 8)` returns exact `[64, 96)` for 4-byte access,
            //    and expands to `[64, 108)` for a 16-byte vector access.
            let masked_ok = LLVMBuildAnd(b, dyn_idx, LLVMConstInt(i64_ty, 7, 0), c"m_ok".as_ptr());
            let mut ok_idx = [zero64, masked_ok];
            let ok_gep =
                LLVMBuildInBoundsGEP2(b, arr_ty, arr_base, ok_idx.as_mut_ptr(), 2, c"ok".as_ptr());
            assert_eq!(state_array_byte_range(ok_gep, state_p, 4), Some((64, 96)));
            assert_eq!(state_array_byte_range(ok_gep, state_p, 16), Some((64, 108)));

            // 3. Shifted index `(dyn_idx & 7) + 1` (could reach 8) or mask `15` must be rejected.
            let shifted = LLVMBuildAdd(b, masked_ok, LLVMConstInt(i64_ty, 1, 0), c"shift".as_ptr());
            let mut sh_idx = [zero64, shifted];
            let sh_gep =
                LLVMBuildInBoundsGEP2(b, arr_ty, arr_base, sh_idx.as_mut_ptr(), 2, c"sh".as_ptr());
            assert_eq!(state_array_byte_range(sh_gep, state_p, 4), None);

            let masked_oob =
                LLVMBuildAnd(b, dyn_idx, LLVMConstInt(i64_ty, 15, 0), c"m_oob".as_ptr());
            let mut oob_idx = [zero64, masked_oob];
            let oob_gep = LLVMBuildInBoundsGEP2(
                b,
                arr_ty,
                arr_base,
                oob_idx.as_mut_ptr(),
                2,
                c"oob".as_ptr(),
            );
            assert_eq!(state_array_byte_range(oob_gep, state_p, 4), None);

            // 4. `!range [0, 8)` loaded init + inductive `range_wrap` counter PHI is proven in `[0, 8)`.
            let range_kind = LLVMGetMDKindIDInContext(ctx, c"range".as_ptr(), 5);
            let init_ld = LLVMBuildLoad2(b, i32_ty, state_p, c"init_idx".as_ptr());
            let mut r_ops = [
                LLVMValueAsMetadata(LLVMConstInt(i32_ty, 0, 0)),
                LLVMValueAsMetadata(LLVMConstInt(i32_ty, 8, 0)),
            ];
            let r_md = LLVMMDNodeInContext2(ctx, r_ops.as_mut_ptr(), r_ops.len());
            LLVMSetMetadata(init_ld, range_kind, LLVMMetadataAsValue(ctx, r_md));
            LLVMBuildBr(b, loop_bb);

            LLVMPositionBuilderAtEnd(b, loop_bb);
            let idx_phi = LLVMBuildPhi(b, i32_ty, c"widx".as_ptr());
            let idx_zext = LLVMBuildZExt(b, idx_phi, i64_ty, c"widx64".as_ptr());
            let mut wrap_idx = [zero64, idx_zext];
            let wrap_gep = LLVMBuildInBoundsGEP2(
                b,
                arr_ty,
                arr_base,
                wrap_idx.as_mut_ptr(),
                2,
                c"wgep".as_ptr(),
            );
            let next = LLVMBuildAdd(b, idx_phi, LLVMConstInt(i32_ty, 1, 0), c"next".as_ptr());
            let over = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntSGT,
                next,
                LLVMConstInt(i32_ty, 7, 0),
                c"over".as_ptr(),
            );
            let wrapped = LLVMBuildSelect(
                b,
                over,
                LLVMConstInt(i32_ty, 0, 0),
                next,
                c"wrapped".as_ptr(),
            );
            let mut phi_v = [init_ld, wrapped];
            let mut phi_b = [entry, loop_bb];
            LLVMAddIncoming(idx_phi, phi_v.as_mut_ptr(), phi_b.as_mut_ptr(), 2);
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            assert_eq!(state_array_byte_range(wrap_gep, state_p, 4), Some((64, 96)));

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn state_array_byte_range_rejects_tightened_phi_cycle_and_narrow_signed_gep_index() {
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"arr_soundness_test".as_ptr(), ctx);
            LLVMSetDataLayout(module, c"e-m:e-p:64:64-i64:64-n8:16:32:64-S128".as_ptr());
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let i1_ty = LLVMInt1TypeInContext(ctx);
            let i8_ty = LLVMInt8TypeInContext(ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let i64_ty = LLVMInt64TypeInContext(ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let arr16_ty = LLVMArrayType2(f32_ty, 16);
            let arr256_ty = LLVMArrayType2(f32_ty, 256);
            let arr2_ty = LLVMArrayType2(f32_ty, 2);
            let mut params = [ptr_ty];
            let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), params.as_mut_ptr(), 1, 0);
            let func = LLVMAddFunction(module, c"test_arr_sound".as_ptr(), fn_ty);
            let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
            let loop_bb = LLVMAppendBasicBlockInContext(ctx, func, c"loop".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let state_p = LLVMGetParam(func, 0);
            let zero64 = LLVMConstInt(i64_ty, 0, 0);

            LLVMPositionBuilderAtEnd(b, entry);
            let mut off64 = [LLVMConstInt(i64_ty, 64, 0)];
            let arr_base =
                LLVMBuildInBoundsGEP2(b, i8_ty, state_p, off64.as_mut_ptr(), 1, c"base".as_ptr());

            // 1. Narrow signed GEP indices: `i8 200` sign-extends to `-56` (must reject),
            //    `i1 true` sign-extends to `-1` (must reject), while `i8 100` is non-negative (`[64, 1088)`).
            let mut i8_neg_idx = [zero64, LLVMConstInt(i8_ty, 200, 0)];
            let i8_neg_gep = LLVMBuildInBoundsGEP2(
                b,
                arr256_ty,
                arr_base,
                i8_neg_idx.as_mut_ptr(),
                2,
                c"i8neg".as_ptr(),
            );
            assert_eq!(state_array_byte_range(i8_neg_gep, state_p, 4), None);

            let mut i1_neg_idx = [zero64, LLVMConstInt(i1_ty, 1, 0)];
            let i1_neg_gep = LLVMBuildInBoundsGEP2(
                b,
                arr2_ty,
                arr_base,
                i1_neg_idx.as_mut_ptr(),
                2,
                c"i1neg".as_ptr(),
            );
            assert_eq!(state_array_byte_range(i1_neg_gep, state_p, 4), None);

            let mut i8_pos_idx = [zero64, LLVMConstInt(i8_ty, 100, 0)];
            let i8_pos_gep = LLVMBuildInBoundsGEP2(
                b,
                arr256_ty,
                arr_base,
                i8_pos_idx.as_mut_ptr(),
                2,
                c"i8pos".as_ptr(),
            );
            assert_eq!(
                state_array_byte_range(i8_pos_gep, state_p, 4),
                Some((64, 1088))
            );
            LLVMBuildBr(b, loop_bb);

            // 2. Unsound tightened PHI cycle counterexample:
            //    `phi = [10, entry], [select(icmp eq (phi + 1), 8, 0, phi + 1), loop]`
            //    indexing `[16 x float]`. At runtime `phi` counts 10, 11, ..., 16, 17, ...
            //    and MUST NOT be proven in `[0, 16)`.
            LLVMPositionBuilderAtEnd(b, loop_bb);
            let bad_phi = LLVMBuildPhi(b, i32_ty, c"bad_phi".as_ptr());
            let mut bad_idx = [zero64, bad_phi];
            let bad_gep = LLVMBuildInBoundsGEP2(
                b,
                arr16_ty,
                arr_base,
                bad_idx.as_mut_ptr(),
                2,
                c"badgep".as_ptr(),
            );
            let t = LLVMBuildAdd(b, bad_phi, LLVMConstInt(i32_ty, 1, 0), c"t".as_ptr());
            let cmp = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntEQ,
                t,
                LLVMConstInt(i32_ty, 8, 0),
                c"eq8".as_ptr(),
            );
            let next = LLVMBuildSelect(b, cmp, LLVMConstInt(i32_ty, 0, 0), t, c"nxt".as_ptr());
            let mut phi_v = [LLVMConstInt(i32_ty, 10, 0), next];
            let mut phi_b = [entry, loop_bb];
            LLVMAddIncoming(bad_phi, phi_v.as_mut_ptr(), phi_b.as_mut_ptr(), 2);
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            assert_eq!(
                state_array_byte_range(bad_gep, state_p, 4),
                None,
                "PHI cycle with tighter inner wrap check (eq 8 < assumed 16) must be rejected"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn clone_speculative_inst_without_poison_flags_strips_all_llvm21_poison_flags() {
        use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyFunction};
        use llvm_sys::ir_reader::LLVMParseIRInContext;

        let ir = "\
define void @f(i32 %a, i32 %b, i64 %c, ptr %p, float %x, float %y, i1 %cond) {
src:
  %v_add = add nsw nuw i32 %a, %b
  %v_sub = sub nsw nuw i32 %a, %b
  %v_mul = mul nsw nuw i32 %a, %b
  %v_shl = shl nsw nuw i32 %a, 2
  %v_lshr = lshr exact i32 %a, 1
  %v_ashr = ashr exact i32 %a, 1
  %v_udiv = udiv exact i32 %a, 3
  %v_sdiv = sdiv exact i32 %a, 3
  %v_or = or disjoint i32 %a, %b
  %v_zext = zext nneg i32 %a to i64
  %v_uitofp = uitofp nneg i32 %a to float
  %v_trunc = trunc nsw nuw i64 %c to i32
  %v_gep = getelementptr inbounds nuw float, ptr %p, i64 %c
  %v_fadd = fadd nnan ninf reassoc float %x, %y
  %v_sel = select nnan ninf reassoc i1 %cond, float %x, float %y
  br label %dst
dst:
  ret void
}
";
        unsafe {
            let ctx = LLVMContextCreate();
            let mem = LLVMCreateMemoryBufferWithMemoryRangeCopy(
                ir.as_ptr().cast(),
                ir.len(),
                c"poison_flags.ll".as_ptr(),
            );
            let mut module: LLVMModuleRef = std::ptr::null_mut();
            let mut err_msg: *mut std::ffi::c_char = std::ptr::null_mut();
            let rc = LLVMParseIRInContext(ctx, mem, &mut module, &mut err_msg);
            assert_eq!(
                rc,
                0,
                "failed to parse test IR: {}",
                if err_msg.is_null() {
                    String::new()
                } else {
                    let s = CStr::from_ptr(err_msg).to_string_lossy().into_owned();
                    LLVMDisposeMessage(err_msg);
                    s
                }
            );

            let func = LLVMGetNamedFunction(module, c"f".as_ptr());
            assert!(!func.is_null());
            let src_bb = LLVMGetFirstBasicBlock(func);
            let dst_bb = LLVMGetNextBasicBlock(src_bb);
            let dst_ret = LLVMGetBasicBlockTerminator(dst_bb);

            let b = LLVMCreateBuilderInContext(ctx);
            LLVMPositionBuilderBefore(b, dst_ret);
            let map: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();

            let mut cloned_ir_lines = Vec::new();
            let mut cur = LLVMGetFirstInstruction(src_bb);
            let mut saw_fp_reassoc = 0usize;
            while !cur.is_null() && cur != LLVMGetBasicBlockTerminator(src_bb) {
                let op = LLVMGetInstructionOpcode(cur);
                if matches!(op, LLVMOpcode::LLVMFAdd | LLVMOpcode::LLVMSelect) {
                    assert_ne!(
                        get_fast_math_flags(cur) & llvm_sys::LLVMFastMathAllowReassoc,
                        0
                    );
                } else {
                    assert_eq!(
                        get_fast_math_flags(cur),
                        0,
                        "non-FPMathOperator must return 0 from get_fast_math_flags"
                    );
                }

                let cloned = clone_speculative_inst_without_poison_flags(b, cur, &map);
                let s_ptr = LLVMPrintValueToString(cloned);
                let s = CStr::from_ptr(s_ptr).to_string_lossy().into_owned();
                LLVMDisposeMessage(s_ptr);
                for forbidden in [
                    " nsw",
                    " nuw",
                    " exact",
                    " disjoint",
                    " nneg",
                    " inbounds",
                    " nnan",
                    " ninf",
                ] {
                    assert!(
                        !s.contains(forbidden),
                        "cloned speculative instruction retained poison flag `{forbidden}`: {s}"
                    );
                }
                if matches!(op, LLVMOpcode::LLVMFAdd | LLVMOpcode::LLVMSelect) {
                    assert!(
                        s.contains("reassoc"),
                        "cloned FP instruction should preserve non-poison `reassoc` flag: {s}"
                    );
                    saw_fp_reassoc += 1;
                }
                cloned_ir_lines.push(s);
                cur = LLVMGetNextInstruction(cur);
            }
            LLVMDisposeBuilder(b);

            assert_eq!(cloned_ir_lines.len(), 15);
            assert_eq!(saw_fp_reassoc, 2);
            assert_eq!(
                LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0,
                "cloned instructions must verify cleanly"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn scalable_vector_types_report_none_for_fixed_layout_queries() {
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"scalable_layout".as_ptr(), ctx);
            let dl = LLVMGetModuleDataLayout(module);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let fixed_v4 = LLVMVectorType(f32_ty, 4);
            let scalable_v4 = LLVMScalableVectorType(f32_ty, 4);
            let mut scalable_struct_elems = [scalable_v4, scalable_v4];
            let scalable_struct = LLVMStructTypeInContext(
                ctx,
                scalable_struct_elems.as_mut_ptr(),
                scalable_struct_elems.len() as u32,
                0,
            );
            let mut fixed_struct_elems = [f32_ty, fixed_v4];
            let fixed_struct = LLVMStructTypeInContext(
                ctx,
                fixed_struct_elems.as_mut_ptr(),
                fixed_struct_elems.len() as u32,
                0,
            );

            assert!(!type_is_scalable(f32_ty));
            assert!(!type_is_scalable(fixed_v4));
            assert!(!type_is_scalable(fixed_struct));
            assert!(type_is_scalable(scalable_v4));
            assert!(type_is_scalable(scalable_struct));

            assert_eq!(abi_byte_size(dl, fixed_v4), Some(16));
            assert_eq!(store_byte_size(dl, fixed_v4), Some(16));
            assert!(abi_alignment(dl, fixed_v4).is_some());
            assert!(abi_byte_size(dl, fixed_struct).is_some());

            // `LLVMTypeIsSized` returns 1 for scalable vectors, yet querying
            // fixed byte sizes directly aborts inside LLVM.
            assert_eq!(LLVMTypeIsSized(scalable_v4), 1);
            assert_eq!(abi_byte_size(dl, scalable_v4), None);
            assert_eq!(store_byte_size(dl, scalable_v4), None);
            assert_eq!(abi_alignment(dl, scalable_v4), None);
            assert_eq!(abi_byte_size(dl, scalable_struct), None);
            assert_eq!(store_byte_size(dl, scalable_struct), None);
            assert_eq!(abi_alignment(dl, scalable_struct), None);

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }
}
