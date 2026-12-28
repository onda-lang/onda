//! Version pointwise audio loops for disjoint or exactly equal bindings. The
//! MIR proof concerns iteration independence, not pointer noalias or FP order.
use super::*;

impl FunctionEmitter<'_, '_> {
    pub(super) unsafe fn lower_pointwise_loop(
        &mut self,
        body: &Block,
    ) -> Result<bool, MirCodegenError> {
        if self.parallel_loop.is_some() {
            return Ok(false);
        }
        let Some(plan) = self.loops.pointwise_audio_loop(body) else {
            return Ok(false);
        };
        if plan.ports.len() < 2 {
            return Ok(false);
        }
        let context = self.module.context;
        let guard = append_block(context, self.declaration.value, "audio_alias_guard")?;
        let parallel = append_block(context, self.declaration.value, "audio_independent")?;
        let scalar = append_block(context, self.declaration.value, "audio_overlap")?;
        let merge = append_block(context, self.declaration.value, "audio_loop_done")?;
        let limit = self.lower_value(onda_mir::counted_loop(body).unwrap().limit)?;
        let enough = LLVMBuildICmp(
            self.builder,
            LLVMIntPredicate::LLVMIntSGE,
            limit,
            LLVMConstInt(LLVMTypeOf(limit), 2, 0),
            c"audio_multiple_frames".as_ptr(),
        );
        // A zero-frame process call need not dereference its audio tables.
        LLVMBuildCondBr(self.builder, enough, guard, scalar);
        LLVMPositionBuilderAtEnd(self.builder, guard);
        let integer = llvm_sys::target::LLVMIntPtrTypeInContext(
            context,
            llvm_sys::target::LLVMGetModuleDataLayout(self.module.module),
        );
        let mut pointers = Vec::new();
        for port in &plan.ports {
            let (field, index) = match *port {
                onda_mir::AudioPort::Input(id) => (0, self.module.layouts.input_bases[id.index()]),
                onda_mir::AudioPort::Output(id) => {
                    (1, self.module.layouts.output_bases[id.index()])
                }
            };
            let port = LLVMConstInt(LLVMInt32TypeInContext(context), index as u64, 0);
            let pointer = self.audio_channel_ptr(field, port)?;
            pointers.push(LLVMBuildPtrToInt(
                self.builder,
                pointer,
                integer,
                c"audio_address".as_ptr(),
            ));
        }
        let extent = LLVMConstInt(
            integer,
            u64::from(self.module.program.config.block_size) * scalar_store_size(plan.scalar),
            0,
        );
        // For wide multi-channel processors (e.g. HOA decoders/mixers), check
        // the common contiguous-planar disjoint layout in O(I + O) first and
        // fall back to the exact O(N^2) pairwise equal-or-disjoint check only
        // when channels are in-place or out of address order.
        let mut used_cold_pairwise = false;
        if pointers.len() > 4 {
            let mut out_ptrs = Vec::new();
            let mut in_ptrs = Vec::new();
            let mut out_indices = Vec::new();
            let mut in_indices = Vec::new();
            for (&port, &addr) in plan.ports.iter().zip(&pointers) {
                match port {
                    onda_mir::AudioPort::Output(id) => {
                        out_ptrs.push(addr);
                        out_indices.push(self.module.layouts.output_bases[id.index()]);
                    }
                    onda_mir::AudioPort::Input(id) => {
                        in_ptrs.push(addr);
                        in_indices.push(self.module.layouts.input_bases[id.index()]);
                    }
                }
            }
            if !out_ptrs.is_empty() {
                // Lean O(I + O) fast path covering monotonically ascending
                // pairwise-disjoint output buffers with either separate
                // non-overlapping inputs or exact in-place (`in[k] == out[k]`).
                // Keeping this check single-direction avoids register spills in
                // the entry block; descending or non-monotonic layouts fall
                // through to the vectorized `__onda_audio_ports_independent`.
                let mut fast_safe = LLVMConstInt(LLVMInt1TypeInContext(context), 1, 0);
                for k in 1..out_ptrs.len() {
                    let gt = LLVMBuildICmp(
                        self.builder,
                        LLVMIntPredicate::LLVMIntUGT,
                        out_ptrs[k],
                        out_ptrs[k - 1],
                        c"audio_out_gt".as_ptr(),
                    );
                    let gap_asc = LLVMBuildSub(
                        self.builder,
                        out_ptrs[k],
                        out_ptrs[k - 1],
                        c"audio_out_gap".as_ptr(),
                    );
                    let far_asc = LLVMBuildICmp(
                        self.builder,
                        LLVMIntPredicate::LLVMIntUGE,
                        gap_asc,
                        extent,
                        c"audio_out_far".as_ptr(),
                    );
                    let ok_asc = LLVMBuildAnd(self.builder, gt, far_asc, c"audio_out_ok".as_ptr());
                    fast_safe =
                        LLVMBuildAnd(self.builder, fast_safe, ok_asc, c"audio_out_asc".as_ptr());
                }
                if !in_ptrs.is_empty() {
                    let exact_in_place = if in_ptrs.len() == out_ptrs.len() {
                        let mut eq_all = LLVMConstInt(LLVMInt1TypeInContext(context), 1, 0);
                        for k in 0..out_ptrs.len() {
                            let eq = LLVMBuildICmp(
                                self.builder,
                                LLVMIntPredicate::LLVMIntEQ,
                                in_ptrs[k],
                                out_ptrs[k],
                                c"audio_ip_eq".as_ptr(),
                            );
                            eq_all =
                                LLVMBuildAnd(self.builder, eq_all, eq, c"audio_ip_all".as_ptr());
                        }
                        Some(eq_all)
                    } else {
                        None
                    };
                    // Balanced binary tree reduction keeps min/max latency O(log I).
                    let mut mins = in_ptrs.clone();
                    let mut maxs = in_ptrs;
                    while mins.len() > 1 {
                        let mut next_mins = Vec::with_capacity(mins.len().div_ceil(2));
                        let mut next_maxs = Vec::with_capacity(maxs.len().div_ceil(2));
                        let mut idx = 0;
                        while idx + 1 < mins.len() {
                            let lt = LLVMBuildICmp(
                                self.builder,
                                LLVMIntPredicate::LLVMIntULT,
                                mins[idx + 1],
                                mins[idx],
                                c"audio_in_lt".as_ptr(),
                            );
                            next_mins.push(LLVMBuildSelect(
                                self.builder,
                                lt,
                                mins[idx + 1],
                                mins[idx],
                                c"audio_in_min".as_ptr(),
                            ));
                            let gt = LLVMBuildICmp(
                                self.builder,
                                LLVMIntPredicate::LLVMIntUGT,
                                maxs[idx + 1],
                                maxs[idx],
                                c"audio_in_gt".as_ptr(),
                            );
                            next_maxs.push(LLVMBuildSelect(
                                self.builder,
                                gt,
                                maxs[idx + 1],
                                maxs[idx],
                                c"audio_in_max".as_ptr(),
                            ));
                            idx += 2;
                        }
                        if idx < mins.len() {
                            next_mins.push(mins[idx]);
                            next_maxs.push(maxs[idx]);
                        }
                        mins = next_mins;
                        maxs = next_maxs;
                    }
                    let min_in = mins[0];
                    let max_in = maxs[0];
                    let first_out = out_ptrs[0];
                    let last_out = out_ptrs[out_ptrs.len() - 1];
                    let in_before = LLVMBuildAnd(
                        self.builder,
                        LLVMBuildICmp(
                            self.builder,
                            LLVMIntPredicate::LLVMIntUGT,
                            first_out,
                            max_in,
                            c"audio_in_bef_gt".as_ptr(),
                        ),
                        LLVMBuildICmp(
                            self.builder,
                            LLVMIntPredicate::LLVMIntUGE,
                            LLVMBuildSub(
                                self.builder,
                                first_out,
                                max_in,
                                c"audio_in_bef_gap".as_ptr(),
                            ),
                            extent,
                            c"audio_in_bef_far".as_ptr(),
                        ),
                        c"audio_in_before".as_ptr(),
                    );
                    let in_after = LLVMBuildAnd(
                        self.builder,
                        LLVMBuildICmp(
                            self.builder,
                            LLVMIntPredicate::LLVMIntUGT,
                            min_in,
                            last_out,
                            c"audio_in_aft_gt".as_ptr(),
                        ),
                        LLVMBuildICmp(
                            self.builder,
                            LLVMIntPredicate::LLVMIntUGE,
                            LLVMBuildSub(
                                self.builder,
                                min_in,
                                last_out,
                                c"audio_in_aft_gap".as_ptr(),
                            ),
                            extent,
                            c"audio_in_aft_far".as_ptr(),
                        ),
                        c"audio_in_after".as_ptr(),
                    );
                    let mut in_ok =
                        LLVMBuildOr(self.builder, in_before, in_after, c"audio_in_ok".as_ptr());
                    if let Some(ip_ok) = exact_in_place {
                        in_ok = LLVMBuildOr(self.builder, in_ok, ip_ok, c"audio_in_ip_ok".as_ptr());
                    }
                    fast_safe =
                        LLVMBuildAnd(self.builder, fast_safe, in_ok, c"audio_fast_safe".as_ptr());
                }
                let pairwise_bb =
                    append_block(context, self.declaration.value, "audio_alias_pairwise")?;
                let fast_br = LLVMBuildCondBr(self.builder, fast_safe, parallel, pairwise_bb);
                super::inline_math::mark_likely_branch(context, fast_br);
                LLVMPositionBuilderAtEnd(self.builder, pairwise_bb);

                // Keep the cold O(N^2) pairwise fallback out-of-line in a
                // `noinline cold` helper when the port table covers dense
                // `0..I` and `0..O`, preventing LLVM from hoisting vector
                // shuffles and stack spills of the pairwise check into the
                // fast-path entry prologue.
                in_indices.sort_unstable();
                out_indices.sort_unstable();
                let dense_in = in_indices.iter().enumerate().all(|(i, &v)| i == v);
                let dense_out = out_indices.iter().enumerate().all(|(i, &v)| i == v);
                if dense_in && dense_out {
                    let in_table = if in_indices.is_empty() {
                        LLVMConstPointerNull(self.module.ptr_ty)
                    } else {
                        load_context_field(
                            self.module,
                            self.builder,
                            self.runtime_context,
                            0,
                            "audio_in_table",
                        )?
                    };
                    let out_table = load_context_field(
                        self.module,
                        self.builder,
                        self.runtime_context,
                        1,
                        "audio_out_table",
                    )?;
                    let safe = emit_audio_ports_independent_call(
                        context,
                        self.module.module,
                        self.builder,
                        self.module.ptr_ty,
                        integer,
                        in_table,
                        in_indices.len() as u32,
                        out_table,
                        out_indices.len() as u32,
                        extent,
                    )?;
                    let br = LLVMBuildCondBr(self.builder, safe, parallel, scalar);
                    super::inline_math::mark_likely_branch(context, br);
                    used_cold_pairwise = true;
                }
            }
        }
        if !used_cold_pairwise {
            let mut safe = LLVMConstInt(LLVMInt1TypeInContext(context), 1, 0);
            for i in 0..pointers.len() {
                for j in i + 1..pointers.len() {
                    if matches!(
                        (plan.ports[i], plan.ports[j]),
                        (onda_mir::AudioPort::Input(_), onda_mir::AudioPort::Input(_))
                    ) {
                        continue;
                    }
                    let (a, b) = (pointers[i], pointers[j]);
                    let equal = LLVMBuildICmp(
                        self.builder,
                        LLVMIntPredicate::LLVMIntEQ,
                        a,
                        b,
                        c"audio_equal".as_ptr(),
                    );
                    let before = LLVMBuildICmp(
                        self.builder,
                        LLVMIntPredicate::LLVMIntULT,
                        a,
                        b,
                        c"audio_before".as_ptr(),
                    );
                    let ab = LLVMBuildSub(self.builder, b, a, c"audio_distance_ab".as_ptr());
                    let ba = LLVMBuildSub(self.builder, a, b, c"audio_distance_ba".as_ptr());
                    let distance =
                        LLVMBuildSelect(self.builder, before, ab, ba, c"audio_distance".as_ptr());
                    let disjoint = LLVMBuildICmp(
                        self.builder,
                        LLVMIntPredicate::LLVMIntUGE,
                        distance,
                        extent,
                        c"audio_disjoint".as_ptr(),
                    );
                    let pair = LLVMBuildOr(
                        self.builder,
                        equal,
                        disjoint,
                        c"audio_pair_independent".as_ptr(),
                    );
                    safe = LLVMBuildAnd(
                        self.builder,
                        safe,
                        pair,
                        c"audio_independent_bindings".as_ptr(),
                    );
                }
            }
            let br = LLVMBuildCondBr(self.builder, safe, parallel, scalar);
            super::inline_math::mark_likely_branch(context, br);
        }
        LLVMPositionBuilderAtEnd(self.builder, parallel);
        self.parallel_loop = Some(super::loop_metadata::ParallelLoop::new(context)?);
        self.lower_plain_loop(body)?;
        self.parallel_loop = None;
        LLVMBuildBr(self.builder, merge);
        LLVMPositionBuilderAtEnd(self.builder, scalar);
        let before_scalar_loop = LLVMGetLastBasicBlock(self.declaration.value);
        self.lower_plain_loop(body)?;
        LLVMBuildBr(self.builder, merge);
        mark_scalar_fallback_loops(context, LLVMGetNextBasicBlock(before_scalar_loop));
        LLVMPositionBuilderAtEnd(self.builder, merge);
        Ok(true)
    }

