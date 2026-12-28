use super::*;
use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyFunction};
use llvm_sys::LLVMIntPredicate;

#[test]
fn version_settled_loop_shared_prepeeled_error_sum_verifies_without_uaf() {
    // Regression: under `--fast-math`, `repair_prepeeled_error_reassoc`
    // replaces and erases a preheader reassociated error sum `outer`
    // (`(e - x) + xp`). If sibling header PHIs (either other candidates or
    // non-candidate PHIs) also take `outer` as their preheader incoming
    // value, `version_settled_loop` must run preheader repair before
    // snapshotting `phi_init`/`phi_back`/`step_map` so no freed
    // `LLVMValueRef` is ever reused.
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"settled_reassoc_uaf".as_ptr(), ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let i8_ty = LLVMInt8TypeInContext(ctx);
        let i32_ty = LLVMInt32TypeInContext(ctx);
        let i64_ty = LLVMInt64TypeInContext(ctx);
        let void_ty = LLVMVoidTypeInContext(ctx);

        let mut params = [ptr_ty, ptr_ty, ptr_ty, f32_ty, i32_ty];
        let fn_ty = LLVMFunctionType(void_ty, params.as_mut_ptr(), 5, 0);
        let func = LLVMAddFunction(module, c"onda_process_reassoc_uaf".as_ptr(), fn_ty);

        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let state_p = LLVMGetParam(func, 0);
        let in_p = LLVMGetParam(func, 1);
        let out_p = LLVMGetParam(func, 2);
        let x_inv = LLVMGetParam(func, 3);
        let n_val = LLVMGetParam(func, 4);

        // Preheader: load `e` at offset 0 and `xp` at offset 4, then build
        // reassociated `outer = (e - x_inv) + xp` and `e_init = outer * 0.5`.
        LLVMPositionBuilderAtEnd(b, pre);
        let mut off0 = [LLVMConstInt(i64_ty, 0, 0)];
        let e_ptr =
            LLVMBuildInBoundsGEP2(b, i8_ty, state_p, off0.as_mut_ptr(), 1, c"e.ptr".as_ptr());
        let mut off4 = [LLVMConstInt(i64_ty, 4, 0)];
        let xp_ptr =
            LLVMBuildInBoundsGEP2(b, i8_ty, state_p, off4.as_mut_ptr(), 1, c"xp.ptr".as_ptr());
        let e0 = LLVMBuildLoad2(b, f32_ty, e_ptr, c"e0".as_ptr());
        let xp0 = LLVMBuildLoad2(b, f32_ty, xp_ptr, c"xp0".as_ptr());

        let inner = LLVMBuildFSub(b, e0, x_inv, c"inner".as_ptr());
        LLVMSetFastMathFlags(inner, llvm_sys::LLVMFastMathAllowReassoc);
        let outer = LLVMBuildFAdd(b, inner, xp0, c"outer".as_ptr());
        LLVMSetFastMathFlags(outer, llvm_sys::LLVMFastMathAllowReassoc);
        let half = LLVMConstReal(f32_ty, 0.5);
        let e_init = LLVMBuildFMul(b, outer, half, c"e.init".as_ptr());
        LLVMSetFastMathFlags(e_init, llvm_sys::LLVMFastMathAllowReassoc);
        LLVMBuildBr(b, body);

        // Loop body with:
        // - `e_phi`: error-decay candidate initialized from `e_init = outer * 0.5`
        // - `shared_cand`: second candidate PHI initialized directly from `outer`
        // - `shared_noncand`: non-candidate PHI initialized directly from `outer`
        LLVMPositionBuilderAtEnd(b, body);
        let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
        let e_phi = LLVMBuildPhi(b, f32_ty, c"e.phi".as_ptr());
        let shared_cand = LLVMBuildPhi(b, f32_ty, c"sc.phi".as_ptr());
        let shared_noncand = LLVMBuildPhi(b, f32_ty, c"snc.phi".as_ptr());

        let e_next = LLVMBuildFMul(b, e_phi, half, c"e.next".as_ptr());
        LLVMSetFastMathFlags(e_next, llvm_sys::LLVMFastMathAllowReassoc);
        let sc_next = LLVMBuildFMul(b, shared_cand, half, c"sc.next".as_ptr());

        let mut in_idx = [iv];
        let in_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, in_p, in_idx.as_mut_ptr(), 1, c"in.p".as_ptr());
        let in_v = LLVMBuildLoad2(b, f32_ty, in_gep, c"in.v".as_ptr());
        let snc_next = LLVMBuildFAdd(b, shared_noncand, in_v, c"snc.next".as_ptr());

        // Anchor `e_phi` on `x_inv` and consume all three PHIs in the output store.
        let y_anchor = LLVMBuildFAdd(b, x_inv, e_phi, c"y.anc".as_ptr());
        let y1 = LLVMBuildFAdd(b, y_anchor, shared_cand, c"y1".as_ptr());
        let y2 = LLVMBuildFAdd(b, y1, snc_next, c"y2".as_ptr());
        let mut out_idx = [iv];
        let out_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idx.as_mut_ptr(), 1, c"out.p".as_ptr());
        LLVMBuildStore(b, y2, out_gep);

        let iv_next = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());
        let cmp = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntSLT,
            iv_next,
            n_val,
            c"c".as_ptr(),
        );
        LLVMBuildCondBr(b, cmp, body, exit);

        let mut bbs = [pre, body];
        let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), iv_next];
        LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
        let mut e_vs = [e_init, e_next];
        LLVMAddIncoming(e_phi, e_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
        let mut sc_vs = [outer, sc_next];
        LLVMAddIncoming(shared_cand, sc_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
        let mut snc_vs = [outer, snc_next];
        LLVMAddIncoming(shared_noncand, snc_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);

        // Exit: write back `e_next` to `e_ptr` and `x_inv` to `xp_ptr` so
        // `repair_prepeeled_error_reassoc` identifies `e0` and `xp0`.
        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildStore(b, e_next, e_ptr);
        LLVMBuildStore(b, x_inv, xp_ptr);
        LLVMBuildRetVoid(b);
        LLVMDisposeBuilder(b);

        let loops = find_innermost_loops(func);
        assert_eq!(loops.len(), 1);
        let (changed, _) = version_settled_loop(ctx, func, &loops[0], true, false);
        assert!(
            changed,
            "expected version_settled_loop to version error-decay loop"
        );
        assert_eq!(
            LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
            0,
            "function IR must verify cleanly after pre-peeled error reassoc repair"
        );

        let ir_ptr = LLVMPrintValueToString(func);
        let ir = std::ffi::CStr::from_ptr(ir_ptr)
            .to_string_lossy()
            .into_owned();
        LLVMDisposeMessage(ir_ptr);
        assert!(
            ir.contains("%err_exact = fadd"),
            "expected repair_prepeeled_error_reassoc to rebuild exact error sum:\n{ir}"
        );
        assert!(
            !ir.contains("%outer ="),
            "original reassociated %outer should be erased and replaced everywhere:\n{ir}"
        );

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn detect_error_decay_rejects_external_use_of_scaled_or_extracted_intermediates() {
    // Case 1: `m = fmul(scale, e)` anchors `x_inv + m` inside the loop AND
    // escapes to an unanchored external store in `exit`.
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"ed_ext_fmul".as_ptr(), ctx);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let i32_ty = LLVMInt32TypeInContext(ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let void_ty = LLVMVoidTypeInContext(ctx);
        let mut params = [ptr_ty, ptr_ty, f32_ty, f32_ty, i32_ty];
        let fn_ty = LLVMFunctionType(void_ty, params.as_mut_ptr(), 5, 0);
        let func = LLVMAddFunction(module, c"onda_process_ed_ext_fmul".as_ptr(), fn_ty);

        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let out_p = LLVMGetParam(func, 0);
        let ext_p = LLVMGetParam(func, 1);
        let e_init = LLVMGetParam(func, 2);
        let x_inv = LLVMGetParam(func, 3);
        let n = LLVMGetParam(func, 4);

        LLVMPositionBuilderAtEnd(b, pre);
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
        let e_phi = LLVMBuildPhi(b, f32_ty, c"e".as_ptr());
        let e_next = LLVMBuildFMul(b, e_phi, LLVMConstReal(f32_ty, 0.5), c"e.n".as_ptr());
        let scaled = LLVMBuildFMul(b, e_phi, LLVMConstReal(f32_ty, 0.25), c"m".as_ptr());
        let anc = LLVMBuildFAdd(b, x_inv, scaled, c"anc".as_ptr());
        let mut idx = [iv];
        let gep = LLVMBuildInBoundsGEP2(b, f32_ty, out_p, idx.as_mut_ptr(), 1, c"p".as_ptr());
        LLVMBuildStore(b, anc, gep);
        let iv_next = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());
        let cmp = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntSLT, iv_next, n, c"c".as_ptr());
        LLVMBuildCondBr(b, cmp, body, exit);

        let mut bbs = [pre, body];
        let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), iv_next];
        LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
        let mut e_vs = [e_init, e_next];
        LLVMAddIncoming(e_phi, e_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);

        // External unanchored consumer of `scaled = fmul(0.25, e)`.
        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildStore(b, scaled, ext_p);
        LLVMBuildRetVoid(b);
        LLVMDisposeBuilder(b);

        let loops = find_innermost_loops(func);
        assert_eq!(loops.len(), 1);
        assert!(
            detect_error_decay(e_phi, e_next, &loops[0]).is_none(),
            "detect_error_decay must reject external uses of in-loop `scale * e`"
        );

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }

    // Case 2: vector `ex = extractelement(e_vec, 0)` anchors `x_inv + ex`
    // inside the loop AND escapes to an external store in `exit`.
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"ed_ext_lane".as_ptr(), ctx);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let v2f32_ty = LLVMVectorType(f32_ty, 2);
        let i32_ty = LLVMInt32TypeInContext(ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let void_ty = LLVMVoidTypeInContext(ctx);
        let mut params = [ptr_ty, ptr_ty, v2f32_ty, f32_ty, i32_ty];
        let fn_ty = LLVMFunctionType(void_ty, params.as_mut_ptr(), 5, 0);
        let func = LLVMAddFunction(module, c"onda_process_ed_ext_lane".as_ptr(), fn_ty);

        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let out_p = LLVMGetParam(func, 0);
        let ext_p = LLVMGetParam(func, 1);
        let e_init = LLVMGetParam(func, 2);
        let x_inv = LLVMGetParam(func, 3);
        let n = LLVMGetParam(func, 4);

        LLVMPositionBuilderAtEnd(b, pre);
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
        let e_phi = LLVMBuildPhi(b, v2f32_ty, c"ev".as_ptr());
        let mut poles = [LLVMConstReal(f32_ty, 0.5), LLVMConstReal(f32_ty, 0.5)];
        let pole_v = LLVMConstVector(poles.as_mut_ptr(), 2);
        let e_next = LLVMBuildFMul(b, e_phi, pole_v, c"ev.n".as_ptr());
        let lane0 =
            LLVMBuildExtractElement(b, e_phi, LLVMConstInt(i32_ty, 0, 0), c"lane0".as_ptr());
        let anc = LLVMBuildFAdd(b, x_inv, lane0, c"anc".as_ptr());
        let mut idx = [iv];
        let gep = LLVMBuildInBoundsGEP2(b, f32_ty, out_p, idx.as_mut_ptr(), 1, c"p".as_ptr());
        LLVMBuildStore(b, anc, gep);
        let iv_next = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());
        let cmp = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntSLT, iv_next, n, c"c".as_ptr());
        LLVMBuildCondBr(b, cmp, body, exit);

        let mut bbs = [pre, body];
        let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), iv_next];
        LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
        let mut e_vs = [e_init, e_next];
        LLVMAddIncoming(e_phi, e_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildStore(b, lane0, ext_p);
        LLVMBuildRetVoid(b);
        LLVMDisposeBuilder(b);

        let loops = find_innermost_loops(func);
        assert_eq!(loops.len(), 1);
        assert!(
            detect_error_decay(e_phi, e_next, &loops[0]).is_none(),
            "detect_error_decay must reject external uses of in-loop `extractelement(e, lane)`"
        );

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn constant_state_offset_uses_datalayout_abi_stride_for_non_pow2_types() {
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"cso_abi_test".as_ptr(), ctx);
        LLVMSetDataLayout(module, c"e-m:e-p:64:64-i64:64-n8:16:32:64-S128".as_ptr());
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let i24_ty = LLVMIntTypeInContext(ctx, 24);
        let i32_ty = LLVMInt32TypeInContext(ctx);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let v3f32_ty = LLVMVectorType(f32_ty, 3);
        let mut params = [ptr_ty];
        let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), params.as_mut_ptr(), 1, 0);
        let func = LLVMAddFunction(module, c"cso_check".as_ptr(), fn_ty);
        let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);
        LLVMPositionBuilderAtEnd(b, entry);
        let st = LLVMGetParam(func, 0);
        let mut idx1 = [LLVMConstInt(i32_ty, 1, 0)];
        let i24_p = LLVMBuildGEP2(b, i24_ty, st, idx1.as_mut_ptr(), 1, c"p_i24".as_ptr());
        let v3_p = LLVMBuildGEP2(b, v3f32_ty, st, idx1.as_mut_ptr(), 1, c"p_v3".as_ptr());
        LLVMBuildRetVoid(b);
        LLVMDisposeBuilder(b);

        assert_eq!(constant_state_offset(i24_p, st), Some(4));
        assert_eq!(constant_state_offset(v3_p, st), Some(16));
        assert_eq!(scalar_or_vec_byte_size(v3f32_ty), None);

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn promote_invariant_branch_state_flags_skips_overlapping_candidates() {
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"flag_overlap_test".as_ptr(), ctx);
        LLVMSetDataLayout(module, c"e-m:e-p:64:64-i64:64-n8:16:32:64-S128".as_ptr());
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let i8_ty = LLVMInt8TypeInContext(ctx);
        let i32_ty = LLVMInt32TypeInContext(ctx);
        let mut params = [ptr_ty, i32_ty];
        let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), params.as_mut_ptr(), 2, 0);
        let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let hdr = LLVMAppendBasicBlockInContext(ctx, func, c"hdr".as_ptr());
        let arm1 = LLVMAppendBasicBlockInContext(ctx, func, c"arm1".as_ptr());
        let mid = LLVMAppendBasicBlockInContext(ctx, func, c"mid".as_ptr());
        let arm2 = LLVMAppendBasicBlockInContext(ctx, func, c"arm2".as_ptr());
        let latch = LLVMAppendBasicBlockInContext(ctx, func, c"latch".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let st = LLVMGetParam(func, 0);
        let n = LLVMGetParam(func, 1);
        LLVMPositionBuilderAtEnd(b, pre);
        let mut off1 = [LLVMConstInt(i32_ty, 1, 0)];
        let st_p1 = LLVMBuildInBoundsGEP2(b, i8_ty, st, off1.as_mut_ptr(), 1, c"p1".as_ptr());
        LLVMBuildBr(b, hdr);

        // Candidate A: `i32` at `%state+0` (`[0, 4)`) drives `hdr` branch, stored in `latch`.
        LLVMPositionBuilderAtEnd(b, hdr);
        let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
        let ld_a = LLVMBuildLoad2(b, i32_ty, st, c"lda".as_ptr());
        let cmp_a = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntNE,
            ld_a,
            LLVMConstInt(i32_ty, 0, 0),
            c"ca".as_ptr(),
        );
        LLVMBuildCondBr(b, cmp_a, arm1, mid);

        LLVMPositionBuilderAtEnd(b, arm1);
        LLVMBuildBr(b, mid);

        // Candidate B: `i8` at `%state+1` (`[1, 2)`, overlapping `[0, 4)`!) drives `mid` branch, stored in `latch`.
        LLVMPositionBuilderAtEnd(b, mid);
        let ld_b = LLVMBuildLoad2(b, i8_ty, st_p1, c"ldb".as_ptr());
        let cmp_b = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntNE,
            ld_b,
            LLVMConstInt(i8_ty, 0, 0),
            c"cb".as_ptr(),
        );
        LLVMBuildCondBr(b, cmp_b, arm2, latch);

        LLVMPositionBuilderAtEnd(b, arm2);
        LLVMBuildBr(b, latch);

        LLVMPositionBuilderAtEnd(b, latch);
        LLVMBuildStore(b, LLVMConstInt(i32_ty, 1, 0), st);
        LLVMBuildStore(b, LLVMConstInt(i8_ty, 1, 0), st_p1);
        let iv_n = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"ivn".as_ptr());
        let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), iv_n];
        let mut iv_bs = [pre, latch];
        LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        let done = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntSLT, iv_n, n, c"done".as_ptr());
        LLVMBuildCondBr(b, done, hdr, exit);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRetVoid(b);
        LLVMDisposeBuilder(b);

        let loops = find_innermost_loops(func);
        assert_eq!(loops.len(), 1);
        assert!(
            !promote_invariant_branch_state_flags(ctx, func, &loops[0]),
            "overlapping branch-flag state candidates ([0,4) and [1,2)) must not be promoted"
        );

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn specialize_invariant_bypass_loop_rejects_switch_nested_diamond() {
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"bypass_switch_test".as_ptr(), ctx);
        let i1_ty = LLVMInt1TypeInContext(ctx);
        let i32_ty = LLVMInt32TypeInContext(ctx);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let mut tanh_p = [f32_ty];
        let tanh_ty = LLVMFunctionType(f32_ty, tanh_p.as_mut_ptr(), 1, 0);
        let tanhf = LLVMAddFunction(module, c"tanhf".as_ptr(), tanh_ty);

        let mut params = [i32_ty, i1_ty, f32_ty, i32_ty];
        let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), params.as_mut_ptr(), 4, 0);
        let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let hdr = LLVMAppendBasicBlockInContext(ctx, func, c"hdr".as_ptr());
        let sw_arm = LLVMAppendBasicBlockInContext(ctx, func, c"sw_arm".as_ptr());
        let exp_arm = LLVMAppendBasicBlockInContext(ctx, func, c"exp_arm".as_ptr());
        let latch = LLVMAppendBasicBlockInContext(ctx, func, c"latch".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let mode = LLVMGetParam(func, 0);
        let inv_cond = LLVMGetParam(func, 1);
        let x = LLVMGetParam(func, 2);
        let n = LLVMGetParam(func, 3);

        LLVMPositionBuilderAtEnd(b, pre);
        LLVMBuildBr(b, hdr);

        LLVMPositionBuilderAtEnd(b, hdr);
        let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
        let sw = LLVMBuildSwitch(b, mode, latch, 1);
        LLVMAddCase(sw, LLVMConstInt(i32_ty, 1, 0), sw_arm);

        // Invariant diamond guarding `tanhf` lives ONLY inside `sw_arm` (not unconditional!).
        LLVMPositionBuilderAtEnd(b, sw_arm);
        LLVMBuildCondBr(b, inv_cond, exp_arm, latch);

        LLVMPositionBuilderAtEnd(b, exp_arm);
        let mut args = [x];
        let _ = LLVMBuildCall2(b, tanh_ty, tanhf, args.as_mut_ptr(), 1, c"t".as_ptr());
        LLVMBuildBr(b, latch);

        LLVMPositionBuilderAtEnd(b, latch);
        let iv_n = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"ivn".as_ptr());
        let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), iv_n];
        let mut iv_bs = [pre, latch];
        LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        let cont = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntSLT, iv_n, n, c"c".as_ptr());
        LLVMBuildCondBr(b, cont, hdr, exit);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRetVoid(b);
        LLVMDisposeBuilder(b);

        let loops = find_innermost_loops(func);
        assert_eq!(loops.len(), 1);
        assert!(
            specialize_invariant_bypass_loop(ctx, &loops[0]).is_none(),
            "diamond nested inside a switch arm must not have its condition hoisted unconditionally"
        );

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn specialize_invariant_bypass_loop_declines_header_exiting_loop() {
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"bypass_hdr_exit".as_ptr(), ctx);
        let i1_ty = LLVMInt1TypeInContext(ctx);
        let i32_ty = LLVMInt32TypeInContext(ctx);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let mut tanh_p = [f32_ty];
        let tanh_ty = LLVMFunctionType(f32_ty, tanh_p.as_mut_ptr(), 1, 0);
        let tanhf = LLVMAddFunction(module, c"tanhf".as_ptr(), tanh_ty);

        let mut params = [i1_ty, f32_ty, i32_ty];
        let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), params.as_mut_ptr(), 3, 0);
        let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let hdr = LLVMAppendBasicBlockInContext(ctx, func, c"hdr".as_ptr());
        let mid = LLVMAppendBasicBlockInContext(ctx, func, c"mid".as_ptr());
        let exp_arm = LLVMAppendBasicBlockInContext(ctx, func, c"exp_arm".as_ptr());
        let latch = LLVMAppendBasicBlockInContext(ctx, func, c"latch".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let inv_cond = LLVMGetParam(func, 0);
        let x = LLVMGetParam(func, 1);
        let n = LLVMGetParam(func, 2);

        LLVMPositionBuilderAtEnd(b, pre);
        LLVMBuildBr(b, hdr);

        // Header exits directly on `iv >= n` (`lp.exit_from == lp.header != lp.latch`),
        // so `mid`'s diamond is NOT guaranteed to execute on iteration 0.
        LLVMPositionBuilderAtEnd(b, hdr);
        let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
        let hdr_cont = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntSLT, iv, n, c"hcont".as_ptr());
        LLVMBuildCondBr(b, hdr_cont, mid, exit);

        LLVMPositionBuilderAtEnd(b, mid);
        LLVMBuildCondBr(b, inv_cond, exp_arm, latch);

        LLVMPositionBuilderAtEnd(b, exp_arm);
        let mut args = [x];
        let _ = LLVMBuildCall2(b, tanh_ty, tanhf, args.as_mut_ptr(), 1, c"t".as_ptr());
        LLVMBuildBr(b, latch);

        LLVMPositionBuilderAtEnd(b, latch);
        let iv_n = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"ivn".as_ptr());
        let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), iv_n];
        let mut iv_bs = [pre, latch];
        LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        LLVMBuildBr(b, hdr);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRetVoid(b);
        LLVMDisposeBuilder(b);

        let loops = find_innermost_loops(func);
        assert_eq!(loops.len(), 1);
        assert_eq!(loops[0].exit_from, hdr);
        assert!(
            specialize_invariant_bypass_loop(ctx, &loops[0]).is_none(),
            "header-exiting loop must not hoist post-header diamond condition into unsw.guard"
        );

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn version_settled_loop_strips_nnan_ninf_on_speculative_guard_clone() {
    use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyFunction};
    use llvm_sys::{LLVMFastMathAll, LLVMFastMathNoInfs, LLVMFastMathNoNaNs, LLVMOpcode};

    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"settled_fmf_strip".as_ptr(), ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let i32_ty = LLVMInt32TypeInContext(ctx);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let mut params = [ptr_ty, f32_ty, f32_ty, i32_ty];
        let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), params.as_mut_ptr(), 4, 0);
        let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let out_p = LLVMGetParam(func, 0);
        let y_init = LLVMGetParam(func, 1);
        let target = LLVMGetParam(func, 2);
        let n = LLVMGetParam(func, 3);

        LLVMPositionBuilderAtEnd(b, pre);
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
        let y_phi = LLVMBuildPhi(b, f32_ty, c"y".as_ptr());
        let diff = LLVMBuildFSub(b, target, y_phi, c"d".as_ptr());
        LLVMSetFastMathFlags(diff, LLVMFastMathAll);
        let step = LLVMBuildFMul(b, diff, LLVMConstReal(f32_ty, 0.1), c"s".as_ptr());
        LLVMSetFastMathFlags(step, LLVMFastMathAll);
        let y_next = LLVMBuildFAdd(b, y_phi, step, c"yn".as_ptr());
        LLVMSetFastMathFlags(y_next, LLVMFastMathAll);
        let mut idx = [iv];
        let gep = LLVMBuildInBoundsGEP2(b, f32_ty, out_p, idx.as_mut_ptr(), 1, c"p".as_ptr());
        LLVMBuildStore(b, y_next, gep);
        let iv_n = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"ivn".as_ptr());
        let cont = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntSLT, iv_n, n, c"c".as_ptr());
        LLVMBuildCondBr(b, cont, body, exit);

        let mut bbs = [pre, body];
        let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), iv_n];
        LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
        let mut y_vs = [y_init, y_next];
        LLVMAddIncoming(y_phi, y_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRetVoid(b);
        LLVMDisposeBuilder(b);

        let loops = find_innermost_loops(func);
        assert_eq!(loops.len(), 1);
        let (changed, _) = version_settled_loop(ctx, func, &loops[0], true, false);
        assert!(changed, "expected smoother loop to version");
        assert_eq!(
            LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
            0
        );

        // Locate `settled.guard` and verify none of its cloned instructions retain `nnan` or `ninf`.
        let mut guard_bb = std::ptr::null_mut();
        let mut cur_bb = LLVMGetFirstBasicBlock(func);
        while !cur_bb.is_null() {
            let mut len = 0usize;
            let nptr = LLVMGetValueName2(LLVMBasicBlockAsValue(cur_bb), &mut len);
            let name = std::str::from_utf8(std::slice::from_raw_parts(nptr.cast::<u8>(), len))
                .unwrap_or("");
            if name.starts_with("settled.guard") {
                guard_bb = cur_bb;
                break;
            }
            cur_bb = LLVMGetNextBasicBlock(cur_bb);
        }
        assert!(!guard_bb.is_null(), "expected settled.guard block");
        let mut inst = LLVMGetFirstInstruction(guard_bb);
        while !inst.is_null() {
            let op = LLVMGetInstructionOpcode(inst);
            if matches!(
                op,
                LLVMOpcode::LLVMFAdd
                    | LLVMOpcode::LLVMFSub
                    | LLVMOpcode::LLVMFMul
                    | LLVMOpcode::LLVMFDiv
                    | LLVMOpcode::LLVMFCmp
                    | LLVMOpcode::LLVMSelect
            ) {
                let fmf = LLVMGetFastMathFlags(inst);
                assert_eq!(
                    fmf & (LLVMFastMathNoNaNs | LLVMFastMathNoInfs),
                    0,
                    "speculative settled.guard clone must not retain nnan/ninf flags"
                );
            }
            inst = LLVMGetNextInstruction(inst);
        }

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn find_invariant_anchor_base_rejects_in_loop_non_fp_math_operands() {
    // Regression: in Default/`--fast-math`, adding a decaying error PHI `e` to a
    // loop-defined non-`FPMathOperator` (such as `load float` or `sitofp`) must
    // reject cleanly before querying `LLVMGetFastMathFlags` (which asserts
    // `isa<FPMathOperator>(this)` on assertions-enabled LLVM builds).
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"anchor_non_fpmath".as_ptr(), ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let i32_ty = LLVMInt32TypeInContext(ctx);
        let void_ty = LLVMVoidTypeInContext(ctx);

        let mut params = [ptr_ty, ptr_ty, f32_ty, i32_ty];
        let fn_ty = LLVMFunctionType(void_ty, params.as_mut_ptr(), 4, 0);
        let func = LLVMAddFunction(module, c"onda_process_anchor_non_fpmath".as_ptr(), fn_ty);

        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let in_p = LLVMGetParam(func, 0);
        let out_p = LLVMGetParam(func, 1);
        let inv_base = LLVMGetParam(func, 2);
        let n_frames = LLVMGetParam(func, 3);

        LLVMPositionBuilderAtEnd(b, pre);
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
        let e_phi = LLVMBuildPhi(b, f32_ty, c"e".as_ptr());
        let e_next = LLVMBuildFMul(b, e_phi, LLVMConstReal(f32_ty, 0.99), c"e.n".as_ptr());
        LLVMSetFastMathFlags(e_next, llvm_sys::LLVMFastMathAllowReassoc);

        let mut idx = [iv];
        let in_gep = LLVMBuildInBoundsGEP2(b, f32_ty, in_p, idx.as_mut_ptr(), 1, c"ig".as_ptr());
        let in_ld = LLVMBuildLoad2(b, f32_ty, in_gep, c"in.ld".as_ptr());
        assert_eq!(LLVMCanValueUseFastMathFlags(in_ld), 0);

        let iv_f = LLVMBuildSIToFP(b, iv, f32_ty, c"iv.f".as_ptr());
        assert_eq!(LLVMCanValueUseFastMathFlags(iv_f), 0);

        let sum_ld = LLVMBuildFAdd(b, in_ld, e_next, c"sum.ld".as_ptr());
        LLVMSetFastMathFlags(sum_ld, llvm_sys::LLVMFastMathAllowReassoc);
        let sum_cast = LLVMBuildFAdd(b, iv_f, e_next, c"sum.cast".as_ptr());
        LLVMSetFastMathFlags(sum_cast, llvm_sys::LLVMFastMathAllowReassoc);
        // Positive control: `fadd reassoc inv_base, in_ld` has invariant anchor `inv_base`.
        let inv_plus_ld = LLVMBuildFAdd(b, inv_base, in_ld, c"inv.ld".as_ptr());
        LLVMSetFastMathFlags(inv_plus_ld, llvm_sys::LLVMFastMathAllowReassoc);

        let out_gep = LLVMBuildInBoundsGEP2(b, f32_ty, out_p, idx.as_mut_ptr(), 1, c"og".as_ptr());
        let tot = LLVMBuildFAdd(
            b,
            LLVMBuildFAdd(b, sum_ld, sum_cast, c"t0".as_ptr()),
            inv_plus_ld,
            c"tot".as_ptr(),
        );
        LLVMBuildStore(b, tot, out_gep);

        let iv_n = LLVMBuildAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());
        let cmp = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntSLT,
            iv_n,
            n_frames,
            c"c".as_ptr(),
        );
        LLVMBuildCondBr(b, cmp, body, exit);

        let mut bbs = [pre, body];
        let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), iv_n];
        LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
        let mut e_vs = [LLVMConstReal(f32_ty, 1.0), e_next];
        LLVMAddIncoming(e_phi, e_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRetVoid(b);
        LLVMDisposeBuilder(b);

        assert_eq!(
            LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
            0
        );
        let loops = find_innermost_loops(func);
        assert_eq!(loops.len(), 1);
        let lp = &loops[0];

        assert_eq!(
            versioning::find_invariant_anchor_base(in_ld, llvm_sys::LLVMFastMathAllowReassoc, lp),
            None,
            "in-loop LoadInst must be rejected without calling LLVMGetFastMathFlags"
        );
        assert_eq!(
            versioning::find_invariant_anchor_base(iv_f, llvm_sys::LLVMFastMathAllowReassoc, lp),
            None,
            "in-loop SIToFPInst must be rejected without calling LLVMGetFastMathFlags"
        );
        assert_eq!(
            versioning::find_invariant_anchor_base(
                inv_plus_ld,
                llvm_sys::LLVMFastMathAllowReassoc,
                lp,
            ),
            Some((inv_base, false)),
            "positive control: reassoc FAdd with invariant operand should still resolve anchor"
        );
        assert!(
            detect_error_decay(e_phi, e_next, lp).is_none(),
            "detect_error_decay must cleanly reject error PHIs added to loop-varying LoadInst/SIToFPInst"
        );

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}
