use super::*;

#[test]
fn build_audio_disjoint_guard_forbids_equal_pointers_for_mixed_element_widths() {
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"disjoint_guard_test".as_ptr(), ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let i1_ty = LLVMInt1TypeInContext(ctx);
        let mut params = [ptr_ty, ptr_ty];
        let fn_ty = LLVMFunctionType(i1_ty, params.as_mut_ptr(), 2, 0);

        let check_has_eq = |w_eb: u64, r_eb: u64, name: &std::ffi::CStr| -> bool {
            let func = LLVMAddFunction(module, name.as_ptr(), fn_ty);
            let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);
            LLVMPositionBuilderAtEnd(b, entry);
            let w = LLVMGetParam(func, 0);
            let r = LLVMGetParam(func, 1);
            let guard = build_audio_disjoint_guard(ctx, module, b, &[(w, w_eb)], &[(r, r_eb)], 256);
            LLVMBuildRet(b, guard);
            LLVMDisposeBuilder(b);

            let mut found_eq = false;
            let mut cur = LLVMGetFirstInstruction(entry);
            while !cur.is_null() {
                if LLVMGetInstructionOpcode(cur) == LLVMOpcode::LLVMICmp
                    && LLVMGetICmpPredicate(cur) == LLVMIntPredicate::LLVMIntEQ
                {
                    found_eq = true;
                    break;
                }
                cur = LLVMGetNextInstruction(cur);
            }
            found_eq
        };

        assert!(
            check_has_eq(4, 4, c"same_width"),
            "matching element widths (4B vs 4B) should allow in-place w == r"
        );
        assert!(
            !check_has_eq(8, 4, c"mixed_width"),
            "mixed element widths (8B vs 4B) must forbid in-place w == r"
        );

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn audio_alias_guard_plan_enforces_mixed_width_and_window_invariants() {
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"guard_plan_test".as_ptr(), ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let i64_ty = LLVMInt64TypeInContext(ctx);
        let i1_ty = LLVMInt1TypeInContext(ctx);
        let mut params = [ptr_ty, ptr_ty, i64_ty];
        let fn_ty = LLVMFunctionType(i1_ty, params.as_mut_ptr(), 3, 0);
        let func = LLVMAddFunction(module, c"plan_check".as_ptr(), fn_ty);
        let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);
        LLVMPositionBuilderAtEnd(b, entry);

        let w = LLVMGetParam(func, 0);
        let r = LLVMGetParam(func, 1);
        let end = LLVMGetParam(func, 2);
        let make_iv = |init_val: u64| CanonicalIv {
            phi: std::ptr::null_mut(),
            ty: i64_ty,
            init: LLVMConstInt(i64_ty, init_val, 0),
            back: std::ptr::null_mut(),
            end,
            latch_cmp: std::ptr::null_mut(),
            latch_br: std::ptr::null_mut(),
            latch_kind: CanonicalLatchKind::Signed,
        };

        let iv_zero = make_iv(0);
        let iv_one = make_iv(1);

        // 1. Same base with mismatched element widths must be rejected.
        assert!(
            AudioAliasGuardPlan::new(&[(w, 8)], &[(w, 4)], &iv_zero, None).is_none(),
            "same-base mixed widths must be rejected"
        );
        // 2. Mixed widths with nonzero `iv.init` must be rejected.
        assert!(
            AudioAliasGuardPlan::new(&[(w, 8)], &[(r, 4)], &iv_one, Some(8)).is_none(),
            "mixed widths with nonzero iv.init must be rejected"
        );
        // 3. Mixed widths with `window_elems = Some(8)` must drop window extent
        //    and emit a full trip-count extent guard (`mul trip, max_elem_bytes`).
        let mixed_plan = AudioAliasGuardPlan::new(&[(w, 8)], &[(r, 4)], &iv_zero, Some(8))
            .expect("mixed widths with iv.init == 0 should produce a trip-extent plan");
        assert!(
            mixed_plan.window_elems.is_none(),
            "mixed widths must not keep a fixed window extent"
        );
        let mixed_guard = mixed_plan
            .emit(ctx, module, b, &iv_zero)
            .expect("distinct w/r must emit guard");
        // 4. Homogeneous widths keep the fixed window extent (`8 * 4 = 32`).
        let same_plan = AudioAliasGuardPlan::new(&[(w, 4)], &[(r, 4)], &iv_zero, Some(8))
            .expect("homogeneous widths should keep window extent");
        assert_eq!(same_plan.window_elems, Some(8));
        let same_guard = same_plan
            .emit(ctx, module, b, &iv_zero)
            .expect("distinct homogeneous w/r must emit guard");
        // 5. Same base + same width needs no guard.
        let inplace_plan = AudioAliasGuardPlan::new(&[(w, 4)], &[(w, 4)], &iv_zero, None)
            .expect("same-base same-width should be accepted");
        assert!(!inplace_plan.needs_guard());
        assert!(inplace_plan.emit(ctx, module, b, &iv_zero).is_none());

        let both = LLVMBuildAnd(b, mixed_guard, same_guard, c"both".as_ptr());
        LLVMBuildRet(b, both);
        LLVMDisposeBuilder(b);

        // Confirm the trip-count multiply (`mul i64 %end, 8`) was emitted for `mixed_plan`.
        let mut saw_trip_mul_8 = false;
        let mut cur = LLVMGetFirstInstruction(entry);
        while !cur.is_null() {
            if LLVMGetInstructionOpcode(cur) == LLVMOpcode::LLVMMul
                && LLVMGetOperand(cur, 0) == end
                && !LLVMIsAConstantInt(LLVMGetOperand(cur, 1)).is_null()
                && LLVMConstIntGetZExtValue(LLVMGetOperand(cur, 1)) == 8
            {
                saw_trip_mul_8 = true;
                break;
            }
            cur = LLVMGetNextInstruction(cur);
        }
        assert!(
            saw_trip_mul_8,
            "mixed-width window plan must fall back to full trip-count extent"
        );

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn canonical_iv_build_iv_add_only_emits_nsw_for_signed_latch() {
    use llvm_sys::core::{LLVMDisposeMessage, LLVMPrintValueToString};

    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"iv_add_test".as_ptr(), ctx);
        let i32_ty = LLVMInt32TypeInContext(ctx);
        let mut params = [i32_ty, i32_ty];
        let fn_ty = LLVMFunctionType(i32_ty, params.as_mut_ptr(), 2, 0);
        let func = LLVMAddFunction(module, c"iv_add_check".as_ptr(), fn_ty);
        let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);
        LLVMPositionBuilderAtEnd(b, entry);

        let a = LLVMGetParam(func, 0);
        let step = LLVMGetParam(func, 1);
        let mk = |latch_kind: CanonicalLatchKind| CanonicalIv {
            phi: std::ptr::null_mut(),
            ty: i32_ty,
            init: a,
            back: std::ptr::null_mut(),
            end: step,
            latch_cmp: std::ptr::null_mut(),
            latch_br: std::ptr::null_mut(),
            latch_kind,
        };

        let s = mk(CanonicalLatchKind::Signed).build_iv_add(b, a, step, c"iv.signed");
        let u = mk(CanonicalLatchKind::Unsigned).build_iv_add(b, s, step, c"iv.unsigned");
        let e = mk(CanonicalLatchKind::Eq).build_iv_add(b, u, step, c"iv.eq");
        LLVMBuildRet(b, e);
        LLVMDisposeBuilder(b);

        let ir_ptr = LLVMPrintValueToString(func);
        let ir = std::ffi::CStr::from_ptr(ir_ptr)
            .to_string_lossy()
            .into_owned();
        LLVMDisposeMessage(ir_ptr);

        assert!(
            ir.contains("%iv.signed = add nsw i32"),
            "Signed latch should preserve `add nsw`:\n{ir}"
        );
        assert!(
            ir.contains("%iv.unsigned = add i32"),
            "Unsigned latch must emit wrapping `add` without `nsw`:\n{ir}"
        );
        assert!(
            ir.contains("%iv.eq = add i32"),
            "Eq latch must emit wrapping `add` without `nsw`:\n{ir}"
        );

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn unknown_select_store_blocks_local_alloca_load_rematerialization() {
    // Regression: a store through a `select` between two local stack allocas
    // (either hoisted to the preheader or inside the loop) must classify as
    // `MemAccess::Unknown` (never `AudioOutput`) and must prevent
    // `is_rematerializable_iv_expr` from rematerializing loads from either
    // local alloca across stages.
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"select_store_test".as_ptr(), ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let i1_ty = LLVMInt1TypeInContext(ctx);
        let i64_ty = LLVMInt64TypeInContext(ctx);
        let void_ty = LLVMVoidTypeInContext(ctx);
        let mut fn_params = [ptr_ty, ptr_ty, ptr_ty, i1_ty, i64_ty];
        let fn_ty = LLVMFunctionType(void_ty, fn_params.as_mut_ptr(), 5, 0);
        let func = LLVMAddFunction(module, c"onda_process_sel_store".as_ptr(), fn_ty);

        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let state_p = LLVMGetParam(func, 0);
        let param_p = LLVMGetParam(func, 1);
        let out_p = LLVMGetParam(func, 2);
        let cond = LLVMGetParam(func, 3);
        let n = LLVMGetParam(func, 4);

        LLVMPositionBuilderAtEnd(b, pre);
        let arr_ty = LLVMArrayType2(f32_ty, 64);
        let alloca_a = LLVMBuildAlloca(b, arr_ty, c"a".as_ptr());
        let alloca_b = LLVMBuildAlloca(b, arr_ty, c"b".as_ptr());
        // Hoisted preheader select between two local stack allocas.
        let sel_base = LLVMBuildSelect(b, cond, alloca_a, alloca_b, c"sel.base".as_ptr());
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let iv = LLVMBuildPhi(b, i64_ty, c"iv".as_ptr());
        let zero64 = LLVMConstInt(i64_ty, 0, 0);

        // Load `a[iv]` (IV-indexed GEP rooted directly at `alloca_a`).
        let mut a_idxs = [zero64, iv];
        let a_gep =
            LLVMBuildInBoundsGEP2(b, arr_ty, alloca_a, a_idxs.as_mut_ptr(), 2, c"a.p".as_ptr());
        let a_val = LLVMBuildLoad2(b, f32_ty, a_gep, c"a.v".as_ptr());

        // Store to `sel_base[iv]` — may overwrite `a[iv]`!
        let mut s_idxs = [iv];
        let s_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, sel_base, s_idxs.as_mut_ptr(), 1, c"s.p".as_ptr());
        let st_sel = LLVMBuildStore(b, LLVMConstReal(f32_ty, 2.0), s_gep);

        let mut out_idxs = [iv];
        let out_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idxs.as_mut_ptr(), 1, c"op".as_ptr());
        LLVMBuildStore(b, a_val, out_gep);

        let iv_next = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i64_ty, 1, 0), c"iv.n".as_ptr());
        let mut iv_vs = [zero64, iv_next];
        let mut iv_bs = [pre, body];
        LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        let cmp = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntSLT, iv_next, n, c"c".as_ptr());
        LLVMBuildCondBr(b, cmp, body, exit);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRetVoid(b);
        LLVMDisposeBuilder(b);

        let loops = find_innermost_loops(func);
        assert_eq!(loops.len(), 1);
        let lp = &loops[0];

        // 1. Store through hoisted `select(cond, alloca_a, alloca_b)` must classify as Unknown.
        let acc = classify_mem_access(st_sel, true, iv, lp, state_p, param_p);
        assert!(
            matches!(acc, Some(MemAccess::Unknown)),
            "store through select of local allocas must classify as Unknown, not AudioOutput"
        );

        // 2. When `has_unknown_store` is true, `load a[iv]` must NOT be rematerializable.
        let written = HashMap::new();
        let remat_set = HashSet::from([a_gep]);
        assert!(
            !is_rematerializable_iv_expr(a_val, iv, &remat_set, &written, true, &lp.block_set),
            "local-alloca load must not rematerialize when loop contains an Unknown store"
        );

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn distribute_loop_maps_iv_back_and_rematerialized_phi_backedges_without_undef() {
    use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyFunction};
    use llvm_sys::core::{LLVMDisposeMessage, LLVMPrintValueToString};

    // Regression:
    // 1. An unguarded (`guard_bb == None`) distributed loop whose body uses
    //    `iv.back` directly must remap `iv.back` into each stage rather than
    //    leaving a reference that `erase_basic_block_safely(lp.header)` turns
    //    into `undef`.
    // 2. Non-IV PHIs whose backedges are `iv.phi`, `iv.back`, or a
    //    `remat_set` expression (with no other consumer in that stage) must
    //    pull those prerequisites into `stage_val_map` instead of leaving
    //    dangling references to `lp.header`.
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"dist_iv_remat_test".as_ptr(), ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let i64_ty = LLVMInt64TypeInContext(ctx);
        let void_ty = LLVMVoidTypeInContext(ctx);

        let mut sinf_params = [f32_ty];
        let sinf_ty = LLVMFunctionType(f32_ty, sinf_params.as_mut_ptr(), 1, 0);
        let sinf_fn = LLVMAddFunction(module, c"sinf".as_ptr(), sinf_ty);

        let mut fn_params = [ptr_ty, ptr_ty, ptr_ty];
        let fn_ty = LLVMFunctionType(void_ty, fn_params.as_mut_ptr(), 3, 0);
        let func = LLVMAddFunction(module, c"onda_process_dist_iv_remat".as_ptr(), fn_ty);

        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let out_p = LLVMGetParam(func, 2);

        LLVMPositionBuilderAtEnd(b, pre);
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let zero64 = LLVMConstInt(i64_ty, 0, 0);
        let one64 = LLVMConstInt(i64_ty, 1, 0);
        let iv = LLVMBuildPhi(b, i64_ty, c"iv".as_ptr());
        let p_iv = LLVMBuildPhi(b, i64_ty, c"p.iv".as_ptr());
        let p_back = LLVMBuildPhi(b, i64_ty, c"p.back".as_ptr());
        let p_remat = LLVMBuildPhi(b, i64_ty, c"p.remat".as_ptr());
        let acc_phi = LLVMBuildPhi(b, f32_ty, c"acc".as_ptr());

        let iv_next = LLVMBuildNSWAdd(b, iv, one64, c"iv.next".as_ptr());
        // Rematerializable IV expression (`add iv, 7`) consumed ONLY by `p_remat`'s backedge.
        let remat_expr = LLVMBuildAdd(b, iv, LLVMConstInt(i64_ty, 7, 0), c"remat.add".as_ptr());

        // Acyclic expensive math stage using `iv.back` directly in the body.
        let next_f = LLVMBuildSIToFP(b, iv_next, f32_ty, c"next.f".as_ptr());
        let mut sin_args = [next_f];
        let sin_v = LLVMBuildCall2(
            b,
            sinf_ty,
            sinf_fn,
            sin_args.as_mut_ptr(),
            1,
            c"sin.v".as_ptr(),
        );

        // Cyclic stage consuming `sin_v` plus the three PHIs backed by `iv`, `iv.back`, `remat_expr`.
        let s01 = LLVMBuildAdd(b, p_iv, p_back, c"s01".as_ptr());
        let s012 = LLVMBuildAdd(b, s01, p_remat, c"s012".as_ptr());
        let pf = LLVMBuildSIToFP(b, s012, f32_ty, c"pf".as_ptr());
        let term = LLVMBuildFAdd(b, sin_v, pf, c"term".as_ptr());
        let acc_next = LLVMBuildFAdd(
            b,
            LLVMBuildFMul(b, acc_phi, LLVMConstReal(f32_ty, 0.5), c"dec".as_ptr()),
            term,
            c"acc.n".as_ptr(),
        );

        let mut out_idxs = [iv];
        let out_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idxs.as_mut_ptr(), 1, c"op".as_ptr());
        LLVMBuildStore(b, acc_next, out_gep);

        let mut iv_vs = [zero64, iv_next];
        let mut iv_bs = [pre, body];
        LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        let mut piv_vs = [zero64, iv];
        LLVMAddIncoming(p_iv, piv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        let mut pback_vs = [zero64, iv_next];
        LLVMAddIncoming(p_back, pback_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        let mut premat_vs = [zero64, remat_expr];
        LLVMAddIncoming(p_remat, premat_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        let mut acc_vs = [LLVMConstReal(f32_ty, 0.0), acc_next];
        LLVMAddIncoming(acc_phi, acc_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);

        // Exact multiple of 64 (`0..256`) with 1 write and 0 reads -> `guard_bb == None`.
        let cmp = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntSLT,
            iv_next,
            LLVMConstInt(i64_ty, 256, 0),
            c"c".as_ptr(),
        );
        LLVMBuildCondBr(b, cmp, body, exit);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRetVoid(b);
        LLVMDisposeBuilder(b);

        let loops = find_innermost_loops(func);
        assert_eq!(loops.len(), 1);
        let tuning = TargetTuning::from_hardware(16, 16, 16, false, false);
        let mut visited = HashSet::new();
        let (changed, _) = distribute_loop(ctx, module, func, &loops[0], 256, tuning, &mut visited)
            .expect("distribute_loop should not error");
        assert!(
            changed,
            "expected 2-stage loop with sinf + cyclic PHIs to distribute"
        );
        assert_eq!(
            LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
            0,
            "distributed function IR must verify cleanly"
        );

        let ir_ptr = LLVMPrintValueToString(func);
        let ir = std::ffi::CStr::from_ptr(ir_ptr)
            .to_string_lossy()
            .into_owned();
        LLVMDisposeMessage(ir_ptr);
        assert!(
            !ir.contains("undef"),
            "unguarded distribution must not leak `undef` from erased header:\n{ir}"
        );

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn match_canonical_iv_rejects_in_loop_reused_latch_cmp() {
    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"iv_cmp_reuse".as_ptr(), ctx);
        let i32_ty = LLVMInt32TypeInContext(ctx);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let void_ty = LLVMVoidTypeInContext(ctx);
        let mut fn_params = [ptr_ty, i32_ty];
        let fn_ty = LLVMFunctionType(void_ty, fn_params.as_mut_ptr(), 2, 0);
        let func = LLVMAddFunction(module, c"onda_process_cmp_reuse".as_ptr(), fn_ty);

        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);
        let out_p = LLVMGetParam(func, 0);
        let n = LLVMGetParam(func, 1);

        LLVMPositionBuilderAtEnd(b, pre);
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
        let iv_next = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());
        let cmp = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntSLT, iv_next, n, c"c".as_ptr());
        let val = LLVMBuildSelect(
            b,
            cmp,
            LLVMConstReal(f32_ty, 1.0),
            LLVMConstReal(f32_ty, 0.0),
            c"sel".as_ptr(),
        );
        let mut idx = [iv];
        let gep = LLVMBuildInBoundsGEP2(b, f32_ty, out_p, idx.as_mut_ptr(), 1, c"p".as_ptr());
        LLVMBuildStore(b, val, gep);
        let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), iv_next];
        let mut iv_bs = [pre, body];
        LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        LLVMBuildCondBr(b, cmp, body, exit);

        LLVMPositionBuilderAtEnd(b, exit);
        LLVMBuildRetVoid(b);
        LLVMDisposeBuilder(b);

        let loops = find_innermost_loops(func);
        assert_eq!(loops.len(), 1);
        assert!(
            match_canonical_iv(&loops[0]).is_none(),
            "match_canonical_iv must reject latch_cmp reused inside the loop body"
        );

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn distribute_loop_marks_multi_store_write_only_local_alloca_cyclic() {
    use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyFunction};
    use llvm_sys::core::{LLVMDisposeMessage, LLVMPrintValueToString};

    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"dist_multi_alloca".as_ptr(), ctx);
        let f32_ty = LLVMFloatTypeInContext(ctx);
        let i64_ty = LLVMInt64TypeInContext(ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let void_ty = LLVMVoidTypeInContext(ctx);

        let mut sinf_params = [f32_ty];
        let sinf_ty = LLVMFunctionType(f32_ty, sinf_params.as_mut_ptr(), 1, 0);
        let sinf_fn = LLVMAddFunction(module, c"sinf".as_ptr(), sinf_ty);

        let mut fn_params = [ptr_ty, ptr_ty, ptr_ty];
        let fn_ty = LLVMFunctionType(void_ty, fn_params.as_mut_ptr(), 3, 0);
        let func = LLVMAddFunction(module, c"onda_process_multi_alloca".as_ptr(), fn_ty);

        let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
        let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
        let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);

        let state_p = LLVMGetParam(func, 0);
        let out_p = LLVMGetParam(func, 2);

        // Stack buffer `[257 x float]` written at BOTH `buf[iv]` and `buf[iv + 1]`
        // (cross-iteration WAW dependence at distance 1), read only after the loop.
        LLVMPositionBuilderAtEnd(b, pre);
        let buf_ty = LLVMArrayType2(f32_ty, 257);
        let buf = LLVMBuildAlloca(b, buf_ty, c"buf".as_ptr());
        LLVMBuildBr(b, body);

        LLVMPositionBuilderAtEnd(b, body);
        let zero64 = LLVMConstInt(i64_ty, 0, 0);
        let one64 = LLVMConstInt(i64_ty, 1, 0);
        let iv = LLVMBuildPhi(b, i64_ty, c"iv".as_ptr());
        let acc_phi = LLVMBuildPhi(b, f32_ty, c"acc".as_ptr());
        let iv_next = LLVMBuildNSWAdd(b, iv, one64, c"iv.n".as_ptr());

        let iv_f = LLVMBuildSIToFP(b, iv, f32_ty, c"iv.f".as_ptr());
        let mut sin_args = [iv_f];
        let sin_v = LLVMBuildCall2(
            b,
            sinf_ty,
            sinf_fn,
            sin_args.as_mut_ptr(),
            1,
            c"sin.v".as_ptr(),
        );
        let sin_v2 = LLVMBuildFAdd(b, sin_v, LLVMConstReal(f32_ty, 1.0), c"sin.v2".as_ptr());

        // Two overlapping affine stores into write-only `buf`.
        let mut idx0 = [zero64, iv];
        let p0 = LLVMBuildInBoundsGEP2(b, buf_ty, buf, idx0.as_mut_ptr(), 2, c"bp0".as_ptr());
        LLVMBuildStore(b, sin_v, p0);
        let mut idx1 = [zero64, iv_next];
        let p1 = LLVMBuildInBoundsGEP2(b, buf_ty, buf, idx1.as_mut_ptr(), 2, c"bp1".as_ptr());
        LLVMBuildStore(b, sin_v2, p1);

        // Cyclic state accumulator so `distribute_loop` distributes the `sinf` stage.
        let acc_next = LLVMBuildFAdd(
            b,
            LLVMBuildFMul(b, acc_phi, LLVMConstReal(f32_ty, 0.5), c"dec".as_ptr()),
            sin_v,
            c"acc.n".as_ptr(),
        );
        let mut out_idx = [iv];
        let out_gep =
            LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idx.as_mut_ptr(), 1, c"op".as_ptr());
        LLVMBuildStore(b, acc_next, out_gep);

        let mut iv_vs = [zero64, iv_next];
        let mut iv_bs = [pre, body];
        LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
        let mut acc_vs = [LLVMConstReal(f32_ty, 0.0), acc_next];
        LLVMAddIncoming(acc_phi, acc_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);

        let cmp = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntSLT,
            iv_next,
            LLVMConstInt(i64_ty, 256, 0),
            c"c".as_ptr(),
        );
        LLVMBuildCondBr(b, cmp, body, exit);

        LLVMPositionBuilderAtEnd(b, exit);
        let mut ex_idx = [zero64, LLVMConstInt(i64_ty, 10, 0)];
        let ex_p = LLVMBuildInBoundsGEP2(b, buf_ty, buf, ex_idx.as_mut_ptr(), 2, c"exp".as_ptr());
        let ex_v = LLVMBuildLoad2(b, f32_ty, ex_p, c"exv".as_ptr());
        LLVMBuildStore(b, ex_v, state_p);
        LLVMBuildRetVoid(b);
        LLVMDisposeBuilder(b);

        let loops = find_innermost_loops(func);
        assert_eq!(loops.len(), 1);
        let tuning = TargetTuning::from_hardware(16, 16, 16, false, false);
        let mut visited = HashSet::new();
        let (changed, _) = distribute_loop(ctx, module, func, &loops[0], 256, tuning, &mut visited)
            .expect("distribute_loop should not error");
        assert_eq!(
            LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
            0,
            "function IR must verify cleanly"
        );
        if changed {
            let ir_ptr = LLVMPrintValueToString(func);
            let ir = std::ffi::CStr::from_ptr(ir_ptr)
                .to_string_lossy()
                .into_owned();
            LLVMDisposeMessage(ir_ptr);
            // Any store into `%bp0` or `%bp1` must NOT carry `!llvm.access.group`.
            for line in ir.lines() {
                if line.contains("store float") && (line.contains("%bp0") || line.contains("%bp1"))
                {
                    assert!(
                        !line.contains("llvm.access.group"),
                        "multi-store write-only LocalAlloca must not be marked parallel:\n{line}\nFull IR:\n{ir}"
                    );
                }
            }
        }

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn canonical_iv_const_trip_count_respects_i32_width_and_32bit_audio_guard() {
    use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyFunction};
    use llvm_sys::core::{LLVMDisposeMessage, LLVMPrintValueToString};

    unsafe {
        let ctx = LLVMContextCreate();
        let module = LLVMModuleCreateWithNameInContext(c"iv_32bit_test".as_ptr(), ctx);
        LLVMSetDataLayout(module, c"e-m:e-p:32:32-i64:64-n32:64-S128".as_ptr());
        let i32_ty = LLVMInt32TypeInContext(ctx);
        let i64_ty = LLVMInt64TypeInContext(ctx);
        let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
        let i1_ty = LLVMInt1TypeInContext(ctx);

        let mk_iv = |ty, init, end, latch_kind| CanonicalIv {
            phi: std::ptr::null_mut(),
            ty,
            init,
            back: std::ptr::null_mut(),
            end,
            latch_cmp: std::ptr::null_mut(),
            latch_br: std::ptr::null_mut(),
            latch_kind,
        };

        // 1. Wrapping `i32` Eq latch (`init = 10, end = 5`) must NOT return `2^64 - 5`.
        let wrap_eq = mk_iv(
            i32_ty,
            LLVMConstInt(i32_ty, 10, 0),
            LLVMConstInt(i32_ty, 5, 0),
            CanonicalLatchKind::Eq,
        );
        assert_eq!(wrap_eq.const_trip_count(), None);
        let eq_same = mk_iv(
            i32_ty,
            LLVMConstInt(i32_ty, 5, 0),
            LLVMConstInt(i32_ty, 5, 0),
            CanonicalLatchKind::Eq,
        );
        assert_eq!(eq_same.const_trip_count(), None);
        let eq_ok = mk_iv(
            i32_ty,
            LLVMConstInt(i32_ty, 0, 0),
            LLVMConstInt(i32_ty, 64, 0),
            CanonicalLatchKind::Eq,
        );
        assert_eq!(eq_ok.const_trip_count(), Some(64));

        // 2. 32-bit target (`p:32:32`) with `i64` IV (`iv_bits > ptr_bits`) must
        //    emit a verified range-fit + `trunc i64 -> i32` audio disjoint guard.
        let mut params = [ptr_ty, ptr_ty, i64_ty];
        let fn_ty = LLVMFunctionType(i1_ty, params.as_mut_ptr(), 3, 0);
        let func = LLVMAddFunction(module, c"guard32".as_ptr(), fn_ty);
        let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
        let b = LLVMCreateBuilderInContext(ctx);
        LLVMPositionBuilderAtEnd(b, entry);
        let w = LLVMGetParam(func, 0);
        let r = LLVMGetParam(func, 1);
        let end64 = LLVMGetParam(func, 2);
        let iv64 = mk_iv(
            i64_ty,
            LLVMConstInt(i64_ty, 0, 0),
            end64,
            CanonicalLatchKind::Unsigned,
        );
        let plan = AudioAliasGuardPlan::new(&[(w, 4)], &[(r, 4)], &iv64, None)
            .expect("32-bit target plan");
        let ok = plan.emit(ctx, module, b, &iv64).expect("emitted guard");
        LLVMBuildRet(b, ok);
        LLVMDisposeBuilder(b);

        assert_eq!(
            LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
            0
        );
        let ir_ptr = LLVMPrintValueToString(func);
        let ir = std::ffi::CStr::from_ptr(ir_ptr)
            .to_string_lossy()
            .into_owned();
        LLVMDisposeMessage(ir_ptr);
        assert!(
            ir.contains("trunc i64") && ir.contains("to i32") && ir.contains("iv.max"),
            "32-bit target with i64 IV must check pointer-width fit and truncate trip to i32:\n{ir}"
        );

        // 3. Signed `i32` IV on 64-bit must use `icmp slt` (`iv.pos`), NOT unsigned `ugt`,
        //    so negative `end` (e.g. `init = 0, end = -5`) is rejected and `init < 0 < end` works.
        LLVMSetDataLayout(module, c"e-m:e-p:64:64-i64:64-n8:16:32:64-S128".as_ptr());
        let mut sparams = [ptr_ty, ptr_ty, i32_ty, i32_ty];
        let sfn_ty = LLVMFunctionType(i1_ty, sparams.as_mut_ptr(), 4, 0);
        let sfunc = LLVMAddFunction(module, c"guard_signed".as_ptr(), sfn_ty);
        let sentry = LLVMAppendBasicBlockInContext(ctx, sfunc, c"entry".as_ptr());
        let sb = LLVMCreateBuilderInContext(ctx);
        LLVMPositionBuilderAtEnd(sb, sentry);
        let sw = LLVMGetParam(sfunc, 0);
        let sr = LLVMGetParam(sfunc, 1);
        let s_init = LLVMGetParam(sfunc, 2);
        let s_end = LLVMGetParam(sfunc, 3);
        let iv_signed = mk_iv(i32_ty, s_init, s_end, CanonicalLatchKind::Signed);
        let splan = AudioAliasGuardPlan::new(&[(sw, 4)], &[(sr, 4)], &iv_signed, None)
            .expect("signed i32 plan");
        let sok = splan
            .emit(ctx, module, sb, &iv_signed)
            .expect("signed guard");
        LLVMBuildRet(sb, sok);
        LLVMDisposeBuilder(sb);

        assert_eq!(
            LLVMVerifyFunction(sfunc, LLVMVerifierFailureAction::LLVMReturnStatusAction),
            0
        );
        let sir_ptr = LLVMPrintValueToString(sfunc);
        let sir = std::ffi::CStr::from_ptr(sir_ptr)
            .to_string_lossy()
            .into_owned();
        LLVMDisposeMessage(sir_ptr);
        assert!(
            sir.contains("icmp slt i32") && !sir.contains("icmp ugt i32"),
            "Signed CanonicalLatchKind must guard positive trip with `icmp slt`, not unsigned `ugt`:\n{sir}"
        );

        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
    }
}