    pub(super) unsafe fn mark_parallel_access(&self, instruction: LLVMValueRef) {
        if let Some(loop_) = self.parallel_loop {
            let name = "llvm.access.group";
            let kind = LLVMGetMDKindIDInContext(
                self.module.context,
                name.as_ptr().cast(),
                name.len() as u32,
            );
            LLVMSetMetadata(
                instruction,
                kind,
                LLVMMetadataAsValue(self.module.context, loop_.accesses),
            );
        }
    }

    pub(super) unsafe fn mark_parallel_latch(&self, branch: LLVMValueRef) {
        if let Some(loop_) = self.parallel_loop {
            let kind = LLVMGetMDKindIDInContext(self.module.context, c"llvm.loop".as_ptr(), 9);
            LLVMSetMetadata(
                branch,
                kind,
                LLVMMetadataAsValue(self.module.context, loop_.id),
            );
        }
    }
}

/// Mark loops inside the cold `audio_overlap` fallback region with
/// `llvm.loop.vectorize.enable = false` and `llvm.loop.unroll.disable`.
/// This fallback only executes when audio buffers partially overlap, so
/// letting `LoopVectorize` synthesize a second O(N^2) runtime alias check for
/// it bloats code size and causes LLVM to hoist vector pointer broadcasts and
/// stack spills into the hot `onda_process` entry prologue.
unsafe fn mark_scalar_fallback_loops(context: LLVMContextRef, start_bb: LLVMBasicBlockRef) {
    let kind = LLVMGetMDKindIDInContext(context, c"llvm.loop".as_ptr(), 9);
    let mut vec_off = [
        LLVMMDStringInContext2(context, c"llvm.loop.vectorize.enable".as_ptr(), 26),
        LLVMValueAsMetadata(LLVMConstInt(LLVMInt1TypeInContext(context), 0, 0)),
    ];
    let vec_off_node = LLVMMDNodeInContext2(context, vec_off.as_mut_ptr(), vec_off.len());
    let mut unroll_off = [LLVMMDStringInContext2(
        context,
        c"llvm.loop.unroll.disable".as_ptr(),
        24,
    )];
    let unroll_off_node = LLVMMDNodeInContext2(context, unroll_off.as_mut_ptr(), unroll_off.len());
    let loop_md = self_referential_metadata_node(context, &[vec_off_node, unroll_off_node]);
    let loop_md_val = LLVMMetadataAsValue(context, loop_md);

    let mut seen: std::collections::HashSet<LLVMBasicBlockRef> = std::collections::HashSet::new();
    let mut bb = start_bb;
    while !bb.is_null() {
        seen.insert(bb);
        let term = LLVMGetBasicBlockTerminator(bb);
        if !term.is_null() {
            let n_succ = LLVMGetNumSuccessors(term);
            let is_backedge = (0..n_succ).any(|i| seen.contains(&LLVMGetSuccessor(term, i)));
            if is_backedge {
                LLVMSetMetadata(term, kind, loop_md_val);
            }
        }
        bb = LLVMGetNextBasicBlock(bb);
    }
}

