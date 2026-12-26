//! Shared low-level LLVM C-API helpers used across `mir_native` IR passes.

use std::collections::HashSet;
use std::ffi::CStr;

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target_machine::LLVMTargetMachineRef;
use llvm_sys::transforms::pass_builder::*;
use llvm_sys::{LLVMOpcode, LLVMTypeKind};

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

/// Byte size of a scalar, vector, or nested fixed-size array LLVM type.
pub(super) unsafe fn array_type_byte_size(ty: LLVMTypeRef) -> Option<i64> {
    match LLVMGetTypeKind(ty) {
        LLVMTypeKind::LLVMArrayTypeKind => {
            let elem = LLVMGetElementType(ty);
            let len = i64::try_from(LLVMGetArrayLength2(ty)).ok()?;
            let elem_sz = array_type_byte_size(elem)?;
            elem_sz.checked_mul(len)
        }
        _ => scalar_or_vec_byte_size(ty),
    }
}

/// If `ptr` is an `inbounds` dynamic-index GEP into a fixed-size array field
/// `[N x T]` at a constant offset inside `state_param`, return its proven byte
/// interval `[lo, hi)`.
pub(super) unsafe fn state_array_byte_range(
    ptr: LLVMValueRef,
    state_param: LLVMValueRef,
) -> Option<(i64, i64)> {
    let gep = LLVMIsAInstruction(ptr);
    if gep.is_null()
        || LLVMGetInstructionOpcode(gep) != LLVMOpcode::LLVMGetElementPtr
        || LLVMIsInBounds(gep) == 0
        || LLVMGetNumOperands(gep) < 3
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
    let byte_len = array_type_byte_size(src_ty)?;
    Some((base_off, base_off.checked_add(byte_len)?))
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
}
