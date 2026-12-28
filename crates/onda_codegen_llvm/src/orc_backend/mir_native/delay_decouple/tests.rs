use std::collections::HashSet;

use llvm_sys::core::*;
use llvm_sys::LLVMIntPredicate;

use super::super::settled_loop::SimpleLoop;
use super::super::target_tuning::TargetTuning;
use super::chunk_decouple::decouple_delay_lines;
use super::linearize::linearize_pure_history_ring;
use super::pure_history::{
    decouple_pure_history_ring_write, prove_nonneg_tap_ub, symbolic_fp_ub, TapUpperBound,
};

#[test]
fn prove_nonneg_tap_ub_rejects_negative_zext_and_accounts_for_nan_in_fptosi_sat() {
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"dd_tap_test".as_ptr(), ctx);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let i32_ty = LLVMInt32TypeInContext(ctx);
        let i64_ty = LLVMInt64TypeInContext(ctx);
        let mut fn_params = [f32_ty];
        let fn_ty = LLVMFunctionType(i64_ty, fn_params.as_mut_ptr(), 1, 0);
        let func = LLVMAddFunction(module, c"test_fn".as_ptr(), fn_ty);
        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);
        LLVMPositionBuilderAtEnd(b, pre);
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let mut min_params = [f32_ty, f32_ty];
        let min_ty = LLVMFunctionType(f32_ty, min_params.as_mut_ptr(), 2, 0);
        let minimum = LLVMAddFunction(module, c"llvm.minimum.f32".as_ptr(), min_ty);
        let mut sat_params = [f32_ty];
        let sat_ty = LLVMFunctionType(i32_ty, sat_params.as_mut_ptr(), 1, 0);
        let fptosi_sat = LLVMAddFunction(module, c"llvm.fptosi.sat.i32.f32".as_ptr(), sat_ty);

        let p0 = LLVMGetParam(func, 0);
        // 1. `fptosi.sat(minimum(p0, -5.0))`: `p0` may be NaN -> `minimum` may be NaN
        //    -> `fptosi.sat(NaN) == 0`, so proven upper bound must be `>= 0.0`, NOT `-5.0`.
        let mut min_args = [p0, LLVMConstReal(f32_ty, -5.0)];
        let mval = LLVMBuildCall2(b, min_ty, minimum, min_args.as_mut_ptr(), 2, c"m".as_ptr());
        let mut sat_args = [mval];
        let sat = LLVMBuildCall2(
            b,
            sat_ty,
            fptosi_sat,
            sat_args.as_mut_ptr(),
            1,
            c"sat".as_ptr(),
        );
        // 2. `zext i32` of a runtime `fptosi.sat` value whose lower bound can be negative
        //    (`lb = -inf`, `ub = 0.0`) must be rejected (otherwise negative inputs wrap to 2^32-1).
        let zext_neg = LLVMBuildZExt(b, sat, i64_ty, c"zn".as_ptr());
        LLVMBuildBr(b, exit);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRet(b, zext_neg);

        let lp = SimpleLoop {
            header: body,
            latch: body,
            preheader: pre,
            exit,
            exit_from: body,
            continue_on_true: false,
            blocks: vec![body],
            block_set: HashSet::from([body]),
            exit_only_from_exit_block: true,
        };

        let (_, sat_ub) = prove_nonneg_tap_ub(sat, &lp, 64.0, 8)
            .expect("fptosi.sat of upper-bounded float should produce bound");
        match sat_ub {
            TapUpperBound::Const(ub) => assert!(
                ub >= 0.0,
                "may-NaN fptosi.sat must clamp upper bound to >= 0.0 (got {ub})"
            ),
            TapUpperBound::AffineFp { bias, .. } => assert!(
                bias >= 0.0,
                "may-NaN fptosi.sat affine bias must be >= 0.0 (got {bias})"
            ),
        }

        assert!(
            prove_nonneg_tap_ub(zext_neg, &lp, 64.0, 8).is_none(),
            "zext of potentially negative signed integer must not produce a small upper bound"
        );

        LLVMDisposeBuilder(b);
        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn delay_decouple_preserves_exit_phi_dominance_for_live_out_iv_back() {
    // Regression: `linearize_pure_history_ring` and `decouple_delay_lines`
    // skip `iv.back` during body cloning; if an exit PHI in `lp.exit`
    // consumes `iv.back`, `wire_exit_edge` must map it to the decoupled
    // counter (`k_next` / `chunk_next`) rather than wiring the uncloned
    // `bb`-defined `iv.back` across a non-dominating edge.
    use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyModule};
    use llvm_sys::core::LLVMDisposeMessage;

    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"dd_exit_dom_test".as_ptr(), ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let i64_ty = LLVMInt64TypeInContext(ctx);
        let mut fn_params = [ptr_ty, ptr_ty, ptr_ty, ptr_ty, i64_ty, i64_ty];
        let fn_ty = LLVMFunctionType(i64_ty, fn_params.as_mut_ptr(), 6, 0);
        let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let state_p = LLVMGetParam(func, 0);
        let in_p = LLVMGetParam(func, 2);
        let out_p = LLVMGetParam(func, 3);
        let n_val = LLVMGetParam(func, 4);
        let w_init = LLVMGetParam(func, 5);

        LLVMPositionBuilderAtEnd(b, pre);
        let ring_ty = LLVMArrayType2(f32_ty, 8);
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let iv_phi = LLVMBuildPhi(b, i64_ty, c"i".as_ptr());
        let w_phi = LLVMBuildPhi(b, i64_ty, c"w".as_ptr());
        let mut in_idx = [iv_phi];
        let in_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, in_p, in_idx.as_mut_ptr(), 1, c"in.p".as_ptr());
        let in_v = LLVMBuildLoad2(b, f32_ty, in_gep, c"in.v".as_ptr());

        let zero64 = LLVMConstInt(i64_ty, 0, 0);
        let mut st_idxs = [zero64, w_phi];
        let st_gep = LLVMBuildInBoundsGEP2(
            b,
            ring_ty,
            state_p,
            st_idxs.as_mut_ptr(),
            2,
            c"h.wp".as_ptr(),
        );
        LLVMBuildStore(b, in_v, st_gep);

        let w_m1 = LLVMBuildAnd(
            b,
            LLVMBuildSub(b, w_phi, LLVMConstInt(i64_ty, 1, 0), c"wm1".as_ptr()),
            LLVMConstInt(i64_ty, 7, 0),
            c"wm1m".as_ptr(),
        );
        let mut r1_idxs = [zero64, w_m1];
        let r1_gep = LLVMBuildInBoundsGEP2(
            b,
            ring_ty,
            state_p,
            r1_idxs.as_mut_ptr(),
            2,
            c"h.r1p".as_ptr(),
        );
        let r1_v = LLVMBuildLoad2(b, f32_ty, r1_gep, c"h.r1".as_ptr());

        let w_m2 = LLVMBuildAnd(
            b,
            LLVMBuildSub(b, w_phi, LLVMConstInt(i64_ty, 2, 0), c"wm2".as_ptr()),
            LLVMConstInt(i64_ty, 7, 0),
            c"wm2m".as_ptr(),
        );
        let mut r2_idxs = [zero64, w_m2];
        let r2_gep = LLVMBuildInBoundsGEP2(
            b,
            ring_ty,
            state_p,
            r2_idxs.as_mut_ptr(),
            2,
            c"h.r2p".as_ptr(),
        );
        let r2_v = LLVMBuildLoad2(b, f32_ty, r2_gep, c"h.r2".as_ptr());

        let sum = LLVMBuildFAdd(b, r1_v, r2_v, c"sum".as_ptr());
        let mut out_idx = [iv_phi];
        let out_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idx.as_mut_ptr(), 1, c"out.p".as_ptr());
        LLVMBuildStore(b, sum, out_gep);

        let w_next = LLVMBuildAnd(
            b,
            LLVMBuildAdd(b, w_phi, LLVMConstInt(i64_ty, 1, 0), c"wp1".as_ptr()),
            LLVMConstInt(i64_ty, 7, 0),
            c"wn".as_ptr(),
        );
        let i_next = LLVMBuildNSWAdd(b, iv_phi, LLVMConstInt(i64_ty, 1, 0), c"inext".as_ptr());
        let done = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntEQ,
            i_next,
            n_val,
            c"done".as_ptr(),
        );
        LLVMBuildCondBr(b, done, exit, body);

        let mut iv_vs = [zero64, i_next];
        let mut iv_bs = [pre, body];
        LLVMAddIncoming(iv_phi, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        let mut w_vs = [w_init, w_next];
        let mut w_bs = [pre, body];
        LLVMAddIncoming(w_phi, w_vs.as_mut_ptr(), w_bs.as_mut_ptr(), 2);

        // Exit block with an LCSSA PHI consuming `iv.back` (`i_next`).
        LLVMPositionBuilderAtEnd(b, exit);
        let exit_i = LLVMBuildPhi(b, i64_ty, c"exit.i".as_ptr());
        let mut ex_vs = [i_next];
        let mut ex_bs = [body];
        LLVMAddIncoming(exit_i, ex_vs.as_mut_ptr(), ex_bs.as_mut_ptr(), 1);
        LLVMBuildRet(b, exit_i);

        let lp = SimpleLoop {
            header: body,
            latch: body,
            preheader: pre,
            exit,
            exit_from: body,
            continue_on_true: false,
            blocks: vec![body],
            block_set: HashSet::from([body]),
            exit_only_from_exit_block: true,
        };

        let tuning = TargetTuning::from_hardware(16, 16, 16, false, false);
        let (changed, _) = linearize_pure_history_ring(ctx, module, func, &lp, 64, tuning)
            .expect("linearize_pure_history_ring should succeed");
        assert!(changed, "expected pure history ring to linearize");
        let ir_ptr = LLVMPrintModuleToString(module);
        let ir_str = std::ffi::CStr::from_ptr(ir_ptr)
            .to_string_lossy()
            .into_owned();
        LLVMDisposeMessage(ir_ptr);
        // For M = 8, `min_n = (8 / 4).clamp(1, 16) == 2`.
        assert!(
            ir_str.contains("fir.ge1 = icmp uge i64 %4, 2"),
            "expected M=8 ring linearize guard to require >= 2 frames:\n{ir_str}"
        );

        let mut msg: *mut std::ffi::c_char = std::ptr::null_mut();
        let invalid = LLVMVerifyModule(
            module,
            LLVMVerifierFailureAction::LLVMReturnStatusAction,
            &mut msg,
        );
        if invalid != 0 {
            let err = if msg.is_null() {
                String::from("unknown LLVM verification error")
            } else {
                let s = std::ffi::CStr::from_ptr(msg).to_string_lossy().into_owned();
                LLVMDisposeMessage(msg);
                s
            };
            panic!("LLVMVerifyModule failed after linearize_pure_history_ring: {err}");
        }
        if !msg.is_null() {
            LLVMDisposeMessage(msg);
        }

        LLVMDisposeBuilder(b);
        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn decouple_pure_history_ring_write_declines_output_store_before_ring_store() {
    // Regression: `decouple_pure_history_ring_write` pre-copies `in_base`
    // into the ring buffer ahead of the inner loop. If an `AudioOutput`
    // store precedes the ring store in the loop body, in-place `out == in`
    // would observe the overwritten output in the original loop rather than
    // the pre-loop input, so the pass must decline.
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"dd_ph_order_test".as_ptr(), ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let i64_ty = LLVMInt64TypeInContext(ctx);
        let mut fn_params = [ptr_ty, ptr_ty, ptr_ty, ptr_ty, i64_ty, i64_ty];
        let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), fn_params.as_mut_ptr(), 6, 0);
        let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let state_p = LLVMGetParam(func, 0);
        let in_p = LLVMGetParam(func, 2);
        let out_p = LLVMGetParam(func, 3);
        let n_val = LLVMGetParam(func, 4);
        let w_init = LLVMGetParam(func, 5);

        LLVMPositionBuilderAtEnd(b, pre);
        let ring_ty = LLVMArrayType2(f32_ty, 256);
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let iv_phi = LLVMBuildPhi(b, i64_ty, c"i".as_ptr());
        let w_phi = LLVMBuildPhi(b, i64_ty, c"w".as_ptr());

        // Store to `out[i]` BEFORE loading `in[i]` and storing into `ring[w]`.
        let mut out_idx = [iv_phi];
        let out_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idx.as_mut_ptr(), 1, c"out.p".as_ptr());
        LLVMBuildStore(b, LLVMConstReal(f32_ty, 1.0), out_gep);

        let mut in_idx = [iv_phi];
        let in_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, in_p, in_idx.as_mut_ptr(), 1, c"in.p".as_ptr());
        let in_v = LLVMBuildLoad2(b, f32_ty, in_gep, c"in.v".as_ptr());

        let zero64 = LLVMConstInt(i64_ty, 0, 0);
        let mut st_idxs = [zero64, w_phi];
        let st_gep = LLVMBuildInBoundsGEP2(
            b,
            ring_ty,
            state_p,
            st_idxs.as_mut_ptr(),
            2,
            c"h.wp".as_ptr(),
        );
        LLVMBuildStore(b, in_v, st_gep);

        let w_m1 = LLVMBuildAnd(
            b,
            LLVMBuildSub(b, w_phi, LLVMConstInt(i64_ty, 1, 0), c"wm1".as_ptr()),
            LLVMConstInt(i64_ty, 255, 0),
            c"wm1m".as_ptr(),
        );
        let mut r1_idxs = [zero64, w_m1];
        let r1_gep = LLVMBuildInBoundsGEP2(
            b,
            ring_ty,
            state_p,
            r1_idxs.as_mut_ptr(),
            2,
            c"h.r1p".as_ptr(),
        );
        let r1_v = LLVMBuildLoad2(b, f32_ty, r1_gep, c"h.r1".as_ptr());
        LLVMBuildStore(b, r1_v, out_gep);

        let w_next = LLVMBuildAnd(
            b,
            LLVMBuildAdd(b, w_phi, LLVMConstInt(i64_ty, 1, 0), c"wp1".as_ptr()),
            LLVMConstInt(i64_ty, 255, 0),
            c"wn".as_ptr(),
        );
        let i_next = LLVMBuildNSWAdd(b, iv_phi, LLVMConstInt(i64_ty, 1, 0), c"inext".as_ptr());
        let done = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntEQ,
            i_next,
            n_val,
            c"done".as_ptr(),
        );
        LLVMBuildCondBr(b, done, exit, body);

        let mut iv_vs = [zero64, i_next];
        let mut iv_bs = [pre, body];
        LLVMAddIncoming(iv_phi, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        let mut w_vs = [w_init, w_next];
        let mut w_bs = [pre, body];
        LLVMAddIncoming(w_phi, w_vs.as_mut_ptr(), w_bs.as_mut_ptr(), 2);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRetVoid(b);

        let lp = SimpleLoop {
            header: body,
            latch: body,
            preheader: pre,
            exit,
            exit_from: body,
            continue_on_true: false,
            blocks: vec![body],
            block_set: HashSet::from([body]),
            exit_only_from_exit_block: true,
        };

        let tuning = TargetTuning::from_hardware(16, 16, 16, false, false);
        let (changed, _) = decouple_pure_history_ring_write(ctx, module, func, &lp, 64, tuning)
            .expect("decouple_pure_history_ring_write should not error");
        assert!(
            !changed,
            "must decline pure-history ring pre-copy when AudioOutput store precedes ring store"
        );

        LLVMDisposeBuilder(b);
        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn linearize_pure_history_ring_declines_output_store_before_ring_store() {
    // Regression: `linearize_pure_history_ring` pre-copies `in1[0..N]` into
    // `win` ahead of `lin_body`. If an `AudioOutput` store precedes the ring
    // store in `bb`, in-place `out == in` would observe the overwritten output
    // in the original loop rather than the pre-loop input.
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"dd_lin_order_test".as_ptr(), ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let i64_ty = LLVMInt64TypeInContext(ctx);
        let mut fn_params = [ptr_ty, ptr_ty, ptr_ty, ptr_ty, i64_ty, i64_ty];
        let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), fn_params.as_mut_ptr(), 6, 0);
        let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let state_p = LLVMGetParam(func, 0);
        let in_p = LLVMGetParam(func, 2);
        let out_p = LLVMGetParam(func, 3);
        let n_val = LLVMGetParam(func, 4);
        let w_init = LLVMGetParam(func, 5);

        LLVMPositionBuilderAtEnd(b, pre);
        let ring_ty = LLVMArrayType2(f32_ty, 8);
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let iv_phi = LLVMBuildPhi(b, i64_ty, c"i".as_ptr());
        let w_phi = LLVMBuildPhi(b, i64_ty, c"w".as_ptr());
        let zero64 = LLVMConstInt(i64_ty, 0, 0);

        // Compute and store `out[i]` BEFORE loading `in[i]` and storing `ring[w]`.
        let w_m1 = LLVMBuildAnd(
            b,
            LLVMBuildSub(b, w_phi, LLVMConstInt(i64_ty, 1, 0), c"wm1".as_ptr()),
            LLVMConstInt(i64_ty, 7, 0),
            c"wm1m".as_ptr(),
        );
        let mut r1_idxs = [zero64, w_m1];
        let r1_gep = LLVMBuildInBoundsGEP2(
            b,
            ring_ty,
            state_p,
            r1_idxs.as_mut_ptr(),
            2,
            c"h.r1p".as_ptr(),
        );
        let r1_v = LLVMBuildLoad2(b, f32_ty, r1_gep, c"h.r1".as_ptr());

        let w_m2 = LLVMBuildAnd(
            b,
            LLVMBuildSub(b, w_phi, LLVMConstInt(i64_ty, 2, 0), c"wm2".as_ptr()),
            LLVMConstInt(i64_ty, 7, 0),
            c"wm2m".as_ptr(),
        );
        let mut r2_idxs = [zero64, w_m2];
        let r2_gep = LLVMBuildInBoundsGEP2(
            b,
            ring_ty,
            state_p,
            r2_idxs.as_mut_ptr(),
            2,
            c"h.r2p".as_ptr(),
        );
        let r2_v = LLVMBuildLoad2(b, f32_ty, r2_gep, c"h.r2".as_ptr());

        let sum = LLVMBuildFAdd(b, r1_v, r2_v, c"sum".as_ptr());
        let mut out_idx = [iv_phi];
        let out_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idx.as_mut_ptr(), 1, c"out.p".as_ptr());
        LLVMBuildStore(b, sum, out_gep);

        let mut in_idx = [iv_phi];
        let in_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, in_p, in_idx.as_mut_ptr(), 1, c"in.p".as_ptr());
        let in_v = LLVMBuildLoad2(b, f32_ty, in_gep, c"in.v".as_ptr());
        let mut st_idxs = [zero64, w_phi];
        let st_gep = LLVMBuildInBoundsGEP2(
            b,
            ring_ty,
            state_p,
            st_idxs.as_mut_ptr(),
            2,
            c"h.wp".as_ptr(),
        );
        LLVMBuildStore(b, in_v, st_gep);

        let w_next = LLVMBuildAnd(
            b,
            LLVMBuildAdd(b, w_phi, LLVMConstInt(i64_ty, 1, 0), c"wp1".as_ptr()),
            LLVMConstInt(i64_ty, 7, 0),
            c"wn".as_ptr(),
        );
        let i_next = LLVMBuildAdd(b, iv_phi, LLVMConstInt(i64_ty, 1, 0), c"inext".as_ptr());
        let done = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntEQ,
            i_next,
            n_val,
            c"done".as_ptr(),
        );
        LLVMBuildCondBr(b, done, exit, body);

        let mut iv_vs = [zero64, i_next];
        let mut iv_bs = [pre, body];
        LLVMAddIncoming(iv_phi, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        let mut w_vs = [w_init, w_next];
        let mut w_bs = [pre, body];
        LLVMAddIncoming(w_phi, w_vs.as_mut_ptr(), w_bs.as_mut_ptr(), 2);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRetVoid(b);

        let lp = SimpleLoop {
            header: body,
            latch: body,
            preheader: pre,
            exit,
            exit_from: body,
            continue_on_true: false,
            blocks: vec![body],
            block_set: HashSet::from([body]),
            exit_only_from_exit_block: true,
        };

        let tuning = TargetTuning::from_hardware(16, 16, 16, false, false);
        let (changed, _) = linearize_pure_history_ring(ctx, module, func, &lp, 64, tuning)
            .expect("linearize_pure_history_ring should not error");
        assert!(
            !changed,
            "must decline pure-history ring linearization when AudioOutput store precedes ring store"
        );

        LLVMDisposeBuilder(b);
        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn decouple_delay_lines_wrapping_eq_iv_omits_nsw_and_verifies() {
    use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyModule};
    use llvm_sys::core::{LLVMDisposeMessage, LLVMPrintValueToString};

    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"dd_eq_iv_test".as_ptr(), ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let i32_ty = LLVMInt32TypeInContext(ctx);
        let i64_ty = LLVMInt64TypeInContext(ctx);
        let mut fn_params = [ptr_ty, ptr_ty, ptr_ty, ptr_ty, i32_ty, i64_ty];
        let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), fn_params.as_mut_ptr(), 6, 0);
        let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let state_p = LLVMGetParam(func, 0);
        let in_p = LLVMGetParam(func, 2);
        let out_p = LLVMGetParam(func, 3);
        let end_v = LLVMGetParam(func, 4);
        let w_init = LLVMGetParam(func, 5);

        LLVMPositionBuilderAtEnd(b, pre);
        let ring_ty = LLVMArrayType2(f32_ty, 128);
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let iv_phi = LLVMBuildPhi(b, i32_ty, c"i".as_ptr());
        let w_phi = LLVMBuildPhi(b, i64_ty, c"w".as_ptr());
        let zero64 = LLVMConstInt(i64_ty, 0, 0);

        let mut d_idxs = [zero64, w_phi];
        let d_gep =
            LLVMBuildInBoundsGEP2(b, ring_ty, state_p, d_idxs.as_mut_ptr(), 2, c"d.p".as_ptr());
        let d_old = LLVMBuildLoad2(b, f32_ty, d_gep, c"d.old".as_ptr());

        let mut in_idx = [iv_phi];
        let in_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, in_p, in_idx.as_mut_ptr(), 1, c"in.p".as_ptr());
        let in_v = LLVMBuildLoad2(b, f32_ty, in_gep, c"in.v".as_ptr());
        let fb = LLVMBuildFMul(b, d_old, LLVMConstReal(f32_ty, 0.5), c"fb".as_ptr());
        let next_d = LLVMBuildFAdd(b, in_v, fb, c"nd".as_ptr());
        LLVMBuildStore(b, next_d, d_gep);

        let mut out_idx = [iv_phi];
        let out_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idx.as_mut_ptr(), 1, c"out.p".as_ptr());
        LLVMBuildStore(b, d_old, out_gep);

        let w_next = LLVMBuildAnd(
            b,
            LLVMBuildAdd(b, w_phi, LLVMConstInt(i64_ty, 1, 0), c"wp1".as_ptr()),
            LLVMConstInt(i64_ty, 127, 0),
            c"wn".as_ptr(),
        );
        // Wrapping `add` + `icmp eq` (`CanonicalLatchKind::Eq`) with arbitrary `i32` bounds.
        let i_next = LLVMBuildAdd(b, iv_phi, LLVMConstInt(i32_ty, 1, 0), c"inext".as_ptr());
        let done = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntEQ,
            i_next,
            end_v,
            c"done".as_ptr(),
        );
        LLVMBuildCondBr(b, done, exit, body);

        let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), i_next];
        let mut iv_bs = [pre, body];
        LLVMAddIncoming(iv_phi, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        let mut w_vs = [w_init, w_next];
        let mut w_bs = [pre, body];
        LLVMAddIncoming(w_phi, w_vs.as_mut_ptr(), w_bs.as_mut_ptr(), 2);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRetVoid(b);

        let lp = SimpleLoop {
            header: body,
            latch: body,
            preheader: pre,
            exit,
            exit_from: body,
            continue_on_true: false,
            blocks: vec![body],
            block_set: HashSet::from([body]),
            exit_only_from_exit_block: true,
        };

        let tuning = TargetTuning::from_hardware(16, 16, 16, false, false);
        let (changed, _) = decouple_delay_lines(ctx, module, func, &lp, 64, tuning)
            .expect("decouple_delay_lines should succeed");
        assert!(changed, "expected delay line to decouple");

        let mut msg: *mut std::ffi::c_char = std::ptr::null_mut();
        let invalid = LLVMVerifyModule(
            module,
            LLVMVerifierFailureAction::LLVMReturnStatusAction,
            &mut msg,
        );
        if !msg.is_null() {
            let err = std::ffi::CStr::from_ptr(msg).to_string_lossy().into_owned();
            LLVMDisposeMessage(msg);
            assert_eq!(invalid, 0, "LLVMVerifyModule failed: {err}");
        } else {
            assert_eq!(invalid, 0, "LLVMVerifyModule failed");
        }

        let ir_ptr = LLVMPrintValueToString(func);
        let ir = std::ffi::CStr::from_ptr(ir_ptr)
            .to_string_lossy()
            .into_owned();
        LLVMDisposeMessage(ir_ptr);
        assert!(
            !ir.contains("%dd.iv = add nsw") && !ir.contains("%dd.cn = add nsw"),
            "wrapping Eq IV must not emit `add nsw` on dd.iv or dd.cn:\n{ir}"
        );

        LLVMDisposeBuilder(b);
        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn symbolic_fp_ub_fadd_rounds_outward_for_f32() {
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"dd_fadd_ub_test".as_ptr(), ctx);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let fn_ty = LLVMFunctionType(f32_ty, std::ptr::null_mut(), 0, 0);
        let func = LLVMAddFunction(module, c"test_fn".as_ptr(), fn_ty);
        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        LLVMPositionBuilderAtEnd(b, pre);
        LLVMBuildBr(b, body);
        LLVMPositionBuilderAtEnd(b, body);
        // `16777216.0f32 + 1.5f32` rounds upward to `16777218.0f32` in IEEE-754 `f32`,
        // while exact `f64` addition gives `16777217.5`.
        let sum = LLVMBuildFAdd(
            b,
            LLVMConstReal(f32_ty, 16_777_216.0),
            LLVMConstReal(f32_ty, 1.5),
            c"s".as_ptr(),
        );
        LLVMBuildBr(b, exit);
        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRet(b, sum);

        let lp = SimpleLoop {
            header: body,
            latch: body,
            preheader: pre,
            exit,
            exit_from: body,
            continue_on_true: false,
            blocks: vec![body],
            block_set: HashSet::from([body]),
            exit_only_from_exit_block: true,
        };

        match symbolic_fp_ub(sum, &lp, 4) {
            Some(TapUpperBound::Const(ub)) => assert!(
                ub >= 16_777_218.0,
                "f32 fadd upper bound must round outward to >= 16777218.0 (got {ub})"
            ),
            other => panic!("expected Const upper bound, got {}", other.is_some()),
        }

        LLVMDisposeBuilder(b);
        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn prove_nonneg_tap_ub_rejects_negative_umin_above_max_safe_and_wrapping_add() {
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"dd_umin_add_test".as_ptr(), ctx);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let i32_ty = LLVMInt32TypeInContext(ctx);
        let mut fn_params = [f32_ty, i32_ty];
        let fn_ty = LLVMFunctionType(i32_ty, fn_params.as_mut_ptr(), 2, 0);
        let func = LLVMAddFunction(module, c"test_fn".as_ptr(), fn_ty);
        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        LLVMPositionBuilderAtEnd(b, pre);
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let mut min_params = [f32_ty, f32_ty];
        let min_ty = LLVMFunctionType(f32_ty, min_params.as_mut_ptr(), 2, 0);
        let minimum = LLVMAddFunction(module, c"llvm.minimum.f32".as_ptr(), min_ty);
        let mut sat_params = [f32_ty];
        let sat_ty = LLVMFunctionType(i32_ty, sat_params.as_mut_ptr(), 1, 0);
        let fptosi_sat = LLVMAddFunction(module, c"llvm.fptosi.sat.i32.f32".as_ptr(), sat_ty);
        let mut imin_params = [i32_ty, i32_ty];
        let imin_ty = LLVMFunctionType(i32_ty, imin_params.as_mut_ptr(), 2, 0);
        let umin_i32 = LLVMAddFunction(module, c"llvm.umin.i32".as_ptr(), imin_ty);
        let smin_i32 = LLVMAddFunction(module, c"llvm.smin.i32".as_ptr(), imin_ty);
        let smax_i32 = LLVMAddFunction(module, c"llvm.smax.i32".as_ptr(), imin_ty);

        let p0 = LLVMGetParam(func, 0);
        let p1 = LLVMGetParam(func, 1);
        // Loop-defined value with no symbolic upper bound so `minimum(v, 10.0)` yields `Const(10.0)`.
        let dyn_x = LLVMBuildFDiv(b, p0, LLVMConstReal(f32_ty, 3.0), c"dx".as_ptr());

        // Case 1: `umin(fptosi.sat(minimum(dyn_x, 10.0)), 255)` with `max_safe = 192`.
        // When `dyn_x = -1.0`, `sat = -1` (`0xffff_ffff`), so `umin = 255 > 192`.
        let mut min_args = [dyn_x, LLVMConstReal(f32_ty, 10.0)];
        let mval = LLVMBuildCall2(b, min_ty, minimum, min_args.as_mut_ptr(), 2, c"m".as_ptr());
        let mut sat_args = [mval];
        let sat = LLVMBuildCall2(
            b,
            sat_ty,
            fptosi_sat,
            sat_args.as_mut_ptr(),
            1,
            c"sat".as_ptr(),
        );
        let mut umin_args = [sat, LLVMConstInt(i32_ty, 255, 0)];
        let bad_umin = LLVMBuildCall2(
            b,
            imin_ty,
            umin_i32,
            umin_args.as_mut_ptr(),
            2,
            c"bad.umin".as_ptr(),
        );

        // Case 1b: `umin(smax(sat, 0), 255)` IS proven non-negative (`0 <= inner <= 10`).
        let mut smax0_args = [sat, LLVMConstInt(i32_ty, 0, 0)];
        let nonneg = LLVMBuildCall2(
            b,
            imin_ty,
            smax_i32,
            smax0_args.as_mut_ptr(),
            2,
            c"nn".as_ptr(),
        );
        let mut ok_umin_args = [nonneg, LLVMConstInt(i32_ty, 255, 0)];
        let ok_umin = LLVMBuildCall2(
            b,
            imin_ty,
            umin_i32,
            ok_umin_args.as_mut_ptr(),
            2,
            c"ok.umin".as_ptr(),
        );

        // Case 2: wrapping `add i32` (without `nsw`) overflowing `i32::MAX`:
        // `smin(add(smax(p1, i32::MAX), 256), 10)` wraps to `-2147483393` at runtime.
        let mut hi_args = [p1, LLVMConstInt(i32_ty, i32::MAX as u64, 0)];
        let hi_val = LLVMBuildCall2(
            b,
            imin_ty,
            smax_i32,
            hi_args.as_mut_ptr(),
            2,
            c"hi".as_ptr(),
        );
        let wrap_add = LLVMBuildAdd(b, hi_val, LLVMConstInt(i32_ty, 256, 0), c"wadd".as_ptr());
        let mut smin_args = [wrap_add, LLVMConstInt(i32_ty, 10, 0)];
        let bad_wrap = LLVMBuildCall2(
            b,
            imin_ty,
            smin_i32,
            smin_args.as_mut_ptr(),
            2,
            c"bad.wrap".as_ptr(),
        );

        // Case 2b: in-range `add i32 nonneg, 1` without `nsw` is provably non-wrapping (`[1, 11]`).
        let ok_add = LLVMBuildAdd(b, nonneg, LLVMConstInt(i32_ty, 1, 0), c"ok.add".as_ptr());

        LLVMBuildBr(b, exit);
        LLVMPositionBuilderAtEnd(b, exit);
        let _ = (bad_umin, ok_umin, bad_wrap);
        LLVMBuildRet(b, ok_add);

        let lp = SimpleLoop {
            header: body,
            latch: body,
            preheader: pre,
            exit,
            exit_from: body,
            continue_on_true: false,
            blocks: vec![body],
            block_set: HashSet::from([body]),
            exit_only_from_exit_block: true,
        };

        assert!(
            prove_nonneg_tap_ub(bad_umin, &lp, 192.0, 8).is_none(),
            "umin(may-negative, 255) with max_safe=192 must be rejected"
        );
        match prove_nonneg_tap_ub(ok_umin, &lp, 192.0, 8) {
            Some((lb, TapUpperBound::Const(ub))) => {
                assert!((lb - 0.0).abs() < 1e-9 && (ub - 10.0).abs() < 1e-9);
            }
            _ => panic!("expected proven [0, 10] bound for umin(nonneg, 255)"),
        }
        assert!(
            prove_nonneg_tap_ub(bad_wrap, &lp, 192.0, 8).is_none(),
            "wrapping add i32 overflowing i32::MAX must not prove a non-negative tap bound"
        );
        match prove_nonneg_tap_ub(ok_add, &lp, 192.0, 8) {
            Some((lb, TapUpperBound::Const(ub))) => {
                assert!((lb - 1.0).abs() < 1e-9 && (ub - 11.0).abs() < 1e-9);
            }
            _ => panic!("expected proven [1, 11] bound for non-wrapping add(nonneg, 1)"),
        }

        LLVMDisposeBuilder(b);
        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn delay_decouple_passes_map_iv_back_in_loop_body() {
    use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyModule};

    // Regression: when `iv.back` (`i + 1`) is also used inside the loop body,
    // `linearize_pure_history_ring`, `decouple_pure_history_ring_write`, and
    // `decouple_delay_lines` must all remap `iv.back` into the cloned loop body
    // so SSA dominance holds.
    unsafe {
        let tuning = TargetTuning::from_hardware(16, 16, 16, false, false);
        let verify_mod = |module: llvm_sys::prelude::LLVMModuleRef, label: &str| {
            let mut msg = std::ptr::null_mut();
            let failed = LLVMVerifyModule(
                module,
                LLVMVerifierFailureAction::LLVMReturnStatusAction,
                &mut msg,
            );
            if failed != 0 {
                let err = if msg.is_null() {
                    String::from("unknown")
                } else {
                    let s = std::ffi::CStr::from_ptr(msg).to_string_lossy().into_owned();
                    LLVMDisposeMessage(msg);
                    s
                };
                panic!("LLVMVerifyModule failed after {label}: {err}");
            }
            if !msg.is_null() {
                LLVMDisposeMessage(msg);
            }
        };

        // 1. `linearize_pure_history_ring` with `iv.back` used in body.
        {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"dd_lin_ivb_test".as_ptr(), ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let i64_ty = LLVMInt64TypeInContext(ctx);
            let mut fn_params = [ptr_ty, ptr_ty, ptr_ty, ptr_ty, i64_ty, i64_ty];
            let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), fn_params.as_mut_ptr(), 6, 0);
            let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let state_p = LLVMGetParam(func, 0);
            let in_p = LLVMGetParam(func, 2);
            let out_p = LLVMGetParam(func, 3);
            let n_val = LLVMGetParam(func, 4);
            let w_init = LLVMGetParam(func, 5);

            LLVMPositionBuilderAtEnd(b, pre);
            let ring_ty = LLVMArrayType2(f32_ty, 16);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv_phi = LLVMBuildPhi(b, i64_ty, c"i".as_ptr());
            let w_phi = LLVMBuildPhi(b, i64_ty, c"w".as_ptr());
            let zero64 = LLVMConstInt(i64_ty, 0, 0);
            let one64 = LLVMConstInt(i64_ty, 1, 0);
            let i_next = LLVMBuildNSWAdd(b, iv_phi, one64, c"inext".as_ptr());

            let mut in_idx = [iv_phi];
            let in_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, in_p, in_idx.as_mut_ptr(), 1, c"in.p".as_ptr());
            let in_v = LLVMBuildLoad2(b, f32_ty, in_gep, c"in.v".as_ptr());
            let mut st_idxs = [zero64, w_phi];
            let st_gep = LLVMBuildInBoundsGEP2(
                b,
                ring_ty,
                state_p,
                st_idxs.as_mut_ptr(),
                2,
                c"h.wp".as_ptr(),
            );
            LLVMBuildStore(b, in_v, st_gep);

            let w_m1 = LLVMBuildAnd(
                b,
                LLVMBuildSub(b, w_phi, one64, c"wm1".as_ptr()),
                LLVMConstInt(i64_ty, 15, 0),
                c"wm1m".as_ptr(),
            );
            let mut r1_idxs = [zero64, w_m1];
            let r1_gep = LLVMBuildInBoundsGEP2(
                b,
                ring_ty,
                state_p,
                r1_idxs.as_mut_ptr(),
                2,
                c"h.r1p".as_ptr(),
            );
            let r1_v = LLVMBuildLoad2(b, f32_ty, r1_gep, c"h.r1".as_ptr());

            let w_m2 = LLVMBuildAnd(
                b,
                LLVMBuildSub(b, w_phi, LLVMConstInt(i64_ty, 2, 0), c"wm2".as_ptr()),
                LLVMConstInt(i64_ty, 15, 0),
                c"wm2m".as_ptr(),
            );
            let mut r2_idxs = [zero64, w_m2];
            let r2_gep = LLVMBuildInBoundsGEP2(
                b,
                ring_ty,
                state_p,
                r2_idxs.as_mut_ptr(),
                2,
                c"h.r2p".as_ptr(),
            );
            let r2_v = LLVMBuildLoad2(b, f32_ty, r2_gep, c"h.r2".as_ptr());

            let tap_sum = LLVMBuildFAdd(b, r1_v, r2_v, c"tsum".as_ptr());
            let ivb_f = LLVMBuildSIToFP(b, i_next, f32_ty, c"ivbf".as_ptr());
            let out_v = LLVMBuildFAdd(b, tap_sum, ivb_f, c"outv".as_ptr());
            let mut out_idx = [iv_phi];
            let out_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idx.as_mut_ptr(), 1, c"out.p".as_ptr());
            LLVMBuildStore(b, out_v, out_gep);

            let w_next = LLVMBuildAnd(
                b,
                LLVMBuildAdd(b, w_phi, one64, c"wp1".as_ptr()),
                LLVMConstInt(i64_ty, 15, 0),
                c"wn".as_ptr(),
            );
            let done = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntEQ,
                i_next,
                n_val,
                c"done".as_ptr(),
            );
            LLVMBuildCondBr(b, done, exit, body);

            let mut iv_vs = [zero64, i_next];
            let mut iv_bs = [pre, body];
            LLVMAddIncoming(iv_phi, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
            let mut w_vs = [w_init, w_next];
            LLVMAddIncoming(w_phi, w_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);

            LLVMPositionBuilderAtEnd(b, exit);
            LLVMBuildRetVoid(b);

            let lp = SimpleLoop {
                header: body,
                latch: body,
                preheader: pre,
                exit,
                exit_from: body,
                continue_on_true: false,
                blocks: vec![body],
                block_set: HashSet::from([body]),
                exit_only_from_exit_block: true,
            };
            let (changed, _) = linearize_pure_history_ring(ctx, module, func, &lp, 64, tuning)
                .expect("linearize_pure_history_ring should not error");
            assert!(changed, "expected linearize_pure_history_ring to fire");
            verify_mod(module, "linearize_pure_history_ring(iv.back)");

            LLVMDisposeBuilder(b);
            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }

        // 2. `decouple_pure_history_ring_write` with `iv.back` used in body.
        {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"dd_ph_ivb_test".as_ptr(), ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let i64_ty = LLVMInt64TypeInContext(ctx);
            let mut fn_params = [ptr_ty, ptr_ty, ptr_ty, ptr_ty, i64_ty, i64_ty];
            let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), fn_params.as_mut_ptr(), 6, 0);
            let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let state_p = LLVMGetParam(func, 0);
            let in_p = LLVMGetParam(func, 2);
            let out_p = LLVMGetParam(func, 3);
            let n_val = LLVMGetParam(func, 4);
            let w_init = LLVMGetParam(func, 5);

            LLVMPositionBuilderAtEnd(b, pre);
            let ring_ty = LLVMArrayType2(f32_ty, 256);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv_phi = LLVMBuildPhi(b, i64_ty, c"i".as_ptr());
            let w_phi = LLVMBuildPhi(b, i64_ty, c"w".as_ptr());
            let zero64 = LLVMConstInt(i64_ty, 0, 0);
            let one64 = LLVMConstInt(i64_ty, 1, 0);
            let i_next = LLVMBuildNSWAdd(b, iv_phi, one64, c"inext".as_ptr());

            let mut in_idx = [iv_phi];
            let in_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, in_p, in_idx.as_mut_ptr(), 1, c"in.p".as_ptr());
            let in_v = LLVMBuildLoad2(b, f32_ty, in_gep, c"in.v".as_ptr());
            let mut st_idxs = [zero64, w_phi];
            let st_gep = LLVMBuildInBoundsGEP2(
                b,
                ring_ty,
                state_p,
                st_idxs.as_mut_ptr(),
                2,
                c"h.wp".as_ptr(),
            );
            LLVMBuildStore(b, in_v, st_gep);

            let w_m1 = LLVMBuildAnd(
                b,
                LLVMBuildSub(b, w_phi, one64, c"wm1".as_ptr()),
                LLVMConstInt(i64_ty, 255, 0),
                c"wm1m".as_ptr(),
            );
            let mut r1_idxs = [zero64, w_m1];
            let r1_gep = LLVMBuildInBoundsGEP2(
                b,
                ring_ty,
                state_p,
                r1_idxs.as_mut_ptr(),
                2,
                c"h.r1p".as_ptr(),
            );
            let r1_v = LLVMBuildLoad2(b, f32_ty, r1_gep, c"h.r1".as_ptr());

            let ivb_f = LLVMBuildSIToFP(b, i_next, f32_ty, c"ivbf".as_ptr());
            let out_v = LLVMBuildFAdd(b, r1_v, ivb_f, c"outv".as_ptr());
            let mut out_idx = [iv_phi];
            let out_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idx.as_mut_ptr(), 1, c"out.p".as_ptr());
            LLVMBuildStore(b, out_v, out_gep);

            let w_next = LLVMBuildAnd(
                b,
                LLVMBuildAdd(b, w_phi, one64, c"wp1".as_ptr()),
                LLVMConstInt(i64_ty, 255, 0),
                c"wn".as_ptr(),
            );
            let done = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntEQ,
                i_next,
                n_val,
                c"done".as_ptr(),
            );
            LLVMBuildCondBr(b, done, exit, body);

            let mut iv_vs = [zero64, i_next];
            let mut iv_bs = [pre, body];
            LLVMAddIncoming(iv_phi, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
            let mut w_vs = [w_init, w_next];
            LLVMAddIncoming(w_phi, w_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);

            LLVMPositionBuilderAtEnd(b, exit);
            LLVMBuildRetVoid(b);

            let lp = SimpleLoop {
                header: body,
                latch: body,
                preheader: pre,
                exit,
                exit_from: body,
                continue_on_true: false,
                blocks: vec![body],
                block_set: HashSet::from([body]),
                exit_only_from_exit_block: true,
            };
            let (changed, _) = decouple_pure_history_ring_write(ctx, module, func, &lp, 64, tuning)
                .expect("decouple_pure_history_ring_write should not error");
            assert!(changed, "expected decouple_pure_history_ring_write to fire");
            verify_mod(module, "decouple_pure_history_ring_write(iv.back)");

            LLVMDisposeBuilder(b);
            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }

        // 3. `decouple_delay_lines` (`chunk_decouple`) with `iv.back` used in body.
        {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"dd_chunk_ivb_test".as_ptr(), ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let i64_ty = LLVMInt64TypeInContext(ctx);
            let mut fn_params = [ptr_ty, ptr_ty, ptr_ty, ptr_ty, i64_ty, i64_ty];
            let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), fn_params.as_mut_ptr(), 6, 0);
            let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let state_p = LLVMGetParam(func, 0);
            let in_p = LLVMGetParam(func, 2);
            let out_p = LLVMGetParam(func, 3);
            let n_val = LLVMGetParam(func, 4);
            let w_init = LLVMGetParam(func, 5);

            LLVMPositionBuilderAtEnd(b, pre);
            let ring_ty = LLVMArrayType2(f32_ty, 256);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv_phi = LLVMBuildPhi(b, i64_ty, c"i".as_ptr());
            let w_phi = LLVMBuildPhi(b, i64_ty, c"w".as_ptr());
            let zero64 = LLVMConstInt(i64_ty, 0, 0);
            let one64 = LLVMConstInt(i64_ty, 1, 0);
            let i_next = LLVMBuildNSWAdd(b, iv_phi, one64, c"inext".as_ptr());

            let mut rw_idxs = [zero64, w_phi];
            let rw_gep = LLVMBuildInBoundsGEP2(
                b,
                ring_ty,
                state_p,
                rw_idxs.as_mut_ptr(),
                2,
                c"d.p".as_ptr(),
            );
            let delayed = LLVMBuildLoad2(b, f32_ty, rw_gep, c"d.ld".as_ptr());

            let mut in_idx = [iv_phi];
            let in_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, in_p, in_idx.as_mut_ptr(), 1, c"in.p".as_ptr());
            let in_v = LLVMBuildLoad2(b, f32_ty, in_gep, c"in.v".as_ptr());
            let ivb_f = LLVMBuildSIToFP(b, i_next, f32_ty, c"ivbf".as_ptr());
            let next_val = LLVMBuildFAdd(
                b,
                LLVMBuildFAdd(b, in_v, ivb_f, c"in.ivb".as_ptr()),
                LLVMBuildFMul(b, delayed, LLVMConstReal(f32_ty, 0.5), c"fb".as_ptr()),
                c"d.st".as_ptr(),
            );
            LLVMBuildStore(b, next_val, rw_gep);

            let mut out_idx = [iv_phi];
            let out_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idx.as_mut_ptr(), 1, c"out.p".as_ptr());
            LLVMBuildStore(b, delayed, out_gep);

            let w_next = LLVMBuildAnd(
                b,
                LLVMBuildAdd(b, w_phi, one64, c"wp1".as_ptr()),
                LLVMConstInt(i64_ty, 255, 0),
                c"wn".as_ptr(),
            );
            let done = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntEQ,
                i_next,
                n_val,
                c"done".as_ptr(),
            );
            LLVMBuildCondBr(b, done, exit, body);

            let mut iv_vs = [zero64, i_next];
            let mut iv_bs = [pre, body];
            LLVMAddIncoming(iv_phi, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
            let mut w_vs = [w_init, w_next];
            LLVMAddIncoming(w_phi, w_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);

            LLVMPositionBuilderAtEnd(b, exit);
            LLVMBuildRetVoid(b);

            let lp = SimpleLoop {
                header: body,
                latch: body,
                preheader: pre,
                exit,
                exit_from: body,
                continue_on_true: false,
                blocks: vec![body],
                block_set: HashSet::from([body]),
                exit_only_from_exit_block: true,
            };
            let (changed, _) = decouple_delay_lines(ctx, module, func, &lp, 64, tuning)
                .expect("decouple_delay_lines should not error");
            assert!(changed, "expected decouple_delay_lines to fire");
            verify_mod(module, "decouple_delay_lines(iv.back)");

            LLVMDisposeBuilder(b);
            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }
}

