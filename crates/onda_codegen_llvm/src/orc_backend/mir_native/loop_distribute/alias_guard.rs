//! Runtime audio-buffer disjointness guard planning and IR emission.

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::LLVMIntPredicate;

use super::super::inline_math::mark_likely_branch;
use super::super::llvm_ir_utils::emit_lifetime_marker;
use super::canonical_iv::{CanonicalIv, CanonicalLatchKind};

/// Authoritative validation and emission boundary for runtime audio-buffer
/// alias guards across loop transforms.
///
/// Enforces:
/// 1. Same-base read/write or duplicate accesses must agree on element width.
/// 2. Mixed element widths require `iv.init == 0` (so base-pointer distances
///    align with iteration 0) and always use full trip-count extent rather than
///    a fixed window extent (different strides close initial gaps mid-loop).
/// 3. Fixed window extents are permitted only when every read and write buffer
///    advances at the exact same element byte stride.
pub(in super::super) struct AudioAliasGuardPlan {
    writes: Vec<(LLVMValueRef, u64)>,
    reads_only: Vec<(LLVMValueRef, u64)>,
    max_elem_bytes: u64,
    pub(super) window_elems: Option<u64>,
}

impl AudioAliasGuardPlan {
    pub(in super::super) unsafe fn new(
        writes_raw: &[(LLVMValueRef, u64)],
        reads_raw: &[(LLVMValueRef, u64)],
        iv: &CanonicalIv,
        window_elems: Option<u64>,
    ) -> Option<Self> {
        let mut writes: Vec<(LLVMValueRef, u64)> = Vec::with_capacity(writes_raw.len());
        let mut max_elem_bytes: u64 = 0;
        for &(wb, web) in writes_raw {
            if web == 0 {
                return None;
            }
            if let Some(&(_, prev_eb)) = writes.iter().find(|&&(b, _)| b == wb) {
                if prev_eb != web {
                    return None;
                }
            } else {
                writes.push((wb, web));
                max_elem_bytes = max_elem_bytes.max(web);
            }
        }
        let mut reads_only: Vec<(LLVMValueRef, u64)> = Vec::with_capacity(reads_raw.len());
        for &(rb, reb) in reads_raw {
            if reb == 0 {
                return None;
            }
            if let Some(&(_, web)) = writes.iter().find(|&&(wb, _)| wb == rb) {
                if web != reb {
                    return None;
                }
                continue;
            }
            if let Some(&(_, prev_eb)) = reads_only.iter().find(|&&(b, _)| b == rb) {
                if prev_eb != reb {
                    return None;
                }
            } else {
                reads_only.push((rb, reb));
                max_elem_bytes = max_elem_bytes.max(reb);
            }
        }
        let all_same_elem = writes
            .iter()
            .chain(reads_only.iter())
            .all(|&(_, eb)| eb == max_elem_bytes);
        let init_is_zero =
            !LLVMIsAConstantInt(iv.init).is_null() && LLVMConstIntGetZExtValue(iv.init) == 0;
        if !all_same_elem && !init_is_zero {
            return None;
        }
        Some(Self {
            writes,
            reads_only,
            max_elem_bytes,
            // Window-sized base-pointer checks are only invariant across
            // iterations/chunks when all buffers advance at the same stride.
            window_elems: all_same_elem.then_some(window_elems).flatten(),
        })
    }

    pub(in super::super) fn needs_guard(&self) -> bool {
        !self.writes.is_empty() && (!self.reads_only.is_empty() || self.writes.len() >= 2)
    }

    pub(in super::super) unsafe fn emit(
        &self,
        context: LLVMContextRef,
        module: LLVMModuleRef,
        gb: LLVMBuilderRef,
        iv: &CanonicalIv,
    ) -> Option<LLVMValueRef> {
        if !self.needs_guard() {
            return None;
        }
        if let Some(w_elems) = self.window_elems {
            if let Some(extent_bytes) = w_elems.checked_mul(self.max_elem_bytes) {
                return Some(build_audio_disjoint_guard(
                    context,
                    module,
                    gb,
                    &self.writes,
                    &self.reads_only,
                    extent_bytes,
                ));
            }
        }
        Some(build_audio_disjoint_guard_for_trip(
            context,
            module,
            gb,
            &self.writes,
            &self.reads_only,
            iv,
            self.max_elem_bytes,
        ))
    }
}