/// Emit (or reuse) an `internal noinline` helper that verifies exact pairwise
/// equal-or-disjoint channel addresses for dense port tables `inputs[0..n_in]`
/// and `outputs[0..n_out]`. Keeping this O(N^2) fallback out-of-line stops LLVM
/// from hoisting vector shuffles and stack spills into the fast-path entry,
/// while avoiding `cold` and using branchless inner reductions lets LLVM
/// SIMD-vectorize the non-monotonic / separate-heap fallback cleanly.
#[allow(clippy::too_many_arguments)]
unsafe fn emit_audio_ports_independent_call(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    ptr_ty: LLVMTypeRef,
    integer: LLVMTypeRef,
    in_table: LLVMValueRef,
    n_in: u32,
    out_table: LLVMValueRef,
    n_out: u32,
    extent: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let i1_ty = LLVMInt1TypeInContext(context);
    let i32_ty = LLVMInt32TypeInContext(context);
    let mut param_tys = [ptr_ty, i32_ty, ptr_ty, i32_ty, integer];
    let fn_ty = LLVMFunctionType(i1_ty, param_tys.as_mut_ptr(), param_tys.len() as u32, 0);
    let name = c"__onda_audio_ports_independent";
    let mut helper = LLVMGetNamedFunction(module, name.as_ptr());
    if helper.is_null() {
        helper = LLVMAddFunction(module, name.as_ptr(), fn_ty);
        LLVMSetLinkage(helper, LLVMLinkage::LLVMInternalLinkage);
        for (attr, val) in [("nounwind", 0), ("willreturn", 0), ("noinline", 0)] {
            add_enum_attribute_at_index(
                context,
                helper,
                llvm_sys::LLVMAttributeFunctionIndex,
                attr,
                val,
            )?;
        }
        add_enum_param_attribute(context, helper, 1, "readonly")?;
        add_enum_param_attribute(context, helper, 3, "readonly")?;

        let p_ins = LLVMGetParam(helper, 0);
        let p_n_in = LLVMGetParam(helper, 1);
        let p_outs = LLVMGetParam(helper, 2);
        let p_n_out = LLVMGetParam(helper, 3);
        let p_ext = LLVMGetParam(helper, 4);

        let entry = append_block(context, helper, "entry")?;
        let ip_loop = append_block(context, helper, "ip_loop")?;
        let ip_body = append_block(context, helper, "ip_body")?;
        let ip_done = append_block(context, helper, "ip_done")?;
        let out_loop = append_block(context, helper, "out_loop")?;
        let out_body = append_block(context, helper, "out_body")?;
        let oo_loop = append_block(context, helper, "oo_loop")?;
        let oo_body = append_block(context, helper, "oo_body")?;
        let oo_done = append_block(context, helper, "oo_done")?;
        let oi_loop = append_block(context, helper, "oi_loop")?;
        let oi_body = append_block(context, helper, "oi_body")?;
        let oi_done = append_block(context, helper, "oi_done")?;
        let out_latch = append_block(context, helper, "out_latch")?;
        let ret_true = append_block(context, helper, "ret_true")?;
        let ret_false = append_block(context, helper, "ret_false")?;

        let b = LLVMCreateBuilderInContext(context);
        let zero32 = LLVMConstInt(i32_ty, 0, 0);
        let one32 = LLVMConstInt(i32_ty, 1, 0);
        let true_i1 = LLVMConstInt(i1_ty, 1, 0);
        let false_i1 = LLVMConstInt(i1_ty, 0, 0);

        // Quick O(N) check: when `n_in == n_out` and every `ins[k] == outs[k]`,
        // verifying pairwise output disjointness already proves `(out[i], in[j])`
        // is equal (`i == j`) or disjoint (`i != j`), skipping `oi_loop` entirely.
        LLVMPositionBuilderAtEnd(b, entry);
        let same_count = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntEQ,
            p_n_in,
            p_n_out,
            c"same_cnt".as_ptr(),
        );
        LLVMBuildCondBr(b, same_count, ip_loop, ip_done);

        LLVMPositionBuilderAtEnd(b, ip_loop);
        let ip_k = LLVMBuildPhi(b, i32_ty, c"ipk".as_ptr());
        let ip_eq_phi = LLVMBuildPhi(b, i1_ty, c"ipeq".as_ptr());
        let ip_end = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntUGE,
            ip_k,
            p_n_out,
            c"ip_end".as_ptr(),
        );
        LLVMBuildCondBr(b, ip_end, ip_done, ip_body);

        LLVMPositionBuilderAtEnd(b, ip_body);
        let mut ip_idx = [ip_k];
        let ip_in_p = LLVMBuildGEP2(b, ptr_ty, p_ins, ip_idx.as_mut_ptr(), 1, c"ipin".as_ptr());
        let ip_out_p = LLVMBuildGEP2(b, ptr_ty, p_outs, ip_idx.as_mut_ptr(), 1, c"ipout".as_ptr());
        let ip_in = LLVMBuildLoad2(b, ptr_ty, ip_in_p, c"ipia".as_ptr());
        let ip_out = LLVMBuildLoad2(b, ptr_ty, ip_out_p, c"ipoa".as_ptr());
        let ip_same = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntEQ,
            ip_in,
            ip_out,
            c"ips".as_ptr(),
        );
        let ip_eq_next = LLVMBuildAnd(b, ip_eq_phi, ip_same, c"ipeqn".as_ptr());
        let ip_k_next = LLVMBuildAdd(b, ip_k, one32, c"ipkn".as_ptr());
        LLVMBuildBr(b, ip_loop);
        let mut ipk_vals = [zero32, ip_k_next];
        let mut ipk_bbs = [entry, ip_body];
        LLVMAddIncoming(ip_k, ipk_vals.as_mut_ptr(), ipk_bbs.as_mut_ptr(), 2);
        let mut ipe_vals = [true_i1, ip_eq_next];
        let mut ipe_bbs = [entry, ip_body];
        LLVMAddIncoming(ip_eq_phi, ipe_vals.as_mut_ptr(), ipe_bbs.as_mut_ptr(), 2);

        LLVMPositionBuilderAtEnd(b, ip_done);
        let exact_in_place = LLVMBuildPhi(b, i1_ty, c"exact_ip".as_ptr());
        let mut ex_vals = [false_i1, ip_eq_phi];
        let mut ex_bbs = [entry, ip_loop];
        LLVMAddIncoming(exact_in_place, ex_vals.as_mut_ptr(), ex_bbs.as_mut_ptr(), 2);
        LLVMBuildBr(b, out_loop);

        // Outer loop over output channels `i = 0..n_out`.
        LLVMPositionBuilderAtEnd(b, out_loop);
        let i_phi = LLVMBuildPhi(b, i32_ty, c"i".as_ptr());
        let i_done = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntUGE,
            i_phi,
            p_n_out,
            c"id".as_ptr(),
        );
        LLVMBuildCondBr(b, i_done, ret_true, out_body);

        LLVMPositionBuilderAtEnd(b, out_body);
        let mut idx_i = [i_phi];
        let op = LLVMBuildGEP2(b, ptr_ty, p_outs, idx_i.as_mut_ptr(), 1, c"op".as_ptr());
        let oa_p = LLVMBuildLoad2(b, ptr_ty, op, c"oap".as_ptr());
        let oa = LLVMBuildPtrToInt(b, oa_p, integer, c"oa".as_ptr());
        let j0 = LLVMBuildAdd(b, i_phi, one32, c"j0".as_ptr());
        LLVMBuildBr(b, oo_loop);

        // Branchless vectorizable output-output inner loop `j = i+1..n_out`.
        LLVMPositionBuilderAtEnd(b, oo_loop);
        let j_phi = LLVMBuildPhi(b, i32_ty, c"j".as_ptr());
        let oo_ok_phi = LLVMBuildPhi(b, i1_ty, c"oo_ok".as_ptr());
        let j_done = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntUGE,
            j_phi,
            p_n_out,
            c"jd".as_ptr(),
        );
        LLVMBuildCondBr(b, j_done, oo_done, oo_body);

        LLVMPositionBuilderAtEnd(b, oo_body);
        let mut idx_j = [j_phi];
        let op2 = LLVMBuildGEP2(b, ptr_ty, p_outs, idx_j.as_mut_ptr(), 1, c"op2".as_ptr());
        let ob_p = LLVMBuildLoad2(b, ptr_ty, op2, c"obp".as_ptr());
        let ob = LLVMBuildPtrToInt(b, ob_p, integer, c"ob".as_ptr());
        let eq = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntEQ, oa, ob, c"eq".as_ptr());
        let lt = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntULT, oa, ob, c"lt".as_ptr());
        let d1 = LLVMBuildSub(b, ob, oa, c"d1".as_ptr());
        let d2 = LLVMBuildSub(b, oa, ob, c"d2".as_ptr());
        let dist = LLVMBuildSelect(b, lt, d1, d2, c"dist".as_ptr());
        let disj = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntUGE,
            dist,
            p_ext,
            c"disj".as_ptr(),
        );
        let ok = LLVMBuildOr(b, eq, disj, c"ok".as_ptr());
        let oo_ok_next = LLVMBuildAnd(b, oo_ok_phi, ok, c"oon".as_ptr());
        let j_next = LLVMBuildAdd(b, j_phi, one32, c"jn".as_ptr());
        LLVMBuildBr(b, oo_loop);
        let mut j_vals = [j0, j_next];
        let mut j_bbs = [out_body, oo_body];
        LLVMAddIncoming(j_phi, j_vals.as_mut_ptr(), j_bbs.as_mut_ptr(), 2);
        let mut oo_vals = [true_i1, oo_ok_next];
        let mut oo_bbs = [out_body, oo_body];
        LLVMAddIncoming(oo_ok_phi, oo_vals.as_mut_ptr(), oo_bbs.as_mut_ptr(), 2);

        LLVMPositionBuilderAtEnd(b, oo_done);
        let oo_skip_oi = append_block(context, helper, "oo_skip_oi")?;
        LLVMBuildCondBr(b, oo_ok_phi, oo_skip_oi, ret_false);

        LLVMPositionBuilderAtEnd(b, oo_skip_oi);
        LLVMBuildCondBr(b, exact_in_place, out_latch, oi_loop);

        // Branchless vectorizable output-input inner loop `k = 0..n_in`.
        LLVMPositionBuilderAtEnd(b, oi_loop);
        let k_phi = LLVMBuildPhi(b, i32_ty, c"k".as_ptr());
        let oi_ok_phi = LLVMBuildPhi(b, i1_ty, c"oi_ok".as_ptr());
        let k_done = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntUGE,
            k_phi,
            p_n_in,
            c"kd".as_ptr(),
        );
        LLVMBuildCondBr(b, k_done, oi_done, oi_body);

        LLVMPositionBuilderAtEnd(b, oi_body);
        let mut idx_k = [k_phi];
        let ip = LLVMBuildGEP2(b, ptr_ty, p_ins, idx_k.as_mut_ptr(), 1, c"ip".as_ptr());
        let ia_p = LLVMBuildLoad2(b, ptr_ty, ip, c"iap".as_ptr());
        let ia = LLVMBuildPtrToInt(b, ia_p, integer, c"ia".as_ptr());
        let eq2 = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntEQ, oa, ia, c"eq2".as_ptr());
        let lt2 = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntULT, oa, ia, c"lt2".as_ptr());
        let d3 = LLVMBuildSub(b, ia, oa, c"d3".as_ptr());
        let d4 = LLVMBuildSub(b, oa, ia, c"d4".as_ptr());
        let dist2 = LLVMBuildSelect(b, lt2, d3, d4, c"dist2".as_ptr());
        let disj2 = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntUGE,
            dist2,
            p_ext,
            c"disj2".as_ptr(),
        );
        let ok2 = LLVMBuildOr(b, eq2, disj2, c"ok2".as_ptr());
        let oi_ok_next = LLVMBuildAnd(b, oi_ok_phi, ok2, c"oin".as_ptr());
        let k_next = LLVMBuildAdd(b, k_phi, one32, c"kn".as_ptr());
        LLVMBuildBr(b, oi_loop);
        let mut k_vals = [zero32, k_next];
        let mut k_bbs = [oo_skip_oi, oi_body];
        LLVMAddIncoming(k_phi, k_vals.as_mut_ptr(), k_bbs.as_mut_ptr(), 2);
        let mut oi_vals = [true_i1, oi_ok_next];
        let mut oi_bbs = [oo_skip_oi, oi_body];
        LLVMAddIncoming(oi_ok_phi, oi_vals.as_mut_ptr(), oi_bbs.as_mut_ptr(), 2);

        LLVMPositionBuilderAtEnd(b, oi_done);
        LLVMBuildCondBr(b, oi_ok_phi, out_latch, ret_false);

        LLVMPositionBuilderAtEnd(b, out_latch);
        let i_next = LLVMBuildAdd(b, i_phi, one32, c"in".as_ptr());
        LLVMBuildBr(b, out_loop);
        let mut i_vals = [zero32, i_next];
        let mut i_bbs = [ip_done, out_latch];
        LLVMAddIncoming(i_phi, i_vals.as_mut_ptr(), i_bbs.as_mut_ptr(), 2);

        LLVMPositionBuilderAtEnd(b, ret_true);
        LLVMBuildRet(b, true_i1);

        LLVMPositionBuilderAtEnd(b, ret_false);
        LLVMBuildRet(b, false_i1);

        LLVMDisposeBuilder(b);
    }

    let mut args = [
        in_table,
        LLVMConstInt(i32_ty, u64::from(n_in), 0),
        out_table,
        LLVMConstInt(i32_ty, u64::from(n_out), 0),
        extent,
    ];
    Ok(LLVMBuildCall2(
        builder,
        fn_ty,
        helper,
        args.as_mut_ptr(),
        args.len() as u32,
        c"audio_independent_bindings".as_ptr(),
    ))
}