#[test]
fn linearize_pure_history_ring_accepts_xor_half_period_tap() {
    use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyModule};

    // Regression: InstCombine folds `(w - M/2) & (M - 1)` on a power-of-2 ring
    // into `xor(w, M/2)`. `collect_clean_wrap_index_chain` must include `xor`
    // so `linearize_pure_history_ring` handles half-period taps consistently
    // with `match_const_ring_lag`.
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"dd_lin_xor_test".as_ptr(), ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let i64_ty = LLVMInt64TypeInContext(ctx);
        let mut fn_params = [ptr_ty, ptr_ty, ptr_ty, ptr_ty, i64_ty, i64_ty];
        let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), fn_params.as_mut_ptr(), 6, 0);
        let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let state_p = LLVMGetParam(func, 0);
        let in_p = LLVMGetParam(func, 2);
        let out_p = LLVMGetParam(func, 3);
        let n_val = LLVMGetParam(func, 4);
        let w_init = LLVMGetParam(func, 5);

        LLVMPositionBuilderAtEnd(b, pre);
        let ring_ty = LLVMArrayType2(f32_ty, 16);
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let iv_phi = LLVMBuildPhi(b, i64_ty, c"i".as_ptr());
        let w_phi = LLVMBuildPhi(b, i64_ty, c"w".as_ptr());
        let zero64 = LLVMConstInt(i64_ty, 0, 0);
        let one64 = LLVMConstInt(i64_ty, 1, 0);
        let i_next = LLVMBuildNSWAdd(b, iv_phi, one64, c"inext".as_ptr());

        let mut in_idx = [iv_phi];
        let in_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, in_p, in_idx.as_mut_ptr(), 1, c"in.p".as_ptr());
        let in_v = LLVMBuildLoad2(b, f32_ty, in_gep, c"in.v".as_ptr());
        let mut st_idxs = [zero64, w_phi];
        let st_gep = LLVMBuildInBoundsGEP2(
            b,
            ring_ty,
            state_p,
            st_idxs.as_mut_ptr(),
            2,
            c"h.wp".as_ptr(),
        );
        LLVMBuildStore(b, in_v, st_gep);

        // Tap 1: `(w - 1) & 15` (lag 1).
        let w_m1 = LLVMBuildAnd(
            b,
            LLVMBuildSub(b, w_phi, one64, c"wm1".as_ptr()),
            LLVMConstInt(i64_ty, 15, 0),
            c"wm1m".as_ptr(),
        );
        let mut r1_idxs = [zero64, w_m1];
        let r1_gep = LLVMBuildInBoundsGEP2(
            b,
            ring_ty,
            state_p,
            r1_idxs.as_mut_ptr(),
            2,
            c"h.r1p".as_ptr(),
        );
        let r1_v = LLVMBuildLoad2(b, f32_ty, r1_gep, c"h.r1".as_ptr());

        // Tap 2: `w ^ 8` (half-period lag 8 folded by InstCombine).
        let w_xor = LLVMBuildXor(b, w_phi, LLVMConstInt(i64_ty, 8, 0), c"wxor8".as_ptr());
        let mut r2_idxs = [zero64, w_xor];
        let r2_gep = LLVMBuildInBoundsGEP2(
            b,
            ring_ty,
            state_p,
            r2_idxs.as_mut_ptr(),
            2,
            c"h.r2p".as_ptr(),
        );
        let r2_v = LLVMBuildLoad2(b, f32_ty, r2_gep, c"h.r2".as_ptr());

        let out_v = LLVMBuildFAdd(b, r1_v, r2_v, c"outv".as_ptr());
        let mut out_idx = [iv_phi];
        let out_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idx.as_mut_ptr(), 1, c"out.p".as_ptr());
        LLVMBuildStore(b, out_v, out_gep);

        let w_next = LLVMBuildAnd(
            b,
            LLVMBuildAdd(b, w_phi, one64, c"wp1".as_ptr()),
            LLVMConstInt(i64_ty, 15, 0),
            c"wn".as_ptr(),
        );
        let done = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntEQ,
            i_next,
            n_val,
            c"done".as_ptr(),
        );
        LLVMBuildCondBr(b, done, exit, body);

        let mut iv_vs = [zero64, i_next];
        let mut iv_bs = [pre, body];
        LLVMAddIncoming(iv_phi, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        let mut w_vs = [w_init, w_next];
        LLVMAddIncoming(w_phi, w_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRetVoid(b);

        let lp = SimpleLoop {
            header: body,
            latch: body,
            preheader: pre,
            exit,
            exit_from: body,
            continue_on_true: false,
            blocks: vec![body],
            block_set: HashSet::from([body]),
            exit_only_from_exit_block: true,
        };
        let tuning = TargetTuning::from_hardware(16, 16, 16, false, false);
        let (changed, _) = linearize_pure_history_ring(ctx, module, func, &lp, 64, tuning)
            .expect("linearize_pure_history_ring should not error");
        assert!(
            changed,
            "expected linearize_pure_history_ring to accept xor(w, M/2) half-period tap"
        );

        let mut msg = std::ptr::null_mut();
        let failed = LLVMVerifyModule(
            module,
            LLVMVerifierFailureAction::LLVMReturnStatusAction,
            &mut msg,
        );
        if failed != 0 {
            let err = if msg.is_null() {
                String::from("unknown")
            } else {
                let s = std::ffi::CStr::from_ptr(msg).to_string_lossy().into_owned();
                LLVMDisposeMessage(msg);
                s
            };
            panic!("LLVMVerifyModule failed after xor half-period linearization: {err}");
        }
        if !msg.is_null() {
            LLVMDisposeMessage(msg);
        }

        LLVMDisposeBuilder(b);
        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn chunk_decouple_enforces_stack_byte_budget_on_arm64_f64_lines() {
    // 32 `f64` delay lines under ARM64 tuning (`delay_decouple_max_lines() == 64`)
    // would require `32 * (64 + 64) * 8 = 32,768` bytes (and 64 lines > 64 KiB).
    // `chunk_decouple` must reject allocations exceeding its 24 KiB stack budget.
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"dd_stack_budget_test".as_ptr(), ctx);
        LLVMSetDataLayout(module, c"e-m:e-p:64:64-i64:64-n32:64-S128".as_ptr());
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let f64_ty = LLVMDoubleTypeInContext(ctx);
        let i64_ty = LLVMInt64TypeInContext(ctx);
        let mut fn_params = [ptr_ty, ptr_ty, ptr_ty, ptr_ty, i64_ty, i64_ty];
        let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), fn_params.as_mut_ptr(), 6, 0);
        let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let state_p = LLVMGetParam(func, 0);
        let in_p = LLVMGetParam(func, 2);
        let out_p = LLVMGetParam(func, 3);
        let w_init = LLVMGetParam(func, 4);
        let n_val = LLVMGetParam(func, 5);

        let num_lines = 32usize;
        let ring_len = 256u64;
        let ring_ty = LLVMArrayType2(f64_ty, ring_len);
        let ring_bytes = ring_len * 8;
        let i8_ty = LLVMInt8TypeInContext(ctx);
        let zero64 = LLVMConstInt(i64_ty, 0, 0);

        LLVMPositionBuilderAtEnd(b, pre);
        let in_ch = LLVMBuildLoad2(b, ptr_ty, in_p, c"in_ch".as_ptr());
        let out_ch = LLVMBuildLoad2(b, ptr_ty, out_p, c"out_ch".as_ptr());
        let mut ring_bases = Vec::with_capacity(num_lines);
        for k in 0..num_lines {
            let mut off = [LLVMConstInt(i64_ty, (k as u64) * ring_bytes, 0)];
            ring_bases.push(LLVMBuildInBoundsGEP2(
                b,
                i8_ty,
                state_p,
                off.as_mut_ptr(),
                1,
                c"rb".as_ptr(),
            ));
        }
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let iv_phi = LLVMBuildPhi(b, i64_ty, c"iv".as_ptr());
        let w_phi = LLVMBuildPhi(b, i64_ty, c"w".as_ptr());
        let mut in_idx = [iv_phi];
        let in_gep =
            LLVMBuildInBoundsGEP2(b, f64_ty, in_ch, in_idx.as_mut_ptr(), 1, c"ip".as_ptr());
        let x = LLVMBuildLoad2(b, f64_ty, in_gep, c"x".as_ptr());
        let mut acc = LLVMConstReal(f64_ty, 0.0);
        for &rb in &ring_bases {
            let mut idxs = [zero64, w_phi];
            let rp = LLVMBuildInBoundsGEP2(b, ring_ty, rb, idxs.as_mut_ptr(), 2, c"rp".as_ptr());
            let y = LLVMBuildLoad2(b, f64_ty, rp, c"y".as_ptr());
            let fb = LLVMBuildFAdd(
                b,
                x,
                LLVMBuildFMul(b, y, LLVMConstReal(f64_ty, 0.5), c"ym".as_ptr()),
                c"fb".as_ptr(),
            );
            LLVMBuildStore(b, fb, rp);
            acc = LLVMBuildFAdd(b, acc, y, c"acc".as_ptr());
        }
        let mut out_idx = [iv_phi];
        let out_gep =
            LLVMBuildInBoundsGEP2(b, f64_ty, out_ch, out_idx.as_mut_ptr(), 1, c"op".as_ptr());
        LLVMBuildStore(b, acc, out_gep);

        let w_next = LLVMBuildAnd(
            b,
            LLVMBuildAdd(b, w_phi, LLVMConstInt(i64_ty, 1, 0), c"wp1".as_ptr()),
            LLVMConstInt(i64_ty, ring_len - 1, 0),
            c"wn".as_ptr(),
        );
        let i_next = LLVMBuildNSWAdd(b, iv_phi, LLVMConstInt(i64_ty, 1, 0), c"inext".as_ptr());
        let done = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntEQ,
            i_next,
            n_val,
            c"done".as_ptr(),
        );
        LLVMBuildCondBr(b, done, exit, body);

        let mut iv_bs = [pre, body];
        let mut iv_vs = [zero64, i_next];
        LLVMAddIncoming(iv_phi, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        let mut w_vs = [w_init, w_next];
        LLVMAddIncoming(w_phi, w_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRetVoid(b);

        let lp = SimpleLoop {
            header: body,
            latch: body,
            preheader: pre,
            exit,
            exit_from: body,
            continue_on_true: false,
            blocks: vec![body],
            block_set: HashSet::from([body]),
            exit_only_from_exit_block: true,
        };
        // ARM64 tuning (`gpr_reg_count = 28` -> `delay_decouple_max_lines() = 64`).
        let arm64 = TargetTuning::from_hardware(16, 32, 28, true, true);
        let (changed, _) = decouple_delay_lines(ctx, module, func, &lp, 64, arm64)
            .expect("decouple_delay_lines should not error");
        assert!(
            !changed,
            "32 f64 lines (32 KiB simultaneous scratch) must decline under 24 KiB stack budget"
        );

        LLVMDisposeBuilder(b);
        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn symbolic_fp_ub_rounds_affine_fp_fadd_outward_for_f32() {
    // Regression: in `f32`, `2_147_483_520.0f32 + 65.0f32` rounds upward to
    // `2_147_483_648.0f32` (`2^31`, saturating `fptosi.sat.i32.f32` to `i32::MAX`
    // so a subsequent non-`nsw` `add i32 i, 10` wraps negative), while raw `f64`
    // arithmetic gave `2_147_483_585.0 <= i32::MAX`. Both `(AffineFp, Const)` and
    // `(AffineFp, AffineFp)` `fadd` arms must round `const_ub` and `bias` outward.
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"dd_affine_f32_ub".as_ptr(), ctx);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let mut params = [f32_ty];
        let fn_ty = LLVMFunctionType(f32_ty, params.as_mut_ptr(), 1, 0);
        let func = LLVMAddFunction(module, c"test_fn".as_ptr(), fn_ty);
        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let inv = LLVMGetParam(func, 0);
        let mut mm_params = [f32_ty, f32_ty];
        let mm_ty = LLVMFunctionType(f32_ty, mm_params.as_mut_ptr(), 2, 0);
        let min_fn = LLVMAddFunction(module, c"llvm.minimum.f32".as_ptr(), mm_ty);
        let max_fn = LLVMAddFunction(module, c"llvm.maximum.f32".as_ptr(), mm_ty);

        LLVMPositionBuilderAtEnd(b, pre);
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let mut max_args = [inv, LLVMConstReal(f32_ty, 0.0)];
        let ge0 = LLVMBuildCall2(b, mm_ty, max_fn, max_args.as_mut_ptr(), 2, c"ge0".as_ptr());
        let mut min_args = [ge0, LLVMConstReal(f32_ty, 2_147_483_520.0)];
        let clamped = LLVMBuildCall2(
            b,
            mm_ty,
            min_fn,
            min_args.as_mut_ptr(),
            2,
            c"clamp".as_ptr(),
        );
        // `(AffineFp, Const)`: `2_147_483_520.0f32 + 65.0f32` -> `2_147_483_648.0f32`.
        let sum_c = LLVMBuildFAdd(b, clamped, LLVMConstReal(f32_ty, 65.0), c"sc".as_ptr());
        // `(AffineFp, AffineFp)`: `clamped` + `clamped` with `const_ub = 16_777_216.0` + `1.5`.
        let mut min_a_args = [ge0, LLVMConstReal(f32_ty, 16_777_216.0)];
        let ca = LLVMBuildCall2(b, mm_ty, min_fn, min_a_args.as_mut_ptr(), 2, c"ca".as_ptr());
        let mut min_b_args = [ge0, LLVMConstReal(f32_ty, 1.5)];
        let cb = LLVMBuildCall2(b, mm_ty, min_fn, min_b_args.as_mut_ptr(), 2, c"cb".as_ptr());
        let sum_aa = LLVMBuildFAdd(b, ca, cb, c"saa".as_ptr());
        LLVMBuildBr(b, exit);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRet(b, sum_c);

        let lp = SimpleLoop {
            header: body,
            latch: body,
            preheader: pre,
            exit,
            exit_from: body,
            continue_on_true: false,
            blocks: vec![body],
            block_set: HashSet::from([body]),
            exit_only_from_exit_block: true,
        };

        match symbolic_fp_ub(sum_c, &lp, 8) {
            Some(TapUpperBound::AffineFp { const_ub, .. }) => {
                let ub = const_ub.expect("clamped AffineFp + Const should carry const_ub");
                assert!(
                    ub >= 2_147_483_648.0,
                    "(AffineFp, Const) f32 fadd const_ub must round outward to >= 2^31 (got {ub})"
                );
            }
            other => panic!("expected AffineFp upper bound, got {}", other.is_some()),
        }
        match symbolic_fp_ub(sum_aa, &lp, 8) {
            Some(TapUpperBound::AffineFp { const_ub, .. }) => {
                let ub = const_ub.expect("clamped AffineFp + AffineFp should carry const_ub");
                assert!(
                    ub >= 16_777_218.0,
                    "(AffineFp, AffineFp) f32 fadd const_ub must round outward to >= 16777218.0 (got {ub})"
                );
            }
            other => panic!("expected AffineFp upper bound, got {}", other.is_some()),
        }

        LLVMDisposeBuilder(b);
        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}
