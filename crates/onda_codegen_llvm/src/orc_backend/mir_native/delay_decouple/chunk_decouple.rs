//! Pass 2: General delay-line chunk decoupling (`M >= chunk_size`) into
//! contiguous pre-read / post-write or zero-copy direct-pointer chunks.

use std::collections::{HashMap, HashSet};

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::{LLVMIntPredicate, LLVMOpcode, LLVMTypeKind};

use super::super::inline_math::mark_likely_branch;
use super::super::llvm_ir_utils::{
    abi_alignment, abi_byte_size, attach_parallel_loop_metadata, const_u64_val,
    emit_lifetime_marker, has_external_use_in_other_block,
};
use super::super::loop_distribute::{
    classify_mem_access, match_canonical_iv, AudioAliasGuardPlan, MemAccess,
};
use super::super::settled_loop::{
    can_wire_exit_edge, expand_vector_reductions_in_block, fn_name, header_phis,
    is_pure_math_callee_name, phi_incoming_for, wire_exit_edge, SimpleLoop,
};
use super::super::target_tuning::TargetTuning;
use super::ring_utils::{
    collect_clean_wrap_index_chain, emit_memcpy, emit_ring_slice_copy, match_invariant_ring_sub,
    match_state_array_gep, match_wrapping_index_phi, StateArrayGep, WrapIndexInfo,
};
use crate::MirCodegenError;

#[derive(Clone, Copy)]
enum DelayPattern {
    /// Fixed-length ring `load B[idx]` strictly before `store w_val, B[idx]`, `M >= 64`.
    FixedRing,
    /// Power-of-2 runtime delay `store w_val, B[w]` and `load B[(w - k_del) & (M - 1)]`,
    /// guarded by `64 <= k_del < M`.
    RuntimeDelay { k_del: LLVMValueRef },
}

struct DelayLineMatch {
    sag: StateArrayGep,
    widx_slot: usize,
    load_inst: LLVMValueRef,
    store_inst: LLVMValueRef,
    store_val: LLVMValueRef,
    pattern: DelayPattern,
    /// Optional 1-sample-delay PHI `y = phi [y_init], [load_inst]`.
    delay_phi: Option<(LLVMValueRef, LLVMValueRef)>,
}

