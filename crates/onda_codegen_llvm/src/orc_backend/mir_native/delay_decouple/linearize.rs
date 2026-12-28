//! Pass 1: Pure-history small power-of-2 ring-buffer linearization into a
//! contiguous stack window `win[M - 1 + N]`.

use std::collections::{HashMap, HashSet};

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::{LLVMIntPredicate, LLVMOpcode};

use super::super::inline_math::mark_likely_branch;
use super::super::llvm_ir_utils::{
    abi_byte_size, attach_parallel_loop_metadata, const_u64_val, emit_lifetime_marker,
    has_external_use_in_other_block,
};
use super::super::loop_distribute::{
    classify_mem_access, match_canonical_iv, root_pointer, AudioAliasGuardPlan, MemAccess,
};
use super::super::settled_loop::{
    can_wire_exit_edge, fn_name, header_phis, is_pure_math_callee_name, retarget_header_phis,
    wire_exit_edge, SimpleLoop,
};
use super::super::target_tuning::TargetTuning;
use super::ring_utils::{
    collect_clean_wrap_index_chain, emit_memcpy, emit_ring_slice_copy, match_const_ring_lag,
    match_linear_audio_load, match_state_array_gep, match_wrapping_index_phi, StateArrayGep,
};
use crate::MirCodegenError;