pub(super) unsafe fn build_audio_disjoint_guard(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    gb: LLVMBuilderRef,
    writes: &[(LLVMValueRef, u64)],
    reads_only: &[(LLVMValueRef, u64)],
    extent_bytes: u64,
) -> LLVMValueRef {
    let intptr_ty = llvm_sys::target::LLVMIntPtrTypeInContext(
        context,
        llvm_sys::target::LLVMGetModuleDataLayout(module),
    );
    let extent = LLVMConstInt(intptr_ty, extent_bytes, 0);
    build_audio_disjoint_guard_extent(context, module, gb, writes, reads_only, extent)
}

/// Build a runtime audio-buffer disjointness guard whose byte extent is derived
/// from the loop's actual trip count `(iv.end - iv.init) * elem_bytes`, preventing
/// under-sized guards when a loop runs for more than `block_size` iterations.
unsafe fn build_audio_disjoint_guard_for_trip(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    gb: LLVMBuilderRef,
    writes: &[(LLVMValueRef, u64)],
    reads_only: &[(LLVMValueRef, u64)],
    iv: &CanonicalIv,
    elem_bytes: u64,
) -> LLVMValueRef {
    let intptr_ty = llvm_sys::target::LLVMIntPtrTypeInContext(
        context,
        llvm_sys::target::LLVMGetModuleDataLayout(module),
    );
    let iv_bits = LLVMGetIntTypeWidth(iv.ty);
    let ptr_bits = LLVMGetIntTypeWidth(intptr_ty);
    let max_ptr = if ptr_bits >= 64 {
        u64::MAX
    } else {
        (1u64 << ptr_bits) - 1
    };
    let max_trips = max_ptr / elem_bytes.max(1);
    let (trip, mut bounds_ok) = iv.build_trip_bound_guard(gb, max_trips);
    // For `Eq` latches, also require monotonic non-wrapping `init < end` unsigned
    // so linear `gep base, iv` accesses stay within one contiguous `[init, end)` span.
    if iv.latch_kind == CanonicalLatchKind::Eq {
        let mono = LLVMBuildICmp(
            gb,
            LLVMIntPredicate::LLVMIntULT,
            iv.init,
            iv.end,
            c"dmono".as_ptr(),
        );
        bounds_ok = LLVMBuildAnd(gb, bounds_ok, mono, c"dmok".as_ptr());
    }
    let trip_ptr = if iv_bits < ptr_bits {
        LLVMBuildZExt(gb, trip, intptr_ty, c"dtrip.p".as_ptr())
    } else if iv_bits > ptr_bits {
        LLVMBuildTrunc(gb, trip, intptr_ty, c"dtrip.p".as_ptr())
    } else {
        trip
    };
    let extent = LLVMBuildMul(
        gb,
        trip_ptr,
        LLVMConstInt(intptr_ty, elem_bytes.max(1), 0),
        c"dext".as_ptr(),
    );
    let disj = build_audio_disjoint_guard_extent(context, module, gb, writes, reads_only, extent);
    LLVMBuildAnd(gb, bounds_ok, disj, c"daok".as_ptr())
}