/// Pass 2: Chunk-decouple state delay lines (`M >= 64`) in `lp` into 64-sample
/// chunks with contiguous pre-read `[65 x T]` and post-write `[64 x T]` buffers.
/// Returns `(transformed, need_vectorize)`.
pub(super) unsafe fn decouple_delay_lines(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    function: LLVMValueRef,
    lp: &SimpleLoop,
    block_size: u32,
    tuning: TargetTuning,
) -> Result<(bool, bool), MirCodegenError> {
    let chunk_size = tuning.chunk_size();
    if block_size < chunk_size as u32 || !can_wire_exit_edge(lp) {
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

    // 1. Collect all wrapping index PHIs with period >= chunk_size.
    let all_phis = header_phis(bb);
    let mut wrap_phis: Vec<WrapIndexInfo> = Vec::new();
    let mut wrap_phi_map: HashMap<LLVMValueRef, usize> = HashMap::new();
    for &p in &all_phis {
        if p == iv.phi {
            continue;
        }
        if let Some(info) = match_wrapping_index_phi(p, lp) {
            if info.period >= chunk_size && !has_external_use_in_other_block(p, bb) {
                let slot = wrap_phis.len();
                wrap_phis.push(info);
                wrap_phi_map.insert(p, slot);
            }
        }
    }
    if wrap_phis.is_empty() {
        return Ok((false, false));
    }

    // 2. Scan loop body instructions, verify safety, and collect all accesses
    //    to state array regions.
    struct ArrayAccesses {
        sag: StateArrayGep,
        loads: Vec<(usize, LLVMValueRef, StateArrayGep)>,
        stores: Vec<(usize, LLVMValueRef, StateArrayGep)>,
    }
    let mut by_state_off: HashMap<i64, ArrayAccesses> = HashMap::new();
    let mut state_off_order: Vec<i64> = Vec::new();
    let mut other_state_writes: Vec<(i64, i64)> = Vec::new();
    let mut other_state_reads: Vec<(i64, i64)> = Vec::new();
    let mut has_local_alloca_writes = false;
    let mut audio_writes: Vec<(LLVMValueRef, u64)> = Vec::new();
    let mut audio_reads: Vec<(LLVMValueRef, u64)> = Vec::new();
    let mut common_audio_offset: Option<Option<LLVMValueRef>> = None;
    let mut common_audio_elem_bytes: Option<u64> = None;

    let mut pos = 0usize;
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
            LLVMOpcode::LLVMLoad | LLVMOpcode::LLVMStore => {
                let is_store = op == LLVMOpcode::LLVMStore;
                let ptr = LLVMGetOperand(inst, if is_store { 1 } else { 0 });
                if let Some(sag) = match_state_array_gep(ptr, state_param) {
                    let entry = by_state_off.entry(sag.state_off).or_insert_with(|| {
                        state_off_order.push(sag.state_off);
                        ArrayAccesses {
                            sag,
                            loads: Vec::new(),
                            stores: Vec::new(),
                        }
                    });
                    if is_store {
                        entry.stores.push((pos, inst, sag));
                    } else {
                        entry.loads.push((pos, inst, sag));
                    }
                } else {
                    let Some(acc) =
                        classify_mem_access(inst, is_store, iv.phi, lp, state_param, param_param)
                    else {
                        return Ok((false, false));
                    };
                    match acc {
                        MemAccess::StateRegion { root_off, byte_len } => {
                            if is_store {
                                other_state_writes.push((root_off, byte_len));
                            } else {
                                other_state_reads.push((root_off, byte_len));
                            }
                        }
                        MemAccess::LocalAlloca(_) if is_store => {
                            has_local_alloca_writes = true;
                        }
                        MemAccess::AudioOutput {
                            base,
                            elem_bytes,
                            offset,
                        } => {
                            if offset.is_some() {
                                if let Some(prev_off) = common_audio_offset {
                                    if prev_off != offset
                                        || common_audio_elem_bytes != Some(elem_bytes)
                                    {
                                        return Ok((false, false));
                                    }
                                } else {
                                    common_audio_offset = Some(offset);
                                    common_audio_elem_bytes = Some(elem_bytes);
                                }
                            } else if common_audio_offset.is_some_and(|o| o.is_some()) {
                                return Ok((false, false));
                            } else {
                                common_audio_offset = Some(None);
                            }
                            if let Some(&(_, prev_eb)) =
                                audio_writes.iter().find(|&&(b, _)| b == base)
                            {
                                if prev_eb != elem_bytes {
                                    return Ok((false, false));
                                }
                            } else {
                                audio_writes.push((base, elem_bytes));
                            }
                        }
                        MemAccess::AudioInput {
                            base,
                            elem_bytes,
                            offset,
                        } => {
                            if offset.is_some() {
                                if let Some(prev_off) = common_audio_offset {
                                    if prev_off != offset
                                        || common_audio_elem_bytes != Some(elem_bytes)
                                    {
                                        return Ok((false, false));
                                    }
                                } else {
                                    common_audio_offset = Some(offset);
                                    common_audio_elem_bytes = Some(elem_bytes);
                                }
                            } else if common_audio_offset.is_some_and(|o| o.is_some()) {
                                return Ok((false, false));
                            } else {
                                common_audio_offset = Some(None);
                            }
                            if let Some(&(_, prev_eb)) =
                                audio_reads.iter().find(|&&(b, _)| b == base)
                            {
                                if prev_eb != elem_bytes {
                                    return Ok((false, false));
                                }
                            } else {
                                audio_reads.push((base, elem_bytes));
                            }
                        }
                        MemAccess::Unknown => return Ok((false, false)),
                        _ => {}
                    }
                }
            }
            _ => {
                if !LLVMIsATerminatorInst(inst).is_null() && inst != iv.latch_br {
                    return Ok((false, false));
                }
            }
        }
        pos += 1;
        inst = LLVMGetNextInstruction(inst);
    }

    // 3. Match candidate delay lines (Pattern A or Pattern B).
    let mut lines: Vec<DelayLineMatch> = Vec::new();
    let mut used_widx_slots: HashSet<usize> = HashSet::new();
    let mut matched_state_offs: HashSet<i64> = HashSet::new();

    for off in &state_off_order {
        let off = *off;
        let Some(aa) = by_state_off.get(&off) else {
            continue;
        };
        if aa.loads.len() != 1 || aa.stores.len() != 1 {
            continue;
        }
        let (ld_pos, ld_inst, ld_sag) = aa.loads[0];
        let (st_pos, st_inst, st_sag) = aa.stores[0];
        if ld_sag.arr_len != st_sag.arr_len
            || ld_sag.elem_ty != st_sag.elem_ty
            || ld_sag.arr_len < chunk_size
        {
            continue;
        }
        let byte_len = (aa.sag.arr_len * aa.sag.elem_bytes) as i64;
        // Verify disjoint from any other state write or non-matched state read.
        if other_state_writes
            .iter()
            .chain(other_state_reads.iter())
            .any(|&(wo, wl)| off < wo.saturating_add(wl) && wo < off.saturating_add(byte_len))
        {
            continue;
        }
        let Some(&wslot) = wrap_phi_map.get(&st_sag.idx_val) else {
            continue;
        };
        let winfo = wrap_phis[wslot];
        if winfo.period != st_sag.arr_len {
            continue;
        }

        let pattern = if ld_sag.idx_val == winfo.phi && ld_pos < st_pos {
            DelayPattern::FixedRing
        } else if winfo.period.is_power_of_two() {
            if let Some(k_del) =
                match_invariant_ring_sub(ld_sag.idx_val, winfo.phi, winfo.period, lp)
            {
                DelayPattern::RuntimeDelay { k_del }
            } else {
                continue;
            }
        } else {
            continue;
        };

        // Check for optional 1-sample-delay PHI `y = phi [y_init], [ld_inst]`.
        let mut delay_phi = None;
        let mut multi_delay_phi = false;
        for &p in &all_phis {
            if p == iv.phi || wrap_phi_map.contains_key(&p) {
                continue;
            }
            if phi_incoming_for(p, bb) == Some(ld_inst) {
                if let Some(y_init) = phi_incoming_for(p, lp.preheader) {
                    if !has_external_use_in_other_block(p, bb) {
                        if delay_phi.is_some() {
                            multi_delay_phi = true;
                        }
                        delay_phi = Some((p, y_init));
                    } else {
                        multi_delay_phi = true;
                    }
                } else {
                    multi_delay_phi = true;
                }
            }
        }
        if multi_delay_phi {
            continue;
        }

        matched_state_offs.insert(off);
        used_widx_slots.insert(wslot);
        lines.push(DelayLineMatch {
            sag: st_sag,
            widx_slot: wslot,
            load_inst: ld_inst,
            store_inst: st_inst,
            store_val: LLVMGetOperand(st_inst, 0),
            pattern,
            delay_phi,
        });
    }

    // Any state array accessed via `StateArrayGep` that was NOT matched as a
    // decoupled delay line still performs undecoupled state accesses inside
    // `dd.inner` and must be recorded in `other_state_writes` / `other_state_reads`
    // (preventing false `is_pure_simd_inner` / `ParallelLoop` metadata and checking overlap).
    for &off in &state_off_order {
        if matched_state_offs.contains(&off) {
            continue;
        }
        if let Some(aa) = by_state_off.get(&off) {
            let byte_len = (aa.sag.arr_len * aa.sag.elem_bytes) as i64;
            if !aa.stores.is_empty() {
                other_state_writes.push((off, byte_len));
            }
            if !aa.loads.is_empty() {
                other_state_reads.push((off, byte_len));
            }
        }
    }
    if lines.iter().enumerate().any(|(i, l)| {
        let off = l.sag.state_off;
        let byte_len = (l.sag.arr_len * l.sag.elem_bytes) as i64;
        let overlaps_other = other_state_writes
            .iter()
            .chain(other_state_reads.iter())
            .any(|&(wo, wl)| off < wo.saturating_add(wl) && wo < off.saturating_add(byte_len));
        let overlaps_sibling = lines.iter().enumerate().any(|(j, other)| {
            if i == j {
                return false;
            }
            let oo = other.sag.state_off;
            let ol = (other.sag.arr_len * other.sag.elem_bytes) as i64;
            off < oo.saturating_add(ol) && oo < off.saturating_add(byte_len)
        });
        overlaps_other || overlaps_sibling
    }) {
        return Ok((false, false));
    }

    if lines.is_empty() || lines.len() > tuning.delay_decouple_max_lines() {
        return Ok((false, false));
    }

    // Verify every used wrapping index PHI is ONLY used by its own wrap update
    // and the matched delay lines' GEPs (no stray index uses in the loop body!).
    let mut allowed_mem_insts: HashSet<LLVMValueRef> = HashSet::new();
    for line in &lines {
        allowed_mem_insts.insert(line.load_inst);
        allowed_mem_insts.insert(line.store_inst);
    }
    let mut active_widx: Vec<WrapIndexInfo> = Vec::new();
    let mut old_to_new_wslot: HashMap<usize, usize> = HashMap::new();
    let mut dead_index_insts: HashSet<LLVMValueRef> = HashSet::new();

    for (old_slot, &winfo) in wrap_phis.iter().enumerate() {
        if !used_widx_slots.contains(&old_slot) {
            continue;
        }
        let Some(chain) =
            collect_clean_wrap_index_chain(bb, iv.latch_br, &winfo, &allowed_mem_insts)
        else {
            return Ok((false, false));
        };
        let new_slot = active_widx.len();
        active_widx.push(winfo);
        old_to_new_wslot.insert(old_slot, new_slot);
        dead_index_insts.extend(chain);
    }
    for line in &mut lines {
        line.widx_slot = old_to_new_wslot[&line.widx_slot];
    }

    // Collect remaining non-decoupled PHIs (e.g. `s[0..7]` damping states in `fdn8`).
    let decoupled_y_phis: HashSet<LLVMValueRef> = lines
        .iter()
        .filter_map(|l| l.delay_phi.map(|(p, _)| p))
        .collect();
    let decoupled_w_phis: HashSet<LLVMValueRef> = active_widx.iter().map(|w| w.phi).collect();
    let mut other_phis: Vec<(LLVMValueRef, LLVMValueRef, LLVMValueRef)> = Vec::new();
    for &p in &all_phis {
        if p == iv.phi || decoupled_w_phis.contains(&p) || decoupled_y_phis.contains(&p) {
            continue;
        }
        let Some(init) = phi_incoming_for(p, lp.preheader) else {
            return Ok((false, false));
        };
        let Some(back) = phi_incoming_for(p, bb) else {
            return Ok((false, false));
        };
        other_phis.push((p, init, back));
    }

    // Profitability: either decoupling removes ALL PHIs and state writes (pure
    // SIMD chunk loop like `tapiir`), OR we decouple >= 2 delay lines (like
    // `fdn8`, `freeverb`, `dattorro`, `diffuser32`).
    let is_pure_simd_inner =
        other_phis.is_empty() && other_state_writes.is_empty() && !has_local_alloca_writes;
    if !is_pure_simd_inner && lines.len() < 2 {
        return Ok((false, false));
    }

    let ph_term = LLVMGetBasicBlockTerminator(lp.preheader);
    if ph_term.is_null()
        || LLVMGetInstructionOpcode(ph_term) != LLVMOpcode::LLVMBr
        || LLVMGetNumSuccessors(ph_term) != 1
    {
        return Ok((false, false));
    }

    // Validate audio read/write width compatibility before mutating `function` IR.
    let audio_guard = if is_pure_simd_inner {
        let Some(plan) =
            AudioAliasGuardPlan::new(&audio_writes, &audio_reads, &iv, Some(chunk_size))
        else {
            return Ok((false, false));
        };
        Some(plan)
    } else {
        None
    };

    // Cap simultaneous scratch stack allocation well within Onda's 64 KiB
    // call-path stack budget across all targets (e.g. 64 f64 lines on ARM64
    // would otherwise allocate 66 KiB simultaneously across the chunk loop).
    const MAX_CHUNK_DECOUPLE_SCRATCH_BYTES: u64 = 24 * 1024;
    let dl = llvm_sys::target::LLVMGetModuleDataLayout(module);
    let mut planned_scratch_specs: Vec<(LLVMTypeRef, LLVMTypeRef, u64, u64, u32)> =
        Vec::with_capacity(lines.len());
    let mut line_access_aligns: Vec<u32> = Vec::with_capacity(lines.len());
    let mut total_scratch_bytes: u64 = 0;
    for line in &lines {
        let rd_len = if line.delay_phi.is_some() {
            chunk_size + 1
        } else {
            chunk_size
        };
        let rd_ty = LLVMArrayType2(line.sag.elem_ty, rd_len);
        let wr_ty = LLVMArrayType2(line.sag.elem_ty, chunk_size);
        let Some(rd_bytes) = abi_byte_size(dl, rd_ty) else {
            return Ok((false, false));
        };
        let Some(wr_bytes) = abi_byte_size(dl, wr_ty) else {
            return Ok((false, false));
        };
        let Some(elem_abi_size) = abi_byte_size(dl, line.sag.elem_ty).filter(|&sz| sz > 0) else {
            return Ok((false, false));
        };
        let elem_align = abi_alignment(dl, line.sag.elem_ty).unwrap_or(1);
        let buf_align = tuning.chunk_buffer_align().max(elem_align);
        let stride_align = 1u32
            .checked_shl(elem_abi_size.trailing_zeros())
            .unwrap_or(1u32 << 31);
        let orig_ring_align = match (
            LLVMGetAlignment(line.load_inst),
            LLVMGetAlignment(line.store_inst),
        ) {
            (0, 0) => elem_align,
            (a, 0) => a,
            (0, b) => b,
            (a, b) => a.min(b),
        };
        let access_align = buf_align.min(stride_align).min(orig_ring_align).max(1);
        let Some(next_total) = total_scratch_bytes
            .checked_add(rd_bytes)
            .and_then(|s| s.checked_add(wr_bytes))
        else {
            return Ok((false, false));
        };
        if next_total > MAX_CHUNK_DECOUPLE_SCRATCH_BYTES {
            return Ok((false, false));
        }
        total_scratch_bytes = next_total;
        planned_scratch_specs.push((rd_ty, wr_ty, rd_bytes, wr_bytes, buf_align));
        line_access_aligns.push(access_align);
    }

    // 4. Allocate aligned `[chunk_size+1 x T]` / `[chunk_size x T]` buffers in entry block.
    let entry_bb = LLVMGetEntryBasicBlock(function);
    let eb = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(eb, LLVMGetFirstInstruction(entry_bb));
    let mut rd_allocas: Vec<LLVMValueRef> = Vec::with_capacity(lines.len());
    let mut wr_allocas: Vec<LLVMValueRef> = Vec::with_capacity(lines.len());
    let mut scratch_lifetimes: Vec<(LLVMValueRef, u64)> = Vec::with_capacity(lines.len() * 2);
    for (rd_ty, wr_ty, rd_bytes, wr_bytes, buf_align) in planned_scratch_specs {
        let rd = LLVMBuildAlloca(eb, rd_ty, c"dd.rd".as_ptr());
        LLVMSetAlignment(rd, buf_align);
        let wr = LLVMBuildAlloca(eb, wr_ty, c"dd.wr".as_ptr());
        LLVMSetAlignment(wr, buf_align);
        scratch_lifetimes.push((rd, rd_bytes));
        scratch_lifetimes.push((wr, wr_bytes));
        rd_allocas.push(rd);
        wr_allocas.push(wr);
    }
    LLVMDisposeBuilder(eb);

    // 5. Build runtime guard in `lp.preheader`:
    //    - `idx_init < M` for every active wrapping index
    //    - `chunk_size <= k_del < M` for every runtime delay
    //    - Audio disjoint/equal check if pure SIMD inner loop or multiple outputs.
    let i64_ty = LLVMInt64TypeInContext(context);
    let b = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(b, ph_term);
    let mut ok = iv.build_positive_trip_guard(b);
    for w in &active_widx {
        let idx_ok = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntULT,
            w.init,
            LLVMConstInt(w.ty, w.period, 0),
            c"dd.iok".as_ptr(),
        );
        ok = LLVMBuildAnd(b, ok, idx_ok, c"dd.ok".as_ptr());
    }
    for line in &lines {
        if let DelayPattern::RuntimeDelay { k_del } = line.pattern {
            let k_ty = LLVMTypeOf(k_del);
            // When pure-SIMD inner uses direct read/write pointers into `B`,
            // guard `chunk_size <= k_del <= M - chunk_size` (or `M - chunk_size - 1`
            // when a 1-sample-delayed tap also reads `B[rd_pos - 1]`) so the read
            // window and write window `[w_cur, w_cur + chunk_size)` are strictly disjoint.
            let can_direct_delay_phi = is_pure_simd_inner
                && line.delay_phi.is_some()
                && line.sag.arr_len > 2 * chunk_size
                && matches!(
                    LLVMGetTypeKind(line.sag.elem_ty),
                    LLVMTypeKind::LLVMFloatTypeKind
                        | LLVMTypeKind::LLVMDoubleTypeKind
                        | LLVMTypeKind::LLVMIntegerTypeKind
                );
            let max_k = if is_pure_simd_inner
                && line.delay_phi.is_none()
                && line.sag.arr_len >= 2 * chunk_size
            {
                line.sag.arr_len - chunk_size
            } else if can_direct_delay_phi {
                line.sag.arr_len - chunk_size - 1
            } else {
                line.sag.arr_len - 1
            };
            let ge_chunk = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntUGE,
                k_del,
                LLVMConstInt(k_ty, chunk_size, 0),
                c"dd.kge".as_ptr(),
            );
            let le_max = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntULE,
                k_del,
                LLVMConstInt(k_ty, max_k, 0),
                c"dd.kle".as_ptr(),
            );
            ok = LLVMBuildAnd(
                b,
                ok,
                LLVMBuildAnd(b, ge_chunk, le_max, c"dd.kok".as_ptr()),
                c"dd.ok2".as_ptr(),
            );
        }
    }
    // Erase `ph_term` before emitting the audio alias guard so multi-channel
    // (`W + R > 6`) pairwise fallback blocks can split `lp.preheader` cleanly.
    LLVMInstructionEraseFromParent(ph_term);
    LLVMPositionBuilderAtEnd(b, lp.preheader);
    if let Some(ref ag_plan) = audio_guard {
        if let Some(ag) = ag_plan.emit(context, module, b, &iv) {
            ok = LLVMBuildAnd(b, ok, ag, c"dd.aok".as_ptr());
        }
    }
    let guard_exit_bb = LLVMGetInsertBlock(b);

    let dd_pre = LLVMAppendBasicBlockInContext(context, function, c"dd.pre".as_ptr());
    let dd_chunk = LLVMAppendBasicBlockInContext(context, function, c"dd.chunk".as_ptr());
    let dd_inner = LLVMAppendBasicBlockInContext(context, function, c"dd.inner".as_ptr());
    let dd_post = LLVMAppendBasicBlockInContext(context, function, c"dd.post".as_ptr());
    let dd_exit = LLVMAppendBasicBlockInContext(context, function, c"dd.exit".as_ptr());

    let gbr = LLVMBuildCondBr(b, ok, dd_pre, bb);
    mark_likely_branch(context, gbr);

    LLVMPositionBuilderAtEnd(b, dd_pre);
    for &(alloca, bytes) in &scratch_lifetimes {
        emit_lifetime_marker(context, module, b, alloca, bytes, true);
    }
    LLVMBuildBr(b, dd_chunk);

    // 6. Outer chunk header `dd.chunk`:
    LLVMPositionBuilderAtEnd(b, dd_chunk);
    let chunk_start = LLVMBuildPhi(b, iv.ty, c"dd.cs".as_ptr());
    let mut cs_iv = [iv.init];
    let mut cs_ib = [dd_pre];
    LLVMAddIncoming(chunk_start, cs_iv.as_mut_ptr(), cs_ib.as_mut_ptr(), 1);

    let mut widx_chunk_phis: Vec<LLVMValueRef> = Vec::with_capacity(active_widx.len());
    for w in &active_widx {
        let p = LLVMBuildPhi(b, w.ty, c"dd.w".as_ptr());
        let mut v = [w.init];
        let mut bb_in = [dd_pre];
        LLVMAddIncoming(p, v.as_mut_ptr(), bb_in.as_mut_ptr(), 1);
        widx_chunk_phis.push(p);
    }
    let mut y_chunk_phis: Vec<Option<LLVMValueRef>> = Vec::with_capacity(lines.len());
    for line in &lines {
        if let Some((_, y_init)) = line.delay_phi {
            let p = LLVMBuildPhi(b, line.sag.elem_ty, c"dd.y".as_ptr());
            let mut v = [y_init];
            let mut bb_in = [dd_pre];
            LLVMAddIncoming(p, v.as_mut_ptr(), bb_in.as_mut_ptr(), 1);
            y_chunk_phis.push(Some(p));
        } else {
            y_chunk_phis.push(None);
        }
    }
    let mut other_chunk_phis: Vec<LLVMValueRef> = Vec::with_capacity(other_phis.len());
    for &(orig_p, init, _) in &other_phis {
        let p = LLVMBuildPhi(b, LLVMTypeOf(orig_p), c"dd.op".as_ptr());
        let mut v = [init];
        let mut bb_in = [dd_pre];
        LLVMAddIncoming(p, v.as_mut_ptr(), bb_in.as_mut_ptr(), 1);
        other_chunk_phis.push(p);
    }

    let c_chunk = LLVMConstInt(iv.ty, chunk_size, 0);
    let chunk_len = if iv.is_exact_chunk_multiple(chunk_size) {
        c_chunk
    } else {
        let rem = LLVMBuildSub(b, iv.end, chunk_start, c"dd.rem".as_ptr());
        let lt = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntULT,
            rem,
            c_chunk,
            c"dd.lt".as_ptr(),
        );
        LLVMBuildSelect(b, lt, rem, c_chunk, c"dd.clen".as_ptr())
    };
    let chunk_len_i64 = if LLVMGetIntTypeWidth(iv.ty) == 64 {
        chunk_len
    } else {
        LLVMBuildZExt(b, chunk_len, i64_ty, c"dd.clen64".as_ptr())
    };

    // Pre-read all delay lines into `rd_allocas[i]`, or for pure-SIMD inner
    // loops (`tapiir`, `diffuser32`) bypass BOTH pre-read and post-write copies
    // on non-wrapping chunks by pointing directly into `&B[rd_pos]` / `&B[w_cur]`.
    let mut cur_pre_bb = dd_chunk;
    let mut rd_y_ptrs: Vec<LLVMValueRef> = Vec::with_capacity(lines.len());
    let mut rd_nxt_ptrs: Vec<LLVMValueRef> = Vec::with_capacity(lines.len());
    let mut wr_direct_ptrs: Vec<Option<(LLVMValueRef, LLVMValueRef)>> =
        Vec::with_capacity(lines.len());
    let mut load_live_outs: Vec<bool> = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        let load_live_out = has_external_use_in_other_block(line.load_inst, bb);
        load_live_outs.push(load_live_out);
        LLVMPositionBuilderAtEnd(b, cur_pre_bb);
        let w_cur = widx_chunk_phis[line.widx_slot];
        let w_ty = active_widx[line.widx_slot].ty;
        let w_cur_i64 = if LLVMGetIntTypeWidth(w_ty) == 64 {
            w_cur
        } else {
            LLVMBuildZExt(b, w_cur, i64_ty, c"dd.w64".as_ptr())
        };
        let mut fixed_direct: Option<(LLVMValueRef, LLVMValueRef)> = None;
        if is_pure_simd_inner {
            let rem_w = LLVMBuildSub(
                b,
                LLVMConstInt(i64_ty, line.sag.arr_len, 0),
                w_cur_i64,
                c"dd.wrem".as_ptr(),
            );
            let wr_fits = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntUGE,
                rem_w,
                chunk_len_i64,
                c"dd.wfits".as_ptr(),
            );
            let mut w_idx = [w_cur_i64];
            let ring_w_ptr = LLVMBuildInBoundsGEP2(
                b,
                line.sag.elem_ty,
                line.sag.base_ptr,
                w_idx.as_mut_ptr(),
                1,
                c"dd.rwp".as_ptr(),
            );
            let dst_ptr =
                LLVMBuildSelect(b, wr_fits, ring_w_ptr, wr_allocas[i], c"dd.wdst".as_ptr());
            wr_direct_ptrs.push(Some((wr_fits, dst_ptr)));
            if matches!(line.pattern, DelayPattern::FixedRing)
                && line.delay_phi.is_none()
                && !load_live_out
            {
                fixed_direct = Some((wr_fits, ring_w_ptr));
            }
        } else {
            wr_direct_ptrs.push(None);
        }
        let rd_pos_w = match line.pattern {
            DelayPattern::FixedRing => w_cur,
            DelayPattern::RuntimeDelay { k_del } => {
                let k_cast = if LLVMTypeOf(k_del) == w_ty {
                    k_del
                } else {
                    LLVMBuildIntCast2(b, k_del, w_ty, 0, c"dd.kc".as_ptr())
                };
                let diff = LLVMBuildSub(b, w_cur, k_cast, c"dd.rdiff".as_ptr());
                LLVMBuildAnd(
                    b,
                    diff,
                    LLVMConstInt(w_ty, line.sag.arr_len - 1, 0),
                    c"dd.rpos".as_ptr(),
                )
            }
        };
        let rd_pos_i64 = if LLVMGetIntTypeWidth(w_ty) == 64 {
            rd_pos_w
        } else {
            LLVMBuildZExt(b, rd_pos_w, i64_ty, c"dd.rp64".as_ptr())
        };
        let allow_direct_rd = is_pure_simd_inner
            && line.delay_phi.is_none()
            && !load_live_out
            && match line.pattern {
                DelayPattern::FixedRing => true,
                DelayPattern::RuntimeDelay { .. } => line.sag.arr_len >= 2 * chunk_size,
            };
        let allow_direct_y_rd = is_pure_simd_inner
            && line.delay_phi.is_some()
            && matches!(line.pattern, DelayPattern::RuntimeDelay { .. })
            && line.sag.arr_len > 2 * chunk_size
            && matches!(
                LLVMGetTypeKind(line.sag.elem_ty),
                LLVMTypeKind::LLVMFloatTypeKind
                    | LLVMTypeKind::LLVMDoubleTypeKind
                    | LLVMTypeKind::LLVMIntegerTypeKind
            );
        if allow_direct_rd {
            // Zero-copy direct-read fast path: on non-wrapping chunks point `rd_ptr`
            // directly at `&B[rd_pos]` and skip the stack `memcpy` completely.
            let c_len = LLVMConstInt(i64_ty, line.sag.arr_len, 0);
            let c_eb = LLVMConstInt(i64_ty, line.sag.elem_bytes, 0);
            let (rd_fits, ring_r_ptr) = if let Some(fd) = fixed_direct {
                fd
            } else {
                let rem_r = LLVMBuildSub(b, c_len, rd_pos_i64, c"dr.rem".as_ptr());
                let fits_r = LLVMBuildICmp(
                    b,
                    LLVMIntPredicate::LLVMIntUGE,
                    rem_r,
                    chunk_len_i64,
                    c"dr.fits".as_ptr(),
                );
                let mut r_idx = [rd_pos_i64];
                let rp = LLVMBuildInBoundsGEP2(
                    b,
                    line.sag.elem_ty,
                    line.sag.base_ptr,
                    r_idx.as_mut_ptr(),
                    1,
                    c"dr.rp".as_ptr(),
                );
                (fits_r, rp)
            };
            let wrap_bb = LLVMAppendBasicBlockInContext(context, function, c"dr.wrap".as_ptr());
            let done_bb = LLVMAppendBasicBlockInContext(context, function, c"dr.done".as_ptr());
            let br = LLVMBuildCondBr(b, rd_fits, done_bb, wrap_bb);
            mark_likely_branch(context, br);

            LLVMPositionBuilderAtEnd(b, wrap_bb);
            let rem = LLVMBuildSub(b, c_len, rd_pos_i64, c"dr.wrem".as_ptr());
            let bytes1 = LLVMBuildMul(b, rem, c_eb, c"dr.b1".as_ptr());
            let tail = LLVMBuildSub(b, chunk_len_i64, rem, c"dr.tail".as_ptr());
            let bytes2 = LLVMBuildMul(b, tail, c_eb, c"dr.b2".as_ptr());
            let mut l_idx = [rem];
            let lin_mid = LLVMBuildInBoundsGEP2(
                b,
                line.sag.elem_ty,
                rd_allocas[i],
                l_idx.as_mut_ptr(),
                1,
                c"dr.lm".as_ptr(),
            );
            emit_memcpy(context, module, b, rd_allocas[i], ring_r_ptr, bytes1)?;
            emit_memcpy(context, module, b, lin_mid, line.sag.base_ptr, bytes2)?;
            LLVMBuildBr(b, done_bb);

            LLVMPositionBuilderAtEnd(b, done_bb);
            let ptr_ty = LLVMPointerTypeInContext(context, 0);
            let rd_ptr = LLVMBuildPhi(b, ptr_ty, c"dd.rdp".as_ptr());
            let mut p_vals = [ring_r_ptr, rd_allocas[i]];
            let mut p_bbs = [cur_pre_bb, wrap_bb];
            LLVMAddIncoming(rd_ptr, p_vals.as_mut_ptr(), p_bbs.as_mut_ptr(), 2);
            rd_y_ptrs.push(rd_allocas[i]);
            rd_nxt_ptrs.push(rd_ptr);
            cur_pre_bb = done_bb;
        } else if let Some(y_p) = y_chunk_phis[i].filter(|_| allow_direct_y_rd) {
            // Zero-copy direct-read for 1-sample-delayed tap `y_phi`: whenever
            // `1 <= rd_pos <= arr_len - chunk_len` and `B[rd_pos - 1]` matches
            // `y_p` bitwise, point `rd_y_ptr = &B[rd_pos - 1]` and `rd_nxt_ptr = &B[rd_pos]`.
            let c_len = LLVMConstInt(i64_ty, line.sag.arr_len, 0);
            let ge1 = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntUGE,
                rd_pos_i64,
                LLVMConstInt(i64_ty, 1, 0),
                c"dy.ge1".as_ptr(),
            );
            let rem_r = LLVMBuildSub(b, c_len, rd_pos_i64, c"dy.rem".as_ptr());
            let fits_r = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntUGE,
                rem_r,
                chunk_len_i64,
                c"dy.fits".as_ptr(),
            );
            let in_bounds = LLVMBuildAnd(b, ge1, fits_r, c"dy.ib".as_ptr());
            let check_bb = LLVMAppendBasicBlockInContext(context, function, c"dy.chk".as_ptr());
            let wrap_bb = LLVMAppendBasicBlockInContext(context, function, c"dy.wrap".as_ptr());
            let done_bb = LLVMAppendBasicBlockInContext(context, function, c"dy.done".as_ptr());
            let br_ib = LLVMBuildCondBr(b, in_bounds, check_bb, wrap_bb);
            mark_likely_branch(context, br_ib);

            LLVMPositionBuilderAtEnd(b, check_bb);
            let prev_idx = LLVMBuildSub(
                b,
                rd_pos_i64,
                LLVMConstInt(i64_ty, 1, 0),
                c"dy.pidx".as_ptr(),
            );
            let mut py_idx = [prev_idx];
            let ring_y_ptr = LLVMBuildInBoundsGEP2(
                b,
                line.sag.elem_ty,
                line.sag.base_ptr,
                py_idx.as_mut_ptr(),
                1,
                c"dy.yp".as_ptr(),
            );
            let mut pr_idx = [rd_pos_i64];
            let ring_r_ptr = LLVMBuildInBoundsGEP2(
                b,
                line.sag.elem_ty,
                line.sag.base_ptr,
                pr_idx.as_mut_ptr(),
                1,
                c"dy.rp".as_ptr(),
            );
            let prev_val = LLVMBuildLoad2(b, line.sag.elem_ty, ring_y_ptr, c"dy.pv".as_ptr());
            LLVMSetAlignment(prev_val, line_access_aligns[i]);
            let (cmp_a, cmp_b) = match LLVMGetTypeKind(line.sag.elem_ty) {
                LLVMTypeKind::LLVMFloatTypeKind => {
                    let i32_ty = LLVMInt32TypeInContext(context);
                    (
                        LLVMBuildBitCast(b, prev_val, i32_ty, c"dy.ba".as_ptr()),
                        LLVMBuildBitCast(b, y_p, i32_ty, c"dy.bb".as_ptr()),
                    )
                }
                LLVMTypeKind::LLVMDoubleTypeKind => (
                    LLVMBuildBitCast(b, prev_val, i64_ty, c"dy.ba".as_ptr()),
                    LLVMBuildBitCast(b, y_p, i64_ty, c"dy.bb".as_ptr()),
                ),
                _ => (prev_val, y_p),
            };
            let y_match = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntEQ,
                cmp_a,
                cmp_b,
                c"dy.eq".as_ptr(),
            );
            let br_eq = LLVMBuildCondBr(b, y_match, done_bb, wrap_bb);
            mark_likely_branch(context, br_eq);

            LLVMPositionBuilderAtEnd(b, wrap_bb);
            LLVMBuildStore(b, y_p, rd_allocas[i]);
            let mut one_idx = [LLVMConstInt(i64_ty, 1, 0)];
            let rd_dst = LLVMBuildInBoundsGEP2(
                b,
                line.sag.elem_ty,
                rd_allocas[i],
                one_idx.as_mut_ptr(),
                1,
                c"dy.rd1".as_ptr(),
            );
            let wrap_end_bb = emit_ring_slice_copy(
                context,
                module,
                function,
                b,
                line.sag.base_ptr,
                line.sag.arr_len,
                line.sag.elem_ty,
                line.sag.elem_bytes,
                rd_pos_i64,
                chunk_len_i64,
                rd_dst,
                true,
            )?;
            LLVMPositionBuilderAtEnd(b, wrap_end_bb);
            LLVMBuildBr(b, done_bb);

            LLVMPositionBuilderAtEnd(b, done_bb);
            let ptr_ty = LLVMPointerTypeInContext(context, 0);
            let rd_y_ptr = LLVMBuildPhi(b, ptr_ty, c"dd.ryp".as_ptr());
            let mut yp_vals = [ring_y_ptr, rd_allocas[i]];
            let mut yp_bbs = [check_bb, wrap_end_bb];
            LLVMAddIncoming(rd_y_ptr, yp_vals.as_mut_ptr(), yp_bbs.as_mut_ptr(), 2);
            let rd_nxt_ptr = LLVMBuildPhi(b, ptr_ty, c"dd.rnp".as_ptr());
            let mut np_vals = [ring_r_ptr, rd_dst];
            let mut np_bbs = [check_bb, wrap_end_bb];
            LLVMAddIncoming(rd_nxt_ptr, np_vals.as_mut_ptr(), np_bbs.as_mut_ptr(), 2);
            rd_y_ptrs.push(rd_y_ptr);
            rd_nxt_ptrs.push(rd_nxt_ptr);
            cur_pre_bb = done_bb;
        } else {
            let rd_dst = if let Some(y_p) = y_chunk_phis[i] {
                LLVMBuildStore(b, y_p, rd_allocas[i]);
                let mut one_idx = [LLVMConstInt(i64_ty, 1, 0)];
                LLVMBuildInBoundsGEP2(
                    b,
                    line.sag.elem_ty,
                    rd_allocas[i],
                    one_idx.as_mut_ptr(),
                    1,
                    c"dd.rd1".as_ptr(),
                )
            } else {
                rd_allocas[i]
            };
            rd_y_ptrs.push(rd_allocas[i]);
            rd_nxt_ptrs.push(rd_dst);
            cur_pre_bb = emit_ring_slice_copy(
                context,
                module,
                function,
                b,
                line.sag.base_ptr,
                line.sag.arr_len,
                line.sag.elem_ty,
                line.sag.elem_bytes,
                rd_pos_i64,
                chunk_len_i64,
                rd_dst,
                true,
            )?;
        }
    }
    LLVMPositionBuilderAtEnd(b, cur_pre_bb);
    LLVMBuildBr(b, dd_inner);

    // 7. Build inner chunk loop `dd.inner` (`k = 0..chunk_len`).
    LLVMPositionBuilderAtEnd(b, dd_inner);
    let k_phi = LLVMBuildPhi(b, iv.ty, c"dd.k".as_ptr());
    let mut k_iv = [LLVMConstInt(iv.ty, 0, 0)];
    let mut k_ib = [cur_pre_bb];
    LLVMAddIncoming(k_phi, k_iv.as_mut_ptr(), k_ib.as_mut_ptr(), 1);
    let k_i64 = if LLVMGetIntTypeWidth(iv.ty) == 64 {
        k_phi
    } else {
        LLVMBuildZExt(b, k_phi, i64_ty, c"dd.k64".as_ptr())
    };

    let mut inner_map: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    let mut other_inner_phis: Vec<LLVMValueRef> = Vec::with_capacity(other_phis.len());
    for (qi, &(orig_p, _, _)) in other_phis.iter().enumerate() {
        let ip = LLVMBuildPhi(b, LLVMTypeOf(orig_p), c"dd.ip".as_ptr());
        let mut v = [other_chunk_phis[qi]];
        let mut bb_in = [cur_pre_bb];
        LLVMAddIncoming(ip, v.as_mut_ptr(), bb_in.as_mut_ptr(), 1);
        inner_map.insert(orig_p, ip);
        other_inner_phis.push(ip);
    }

    let inner_iv = iv.build_iv_add(b, chunk_start, k_phi, c"dd.iv");
    iv.insert_mapped(b, bb, inner_iv, &mut inner_map);

    // Emit loads from `rd_y_ptrs[i][k]` (for `y_phi`) and `rd_nxt_ptrs[i][k]` (for `load_inst`).
    for (i, line) in lines.iter().enumerate() {
        if let Some((y_phi, _)) = line.delay_phi {
            let mut idx0 = [k_i64];
            let p0 = LLVMBuildInBoundsGEP2(
                b,
                line.sag.elem_ty,
                rd_y_ptrs[i],
                idx0.as_mut_ptr(),
                1,
                c"dd.yp".as_ptr(),
            );
            let yv = LLVMBuildLoad2(b, line.sag.elem_ty, p0, c"dd.yv".as_ptr());
            LLVMSetAlignment(yv, line_access_aligns[i]);
            inner_map.insert(y_phi, yv);
        }
        let mut idx1 = [k_i64];
        let p1 = LLVMBuildInBoundsGEP2(
            b,
            line.sag.elem_ty,
            rd_nxt_ptrs[i],
            idx1.as_mut_ptr(),
            1,
            c"dd.np".as_ptr(),
        );
        let nv = LLVMBuildLoad2(b, line.sag.elem_ty, p1, c"dd.nv".as_ptr());
        LLVMSetAlignment(nv, line_access_aligns[i]);
        inner_map.insert(line.load_inst, nv);
    }

    let line_load_set: HashSet<LLVMValueRef> = lines.iter().map(|l| l.load_inst).collect();
    let line_store_map: HashMap<LLVMValueRef, usize> = lines
        .iter()
        .enumerate()
        .map(|(i, l)| (l.store_inst, i))
        .collect();

    // Clone remaining body instructions in original order.
    let mut cur = LLVMGetFirstInstruction(bb);
    while !cur.is_null() {
        if cur == iv.phi
            || cur == iv.back
            || cur == iv.latch_cmp
            || cur == iv.latch_br
            || LLVMGetInstructionOpcode(cur) == LLVMOpcode::LLVMPHI
            || dead_index_insts.contains(&cur)
            || line_load_set.contains(&cur)
        {
            cur = LLVMGetNextInstruction(cur);
            continue;
        }
        if let Some(&li) = line_store_map.get(&cur) {
            let line = &lines[li];
            let mapped_val = inner_map
                .get(&line.store_val)
                .copied()
                .unwrap_or(line.store_val);
            let wr_base = wr_direct_ptrs[li].map_or(wr_allocas[li], |(_, p)| p);
            let mut w_idx = [k_i64];
            let wp = LLVMBuildInBoundsGEP2(
                b,
                line.sag.elem_ty,
                wr_base,
                w_idx.as_mut_ptr(),
                1,
                c"dd.wp".as_ptr(),
            );
            let st = LLVMBuildStore(b, mapped_val, wp);
            LLVMSetAlignment(st, line_access_aligns[li]);
            cur = LLVMGetNextInstruction(cur);
            continue;
        }
        let cloned = LLVMInstructionClone(cur);
        let nops = LLVMGetNumOperands(cloned) as u32;
        for oi in 0..nops {
            let opnd = LLVMGetOperand(cloned, oi);
            if let Some(&mapped) = inner_map.get(&opnd) {
                LLVMSetOperand(cloned, oi, mapped);
            }
        }
        LLVMInsertIntoBuilder(b, cloned);
        inner_map.insert(cur, cloned);
        cur = LLVMGetNextInstruction(cur);
    }

    // Close inner PHI backedges & latch.
    for (qi, &(_, _, back)) in other_phis.iter().enumerate() {
        let mapped_back = inner_map.get(&back).copied().unwrap_or(back);
        let mut v = [mapped_back];
        let mut bb_in = [dd_inner];
        LLVMAddIncoming(other_inner_phis[qi], v.as_mut_ptr(), bb_in.as_mut_ptr(), 1);
    }
    let k_next = LLVMBuildNSWAdd(b, k_phi, LLVMConstInt(iv.ty, 1, 0), c"dd.kn".as_ptr());
    let mut kn_v = [k_next];
    let mut kn_b = [dd_inner];
    LLVMAddIncoming(k_phi, kn_v.as_mut_ptr(), kn_b.as_mut_ptr(), 1);
    let inner_done = LLVMBuildICmp(
        b,
        LLVMIntPredicate::LLVMIntEQ,
        k_next,
        chunk_len,
        c"dd.idone".as_ptr(),
    );
    let inner_br = LLVMBuildCondBr(b, inner_done, dd_post, dd_inner);

    if is_pure_simd_inner {
        expand_vector_reductions_in_block(context, dd_inner);
        attach_parallel_loop_metadata(context, dd_inner, inner_br)?;
    }

    // 8. Post-chunk `dd.post`: copy `wr_allocas[i]` back into `B[w_cur..]`
    //    (only on cold wrap chunks when direct-write is active), load
    //    `y_next[i] = rd_allocas[i][chunk_len]`, advance `w_cur` and `chunk_start`.
    let mut cur_post_bb = dd_post;
    let mut y_next_vals: Vec<Option<LLVMValueRef>> = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        LLVMPositionBuilderAtEnd(b, cur_post_bb);
        let w_cur = widx_chunk_phis[line.widx_slot];
        let w_ty = active_widx[line.widx_slot].ty;
        let w_cur_i64 = if LLVMGetIntTypeWidth(w_ty) == 64 {
            w_cur
        } else {
            LLVMBuildZExt(b, w_cur, i64_ty, c"dd.wp64".as_ptr())
        };
        if let Some((wr_fits, _)) = wr_direct_ptrs[i] {
            let wrap_wb = LLVMAppendBasicBlockInContext(context, function, c"dd.wwrap".as_ptr());
            let wb_done = LLVMAppendBasicBlockInContext(context, function, c"dd.wdone".as_ptr());
            let wbr = LLVMBuildCondBr(b, wr_fits, wb_done, wrap_wb);
            mark_likely_branch(context, wbr);
            LLVMPositionBuilderAtEnd(b, wrap_wb);
            let c_len = LLVMConstInt(i64_ty, line.sag.arr_len, 0);
            let c_eb = LLVMConstInt(i64_ty, line.sag.elem_bytes, 0);
            let rem = LLVMBuildSub(b, c_len, w_cur_i64, c"ww.rem".as_ptr());
            let mut p_idx = [w_cur_i64];
            let ring_p = LLVMBuildInBoundsGEP2(
                b,
                line.sag.elem_ty,
                line.sag.base_ptr,
                p_idx.as_mut_ptr(),
                1,
                c"ww.rp".as_ptr(),
            );
            let bytes1 = LLVMBuildMul(b, rem, c_eb, c"ww.b1".as_ptr());
            let tail = LLVMBuildSub(b, chunk_len_i64, rem, c"ww.tail".as_ptr());
            let bytes2 = LLVMBuildMul(b, tail, c_eb, c"ww.b2".as_ptr());
            let mut l_idx = [rem];
            let lin_mid = LLVMBuildInBoundsGEP2(
                b,
                line.sag.elem_ty,
                wr_allocas[i],
                l_idx.as_mut_ptr(),
                1,
                c"ww.lm".as_ptr(),
            );
            emit_memcpy(context, module, b, ring_p, wr_allocas[i], bytes1)?;
            emit_memcpy(context, module, b, line.sag.base_ptr, lin_mid, bytes2)?;
            LLVMBuildBr(b, wb_done);
            cur_post_bb = wb_done;
        } else {
            cur_post_bb = emit_ring_slice_copy(
                context,
                module,
                function,
                b,
                line.sag.base_ptr,
                line.sag.arr_len,
                line.sag.elem_ty,
                line.sag.elem_bytes,
                w_cur_i64,
                chunk_len_i64,
                wr_allocas[i],
                false,
            )?;
        }
        LLVMPositionBuilderAtEnd(b, cur_post_bb);
        if y_chunk_phis[i].is_some() {
            let mut end_idx = [chunk_len_i64];
            let yp = LLVMBuildInBoundsGEP2(
                b,
                line.sag.elem_ty,
                rd_y_ptrs[i],
                end_idx.as_mut_ptr(),
                1,
                c"dd.ynp".as_ptr(),
            );
            let yv = LLVMBuildLoad2(b, line.sag.elem_ty, yp, c"dd.yn".as_ptr());
            LLVMSetAlignment(yv, line_access_aligns[i]);
            y_next_vals.push(Some(yv));
        } else if load_live_outs[i] {
            let last_idx = LLVMBuildSub(
                b,
                chunk_len_i64,
                LLVMConstInt(i64_ty, 1, 0),
                c"dd.li".as_ptr(),
            );
            let mut end_idx = [last_idx];
            let lp_p = LLVMBuildInBoundsGEP2(
                b,
                line.sag.elem_ty,
                rd_allocas[i],
                end_idx.as_mut_ptr(),
                1,
                c"dd.lnp".as_ptr(),
            );
            let lv = LLVMBuildLoad2(b, line.sag.elem_ty, lp_p, c"dd.ln".as_ptr());
            LLVMSetAlignment(lv, line_access_aligns[i]);
            y_next_vals.push(Some(lv));
        } else {
            y_next_vals.push(None);
        }
    }

    LLVMPositionBuilderAtEnd(b, cur_post_bb);
    let mut widx_next_vals: Vec<LLVMValueRef> = Vec::with_capacity(active_widx.len());
    for (wi, w) in active_widx.iter().enumerate() {
        let cl_w = if LLVMTypeOf(chunk_len) == w.ty {
            chunk_len
        } else {
            LLVMBuildIntCast2(b, chunk_len, w.ty, 0, c"dd.clw".as_ptr())
        };
        let sum = LLVMBuildAdd(b, widx_chunk_phis[wi], cl_w, c"dd.wsum".as_ptr());
        let w_next = if w.period.is_power_of_two() {
            LLVMBuildAnd(
                b,
                sum,
                LLVMConstInt(w.ty, w.period - 1, 0),
                c"dd.wn".as_ptr(),
            )
        } else {
            let c_m = LLVMConstInt(w.ty, w.period, 0);
            let wrapped = LLVMBuildSub(b, sum, c_m, c"dd.wsub".as_ptr());
            let ge = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntUGE,
                sum,
                c_m,
                c"dd.wge".as_ptr(),
            );
            LLVMBuildSelect(b, ge, wrapped, sum, c"dd.wn".as_ptr())
        };
        widx_next_vals.push(w_next);
        let mut v = [w_next];
        let mut bb_in = [cur_post_bb];
        LLVMAddIncoming(widx_chunk_phis[wi], v.as_mut_ptr(), bb_in.as_mut_ptr(), 1);
    }

    for (i, y_p_opt) in y_chunk_phis.iter().enumerate() {
        if let (Some(y_p), Some(yn)) = (*y_p_opt, y_next_vals[i]) {
            let mut v = [yn];
            let mut bb_in = [cur_post_bb];
            LLVMAddIncoming(y_p, v.as_mut_ptr(), bb_in.as_mut_ptr(), 1);
        }
    }

    let mut other_exit_vals: Vec<LLVMValueRef> = Vec::with_capacity(other_phis.len());
    for (qi, &(_, _, back)) in other_phis.iter().enumerate() {
        let mapped_back = inner_map.get(&back).copied().unwrap_or(back);
        other_exit_vals.push(mapped_back);
        let mut v = [mapped_back];
        let mut bb_in = [cur_post_bb];
        LLVMAddIncoming(other_chunk_phis[qi], v.as_mut_ptr(), bb_in.as_mut_ptr(), 1);
    }

    let chunk_next = iv.build_iv_add(b, chunk_start, chunk_len, c"dd.cn");
    let mut cn_v = [chunk_next];
    let mut cn_b = [cur_post_bb];
    LLVMAddIncoming(chunk_start, cn_v.as_mut_ptr(), cn_b.as_mut_ptr(), 1);
    let all_done = LLVMBuildICmp(
        b,
        LLVMIntPredicate::LLVMIntEQ,
        chunk_next,
        iv.end,
        c"dd.done".as_ptr(),
    );
    LLVMBuildCondBr(b, all_done, dd_exit, dd_chunk);

    // 9. Wire `dd.exit -> lp.exit`.
    LLVMPositionBuilderAtEnd(b, dd_exit);
    for &(alloca, bytes) in &scratch_lifetimes {
        emit_lifetime_marker(context, module, b, alloca, bytes, false);
    }
    LLVMBuildBr(b, lp.exit);

    let mut exit_map: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    exit_map.insert(iv.back, chunk_next);
    for (wi, w) in active_widx.iter().enumerate() {
        exit_map.insert(w.back, widx_next_vals[wi]);
    }
    for (i, line) in lines.iter().enumerate() {
        if let Some(yn) = y_next_vals[i] {
            exit_map.insert(line.load_inst, yn);
        }
    }
    for (qi, &(orig_p, _, back)) in other_phis.iter().enumerate() {
        exit_map.insert(orig_p, other_inner_phis[qi]);
        exit_map.insert(back, other_exit_vals[qi]);
    }
    wire_exit_edge(context, lp, dd_exit, |v| {
        exit_map
            .get(&v)
            .copied()
            .or_else(|| inner_map.get(&v).copied())
            .unwrap_or(v)
    });

    LLVMDisposeBuilder(b);
    super::super::settled_loop::retarget_header_phis(context, bb, lp.preheader, guard_exit_bb);
    Ok((true, is_pure_simd_inner))
}