#[test]
fn cyclic_to_cyclic_vector_stage_buffer_uses_datalayout_alignment_and_size() {
    use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyFunction};
    use llvm_sys::core::{LLVMDisposeMessage, LLVMPrintValueToString};

    unsafe {
        for (lanes, expected_alloca_align, expected_access_align) in
            [(8u32, 32u32, 32u32), (3u32, 16u32, 16u32)]
        {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"vec_buf_align".as_ptr(), ctx);
            LLVMSetDataLayout(module, c"e-m:e-p:64:64-i64:64-n8:16:32:64-S128".as_ptr());
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let i64_ty = LLVMInt64TypeInContext(ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let vec_ty = LLVMVectorType(f32_ty, lanes);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);

            // Build two cyclic stages separated by high FP pressure (`> 12` FP PHIs)
            // connected by a `<lanes x float>` cyclic-to-cyclic inter-stage edge
            // under 16-byte `chunk_buffer_align()` (SSE2/ARM64 NEON tuning).
            let mut params = [ptr_ty, ptr_ty, ptr_ty, ptr_ty];
            let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), params.as_mut_ptr(), 4, 0);
            let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let state_p = LLVMGetParam(func, 0);
            let out_p = LLVMGetParam(func, 3);
            LLVMPositionBuilderAtEnd(b, pre);
            let zero_v = LLVMConstNull(vec_ty);
            let zero_f = LLVMConstReal(f32_ty, 0.0);
            let c_half = LLVMConstReal(f32_ty, 0.5);
            let mut ones = vec![c_half; lanes as usize];
            let v_half = LLVMConstVector(ones.as_mut_ptr(), lanes);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv = LLVMBuildPhi(b, i64_ty, c"iv".as_ptr());
            let v0 = LLVMBuildPhi(b, vec_ty, c"v0".as_ptr());
            let s0_count = if lanes == 8 { 15usize } else { 17usize };
            let mut s0_phi_vals = Vec::with_capacity(s0_count);
            for _ in 0..s0_count {
                s0_phi_vals.push(LLVMBuildPhi(b, f32_ty, c"p0".as_ptr()));
            }
            let v1 = LLVMBuildPhi(b, vec_ty, c"v1".as_ptr());
            let mut s1_phi_vals = Vec::with_capacity(16);
            for _ in 0..16 {
                s1_phi_vals.push(LLVMBuildPhi(b, f32_ty, c"p1".as_ptr()));
            }

            // Stage 0 (cyclic): 16 scalar PHIs feeding into vector recurrence `v0`
            // so Stage 0 reaches `max_stage_fp_states` (18) and MUST split before `v1`,
            // forcing `<lanes x float>` (`v0_n`) across the cyclic-to-cyclic stage boundary.
            let mut s0_phis = Vec::new();
            let mut s0_acc = c_half;
            for p in s0_phi_vals {
                let pn = LLVMBuildFAdd(
                    b,
                    LLVMBuildFMul(b, p, c_half, c"m0".as_ptr()),
                    s0_acc,
                    c"a0".as_ptr(),
                );
                s0_phis.push((p, pn));
                s0_acc = pn;
            }
            let v0_in = LLVMBuildInsertElement(
                b,
                v_half,
                s0_acc,
                LLVMConstInt(i32_ty, 0, 0),
                c"v0i".as_ptr(),
            );
            let v0_n = LLVMBuildFAdd(
                b,
                LLVMBuildFMul(b, v0, v_half, c"v0m".as_ptr()),
                v0_in,
                c"v0n".as_ptr(),
            );
            // Stage 1 (cyclic): consumes `v0_n` directly as `<lanes x float>` (cyclic -> cyclic!)
            // plus 16 more FP PHIs so total FP pressure forces a stage split across `v0_n`.
            let v1_n = LLVMBuildFAdd(
                b,
                LLVMBuildFMul(b, v1, v_half, c"v1m".as_ptr()),
                v0_n,
                c"v1n".as_ptr(),
            );
            let mut s1_phis = Vec::new();
            let mut s1_acc =
                LLVMBuildExtractElement(b, v1_n, LLVMConstInt(i32_ty, 0, 0), c"v1e".as_ptr());
            for p in s1_phi_vals {
                let pn = LLVMBuildFAdd(
                    b,
                    LLVMBuildFMul(b, p, c_half, c"m1".as_ptr()),
                    s1_acc,
                    c"a1".as_ptr(),
                );
                s1_phis.push((p, pn));
                s1_acc = pn;
            }
            let sum_out = LLVMBuildFAdd(b, s0_acc, s1_acc, c"sout".as_ptr());
            let mut oidx = [iv];
            let op = LLVMBuildInBoundsGEP2(b, f32_ty, out_p, oidx.as_mut_ptr(), 1, c"op".as_ptr());
            LLVMBuildStore(b, sum_out, op);

            let iv_n = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i64_ty, 1, 0), c"ivn".as_ptr());
            let cmp = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntULT,
                iv_n,
                LLVMConstInt(i64_ty, 128, 0),
                c"cmp".as_ptr(),
            );
            LLVMBuildCondBr(b, cmp, body, exit);

            let mut bbs = [pre, body];
            let mut iv_vs = [LLVMConstInt(i64_ty, 0, 0), iv_n];
            LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
            let mut v0_vs = [zero_v, v0_n];
            LLVMAddIncoming(v0, v0_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
            let mut v1_vs = [zero_v, v1_n];
            LLVMAddIncoming(v1, v1_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
            for (p, pn) in s0_phis.into_iter().chain(s1_phis) {
                let mut vs = [zero_f, pn];
                LLVMAddIncoming(p, vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
            }

            LLVMPositionBuilderAtEnd(b, exit);
            LLVMBuildStore(b, sum_out, state_p);
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            let loops = find_innermost_loops(func);
            assert_eq!(loops.len(), 1);
            // 16B `chunk_buffer_align()` (SSE2/NEON) with 16 FP regs to force pressure split.
            let tuning = TargetTuning::from_hardware(16, 16, 16, false, false);
            let mut visited = HashSet::new();
            let (changed, _) =
                distribute_loop(ctx, module, func, &loops[0], 128, tuning, &mut visited)
                    .expect("distribute_loop should succeed");
            assert!(changed, "lanes={lanes}: expected cyclic-to-cyclic split");
            assert_eq!(
                LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0,
                "lanes={lanes}: distributed IR must verify cleanly"
            );

            // Inspect entry alloca alignments and dist.buf load/store alignments.
            let mut vec_alloca_align = None;
            let mut cur = LLVMGetFirstInstruction(pre);
            while !cur.is_null() {
                if LLVMGetInstructionOpcode(cur) == LLVMOpcode::LLVMAlloca {
                    let aty = LLVMGetAllocatedType(cur);
                    if LLVMGetTypeKind(aty) == LLVMTypeKind::LLVMArrayTypeKind
                        && LLVMGetElementType(aty) == vec_ty
                    {
                        vec_alloca_align = Some(LLVMGetAlignment(cur));
                    }
                }
                cur = LLVMGetNextInstruction(cur);
            }
            assert_eq!(
                vec_alloca_align,
                Some(expected_alloca_align),
                "lanes={lanes}: vector alloca alignment must be >= DataLayout ABI align"
            );

            let ir_ptr = LLVMPrintValueToString(func);
            let ir = std::ffi::CStr::from_ptr(ir_ptr)
                .to_string_lossy()
                .into_owned();
            LLVMDisposeMessage(ir_ptr);
            assert!(
                ir.contains(&format!("align {expected_access_align}")),
                "lanes={lanes}: expected align {expected_access_align} on vector buffer load/store:\n{ir}"
            );
            assert!(
                !ir.contains("align 12"),
                "lanes={lanes}: must never emit non-power-of-two align 12:\n{ir}"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }
}

#[test]
fn distribute_loop_declines_when_vector_stage_buffers_exceed_stack_budget() {
    // Two coupled 10-PHI cyclic vector SCCs (`v0` -> `v1`) force a pressure
    // split with exactly 10 cyclic-to-cyclic `<W x double>` edges across the
    // stage boundary (`10 <= max_buffer_edges`).
    // - `W = 4` (32 B/elem * 64 frames * 10 edges = 20 KiB <= 32 KiB): distributes.
    // - `W = 8` (64 B/elem * 64 frames * 10 edges = 40 KiB >  32 KiB): declines
    //   cleanly without allocating entry-block stack buffers.
    for (lanes, expect_changed) in [(4u32, true), (8u32, false)] {
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"dist_stack_cap".as_ptr(), ctx);
            LLVMSetDataLayout(module, c"e-m:e-p:64:64-i64:64-n8:16:32:64-S128".as_ptr());
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let i64_ty = LLVMInt64TypeInContext(ctx);
            let f64_ty = LLVMDoubleTypeInContext(ctx);
            let vec_ty = LLVMVectorType(f64_ty, lanes);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);

            let mut params = [ptr_ty, ptr_ty, ptr_ty, ptr_ty];
            let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), params.as_mut_ptr(), 4, 0);
            let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let state_p = LLVMGetParam(func, 0);
            let out_p = LLVMGetParam(func, 3);
            LLVMPositionBuilderAtEnd(b, pre);
            let zero_v = LLVMConstNull(vec_ty);
            let c_half = LLVMConstReal(f64_ty, 0.5);
            let mut halves = vec![c_half; lanes as usize];
            let v_half = LLVMConstVector(halves.as_mut_ptr(), lanes);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv = LLVMBuildPhi(b, i64_ty, c"iv".as_ptr());
            let mut v0s = Vec::with_capacity(10);
            for _ in 0..10 {
                v0s.push(LLVMBuildPhi(b, vec_ty, c"v0".as_ptr()));
            }
            let mut v1s = Vec::with_capacity(10);
            for _ in 0..10 {
                v1s.push(LLVMBuildPhi(b, vec_ty, c"v1".as_ptr()));
            }

            // Couple `v0[0..10]` into one cyclic SCC so all 10 `v0_next` values
            // belong to Stage 0 and cross into Stage 1.
            let mut v0_nexts = Vec::with_capacity(10);
            for k in 0..10 {
                let prev = v0s[(k + 1) % 10];
                let m = LLVMBuildFMul(b, v0s[k], v_half, c"m0".as_ptr());
                let n = LLVMBuildFAdd(b, m, prev, c"n0".as_ptr());
                v0_nexts.push(n);
            }
            // Couple `v1[0..10]` into a second cyclic SCC consuming every `v0_next[k]`.
            let mut v1_nexts = Vec::with_capacity(10);
            let mut acc = zero_v;
            for k in 0..10 {
                let prev = v1s[(k + 1) % 10];
                let m = LLVMBuildFMul(b, v1s[k], v_half, c"m1".as_ptr());
                let c = LLVMBuildFAdd(b, m, prev, c"c1".as_ptr());
                let n = LLVMBuildFAdd(b, c, v0_nexts[k], c"n1".as_ptr());
                acc = LLVMBuildFAdd(b, acc, n, c"acc".as_ptr());
                v1_nexts.push(n);
            }
            let out_s = LLVMBuildExtractElement(b, acc, LLVMConstInt(i32_ty, 0, 0), c"el".as_ptr());
            let mut oidx = [iv];
            let op = LLVMBuildInBoundsGEP2(b, f64_ty, out_p, oidx.as_mut_ptr(), 1, c"op".as_ptr());
            LLVMBuildStore(b, out_s, op);

            let iv_n = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i64_ty, 1, 0), c"ivn".as_ptr());
            let cmp = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntULT,
                iv_n,
                LLVMConstInt(i64_ty, 128, 0),
                c"cmp".as_ptr(),
            );
            LLVMBuildCondBr(b, cmp, body, exit);

            let mut bbs = [pre, body];
            let mut iv_vs = [LLVMConstInt(i64_ty, 0, 0), iv_n];
            LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
            for (p, n) in v0s.into_iter().zip(v0_nexts) {
                let mut vs = [zero_v, n];
                LLVMAddIncoming(p, vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
            }
            for (p, n) in v1s.into_iter().zip(v1_nexts) {
                let mut vs = [zero_v, n];
                LLVMAddIncoming(p, vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
            }

            LLVMPositionBuilderAtEnd(b, exit);
            LLVMBuildStore(b, out_s, state_p);
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            let loops = find_innermost_loops(func);
            assert_eq!(loops.len(), 1);
            let tuning = TargetTuning::from_hardware(32, 16, 16, true, true);
            let mut visited = HashSet::new();
            let (changed, _) =
                distribute_loop(ctx, module, func, &loops[0], 128, tuning, &mut visited)
                    .expect("distribute_loop should not error");
            assert_eq!(
                changed, expect_changed,
                "lanes={lanes}: unexpected distribute_loop decision under 32 KiB stack budget"
            );
            assert_eq!(
                llvm_sys::analysis::LLVMVerifyFunction(
                    func,
                    llvm_sys::analysis::LLVMVerifierFailureAction::LLVMReturnStatusAction,
                ),
                0,
                "lanes={lanes}: IR must verify cleanly"
            );
            if !expect_changed {
                let mut cur = LLVMGetFirstInstruction(pre);
                while !cur.is_null() {
                    assert_ne!(
                        LLVMGetInstructionOpcode(cur),
                        LLVMOpcode::LLVMAlloca,
                        "lanes={lanes}: declined distribution must not leave entry allocas behind"
                    );
                    cur = LLVMGetNextInstruction(cur);
                }
            }

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }
}