unsafe fn build_audio_disjoint_guard_extent(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    gb: LLVMBuilderRef,
    writes: &[(LLVMValueRef, u64)],
    reads_only: &[(LLVMValueRef, u64)],
    extent: LLVMValueRef,
) -> LLVMValueRef {
    let intptr_ty = llvm_sys::target::LLVMIntPtrTypeInContext(
        context,
        llvm_sys::target::LLVMGetModuleDataLayout(module),
    );
    let w_addrs: Vec<(LLVMValueRef, u64)> = writes
        .iter()
        .map(|&(p, eb)| (LLVMBuildPtrToInt(gb, p, intptr_ty, c"dwa".as_ptr()), eb))
        .collect();
    let r_addrs: Vec<(LLVMValueRef, u64)> = reads_only
        .iter()
        .map(|&(p, eb)| (LLVMBuildPtrToInt(gb, p, intptr_ty, c"dra".as_ptr()), eb))
        .collect();

    let mut safe = LLVMConstInt(LLVMInt1TypeInContext(context), 1, 0);
    if w_addrs.len() + r_addrs.len() <= 6 {
        let mut check_pair = |a: LLVMValueRef, b: LLVMValueRef, allow_equal: bool| {
            let before = LLVMBuildICmp(gb, LLVMIntPredicate::LLVMIntULT, a, b, c"dlt".as_ptr());
            let ab = LLVMBuildSub(gb, b, a, c"dab".as_ptr());
            let ba = LLVMBuildSub(gb, a, b, c"dba".as_ptr());
            let dist = LLVMBuildSelect(gb, before, ab, ba, c"ddist".as_ptr());
            let disj = LLVMBuildICmp(
                gb,
                LLVMIntPredicate::LLVMIntUGE,
                dist,
                extent,
                c"ddisj".as_ptr(),
            );
            let ok = if allow_equal {
                let eq = LLVMBuildICmp(gb, LLVMIntPredicate::LLVMIntEQ, a, b, c"deq".as_ptr());
                LLVMBuildOr(gb, eq, disj, c"dpok".as_ptr())
            } else {
                disj
            };
            safe = LLVMBuildAnd(gb, safe, ok, c"dsok".as_ptr());
        };
        for i in 0..w_addrs.len() {
            for j in i + 1..w_addrs.len() {
                check_pair(w_addrs[i].0, w_addrs[j].0, false);
            }
            for &(r, r_eb) in &r_addrs {
                // In-place `w == r` is sound only when element widths match; mixed
                // widths (e.g. `f32` read vs `f64` write) clobber later iterations.
                check_pair(w_addrs[i].0, r, w_addrs[i].1 == r_eb);
            }
        }
    } else {
        for i in 1..w_addrs.len() {
            let gt = LLVMBuildICmp(
                gb,
                LLVMIntPredicate::LLVMIntUGT,
                w_addrs[i].0,
                w_addrs[i - 1].0,
                c"dwgt".as_ptr(),
            );
            let gap = LLVMBuildSub(gb, w_addrs[i].0, w_addrs[i - 1].0, c"dwgap".as_ptr());
            let far = LLVMBuildICmp(
                gb,
                LLVMIntPredicate::LLVMIntUGE,
                gap,
                extent,
                c"dwfar".as_ptr(),
            );
            safe = LLVMBuildAnd(
                gb,
                safe,
                LLVMBuildAnd(gb, gt, far, c"dwok".as_ptr()),
                c"dws".as_ptr(),
            );
        }
        if !r_addrs.is_empty() && !w_addrs.is_empty() {
            let exact_in_place = if w_addrs.len() == r_addrs.len()
                && w_addrs
                    .iter()
                    .zip(&r_addrs)
                    .all(|(&(_, web), &(_, reb))| web == reb)
            {
                let mut eq_all = LLVMConstInt(LLVMInt1TypeInContext(context), 1, 0);
                for k in 0..w_addrs.len() {
                    let eq = LLVMBuildICmp(
                        gb,
                        LLVMIntPredicate::LLVMIntEQ,
                        w_addrs[k].0,
                        r_addrs[k].0,
                        c"dipeq".as_ptr(),
                    );
                    eq_all = LLVMBuildAnd(gb, eq_all, eq, c"dipall".as_ptr());
                }
                Some(eq_all)
            } else {
                None
            };
            let mut min_r = r_addrs[0].0;
            let mut max_r = r_addrs[0].0;
            for &(r, _) in &r_addrs[1..] {
                let lt =
                    LLVMBuildICmp(gb, LLVMIntPredicate::LLVMIntULT, r, min_r, c"drlt".as_ptr());
                min_r = LLVMBuildSelect(gb, lt, r, min_r, c"drmin".as_ptr());
                let gt =
                    LLVMBuildICmp(gb, LLVMIntPredicate::LLVMIntUGT, r, max_r, c"drgt".as_ptr());
                max_r = LLVMBuildSelect(gb, gt, r, max_r, c"drmax".as_ptr());
            }
            let first_w = w_addrs[0].0;
            let last_w = w_addrs[w_addrs.len() - 1].0;
            let r_before = LLVMBuildAnd(
                gb,
                LLVMBuildICmp(
                    gb,
                    LLVMIntPredicate::LLVMIntUGT,
                    first_w,
                    max_r,
                    c"dbgt".as_ptr(),
                ),
                LLVMBuildICmp(
                    gb,
                    LLVMIntPredicate::LLVMIntUGE,
                    LLVMBuildSub(gb, first_w, max_r, c"dbgap".as_ptr()),
                    extent,
                    c"dbfar".as_ptr(),
                ),
                c"drbef".as_ptr(),
            );
            let r_after = LLVMBuildAnd(
                gb,
                LLVMBuildICmp(
                    gb,
                    LLVMIntPredicate::LLVMIntUGT,
                    min_r,
                    last_w,
                    c"dagt".as_ptr(),
                ),
                LLVMBuildICmp(
                    gb,
                    LLVMIntPredicate::LLVMIntUGE,
                    LLVMBuildSub(gb, min_r, last_w, c"dagap".as_ptr()),
                    extent,
                    c"dafar".as_ptr(),
                ),
                c"draft".as_ptr(),
            );
            let mut r_ok = LLVMBuildOr(gb, r_before, r_after, c"drok".as_ptr());
            if let Some(ip_ok) = exact_in_place {
                r_ok = LLVMBuildOr(gb, r_ok, ip_ok, c"dripok".as_ptr());
            }
            safe = LLVMBuildAnd(gb, safe, r_ok, c"dparok".as_ptr());
        }
        // Fallback for non-ascending or per-channel heap-allocated host buffers
        // (e.g. JUCE/VST3/CLAP/CoreAudio): invoke an out-of-line exact pairwise
        // helper only when the O(W + R) fast check fails, preserving zero call
        // and stack overhead on contiguous/in-place hosts.
        let fast_bb = LLVMGetInsertBlock(gb);
        let func = LLVMGetBasicBlockParent(fast_bb);
        let pw_bb = LLVMAppendBasicBlockInContext(context, func, c"dguard.pw".as_ptr());
        let merge_bb = LLVMAppendBasicBlockInContext(context, func, c"dguard.merge".as_ptr());
        let fast_br = LLVMBuildCondBr(gb, safe, merge_bb, pw_bb);
        mark_likely_branch(context, fast_br);

        let entry_bb = LLVMGetEntryBasicBlock(func);
        let ab = LLVMCreateBuilderInContext(context);
        let first_entry = LLVMGetFirstInstruction(entry_bb);
        if first_entry.is_null() {
            LLVMPositionBuilderAtEnd(ab, entry_bb);
        } else {
            LLVMPositionBuilderBefore(ab, first_entry);
        }
        let ptr_ty = LLVMPointerTypeInContext(context, 0);
        let i32_ty = LLVMInt32TypeInContext(context);
        let ptr_bytes = u64::from(llvm_sys::target::LLVMPointerSize(
            llvm_sys::target::LLVMGetModuleDataLayout(module),
        ));
        let w_arr_ty = LLVMArrayType2(intptr_ty, w_addrs.len() as u64);
        let w_alloca = LLVMBuildAlloca(ab, w_arr_ty, c"dg.w".as_ptr());
        let w_bytes = (w_addrs.len() as u64).saturating_mul(ptr_bytes);
        let (r_alloca, r_bytes) = if r_addrs.is_empty() {
            (LLVMConstPointerNull(ptr_ty), 0u64)
        } else {
            let r_arr_ty = LLVMArrayType2(intptr_ty, r_addrs.len() as u64);
            (
                LLVMBuildAlloca(ab, r_arr_ty, c"dg.r".as_ptr()),
                (r_addrs.len() as u64).saturating_mul(ptr_bytes),
            )
        };
        LLVMDisposeBuilder(ab);

        LLVMPositionBuilderAtEnd(gb, pw_bb);
        emit_lifetime_marker(context, module, gb, w_alloca, w_bytes, true);
        if r_bytes > 0 {
            emit_lifetime_marker(context, module, gb, r_alloca, r_bytes, true);
        }
        for (i, &(wa, _)) in w_addrs.iter().enumerate() {
            let mut idx = [LLVMConstInt(i32_ty, i as u64, 0)];
            let slot = LLVMBuildInBoundsGEP2(
                gb,
                intptr_ty,
                w_alloca,
                idx.as_mut_ptr(),
                1,
                c"dg.wp".as_ptr(),
            );
            LLVMBuildStore(gb, wa, slot);
        }
        for (i, &(ra, _)) in r_addrs.iter().enumerate() {
            let mut idx = [LLVMConstInt(i32_ty, i as u64, 0)];
            let slot = LLVMBuildInBoundsGEP2(
                gb,
                intptr_ty,
                r_alloca,
                idx.as_mut_ptr(),
                1,
                c"dg.rp".as_ptr(),
            );
            LLVMBuildStore(gb, ra, slot);
        }
        let all_same_rw_width = w_addrs
            .iter()
            .all(|&(_, web)| r_addrs.iter().all(|&(_, reb)| web == reb));
        let pw_ok = emit_audio_ptrs_disjoint_call(
            context,
            module,
            gb,
            intptr_ty,
            w_alloca,
            w_addrs.len() as u32,
            r_alloca,
            r_addrs.len() as u32,
            extent,
            all_same_rw_width,
        );
        if r_bytes > 0 {
            emit_lifetime_marker(context, module, gb, r_alloca, r_bytes, false);
        }
        emit_lifetime_marker(context, module, gb, w_alloca, w_bytes, false);
        LLVMBuildBr(gb, merge_bb);

        LLVMPositionBuilderAtEnd(gb, merge_bb);
        let merged = LLVMBuildPhi(gb, LLVMInt1TypeInContext(context), c"dguard.ok".as_ptr());
        let mut vals = [LLVMConstInt(LLVMInt1TypeInContext(context), 1, 0), pw_ok];
        let mut bbs = [fast_bb, pw_bb];
        LLVMAddIncoming(merged, vals.as_mut_ptr(), bbs.as_mut_ptr(), 2);
        safe = merged;
    }
    safe
}