/// Pass 1: Linearize a pure-history small power-of-2 ring buffer (e.g. `fir32c`)
/// into a stack window `win[M - 1 + N]`. Returns `(transformed, need_vectorize)`.
pub(super) unsafe fn linearize_pure_history_ring(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    function: LLVMValueRef,
    lp: &SimpleLoop,
    block_size: u32,
    tuning: TargetTuning,
) -> Result<(bool, bool), MirCodegenError> {
    if !can_wire_exit_edge(lp) {
        return Ok((false, false));
    }
    let Some(iv) = match_canonical_iv(lp) else {
        return Ok((false, false));
    };
    if const_u64_val(iv.init) != Some(0) {
        return Ok((false, false));
    }
    let bb = lp.header;
    let state_param = if LLVMCountParams(function) >= 1 {
        LLVMGetParam(function, 0)
    } else {
        std::ptr::null_mut()
    };
    let param_param = if LLVMCountParams(function) >= 2 {
        LLVMGetParam(function, 1)
    } else {
        std::ptr::null_mut()
    };

    // Only apply to loops with a single wrapping index PHI (pure FIR / tapped delay).
    let phis = header_phis(bb);
    let non_iv_phis: Vec<LLVMValueRef> = phis.into_iter().filter(|&p| p != iv.phi).collect();
    if non_iv_phis.len() != 1 {
        return Ok((false, false));
    }
    let Some(widx) = match_wrapping_index_phi(non_iv_phis[0], lp) else {
        return Ok((false, false));
    };
    if !widx.period.is_power_of_two() || widx.period > tuning.delay_decouple_max_linear_ring() {
        return Ok((false, false));
    }
    if has_external_use_in_other_block(widx.phi, bb) {
        return Ok((false, false));
    }

    // Scan loop instructions: find the single store to ring `h`, all loads from `h`,
    // and ensure no other state writes or unsafe calls exist.
    let mut ring_store: Option<(LLVMValueRef, StateArrayGep, LLVMValueRef)> = None;
    let mut ring_loads: Vec<(LLVMValueRef, u64)> = Vec::new();
    let mut ring_region: Option<(i64, i64)> = None;
    let mut audio_out: Option<(LLVMValueRef, u64, Option<LLVMValueRef>)> = None;

    let mut inst = LLVMGetFirstInstruction(bb);
    while !inst.is_null() {
        let op = LLVMGetInstructionOpcode(inst);
        match op {
            LLVMOpcode::LLVMCall => {
                if !is_pure_math_callee_name(&fn_name(LLVMGetCalledValue(inst))) {
                    return Ok((false, false));
                }
            }
            LLVMOpcode::LLVMInvoke | LLVMOpcode::LLVMAtomicRMW | LLVMOpcode::LLVMAtomicCmpXchg => {
                return Ok((false, false));
            }
            LLVMOpcode::LLVMStore => {
                let ptr = LLVMGetOperand(inst, 1);
                let val = LLVMGetOperand(inst, 0);
                if let Some(sag) = match_state_array_gep(ptr, state_param) {
                    if sag.arr_len == widx.period && sag.idx_val == widx.phi {
                        // Reject when an AudioOutput store precedes the ring store:
                        // under in-place `in1 == out1`, pre-copying `in1[0..N]` into
                        // `win` before `lin_body` would bypass the prior output write.
                        if ring_store.is_some() || audio_out.is_some() {
                            return Ok((false, false));
                        }
                        ring_store = Some((inst, sag, val));
                        ring_region = Some((sag.state_off, (sag.arr_len * sag.elem_bytes) as i64));
                    } else {
                        return Ok((false, false));
                    }
                } else {
                    let Some(acc) =
                        classify_mem_access(inst, true, iv.phi, lp, state_param, param_param)
                    else {
                        return Ok((false, false));
                    };
                    match acc {
                        MemAccess::AudioOutput {
                            base,
                            elem_bytes,
                            offset,
                        } => {
                            if audio_out.is_some() {
                                return Ok((false, false));
                            }
                            audio_out = Some((base, elem_bytes, offset));
                        }
                        _ => return Ok((false, false)),
                    }
                }
            }
            LLVMOpcode::LLVMLoad => {
                let ptr = LLVMGetOperand(inst, 0);
                if let Some(sag) = match_state_array_gep(ptr, state_param) {
                    if sag.arr_len == widx.period {
                        let Some(lag) =
                            match_const_ring_lag(sag.idx_val, widx.phi, widx.period, bb)
                        else {
                            return Ok((false, false));
                        };
                        // A `lag == 0` read before `ring_store` observes the `M`-sample-old
                        // element rather than the newly stored `in1` sample.
                        if lag == 0 && ring_store.is_none() {
                            return Ok((false, false));
                        }
                        ring_loads.push((inst, lag));
                    } else {
                        return Ok((false, false));
                    }
                } else if root_pointer(ptr) == state_param {
                    return Ok((false, false));
                }
            }
            _ => {}
        }
        inst = LLVMGetNextInstruction(inst);
    }

    let Some((st_inst, sag, st_val)) = ring_store else {
        return Ok((false, false));
    };
    let Some((r_off, _)) = ring_region else {
        return Ok((false, false));
    };
    let Some((out_base, out_eb, out_off)) = audio_out else {
        return Ok((false, false));
    };
    if ring_loads.len() < 2 {
        return Ok((false, false));
    }
    // Verify all ring loads target the exact same state array offset.
    for &(ld, _) in &ring_loads {
        let Some(ld_sag) = match_state_array_gep(LLVMGetOperand(ld, 0), state_param) else {
            return Ok((false, false));
        };
        if ld_sag.state_off != r_off || ld_sag.elem_ty != sag.elem_ty {
            return Ok((false, false));
        }
    }
    // Require stored value to be a direct linear audio input load (`in[k]`).
    let Some((in_base, in_start_off, in_eb)) =
        match_linear_audio_load(st_val, &iv, lp, state_param, param_param)
    else {
        return Ok((false, false));
    };
    if in_eb != sag.elem_bytes || in_start_off.is_some() || out_off.is_some() {
        return Ok((false, false));
    }
    let Some(audio_guard) =
        AudioAliasGuardPlan::new(&[(out_base, out_eb)], &[(in_base, in_eb)], &iv, None)
    else {
        return Ok((false, false));
    };
    // Verify no other audio inputs exist in the loop (so replacing `st_val` with
    // `win[M - 1 + k]` leaves ONLY `win` reads and 1 `AudioOutput` write — zero aliasing!).
    let mut scan = LLVMGetFirstInstruction(bb);
    while !scan.is_null() {
        if LLVMGetInstructionOpcode(scan) == LLVMOpcode::LLVMLoad && scan != st_val {
            let is_ring = ring_loads.iter().any(|&(l, _)| l == scan);
            if !is_ring {
                let root = root_pointer(LLVMGetOperand(scan, 0));
                let is_const = (!LLVMIsAGlobalVariable(root).is_null()
                    && LLVMIsGlobalConstant(root) != 0)
                    || (!param_param.is_null() && root == param_param);
                if !is_const {
                    return Ok((false, false));
                }
            }
        }
        scan = LLVMGetNextInstruction(scan);
    }

    let ph_term = LLVMGetBasicBlockTerminator(lp.preheader);
    if ph_term.is_null()
        || LLVMGetInstructionOpcode(ph_term) != LLVMOpcode::LLVMBr
        || LLVMGetNumSuccessors(ph_term) != 1
    {
        return Ok((false, false));
    }

    // Verify `widx.phi` is used exclusively by its own index/wrap arithmetic and
    // the matched ring store/loads (no stray scalar/output uses of `widx.phi`).
    let mut allowed_mem_insts: HashSet<LLVMValueRef> = HashSet::new();
    allowed_mem_insts.insert(st_inst);
    for &(ld, _) in &ring_loads {
        allowed_mem_insts.insert(ld);
    }
    let Some(dead_idx_insts) =
        collect_clean_wrap_index_chain(bb, iv.latch_br, &widx, &allowed_mem_insts)
    else {
        return Ok((false, false));
    };

    let m = widx.period;
    let mask = m - 1;
    // Cap the entry-block stack window within Onda's 64 KiB call-path stack
    // budget even for large offline `--block-size` values (e.g. 65536). Runtime
    // blocks larger than `max_block` cleanly fall back to the ring loop.
    let max_win_elems = (16 * 1024 / sag.elem_bytes.max(1)).max(256);
    let max_block = u64::from(block_size).clamp(256, max_win_elems);
    let win_len = (m - 1) + max_block;

    // Allocate 32-byte-aligned `[win_len x T]` stack window in entry block.
    let entry_bb = LLVMGetEntryBasicBlock(function);
    let eb = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(eb, LLVMGetFirstInstruction(entry_bb));
    let dl = llvm_sys::target::LLVMGetModuleDataLayout(module);
    let win_arr_ty = LLVMArrayType2(sag.elem_ty, win_len);
    let win_bytes = abi_byte_size(dl, win_arr_ty).unwrap_or(0);
    let win_alloca = LLVMBuildAlloca(eb, win_arr_ty, c"fir.win".as_ptr());
    LLVMSetAlignment(win_alloca, tuning.chunk_buffer_align());
    LLVMDisposeBuilder(eb);

    let i64_ty = LLVMInt64TypeInContext(context);
    let b = LLVMCreateBuilderInContext(context);
    let lin_pre = LLVMAppendBasicBlockInContext(context, function, c"fir.pre".as_ptr());
    let lin_body = LLVMAppendBasicBlockInContext(context, function, c"fir.body".as_ptr());
    let lin_post = LLVMAppendBasicBlockInContext(context, function, c"fir.post".as_ptr());

    // Guard in `lp.preheader`: `min_n <= N <= max_block && idx_init < M`, where
    // `min_n` amortizes copying `M - 1` ring history elements on sub-block calls.
    let min_n = (m / 4).clamp(1, 16);
    LLVMPositionBuilderBefore(b, ph_term);
    let n_val = if !LLVMIsAConstantInt(iv.init).is_null() && LLVMConstIntGetZExtValue(iv.init) == 0
    {
        iv.end
    } else {
        LLVMBuildSub(b, iv.end, iv.init, c"fir.n".as_ptr())
    };
    let n_i64 = if LLVMGetIntTypeWidth(iv.ty) == 64 {
        n_val
    } else {
        LLVMBuildZExt(b, n_val, i64_ty, c"fir.n64".as_ptr())
    };
    let idx_init_i64 = if LLVMGetIntTypeWidth(widx.ty) == 64 {
        widx.init
    } else {
        LLVMBuildZExt(b, widx.init, i64_ty, c"fir.idx0".as_ptr())
    };
    let n_pos = iv.build_positive_trip_guard(b);
    let n_ge1 = LLVMBuildAnd(
        b,
        n_pos,
        LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntUGE,
            n_i64,
            LLVMConstInt(i64_ty, min_n, 0),
            c"fir.ge1".as_ptr(),
        ),
        c"fir.pos".as_ptr(),
    );
    let n_le_max = LLVMBuildICmp(
        b,
        LLVMIntPredicate::LLVMIntULE,
        n_i64,
        LLVMConstInt(i64_ty, max_block, 0),
        c"fir.lem".as_ptr(),
    );
    let idx_ok = LLVMBuildICmp(
        b,
        LLVMIntPredicate::LLVMIntULT,
        idx_init_i64,
        LLVMConstInt(i64_ty, m, 0),
        c"fir.iok".as_ptr(),
    );
    let mut ok = LLVMBuildAnd(
        b,
        LLVMBuildAnd(b, n_ge1, n_le_max, c"fir.nok".as_ptr()),
        idx_ok,
        c"fir.ok".as_ptr(),
    );
    // Pre-copying `in1[0..N]` into `win` before writing `out1[0..N]` requires
    // `out1 == in1` (same-width in-place) or `|out1 - in1| >= N * elem_bytes` (no partial overlap).
    LLVMInstructionEraseFromParent(ph_term);
    LLVMPositionBuilderAtEnd(b, lp.preheader);
    if let Some(ag) = audio_guard.emit(context, module, b, &iv) {
        ok = LLVMBuildAnd(b, ok, ag, c"fir.aok".as_ptr());
    }
    let guard_exit_bb = LLVMGetInsertBlock(b);
    let gbr = LLVMBuildCondBr(b, ok, lin_pre, bb);
    mark_likely_branch(context, gbr);

    // `lin_pre`: copy `M - 1` history elements into `win[0..M-1]`, then `memcpy`
    // `N` input samples into `win[M-1 .. M-1+N]`.
    LLVMPositionBuilderAtEnd(b, lin_pre);
    emit_lifetime_marker(context, module, b, win_alloca, win_bytes, true);
    let hist_start = LLVMBuildAnd(
        b,
        LLVMBuildAdd(
            b,
            idx_init_i64,
            LLVMConstInt(i64_ty, 1, 0),
            c"fir.h1".as_ptr(),
        ),
        LLVMConstInt(i64_ty, mask, 0),
        c"fir.hs".as_ptr(),
    );
    let pre_done = emit_ring_slice_copy(
        context,
        module,
        function,
        b,
        sag.base_ptr,
        m,
        sag.elem_ty,
        sag.elem_bytes,
        hist_start,
        LLVMConstInt(i64_ty, m - 1, 0),
        win_alloca,
        true,
    )?;
    LLVMPositionBuilderAtEnd(b, pre_done);
    let mut win_in_idx = [LLVMConstInt(i64_ty, m - 1, 0)];
    let win_in_ptr = LLVMBuildInBoundsGEP2(
        b,
        sag.elem_ty,
        win_alloca,
        win_in_idx.as_mut_ptr(),
        1,
        c"fir.win.in".as_ptr(),
    );
    let in_src_ptr = if let Some(off) = in_start_off {
        let mut o_idx = [off];
        LLVMBuildGEP2(
            b,
            sag.elem_ty,
            in_base,
            o_idx.as_mut_ptr(),
            1,
            c"fir.ins".as_ptr(),
        )
    } else if !LLVMIsAConstantInt(iv.init).is_null() && LLVMConstIntGetZExtValue(iv.init) == 0 {
        in_base
    } else {
        let mut o_idx = [iv.init];
        LLVMBuildGEP2(
            b,
            sag.elem_ty,
            in_base,
            o_idx.as_mut_ptr(),
            1,
            c"fir.ins".as_ptr(),
        )
    };
    let in_bytes = LLVMBuildMul(
        b,
        n_i64,
        LLVMConstInt(i64_ty, sag.elem_bytes, 0),
        c"fir.inb".as_ptr(),
    );
    emit_memcpy(context, module, b, win_in_ptr, in_src_ptr, in_bytes)?;
    LLVMBuildBr(b, lin_body);

    // `lin_body`: clone loop body, replacing `st_val` and all `ring_loads` with
    // contiguous `win[(M - 1 - lag) + k]` loads.
    let load_lags: HashMap<LLVMValueRef, u64> = ring_loads.iter().copied().collect();
    let mut skip_insts: HashSet<LLVMValueRef> = HashSet::new();
    skip_insts.insert(widx.phi);
    skip_insts.insert(st_inst);
    skip_insts.insert(st_val);
    for &(ld, _) in &ring_loads {
        skip_insts.insert(ld);
    }

    LLVMPositionBuilderAtEnd(b, lin_body);
    let k_phi = LLVMBuildPhi(b, iv.ty, c"fir.k".as_ptr());
    let mut k_init_v = [iv.init];
    let mut k_init_b = [pre_done];
    LLVMAddIncoming(k_phi, k_init_v.as_mut_ptr(), k_init_b.as_mut_ptr(), 1);
    let k_i64 = if LLVMGetIntTypeWidth(iv.ty) == 64 {
        k_phi
    } else {
        LLVMBuildZExt(b, k_phi, i64_ty, c"fir.k64".as_ptr())
    };

    let mut vmap: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    iv.insert_mapped(b, bb, k_phi, &mut vmap);

    // Load tap 0 (`st_val` replacement) at `win[(M - 1) + k]`.
    let tap0_off = LLVMBuildAdd(b, k_i64, LLVMConstInt(i64_ty, m - 1, 0), c"fir.t0".as_ptr());
    let mut t0_idx = [tap0_off];
    let t0_ptr = LLVMBuildInBoundsGEP2(
        b,
        sag.elem_ty,
        win_alloca,
        t0_idx.as_mut_ptr(),
        1,
        c"fir.p0".as_ptr(),
    );
    let t0_ld = LLVMBuildLoad2(b, sag.elem_ty, t0_ptr, c"fir.v0".as_ptr());
    LLVMSetAlignment(t0_ld, sag.elem_bytes as u32);
    vmap.insert(st_val, t0_ld);

    // Load all other taps at `win[(M - 1 - lag) + k]`.
    for &(orig_ld, lag) in &ring_loads {
        let base_off = (m - 1) - lag;
        let idx_e = if base_off == 0 {
            k_i64
        } else {
            LLVMBuildAdd(
                b,
                k_i64,
                LLVMConstInt(i64_ty, base_off, 0),
                c"fir.ti".as_ptr(),
            )
        };
        let mut ti_idx = [idx_e];
        let tp = LLVMBuildInBoundsGEP2(
            b,
            sag.elem_ty,
            win_alloca,
            ti_idx.as_mut_ptr(),
            1,
            c"fir.pi".as_ptr(),
        );
        let lv = LLVMBuildLoad2(b, sag.elem_ty, tp, c"fir.vi".as_ptr());
        LLVMSetAlignment(lv, sag.elem_bytes as u32);
        vmap.insert(orig_ld, lv);
    }

    // Clone remaining body instructions (compute + output store), skipping the
    // verified wrap-index chain `dead_idx_insts`.
    let mut cur = LLVMGetFirstInstruction(bb);
    while !cur.is_null() {
        if cur == iv.phi
            || cur == iv.back
            || cur == iv.latch_cmp
            || cur == iv.latch_br
            || skip_insts.contains(&cur)
            || dead_idx_insts.contains(&cur)
            || LLVMGetInstructionOpcode(cur) == LLVMOpcode::LLVMPHI
        {
            cur = LLVMGetNextInstruction(cur);
            continue;
        }
        // Skip dead GEP feeding `st_val` if unused.
        if cur == LLVMGetOperand(st_val, 0)
            && LLVMGetInstructionOpcode(cur) == LLVMOpcode::LLVMGetElementPtr
        {
            let mut other_use = false;
            let mut u = LLVMGetFirstUse(cur);
            while !u.is_null() {
                if LLVMGetUser(u) != st_val {
                    other_use = true;
                    break;
                }
                u = LLVMGetNextUse(u);
            }
            if !other_use {
                cur = LLVMGetNextInstruction(cur);
                continue;
            }
        }
        let cloned = LLVMInstructionClone(cur);
        let nops = LLVMGetNumOperands(cloned) as u32;
        for oi in 0..nops {
            let opnd = LLVMGetOperand(cloned, oi);
            if let Some(&mapped) = vmap.get(&opnd) {
                LLVMSetOperand(cloned, oi, mapped);
            }
        }
        LLVMInsertIntoBuilder(b, cloned);
        vmap.insert(cur, cloned);
        cur = LLVMGetNextInstruction(cur);
    }

    let k_next = LLVMBuildNSWAdd(b, k_phi, LLVMConstInt(iv.ty, 1, 0), c"fir.kn".as_ptr());
    let mut kn_v = [k_next];
    let mut kn_b = [lin_body];
    LLVMAddIncoming(k_phi, kn_v.as_mut_ptr(), kn_b.as_mut_ptr(), 1);
    let done_cmp = LLVMBuildICmp(
        b,
        LLVMIntPredicate::LLVMIntEQ,
        k_next,
        iv.end,
        c"fir.done".as_ptr(),
    );
    let body_br = LLVMBuildCondBr(b, done_cmp, lin_post, lin_body);

    // Annotate `lin_body` with `ParallelLoop` (only reads `win` alloca & constants, writes 1 output).
    attach_parallel_loop_metadata(context, lin_body, body_br)?;

    // `lin_post`: write final `M` samples `win[N - 1 .. N - 1 + M]` back to `h`
    // starting at `idx_end = (idx_init + N) & mask`, then branch to `lp.exit`.
    LLVMPositionBuilderAtEnd(b, lin_post);
    let idx_end_i64 = LLVMBuildAnd(
        b,
        LLVMBuildAdd(b, idx_init_i64, n_i64, c"fir.ie1".as_ptr()),
        LLVMConstInt(i64_ty, mask, 0),
        c"fir.ie".as_ptr(),
    );
    let idx_end = if LLVMGetIntTypeWidth(widx.ty) == 64 {
        idx_end_i64
    } else {
        LLVMBuildTrunc(b, idx_end_i64, widx.ty, c"fir.ie32".as_ptr())
    };
    let wb_off = LLVMBuildSub(b, n_i64, LLVMConstInt(i64_ty, 1, 0), c"fir.wbo".as_ptr());
    let mut wb_idx = [wb_off];
    let win_wb_ptr = LLVMBuildInBoundsGEP2(
        b,
        sag.elem_ty,
        win_alloca,
        wb_idx.as_mut_ptr(),
        1,
        c"fir.wbp".as_ptr(),
    );
    let post_done = emit_ring_slice_copy(
        context,
        module,
        function,
        b,
        sag.base_ptr,
        m,
        sag.elem_ty,
        sag.elem_bytes,
        idx_end_i64,
        LLVMConstInt(i64_ty, m, 0),
        win_wb_ptr,
        false,
    )?;
    LLVMPositionBuilderAtEnd(b, post_done);
    emit_lifetime_marker(context, module, b, win_alloca, win_bytes, false);
    LLVMBuildBr(b, lp.exit);

    // Wire exit PHIs in `lp.exit`.
    vmap.insert(iv.back, k_next);
    vmap.insert(widx.back, idx_end);
    wire_exit_edge(context, lp, post_done, |v| {
        if v == widx.back {
            idx_end
        } else {
            vmap.get(&v).copied().unwrap_or(v)
        }
    });
    let _ = load_lags;
    LLVMDisposeBuilder(b);
    retarget_header_phis(context, bb, lp.preheader, guard_exit_bb);
    Ok((true, true))
}
