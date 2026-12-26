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