/// Emit (or reuse) an `internal noinline` helper that verifies exact pairwise
/// audio pointer independence for `W + R > 6` loops:
/// - write-write pairs must be strictly disjoint (`|w[i] - w[j]| >= extent`),
/// - write-read pairs must be disjoint or (when `allow_eq_rw`) exactly equal.
#[allow(clippy::too_many_arguments)]
unsafe fn emit_audio_ptrs_disjoint_call(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    gb: LLVMBuilderRef,
    intptr_ty: LLVMTypeRef,
    w_arr: LLVMValueRef,
    n_w: u32,
    r_arr: LLVMValueRef,
    n_r: u32,
    extent: LLVMValueRef,
    allow_eq_rw: bool,
) -> LLVMValueRef {
    let i1_ty = LLVMInt1TypeInContext(context);
    let i32_ty = LLVMInt32TypeInContext(context);
    let ptr_ty = LLVMPointerTypeInContext(context, 0);
    let mut param_tys = [ptr_ty, i32_ty, ptr_ty, i32_ty, intptr_ty, i1_ty];
    let fn_ty = LLVMFunctionType(i1_ty, param_tys.as_mut_ptr(), param_tys.len() as u32, 0);
    let name = c"__onda_audio_ptrs_disjoint";
    let mut helper = LLVMGetNamedFunction(module, name.as_ptr());
    if helper.is_null() {
        helper = LLVMAddFunction(module, name.as_ptr(), fn_ty);
        LLVMSetLinkage(helper, llvm_sys::LLVMLinkage::LLVMInternalLinkage);
        for attr in ["nounwind", "willreturn", "noinline"] {
            let kind = LLVMGetEnumAttributeKindForName(attr.as_ptr().cast(), attr.len());
            if kind != 0 {
                LLVMAddAttributeAtIndex(
                    helper,
                    llvm_sys::LLVMAttributeFunctionIndex,
                    LLVMCreateEnumAttribute(context, kind, 0),
                );
            }
        }
        let ro_kind = LLVMGetEnumAttributeKindForName(c"readonly".as_ptr(), 8);
        if ro_kind != 0 {
            let ro = LLVMCreateEnumAttribute(context, ro_kind, 0);
            LLVMAddAttributeAtIndex(helper, 1, ro);
            LLVMAddAttributeAtIndex(helper, 3, ro);
        }

        let p_w = LLVMGetParam(helper, 0);
        let p_nw = LLVMGetParam(helper, 1);
        let p_r = LLVMGetParam(helper, 2);
        let p_nr = LLVMGetParam(helper, 3);
        let p_ext = LLVMGetParam(helper, 4);
        let p_eq = LLVMGetParam(helper, 5);

        let entry = LLVMAppendBasicBlockInContext(context, helper, c"entry".as_ptr());
        let w_loop = LLVMAppendBasicBlockInContext(context, helper, c"w.loop".as_ptr());
        let w_body = LLVMAppendBasicBlockInContext(context, helper, c"w.body".as_ptr());
        let ww_loop = LLVMAppendBasicBlockInContext(context, helper, c"ww.loop".as_ptr());
        let ww_body = LLVMAppendBasicBlockInContext(context, helper, c"ww.body".as_ptr());
        let ww_done = LLVMAppendBasicBlockInContext(context, helper, c"ww.done".as_ptr());
        let wr_loop = LLVMAppendBasicBlockInContext(context, helper, c"wr.loop".as_ptr());
        let wr_body = LLVMAppendBasicBlockInContext(context, helper, c"wr.body".as_ptr());
        let wr_done = LLVMAppendBasicBlockInContext(context, helper, c"wr.done".as_ptr());
        let w_latch = LLVMAppendBasicBlockInContext(context, helper, c"w.latch".as_ptr());
        let ret_true = LLVMAppendBasicBlockInContext(context, helper, c"ret.t".as_ptr());
        let ret_false = LLVMAppendBasicBlockInContext(context, helper, c"ret.f".as_ptr());

        let b = LLVMCreateBuilderInContext(context);
        let zero32 = LLVMConstInt(i32_ty, 0, 0);
        let one32 = LLVMConstInt(i32_ty, 1, 0);
        let true1 = LLVMConstInt(i1_ty, 1, 0);
        let false1 = LLVMConstInt(i1_ty, 0, 0);

        LLVMPositionBuilderAtEnd(b, entry);
        LLVMBuildBr(b, w_loop);

        LLVMPositionBuilderAtEnd(b, w_loop);
        let i_phi = LLVMBuildPhi(b, i32_ty, c"i".as_ptr());
        let i_done = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntUGE, i_phi, p_nw, c"id".as_ptr());
        LLVMBuildCondBr(b, i_done, ret_true, w_body);

        LLVMPositionBuilderAtEnd(b, w_body);
        let mut idx_i = [i_phi];
        let wp = LLVMBuildGEP2(b, intptr_ty, p_w, idx_i.as_mut_ptr(), 1, c"wp".as_ptr());
        let wa = LLVMBuildLoad2(b, intptr_ty, wp, c"wa".as_ptr());
        let j0 = LLVMBuildAdd(b, i_phi, one32, c"j0".as_ptr());
        LLVMBuildBr(b, ww_loop);

        LLVMPositionBuilderAtEnd(b, ww_loop);
        let j_phi = LLVMBuildPhi(b, i32_ty, c"j".as_ptr());
        let ww_ok = LLVMBuildPhi(b, i1_ty, c"wwok".as_ptr());
        let j_done = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntUGE, j_phi, p_nw, c"jd".as_ptr());
        LLVMBuildCondBr(b, j_done, ww_done, ww_body);

        LLVMPositionBuilderAtEnd(b, ww_body);
        let mut idx_j = [j_phi];
        let wp2 = LLVMBuildGEP2(b, intptr_ty, p_w, idx_j.as_mut_ptr(), 1, c"wp2".as_ptr());
        let wb = LLVMBuildLoad2(b, intptr_ty, wp2, c"wb".as_ptr());
        let lt = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntULT, wa, wb, c"lt".as_ptr());
        let d1 = LLVMBuildSub(b, wb, wa, c"d1".as_ptr());
        let d2 = LLVMBuildSub(b, wa, wb, c"d2".as_ptr());
        let dist = LLVMBuildSelect(b, lt, d1, d2, c"dist".as_ptr());
        let disj = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntUGE,
            dist,
            p_ext,
            c"disj".as_ptr(),
        );
        let ww_ok_n = LLVMBuildAnd(b, ww_ok, disj, c"wwn".as_ptr());
        let j_n = LLVMBuildAdd(b, j_phi, one32, c"jn".as_ptr());
        LLVMBuildBr(b, ww_loop);
        let mut jv = [j0, j_n];
        let mut jb = [w_body, ww_body];
        LLVMAddIncoming(j_phi, jv.as_mut_ptr(), jb.as_mut_ptr(), 2);
        let mut wwv = [true1, ww_ok_n];
        let mut wwb = [w_body, ww_body];
        LLVMAddIncoming(ww_ok, wwv.as_mut_ptr(), wwb.as_mut_ptr(), 2);

        LLVMPositionBuilderAtEnd(b, ww_done);
        LLVMBuildCondBr(b, ww_ok, wr_loop, ret_false);

        LLVMPositionBuilderAtEnd(b, wr_loop);
        let k_phi = LLVMBuildPhi(b, i32_ty, c"k".as_ptr());
        let wr_ok = LLVMBuildPhi(b, i1_ty, c"wrok".as_ptr());
        let k_done = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntUGE, k_phi, p_nr, c"kd".as_ptr());
        LLVMBuildCondBr(b, k_done, wr_done, wr_body);

        LLVMPositionBuilderAtEnd(b, wr_body);
        let mut idx_k = [k_phi];
        let rp = LLVMBuildGEP2(b, intptr_ty, p_r, idx_k.as_mut_ptr(), 1, c"rp".as_ptr());
        let ra = LLVMBuildLoad2(b, intptr_ty, rp, c"ra".as_ptr());
        let lt2 = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntULT, wa, ra, c"lt2".as_ptr());
        let d3 = LLVMBuildSub(b, ra, wa, c"d3".as_ptr());
        let d4 = LLVMBuildSub(b, wa, ra, c"d4".as_ptr());
        let dist2 = LLVMBuildSelect(b, lt2, d3, d4, c"dist2".as_ptr());
        let disj2 = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntUGE,
            dist2,
            p_ext,
            c"disj2".as_ptr(),
        );
        let eq2 = LLVMBuildAnd(
            b,
            p_eq,
            LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntEQ, wa, ra, c"eq2".as_ptr()),
            c"eqok".as_ptr(),
        );
        let ok2 = LLVMBuildOr(b, eq2, disj2, c"ok2".as_ptr());
        let wr_ok_n = LLVMBuildAnd(b, wr_ok, ok2, c"wrn".as_ptr());
        let k_n = LLVMBuildAdd(b, k_phi, one32, c"kn".as_ptr());
        LLVMBuildBr(b, wr_loop);
        let mut kv = [zero32, k_n];
        let mut kb = [ww_done, wr_body];
        LLVMAddIncoming(k_phi, kv.as_mut_ptr(), kb.as_mut_ptr(), 2);
        let mut wrv = [true1, wr_ok_n];
        let mut wrb = [ww_done, wr_body];
        LLVMAddIncoming(wr_ok, wrv.as_mut_ptr(), wrb.as_mut_ptr(), 2);

        LLVMPositionBuilderAtEnd(b, wr_done);
        LLVMBuildCondBr(b, wr_ok, w_latch, ret_false);

        LLVMPositionBuilderAtEnd(b, w_latch);
        let i_n = LLVMBuildAdd(b, i_phi, one32, c"in".as_ptr());
        LLVMBuildBr(b, w_loop);
        let mut iv = [zero32, i_n];
        let mut ib = [entry, w_latch];
        LLVMAddIncoming(i_phi, iv.as_mut_ptr(), ib.as_mut_ptr(), 2);

        LLVMPositionBuilderAtEnd(b, ret_true);
        LLVMBuildRet(b, true1);

        LLVMPositionBuilderAtEnd(b, ret_false);
        LLVMBuildRet(b, false1);
        LLVMDisposeBuilder(b);
    }

    let mut args = [
        w_arr,
        LLVMConstInt(i32_ty, u64::from(n_w), 0),
        r_arr,
        LLVMConstInt(i32_ty, u64::from(n_r), 0),
        extent,
        LLVMConstInt(i1_ty, u64::from(allow_eq_rw), 0),
    ];
    LLVMBuildCall2(
        gb,
        fn_ty,
        helper,
        args.as_mut_ptr(),
        args.len() as u32,
        c"dpw.ok".as_ptr(),
    )
}
