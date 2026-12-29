//! Floating-point phasor and invariant `frem` loop optimizations (`onda_process*`).
//!
//! 1. `hoist_invariant_frem_loops`: hoists invariant `frem` fast-path checks out
//!    of 3-block additive-phasor loops into a single-block `frem.fast` loop so
//!    downstream delay decoupling and loop distribution can analyze them.
//! 2. `eliminate_fast_affine_phasors`: under `reassoc` (Default / `--fast-math`),
//!    breaks constant-increment phasor recurrences using exact `f64` affine phase
//!    so oscillator loops vectorize end-to-end.
//! 3. `version_exact_phasor_wrap`: versions tiny strict-math phasor stages with
//!    bit-exact `s >= 1.0 ? s - 1.0 : s` wrap.
//!
//! Uses only the portable LLVM-C API (`llvm_sys`).
use std::collections::{HashMap, HashSet};
use std::ffi::c_char;

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target_machine::LLVMCodeGenOptLevel;
use llvm_sys::{
    LLVMFastMathAllowReassoc, LLVMFastMathNoInfs, LLVMFastMathNoNaNs, LLVMIntPredicate, LLVMOpcode,
    LLVMRealPredicate, LLVMTypeKind,
};

use super::ensure_named_function;
use super::inline_math::mark_likely_branch;
use super::llvm_ir_utils::is_process_function;
use super::loop_distribute::{classify_mem_access, match_canonical_iv, MemAccess};
use super::settled_loop::{
    can_wire_exit_edge, find_innermost_loops, fn_name, header_phis, is_defined_in_loop,
    is_pure_math_callee_name, phi_incoming_for, replace_phi_incoming_edge, wire_exit_edge,
    SimpleLoop,
};
use super::target_tuning::TargetTuning;
use crate::MirCodegenError;

/// Detect constant-increment floating-point phasors `ph_next = (ph + inc) - floor(ph + inc)`
/// inside `lp`:
/// - Under `reassoc` (Default / `--fast-math`), break the loop-carried recurrence
///   entirely using exact `f64` affine phase `frac(double(ph0) + (k + 1) * double(inc))`,
///   allowing the entire oscillator loop (e.g. `sine`, `autopan`, `svf_mod`) to
///   vectorize end-to-end without a scalar phasor stage.
/// - Returns `(changed, need_vectorize)`.
pub(super) unsafe fn eliminate_fast_affine_phasors(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    lp: &SimpleLoop,
    tuning: TargetTuning,
    visited_headers: &mut HashSet<LLVMBasicBlockRef>,
) -> Result<(bool, bool), MirCodegenError> {
    // Affine phase reduction emits `@llvm.floor.f64` inside the vectorized loop.
    // On targets without hardware FP rounding (e.g., baseline x86-64 SSE2),
    // LLVM legalizes `<2 x double>` floor into scalar `callq floor` libcalls,
    // which is far slower than a branchless `select` wrap.
    if !tuning.has_hw_round() {
        return Ok((false, false));
    }
    let Some(mut iv) = match_canonical_iv(lp) else {
        return Ok((false, false));
    };
    let bb = lp.header;
    let f32_ty = LLVMFloatTypeInContext(context);
    let f64_ty = LLVMDoubleTypeInContext(context);

    struct PhasorMatch {
        phi: LLVMValueRef,
        init: LLVMValueRef,
        inc: LLVMValueRef,
        period: Option<LLVMValueRef>,
        sum: LLVMValueRef,
        aux: Vec<LLVMValueRef>,
        back: LLVMValueRef,
    }

    let mut matches: Vec<PhasorMatch> = Vec::new();
    for phi in header_phis(bb) {
        if phi == iv.phi || LLVMTypeOf(phi) != f32_ty {
            continue;
        }
        let Some(init) = phi_incoming_for(phi, lp.preheader) else {
            continue;
        };
        let Some(back) = phi_incoming_for(phi, bb) else {
            continue;
        };
        let back_inst = LLVMIsAInstruction(back);
        if back_inst.is_null() || LLVMGetInstructionParent(back_inst) != bb {
            continue;
        }
        let only_used_by = |v: LLVMValueRef, allowed: LLVMValueRef| -> bool {
            let mut u = LLVMGetFirstUse(v);
            while !u.is_null() {
                if LLVMGetUser(u) != allowed {
                    return false;
                }
                u = LLVMGetNextUse(u);
            }
            true
        };
        match LLVMGetInstructionOpcode(back_inst) {
            LLVMOpcode::LLVMFSub => {
                let sum = LLVMGetOperand(back_inst, 0);
                let rhs = LLVMGetOperand(back_inst, 1);
                let sum_inst = LLVMIsAInstruction(sum);
                let rhs_inst = LLVMIsAInstruction(rhs);
                if sum_inst.is_null()
                    || rhs_inst.is_null()
                    || LLVMGetInstructionParent(sum_inst) != bb
                    || LLVMGetInstructionParent(rhs_inst) != bb
                    || LLVMGetInstructionOpcode(sum_inst) != LLVMOpcode::LLVMFAdd
                    || (LLVMGetFastMathFlags(sum_inst) & LLVMFastMathAllowReassoc) == 0
                {
                    continue;
                }
                let s0 = LLVMGetOperand(sum_inst, 0);
                let s1 = LLVMGetOperand(sum_inst, 1);
                let inc = if s0 == phi && !is_defined_in_loop(s1, &lp.block_set) {
                    s1
                } else if s1 == phi && !is_defined_in_loop(s0, &lp.block_set) {
                    s0
                } else {
                    continue;
                };
                if LLVMGetInstructionOpcode(rhs_inst) == LLVMOpcode::LLVMCall
                    && fn_name(LLVMGetCalledValue(rhs_inst)) == "llvm.floor.f32"
                    && LLVMGetOperand(rhs_inst, 0) == sum
                    && (LLVMGetFastMathFlags(back_inst) & LLVMFastMathAllowReassoc) != 0
                {
                    let mut sum_ok = true;
                    let mut u = LLVMGetFirstUse(sum_inst);
                    while !u.is_null() {
                        let usr = LLVMGetUser(u);
                        if usr != rhs_inst && usr != back_inst {
                            sum_ok = false;
                            break;
                        }
                        u = LLVMGetNextUse(u);
                    }
                    if !sum_ok || !only_used_by(rhs_inst, back_inst) {
                        continue;
                    }
                    matches.push(PhasorMatch {
                        phi,
                        init,
                        inc,
                        period: None,
                        sum: sum_inst,
                        aux: vec![rhs_inst],
                        back: back_inst,
                    });
                } else if LLVMGetInstructionOpcode(rhs_inst) == LLVMOpcode::LLVMSelect {
                    // Canonical InstCombine form of `frem.fast`:
                    // `fsub(sum, select(fcmp olt(sum, period), 0.0, period))`
                    // (or `select(fcmp oge(sum, period), period, 0.0)`).
                    // Note: `sum_inst` (`fadd fast`) already proved `reassoc` above;
                    // the wrapping `fsub` emitted by `hoist_invariant_frem_loops`
                    // intentionally omits fast flags for Sterbenz exactness.
                    let cond = LLVMIsAInstruction(LLVMGetOperand(rhs_inst, 0));
                    if cond.is_null()
                        || LLVMGetInstructionParent(cond) != bb
                        || LLVMGetInstructionOpcode(cond) != LLVMOpcode::LLVMFCmp
                        || LLVMGetOperand(cond, 0) != sum
                    {
                        continue;
                    }
                    let pred = LLVMGetFCmpPredicate(cond);
                    let period = LLVMGetOperand(cond, 1);
                    if is_defined_in_loop(period, &lp.block_set) {
                        continue;
                    }
                    let t_val = LLVMGetOperand(rhs_inst, 1);
                    let f_val = LLVMGetOperand(rhs_inst, 2);
                    let is_zero = |v: LLVMValueRef| -> bool {
                        if !LLVMIsAConstantFP(v).is_null() {
                            let mut loses = 0;
                            LLVMConstRealGetDouble(v, &mut loses) == 0.0
                        } else {
                            false
                        }
                    };
                    let sel_ok = (pred == LLVMRealPredicate::LLVMRealOLT
                        && is_zero(t_val)
                        && f_val == period)
                        || (pred == LLVMRealPredicate::LLVMRealOGE
                            && t_val == period
                            && is_zero(f_val));
                    if !sel_ok {
                        continue;
                    }
                    let mut sum_ok = true;
                    let mut u = LLVMGetFirstUse(sum_inst);
                    while !u.is_null() {
                        let usr = LLVMGetUser(u);
                        if usr != cond && usr != back_inst {
                            sum_ok = false;
                            break;
                        }
                        u = LLVMGetNextUse(u);
                    }
                    if !sum_ok
                        || !only_used_by(rhs_inst, back_inst)
                        || !only_used_by(cond, rhs_inst)
                    {
                        continue;
                    }
                    matches.push(PhasorMatch {
                        phi,
                        init,
                        inc,
                        period: Some(period),
                        sum: sum_inst,
                        aux: vec![rhs_inst, cond],
                        back: back_inst,
                    });
                }
            }
            LLVMOpcode::LLVMSelect => {
                // Match `select(olt(fadd fast (phi, inc), period), sum, fsub(sum, period))`
                // produced by `hoist_invariant_frem_loop` (e.g. `pitch_shifter` FM).
                let cond = LLVMIsAInstruction(LLVMGetOperand(back_inst, 0));
                let sum = LLVMGetOperand(back_inst, 1);
                let diff = LLVMIsAInstruction(LLVMGetOperand(back_inst, 2));
                if cond.is_null()
                    || diff.is_null()
                    || LLVMGetInstructionParent(cond) != bb
                    || LLVMGetInstructionParent(diff) != bb
                    || LLVMGetInstructionOpcode(cond) != LLVMOpcode::LLVMFCmp
                    || LLVMGetFCmpPredicate(cond) != LLVMRealPredicate::LLVMRealOLT
                    || LLVMGetInstructionOpcode(diff) != LLVMOpcode::LLVMFSub
                    || LLVMGetOperand(cond, 0) != sum
                    || LLVMGetOperand(diff, 0) != sum
                {
                    continue;
                }
                let period = LLVMGetOperand(cond, 1);
                if LLVMGetOperand(diff, 1) != period || is_defined_in_loop(period, &lp.block_set) {
                    continue;
                }
                let sum_inst = LLVMIsAInstruction(sum);
                if sum_inst.is_null()
                    || LLVMGetInstructionParent(sum_inst) != bb
                    || LLVMGetInstructionOpcode(sum_inst) != LLVMOpcode::LLVMFAdd
                    || (LLVMGetFastMathFlags(sum_inst) & LLVMFastMathAllowReassoc) == 0
                {
                    continue;
                }
                let s0 = LLVMGetOperand(sum_inst, 0);
                let s1 = LLVMGetOperand(sum_inst, 1);
                let inc = if s0 == phi && !is_defined_in_loop(s1, &lp.block_set) {
                    s1
                } else if s1 == phi && !is_defined_in_loop(s0, &lp.block_set) {
                    s0
                } else {
                    continue;
                };
                let mut sum_ok = true;
                let mut u = LLVMGetFirstUse(sum_inst);
                while !u.is_null() {
                    let usr = LLVMGetUser(u);
                    if usr != cond && usr != diff && usr != back_inst {
                        sum_ok = false;
                        break;
                    }
                    u = LLVMGetNextUse(u);
                }
                if !sum_ok || !only_used_by(cond, back_inst) || !only_used_by(diff, back_inst) {
                    continue;
                }
                matches.push(PhasorMatch {
                    phi,
                    init,
                    inc,
                    period: Some(period),
                    sum: sum_inst,
                    aux: vec![cond, diff],
                    back: back_inst,
                });
            }
            _ => continue,
        }
    }

    if matches.is_empty() {
        return Ok((false, false));
    }

    let const_f32_val = |v: LLVMValueRef| -> Option<f64> {
        if LLVMIsAConstantFP(v).is_null() {
            return None;
        }
        let mut loses = 0;
        let d = LLVMConstRealGetDouble(v, &mut loses);
        d.is_finite().then_some(d)
    };
    const UNIT_MAX_MAG: f64 = 1.0e4;
    const AFFINE_MAX_TRIP: u64 = 16_384;
    enum PhasorGuard {
        Period {
            init: LLVMValueRef,
            inc: LLVMValueRef,
            period: LLVMValueRef,
            need_trip_check: bool,
        },
        Unit {
            init: LLVMValueRef,
            inc: LLVMValueRef,
            need_trip_check: bool,
        },
    }
    let trip_proven_small = iv
        .const_trip_count()
        .is_some_and(|tc| tc <= AFFINE_MAX_TRIP);
    let matches_needing_guard: Vec<PhasorGuard> =
        matches
            .iter()
            .filter_map(|m| match m.period {
                Some(p) => {
                    let vals_proven = const_f32_val(p)
                        .zip(const_f32_val(m.init))
                        .zip(const_f32_val(m.inc))
                        .is_some_and(|((pv, iv_f), incv)| {
                            (1e-30..=(f64::from(f32::MAX) * 0.5)).contains(&pv)
                                && (0.0..pv).contains(&iv_f)
                                && (0.0..pv).contains(&incv)
                        });
                    (!(vals_proven && trip_proven_small)).then_some(PhasorGuard::Period {
                        init: m.init,
                        inc: m.inc,
                        period: p,
                        need_trip_check: !trip_proven_small,
                    })
                }
                None => {
                    // Keep `|f64(init) + k * f64(inc)| < 2^28` (leaving >= 25
                    // fractional bits in `f64`, strictly exceeding `f32` precision)
                    // and reject NaN/±Inf/huge magnitudes that would suffer
                    // catastrophic cancellation in affine `f64` instead of wrapping
                    // immediately on sample 0.
                    let vals_proven = const_f32_val(m.init).zip(const_f32_val(m.inc)).is_some_and(
                        |(iv_f, incv)| iv_f.abs() <= UNIT_MAX_MAG && incv.abs() <= UNIT_MAX_MAG,
                    );
                    (!(vals_proven && trip_proven_small)).then_some(PhasorGuard::Unit {
                        init: m.init,
                        inc: m.inc,
                        need_trip_check: !trip_proven_small,
                    })
                }
            })
            .collect();

    // If any matched phasor is not statically proven inside its safe affine
    // domain (`[0, period)` with `period in [1e-30, f32::MAX/2]` for
    // single-wrap phasors, or finite `|init|, |inc| <= 1e4` and `trip <= 16384`
    // for unbounded `x - floor(x)` phasors), version the loop behind a
    // preheader guard that falls back to the original scalar loop.
    let mut preheader_for_consts = lp.preheader;
    if !matches_needing_guard.is_empty() {
        let ph_term = LLVMGetBasicBlockTerminator(lp.preheader);
        if ph_term.is_null()
            || LLVMGetInstructionOpcode(ph_term) != LLVMOpcode::LLVMBr
            || LLVMGetNumSuccessors(ph_term) != 1
            || !can_wire_exit_edge(lp)
        {
            return Ok((false, false));
        }
        let function = LLVMGetBasicBlockParent(bb);

        let aff_pre = LLVMInsertBasicBlockInContext(context, bb, c"ph.aff.pre".as_ptr());
        let fallback_bb = LLVMAppendBasicBlockInContext(context, function, c"ph.aff.fb".as_ptr());
        let fb = LLVMCreateBuilderInContext(context);
        LLVMPositionBuilderAtEnd(fb, fallback_bb);
        let mut vmap: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
        let mut orig_phis: Vec<LLVMValueRef> = Vec::new();
        let mut inst = LLVMGetFirstInstruction(bb);
        while !inst.is_null() && LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMPHI {
            let new_phi = LLVMBuildPhi(fb, LLVMTypeOf(inst), c"ph.fb.phi".as_ptr());
            vmap.insert(inst, new_phi);
            orig_phis.push(inst);
            inst = LLVMGetNextInstruction(inst);
        }
        while !inst.is_null() {
            let cloned = LLVMInstructionClone(inst);
            if LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMBr {
                let n_succ = LLVMGetNumSuccessors(cloned);
                for si in 0..n_succ {
                    if LLVMGetSuccessor(cloned, si) == bb {
                        LLVMSetSuccessor(cloned, si, fallback_bb);
                    }
                }
                let cond = LLVMGetCondition(cloned);
                if !cond.is_null() {
                    if let Some(&mapped) = vmap.get(&cond) {
                        LLVMSetCondition(cloned, mapped);
                    }
                }
            } else {
                let n_ops = LLVMGetNumOperands(cloned) as u32;
                let limit = if LLVMGetInstructionOpcode(cloned) == LLVMOpcode::LLVMCall {
                    n_ops.saturating_sub(1)
                } else {
                    n_ops
                };
                for oi in 0..limit {
                    let opnd = LLVMGetOperand(cloned, oi);
                    if let Some(&mapped) = vmap.get(&opnd) {
                        LLVMSetOperand(cloned, oi, mapped);
                    }
                }
            }
            LLVMInsertIntoBuilder(fb, cloned);
            vmap.insert(inst, cloned);
            inst = LLVMGetNextInstruction(inst);
        }
        // Wire `new_phi` incoming edges and `lp.exit` BEFORE replacing `orig_phi`
        // (since `replace_phi_incoming_edge` RAUWs and frees `orig_phi`).
        let mut phis_to_retarget: Vec<(LLVMValueRef, LLVMValueRef)> = Vec::new();
        for &orig_phi in &orig_phis {
            let new_phi = vmap[&orig_phi];
            if let Some(init) = phi_incoming_for(orig_phi, lp.preheader) {
                let mut v = init;
                let mut b = lp.preheader;
                LLVMAddIncoming(new_phi, &mut v, &mut b, 1);
                phis_to_retarget.push((orig_phi, init));
            }
            if let Some(back) = phi_incoming_for(orig_phi, bb) {
                let mut v = vmap.get(&back).copied().unwrap_or(back);
                let mut b = fallback_bb;
                LLVMAddIncoming(new_phi, &mut v, &mut b, 1);
            }
        }
        wire_exit_edge(context, lp, fallback_bb, |v| {
            vmap.get(&v).copied().unwrap_or(v)
        });
        let mut phi_replacements: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
        for (orig_phi, init) in phis_to_retarget {
            let fresh = replace_phi_incoming_edge(context, orig_phi, lp.preheader, init, aff_pre);
            phi_replacements.insert(orig_phi, fresh);
        }
        if let Some(&fresh_iv) = phi_replacements.get(&iv.phi) {
            iv.phi = fresh_iv;
        }
        for m in &mut matches {
            if let Some(&fresh_phi) = phi_replacements.get(&m.phi) {
                m.phi = fresh_phi;
            }
        }
        LLVMDisposeBuilder(fb);

        let gb = LLVMCreateBuilderInContext(context);
        LLVMPositionBuilderBefore(gb, ph_term);
        let zero_f = LLVMConstReal(f32_ty, 0.0);
        let min_safe = LLVMConstReal(f32_ty, 1e-30);
        let max_safe = LLVMConstReal(f32_ty, f64::from(f32::MAX) * 0.5);
        let unit_lo = LLVMConstReal(f32_ty, -UNIT_MAX_MAG);
        let unit_hi = LLVMConstReal(f32_ty, UNIT_MAX_MAG);
        let mut ok = LLVMConstInt(LLVMInt1TypeInContext(context), 1, 0);
        let mut checked_trip = false;
        let emit_trip_check =
            |gb: LLVMBuilderRef, checked_trip: &mut bool| -> Option<LLVMValueRef> {
                if *checked_trip {
                    return None;
                }
                *checked_trip = true;
                // Prove `1 <= exact_trip_count <= AFFINE_MAX_TRIP` under `iv.latch_kind`
                // (rejecting `Eq` wrap-around loops where `init == end` has `trip == 0`
                // yet runs `2^W` iterations).
                let (_, trip_ok) = iv.build_trip_bound_guard(gb, AFFINE_MAX_TRIP);
                Some(trip_ok)
            };
        for guard in &matches_needing_guard {
            match *guard {
                PhasorGuard::Period {
                    init,
                    inc,
                    period,
                    need_trip_check,
                } => {
                    let p_lo = LLVMBuildFCmp(
                        gb,
                        LLVMRealPredicate::LLVMRealOGE,
                        period,
                        min_safe,
                        c"pa.plo".as_ptr(),
                    );
                    let p_hi = LLVMBuildFCmp(
                        gb,
                        LLVMRealPredicate::LLVMRealOLE,
                        period,
                        max_safe,
                        c"pa.phi".as_ptr(),
                    );
                    let i_lo = LLVMBuildFCmp(
                        gb,
                        LLVMRealPredicate::LLVMRealOGE,
                        init,
                        zero_f,
                        c"pa.i0".as_ptr(),
                    );
                    let i_hi = LLVMBuildFCmp(
                        gb,
                        LLVMRealPredicate::LLVMRealOLT,
                        init,
                        period,
                        c"pa.ip".as_ptr(),
                    );
                    let s_lo = LLVMBuildFCmp(
                        gb,
                        LLVMRealPredicate::LLVMRealOGE,
                        inc,
                        zero_f,
                        c"pa.s0".as_ptr(),
                    );
                    let s_hi = LLVMBuildFCmp(
                        gb,
                        LLVMRealPredicate::LLVMRealOLT,
                        inc,
                        period,
                        c"pa.sp".as_ptr(),
                    );
                    let mut pok = LLVMBuildAnd(
                        gb,
                        LLVMBuildAnd(gb, p_lo, p_hi, c"pa.pok".as_ptr()),
                        LLVMBuildAnd(
                            gb,
                            LLVMBuildAnd(gb, i_lo, i_hi, c"pa.iok".as_ptr()),
                            LLVMBuildAnd(gb, s_lo, s_hi, c"pa.sok".as_ptr()),
                            c"pa.isok".as_ptr(),
                        ),
                        c"pa.mok".as_ptr(),
                    );
                    if need_trip_check {
                        if let Some(trip_ok) = emit_trip_check(gb, &mut checked_trip) {
                            pok = LLVMBuildAnd(gb, pok, trip_ok, c"pa.ptok".as_ptr());
                        }
                    }
                    ok = LLVMBuildAnd(gb, ok, pok, c"pa.all".as_ptr());
                }
                PhasorGuard::Unit {
                    init,
                    inc,
                    need_trip_check,
                } => {
                    let i_lo = LLVMBuildFCmp(
                        gb,
                        LLVMRealPredicate::LLVMRealOGE,
                        init,
                        unit_lo,
                        c"pa.uilo".as_ptr(),
                    );
                    let i_hi = LLVMBuildFCmp(
                        gb,
                        LLVMRealPredicate::LLVMRealOLE,
                        init,
                        unit_hi,
                        c"pa.uihi".as_ptr(),
                    );
                    let s_lo = LLVMBuildFCmp(
                        gb,
                        LLVMRealPredicate::LLVMRealOGE,
                        inc,
                        unit_lo,
                        c"pa.uslo".as_ptr(),
                    );
                    let s_hi = LLVMBuildFCmp(
                        gb,
                        LLVMRealPredicate::LLVMRealOLE,
                        inc,
                        unit_hi,
                        c"pa.ushi".as_ptr(),
                    );
                    let mut uok = LLVMBuildAnd(
                        gb,
                        LLVMBuildAnd(gb, i_lo, i_hi, c"pa.uiok".as_ptr()),
                        LLVMBuildAnd(gb, s_lo, s_hi, c"pa.usok".as_ptr()),
                        c"pa.uok".as_ptr(),
                    );
                    if need_trip_check {
                        if let Some(trip_ok) = emit_trip_check(gb, &mut checked_trip) {
                            uok = LLVMBuildAnd(gb, uok, trip_ok, c"pa.utok".as_ptr());
                        }
                    }
                    ok = LLVMBuildAnd(gb, ok, uok, c"pa.all".as_ptr());
                }
            }
        }
        let gbr = LLVMBuildCondBr(gb, ok, aff_pre, fallback_bb);
        mark_likely_branch(context, gbr);
        LLVMInstructionEraseFromParent(ph_term);
        LLVMPositionBuilderAtEnd(gb, aff_pre);
        LLVMBuildBr(gb, bb);
        LLVMDisposeBuilder(gb);
        preheader_for_consts = aff_pre;
        visited_headers.insert(fallback_bb);
    }

    let mut floor_params = [f64_ty];
    let floor_ty = LLVMFunctionType(f64_ty, floor_params.as_mut_ptr(), 1, 0);
    let floor_f64 = ensure_named_function(module, "llvm.floor.f64", floor_ty)?;
    let use_hw_fma = tuning.has_hw_fma();
    let mut fma_params = [f64_ty, f64_ty, f64_ty];
    let fma_ty = LLVMFunctionType(f64_ty, fma_params.as_mut_ptr(), 3, 0);
    let fma_f64 = if use_hw_fma {
        Some(ensure_named_function(module, "llvm.fma.f64", fma_ty)?)
    } else {
        None
    };

    let pb = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(pb, LLVMGetBasicBlockTerminator(preheader_for_consts));

    let lb = LLVMCreateBuilderInContext(context);
    let mut first_non_phi = LLVMGetFirstInstruction(bb);
    while !first_non_phi.is_null() && LLVMGetInstructionOpcode(first_non_phi) == LLVMOpcode::LLVMPHI
    {
        first_non_phi = LLVMGetNextInstruction(first_non_phi);
    }
    LLVMPositionBuilderBefore(lb, first_non_phi);

    let init_is_zero =
        !LLVMIsAConstantInt(iv.init).is_null() && LLVMConstIntGetZExtValue(iv.init) == 0;
    let step_i = if init_is_zero {
        iv.phi
    } else {
        LLVMBuildSub(lb, iv.phi, iv.init, c"ph.step".as_ptr())
    };
    let step_next_i = if init_is_zero {
        LLVMBuildAdd(lb, iv.phi, LLVMConstInt(iv.ty, 1, 0), c"ph.step1".as_ptr())
    } else {
        LLVMBuildAdd(lb, step_i, LLVMConstInt(iv.ty, 1, 0), c"ph.step1".as_ptr())
    };
    let kf_cur = LLVMBuildUIToFP(lb, step_i, f64_ty, c"ph.k".as_ptr());
    let kf_nxt = LLVMBuildUIToFP(lb, step_next_i, f64_ty, c"ph.k1".as_ptr());

    let mut erase_back: Vec<LLVMValueRef> = Vec::with_capacity(matches.len());
    let mut erase_aux: Vec<LLVMValueRef> = Vec::new();
    let mut erase_sum: Vec<LLVMValueRef> = Vec::with_capacity(matches.len());
    let mut erase_phi: Vec<LLVMValueRef> = Vec::with_capacity(matches.len());

    for m in matches {
        let base_d = LLVMBuildFPExt(pb, m.init, f64_ty, c"ph.base".as_ptr());
        let inc_d = LLVMBuildFPExt(pb, m.inc, f64_ty, c"ph.inc".as_ptr());
        let period_parts = m.period.map(|p_val| {
            let pd = LLVMBuildFPExt(pb, p_val, f64_ty, c"ph.per".as_ptr());
            let inv_pd = LLVMBuildFDiv(pb, LLVMConstReal(f64_ty, 1.0), pd, c"ph.iper".as_ptr());
            let neg_pd = LLVMBuildFNeg(pb, pd, c"ph.nper".as_ptr());
            (pd, inv_pd, neg_pd)
        });
        let emit_fma = |a: LLVMValueRef, b: LLVMValueRef, c: LLVMValueRef, name: *const c_char| {
            if let Some(fma_fn) = fma_f64 {
                let mut fma_args = [a, b, c];
                LLVMBuildCall2(lb, fma_ty, fma_fn, fma_args.as_mut_ptr(), 3, name)
            } else {
                let prod = LLVMBuildFMul(lb, a, b, c"ph.mul".as_ptr());
                LLVMBuildFAdd(lb, prod, c, name)
            }
        };
        let emit_wrap = |kf: LLVMValueRef| -> LLVMValueRef {
            let p = emit_fma(kf, inc_d, base_d, c"ph.p".as_ptr());
            let wrapped = if let Some((pd, inv_pd, neg_pd)) = period_parts {
                let scaled = LLVMBuildFMul(lb, p, inv_pd, c"ph.sc".as_ptr());
                let mut fl_args = [scaled];
                let q = LLVMBuildCall2(
                    lb,
                    floor_ty,
                    floor_f64,
                    fl_args.as_mut_ptr(),
                    1,
                    c"ph.q".as_ptr(),
                );
                let rem = emit_fma(q, neg_pd, p, c"ph.rem".as_ptr());
                let lt0 = LLVMBuildFCmp(
                    lb,
                    LLVMRealPredicate::LLVMRealOLT,
                    rem,
                    LLVMConstReal(f64_ty, 0.0),
                    c"ph.lt0".as_ptr(),
                );
                let rem_p = LLVMBuildFAdd(lb, rem, pd, c"ph.remp".as_ptr());
                let rem1 = LLVMBuildSelect(lb, lt0, rem_p, rem, c"ph.w0".as_ptr());
                // Guard against `p * (1/pd)` rounding down at exact integer multiples
                // of `pd` (e.g. `49 * (1/49) < 1`) or `-tiny + pd == pd`, either of
                // which would otherwise leave `rem == pd` instead of wrapping to `0`.
                let gep = LLVMBuildFCmp(
                    lb,
                    LLVMRealPredicate::LLVMRealOGE,
                    rem1,
                    pd,
                    c"ph.gep".as_ptr(),
                );
                let rem_m = LLVMBuildFSub(lb, rem1, pd, c"ph.remm".as_ptr());
                LLVMBuildSelect(lb, gep, rem_m, rem1, c"ph.w".as_ptr())
            } else {
                let mut fl_args = [p];
                let fl = LLVMBuildCall2(
                    lb,
                    floor_ty,
                    floor_f64,
                    fl_args.as_mut_ptr(),
                    1,
                    c"ph.fl".as_ptr(),
                );
                LLVMBuildFSub(lb, p, fl, c"ph.r".as_ptr())
            };
            let v = LLVMBuildFPTrunc(lb, wrapped, f32_ty, c"ph.v".as_ptr());
            // `fptrunc` from `f64` to `f32` can round a value in
            // `[bound - 0.5*ulp_f32(bound), bound)` up to `bound` (`1.0` or `period`),
            // violating `[0, bound)`. Wrap that exact boundary to `0.0` while
            // preserving `NaN` (`fcmp oge` is false on `NaN`).
            let bound_f32 = m.period.unwrap_or_else(|| LLVMConstReal(f32_ty, 1.0));
            let ge_bound = LLVMBuildFCmp(
                lb,
                LLVMRealPredicate::LLVMRealOGE,
                v,
                bound_f32,
                c"ph.geb".as_ptr(),
            );
            LLVMBuildSelect(
                lb,
                ge_bound,
                LLVMConstReal(f32_ty, 0.0),
                v,
                c"ph.cl".as_ptr(),
            )
        };

        let mut cur_uses: Vec<(LLVMValueRef, u32)> = Vec::new();
        let mut u = LLVMGetFirstUse(m.phi);
        while !u.is_null() {
            let usr = LLVMGetUser(u);
            if usr != m.sum {
                let uinst = LLVMIsAInstruction(usr);
                if !uinst.is_null() {
                    let nops = LLVMGetNumOperands(uinst) as u32;
                    for oi in 0..nops {
                        if LLVMGetOperand(uinst, oi) == m.phi {
                            cur_uses.push((uinst, oi));
                        }
                    }
                }
            }
            u = LLVMGetNextUse(u);
        }

        if !cur_uses.is_empty() {
            let mut new_cur = emit_wrap(kf_cur);
            // For unbounded `x - floor(x)` phasors (`period == None`), iteration 0
            // observes `m.init` unwrapped; preserve `m.init` on `step_i == 0` unless
            // `m.init` is statically proven in `[0.0, 1.0)` AND `m.inc` cannot be
            // non-finite (otherwise `0.0 * ±Inf` or `0.0 * NaN` would turn sample 0
            // into `NaN` under default math where `reassoc` is set without `nnan`/`ninf`).
            let sum_fmf = LLVMGetFastMathFlags(m.sum);
            let inc_known_finite = const_f32_val(m.inc).is_some()
                || (sum_fmf & (LLVMFastMathNoNaNs | LLVMFastMathNoInfs))
                    == (LLVMFastMathNoNaNs | LLVMFastMathNoInfs);
            if m.period.is_none()
                && !(inc_known_finite
                    && const_f32_val(m.init).is_some_and(|v| (0.0..1.0).contains(&v)))
            {
                let is_first = LLVMBuildICmp(
                    lb,
                    LLVMIntPredicate::LLVMIntEQ,
                    step_i,
                    LLVMConstInt(iv.ty, 0, 0),
                    c"ph.first".as_ptr(),
                );
                new_cur = LLVMBuildSelect(lb, is_first, m.init, new_cur, c"ph.cur0".as_ptr());
            }
            for (uinst, oi) in cur_uses {
                LLVMSetOperand(uinst, oi, new_cur);
            }
        }

        let new_nxt = emit_wrap(kf_nxt);

        LLVMReplaceAllUsesWith(m.back, new_nxt);
        erase_back.push(m.back);
        erase_aux.extend(m.aux);
        erase_sum.push(m.sum);
        erase_phi.push(m.phi);
    }

    // Erase dead phasor instructions only after `lb` has finished inserting all
    // replacement instructions (otherwise erasing `m.sum` when it equals
    // `first_non_phi` invalidates `lb`'s insertion point for subsequent matches).
    let mut erased: HashSet<LLVMValueRef> = HashSet::new();
    for inst in erase_back
        .into_iter()
        .chain(erase_aux)
        .chain(erase_sum)
        .chain(erase_phi)
    {
        if erased.insert(inst) && LLVMGetFirstUse(inst).is_null() {
            LLVMInstructionEraseFromParent(inst);
        }
    }

    // If eliminating the phasor(s) left a pure zero-state-write, single-output
    // loop (e.g. `dd.ph.inner` in `pitch_shifter` FM), annotate `ParallelLoop`
    // so `LoopVectorize` widens the loop directly without any runtime alias check.
    let remaining_non_iv_phis = header_phis(bb).into_iter().any(|p| p != iv.phi);
    if !remaining_non_iv_phis {
        let function = LLVMGetBasicBlockParent(bb);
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
        let mut all_safe = true;
        let mut audio_out_count = 0usize;
        let mut scan = LLVMGetFirstInstruction(bb);
        while !scan.is_null() {
            let op = LLVMGetInstructionOpcode(scan);
            if op == LLVMOpcode::LLVMCall {
                if !is_pure_math_callee_name(&fn_name(LLVMGetCalledValue(scan))) {
                    all_safe = false;
                    break;
                }
            } else if matches!(
                op,
                LLVMOpcode::LLVMInvoke | LLVMOpcode::LLVMAtomicRMW | LLVMOpcode::LLVMAtomicCmpXchg
            ) {
                all_safe = false;
                break;
            } else if op == LLVMOpcode::LLVMLoad || op == LLVMOpcode::LLVMStore {
                let is_st = op == LLVMOpcode::LLVMStore;
                match classify_mem_access(scan, is_st, iv.phi, lp, state_param, param_param) {
                    Some(MemAccess::ReadOnly) | Some(MemAccess::StateRegion { .. }) if !is_st => {}
                    Some(MemAccess::AudioOutput { .. }) if is_st => {
                        audio_out_count += 1;
                        if audio_out_count > 1 {
                            all_safe = false;
                            break;
                        }
                    }
                    _ => {
                        all_safe = false;
                        break;
                    }
                }
            }
            scan = LLVMGetNextInstruction(scan);
        }
        if all_safe && audio_out_count == 1 {
            super::llvm_ir_utils::attach_parallel_loop_metadata(context, bb, iv.latch_br)?;
        }
    }

    LLVMDisposeBuilder(pb);
    LLVMDisposeBuilder(lb);
    Ok((true, true))
}

/// Bit-exact IEEE-754 fast wrap versioning for tiny scalar phasor stages
/// (`dist.s0` or small loops `<= 24` instructions) where
/// `ph_next = (ph + inc) - floor(ph + inc)`.
/// Guarded by `0.0 <= ph_init < 1.0 && 0.0 <= inc < 1.0`, `ph + inc < 2.0`
/// inductively for every iteration, so `(ph + inc) - floor(ph + inc)` is
/// bit-for-bit identical to `s >= 1.0 ? s - 1.0 : s` (4-cycle select vs
/// 16-cycle `vroundss`).
pub(super) unsafe fn version_exact_phasor_wrap(
    context: LLVMContextRef,
    function: LLVMValueRef,
    lp: &SimpleLoop,
) -> bool {
    if lp.blocks.len() != 1
        || lp.header != lp.latch
        || lp.exit_from != lp.latch
        || !can_wire_exit_edge(lp)
    {
        return false;
    }
    let bb = lp.header;
    let mut inst_count = 0usize;
    let mut cur = LLVMGetFirstInstruction(bb);
    while !cur.is_null() {
        inst_count += 1;
        cur = LLVMGetNextInstruction(cur);
    }
    if inst_count > 24 {
        return false;
    }

    let f32_ty = LLVMFloatTypeInContext(context);
    struct ExactPhasor {
        init: LLVMValueRef,
        inc: LLVMValueRef,
        sum: LLVMValueRef,
        fl: LLVMValueRef,
        back: LLVMValueRef,
    }
    let mut found: Vec<ExactPhasor> = Vec::new();
    for phi in header_phis(bb) {
        if LLVMTypeOf(phi) != f32_ty {
            continue;
        }
        let Some(init) = phi_incoming_for(phi, lp.preheader) else {
            continue;
        };
        let Some(back) = phi_incoming_for(phi, bb) else {
            continue;
        };
        let back_inst = LLVMIsAInstruction(back);
        if back_inst.is_null()
            || LLVMGetInstructionParent(back_inst) != bb
            || LLVMGetInstructionOpcode(back_inst) != LLVMOpcode::LLVMFSub
        {
            continue;
        }
        let sum = LLVMGetOperand(back_inst, 0);
        let fl = LLVMGetOperand(back_inst, 1);
        let sum_inst = LLVMIsAInstruction(sum);
        let fl_inst = LLVMIsAInstruction(fl);
        if sum_inst.is_null()
            || fl_inst.is_null()
            || LLVMGetInstructionParent(sum_inst) != bb
            || LLVMGetInstructionParent(fl_inst) != bb
            || LLVMGetInstructionOpcode(sum_inst) != LLVMOpcode::LLVMFAdd
            || LLVMGetInstructionOpcode(fl_inst) != LLVMOpcode::LLVMCall
            || fn_name(LLVMGetCalledValue(fl_inst)) != "llvm.floor.f32"
            || LLVMGetOperand(fl_inst, 0) != sum
        {
            continue;
        }
        let s0 = LLVMGetOperand(sum_inst, 0);
        let s1 = LLVMGetOperand(sum_inst, 1);
        let inc = if s0 == phi && !is_defined_in_loop(s1, &lp.block_set) {
            s1
        } else if s1 == phi && !is_defined_in_loop(s0, &lp.block_set) {
            s0
        } else {
            continue;
        };
        // Ensure `fl_inst` (`floor(sum)`) is only consumed by `back_inst`;
        // otherwise skipping `fl_inst` when cloning into `fast_bb` would leave
        // a non-dominating reference to `bb`'s `fl_inst`.
        let mut fl_single_use = true;
        let mut fu = LLVMGetFirstUse(fl_inst);
        while !fu.is_null() {
            if LLVMGetUser(fu) != back_inst {
                fl_single_use = false;
                break;
            }
            fu = LLVMGetNextUse(fu);
        }
        if !fl_single_use {
            continue;
        }
        found.push(ExactPhasor {
            init,
            inc,
            sum: sum_inst,
            fl: fl_inst,
            back: back_inst,
        });
    }
    if found.is_empty() {
        return false;
    }

    let ph_term = LLVMGetBasicBlockTerminator(lp.preheader);
    if ph_term.is_null()
        || LLVMGetInstructionOpcode(ph_term) != LLVMOpcode::LLVMBr
        || LLVMGetNumSuccessors(ph_term) != 1
    {
        return false;
    }

    let i32_ty = LLVMInt32TypeInContext(context);
    let i32_zero = LLVMConstInt(i32_ty, 0, 0);
    let one = LLVMConstReal(f32_ty, 1.0);
    let gb = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(gb, ph_term);
    let mut ok = LLVMConstInt(LLVMInt1TypeInContext(context), 1, 0);
    for p in &found {
        // Check positive sign bit (`bitcast f32 -> i32 >= 0`) so `-0.0` is excluded:
        // `(-0.0 + -0.0) - floor(-0.0) = +0.0`, whereas `select(-0.0 >= 1.0, ..., -0.0) = -0.0`.
        let p_bits = LLVMBuildBitCast(gb, p.init, i32_ty, c"pbits".as_ptr());
        let i_bits = LLVMBuildBitCast(gb, p.inc, i32_ty, c"ibits".as_ptr());
        let p_ge0 = LLVMBuildICmp(
            gb,
            LLVMIntPredicate::LLVMIntSGE,
            p_bits,
            i32_zero,
            c"pge0".as_ptr(),
        );
        let p_lt1 = LLVMBuildFCmp(
            gb,
            LLVMRealPredicate::LLVMRealOLT,
            p.init,
            one,
            c"plt1".as_ptr(),
        );
        let i_ge0 = LLVMBuildICmp(
            gb,
            LLVMIntPredicate::LLVMIntSGE,
            i_bits,
            i32_zero,
            c"ige0".as_ptr(),
        );
        let i_lt1 = LLVMBuildFCmp(
            gb,
            LLVMRealPredicate::LLVMRealOLT,
            p.inc,
            one,
            c"ilt1".as_ptr(),
        );
        let pok = LLVMBuildAnd(
            gb,
            LLVMBuildAnd(gb, p_ge0, p_lt1, c"pok".as_ptr()),
            LLVMBuildAnd(gb, i_ge0, i_lt1, c"iok".as_ptr()),
            c"phok".as_ptr(),
        );
        ok = LLVMBuildAnd(gb, ok, pok, c"phall".as_ptr());
    }

    let fast_bb = LLVMAppendBasicBlockInContext(context, function, c"phasor.fast".as_ptr());
    let mut vmap: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    let fb = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderAtEnd(fb, fast_bb);

    let fl_set: HashSet<LLVMValueRef> = found.iter().map(|p| p.fl).collect();
    let back_to_sum: HashMap<LLVMValueRef, LLVMValueRef> =
        found.iter().map(|p| (p.back, p.sum)).collect();

    // Clone PHIs first.
    let mut orig_phis: Vec<LLVMValueRef> = Vec::new();
    let mut inst = LLVMGetFirstInstruction(bb);
    while !inst.is_null() && LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMPHI {
        let new_phi = LLVMBuildPhi(fb, LLVMTypeOf(inst), c"fphi".as_ptr());
        vmap.insert(inst, new_phi);
        orig_phis.push(inst);
        inst = LLVMGetNextInstruction(inst);
    }

    // Clone body instructions, replacing `fsub(sum, floor(sum))` with `select(sum >= 1.0, sum - 1.0, sum)`.
    while !inst.is_null() {
        if fl_set.contains(&inst) {
            inst = LLVMGetNextInstruction(inst);
            continue;
        }
        if let Some(&orig_sum) = back_to_sum.get(&inst) {
            let mapped_sum = vmap.get(&orig_sum).copied().unwrap_or(orig_sum);
            let fmf = LLVMGetFastMathFlags(inst);
            let wrapped = LLVMBuildFSub(fb, mapped_sum, one, c"ph.sub1".as_ptr());
            LLVMSetFastMathFlags(wrapped, fmf);
            let ge1 = LLVMBuildFCmp(
                fb,
                LLVMRealPredicate::LLVMRealOGE,
                mapped_sum,
                one,
                c"ph.ge1".as_ptr(),
            );
            let sel = LLVMBuildSelect(fb, ge1, wrapped, mapped_sum, c"ph.wrap".as_ptr());
            vmap.insert(inst, sel);
            inst = LLVMGetNextInstruction(inst);
            continue;
        }
        let cloned = LLVMInstructionClone(inst);
        if LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMBr {
            let n_succ = LLVMGetNumSuccessors(cloned);
            for si in 0..n_succ {
                if LLVMGetSuccessor(cloned, si) == bb {
                    LLVMSetSuccessor(cloned, si, fast_bb);
                }
            }
            let cond = LLVMGetCondition(cloned);
            if !cond.is_null() {
                if let Some(&mapped) = vmap.get(&cond) {
                    LLVMSetCondition(cloned, mapped);
                }
            }
        } else {
            let n_ops = LLVMGetNumOperands(cloned) as u32;
            for oi in 0..n_ops {
                let opnd = LLVMGetOperand(cloned, oi);
                if let Some(&mapped) = vmap.get(&opnd) {
                    LLVMSetOperand(cloned, oi, mapped);
                }
            }
        }
        LLVMInsertIntoBuilder(fb, cloned);
        vmap.insert(inst, cloned);
        inst = LLVMGetNextInstruction(inst);
    }

    // Populate cloned PHI incoming edges.
    for &orig_phi in &orig_phis {
        let new_phi = vmap[&orig_phi];
        if let Some(init) = phi_incoming_for(orig_phi, lp.preheader) {
            let mut v = init;
            let mut b = lp.preheader;
            LLVMAddIncoming(new_phi, &mut v, &mut b, 1);
        }
        if let Some(back) = phi_incoming_for(orig_phi, bb) {
            let mut v = vmap.get(&back).copied().unwrap_or(back);
            let mut b = fast_bb;
            LLVMAddIncoming(new_phi, &mut v, &mut b, 1);
        }
    }

    // Wire exit PHIs for values flowing out of `bb` to `lp.exit`.
    wire_exit_edge(context, lp, fast_bb, |v| vmap.get(&v).copied().unwrap_or(v));

    // Replace preheader unconditional branch with guarded branch.
    let br = LLVMBuildCondBr(gb, ok, fast_bb, bb);
    mark_likely_branch(context, br);
    LLVMInstructionEraseFromParent(ph_term);

    LLVMDisposeBuilder(gb);
    LLVMDisposeBuilder(fb);
    true
}

/// Version a 3-block loop containing an emitted `frem` diamond
/// (`header -> frem_slow -> frem_done -> header`) for a positive additive
/// phasor `d = (d + step) % period` behind the exact loop-invariant IEEE-754
/// Sterbenz guard `period >= min_safe && 0 <= d_init < period && 0 <= step < period`.
/// By IEEE-754 Sterbenz's Lemma, for every finite `0 <= d < period` and
/// `0 <= step < period`, `rn(d + step) < 2 * period`, and subtracting `period`
/// when `>= period` is bit-exact and stays strictly in `[0, period)` on every
/// iteration — collapsing the 3-block loop into a single branchless block.
unsafe fn hoist_invariant_frem_loop(context: LLVMContextRef, lp: &SimpleLoop) -> bool {
    if lp.blocks.len() != 3
        || lp.header == lp.latch
        || lp.exit_from != lp.latch
        || !can_wire_exit_edge(lp)
    {
        return false;
    }
    let header = lp.header;
    let done = lp.latch;
    let Some(&slow) = lp.blocks.iter().find(|&&b| b != header && b != done) else {
        return false;
    };
    let h_term = LLVMGetBasicBlockTerminator(header);
    if h_term.is_null()
        || LLVMGetInstructionOpcode(h_term) != LLVMOpcode::LLVMBr
        || LLVMGetNumSuccessors(h_term) != 2
    {
        return false;
    }
    let s0 = LLVMGetSuccessor(h_term, 0);
    let s1 = LLVMGetSuccessor(h_term, 1);
    if !((s0 == done && s1 == slow) || (s0 == slow && s1 == done)) {
        return false;
    }
    let slow_term = LLVMGetBasicBlockTerminator(slow);
    if slow_term.is_null()
        || LLVMGetInstructionOpcode(slow_term) != LLVMOpcode::LLVMBr
        || LLVMGetNumSuccessors(slow_term) != 1
        || LLVMGetSuccessor(slow_term, 0) != done
    {
        return false;
    }
    let done_term = LLVMGetBasicBlockTerminator(done);
    if done_term.is_null()
        || LLVMGetInstructionOpcode(done_term) != LLVMOpcode::LLVMBr
        || LLVMGetNumSuccessors(done_term) != 2
    {
        return false;
    }
    let ph_term = LLVMGetBasicBlockTerminator(lp.preheader);
    if ph_term.is_null()
        || LLVMGetInstructionOpcode(ph_term) != LLVMOpcode::LLVMBr
        || LLVMGetNumSuccessors(ph_term) != 1
    {
        return false;
    }

    // Verify `slow` contains only a single `@__onda_frem_slow_f32/f64(sum, period)` call.
    let mut slow_call: LLVMValueRef = std::ptr::null_mut();
    let mut cur = LLVMGetFirstInstruction(slow);
    while !cur.is_null() && cur != slow_term {
        if LLVMGetInstructionOpcode(cur) != LLVMOpcode::LLVMCall || !slow_call.is_null() {
            return false;
        }
        let cname = fn_name(LLVMGetCalledValue(cur));
        if !matches!(
            cname.as_str(),
            "__onda_frem_slow_f32"
                | "__onda_frem_slow_f64"
                | "__onda_frem_slow_fast_f32"
                | "__onda_frem_slow_fast_f64"
        ) {
            return false;
        }
        slow_call = cur;
        cur = LLVMGetNextInstruction(cur);
    }
    if slow_call.is_null() {
        return false;
    }
    let sum_val = LLVMGetOperand(slow_call, 0);
    let period = LLVMGetOperand(slow_call, 1);
    if is_defined_in_loop(period, &lp.block_set) {
        return false;
    }

    // `done` must have a single PHI merging `[fast_val, header]` and `[slow_call, slow]`.
    let done_phis = header_phis(done);
    if done_phis.len() != 1 {
        return false;
    }
    let frem_res = done_phis[0];
    if phi_incoming_for(frem_res, slow) != Some(slow_call) {
        return false;
    }
    let Some(fast_val) = phi_incoming_for(frem_res, header) else {
        return false;
    };
    let fast_inst = LLVMIsAInstruction(fast_val);
    if fast_inst.is_null()
        || LLVMGetInstructionParent(fast_inst) != header
        || LLVMGetInstructionOpcode(fast_inst) != LLVMOpcode::LLVMSelect
    {
        return false;
    }
    let f_cond = LLVMIsAInstruction(LLVMGetOperand(fast_inst, 0));
    if f_cond.is_null()
        || LLVMGetInstructionOpcode(f_cond) != LLVMOpcode::LLVMFCmp
        || LLVMGetFCmpPredicate(f_cond) != LLVMRealPredicate::LLVMRealOLT
        || LLVMGetOperand(f_cond, 0) != sum_val
        || LLVMGetOperand(f_cond, 1) != period
        || LLVMGetOperand(fast_inst, 1) != sum_val
    {
        return false;
    }
    let diff_inst = LLVMIsAInstruction(LLVMGetOperand(fast_inst, 2));
    if diff_inst.is_null()
        || LLVMGetInstructionOpcode(diff_inst) != LLVMOpcode::LLVMFSub
        || LLVMGetOperand(diff_inst, 0) != sum_val
        || LLVMGetOperand(diff_inst, 1) != period
    {
        return false;
    }

    // Verify `h_term`'s branch predicate is a pure boolean guard over `sum_val`/`diff_inst`
    // and loop-invariant values (i.e. the compiler-emitted `frem` fast-path condition,
    // not an unrelated branch).
    unsafe fn check_frem_guard_cond(
        v: LLVMValueRef,
        sum_val: LLVMValueRef,
        diff_inst: LLVMValueRef,
        header: LLVMBasicBlockRef,
        block_set: &HashSet<LLVMBasicBlockRef>,
        depth: usize,
    ) -> (bool, bool) {
        if depth == 0 || v.is_null() {
            return (false, false);
        }
        if !is_defined_in_loop(v, block_set) {
            return (true, false);
        }
        let inst = LLVMIsAInstruction(v);
        if inst.is_null() || LLVMGetInstructionParent(inst) != header {
            return (false, false);
        }
        match LLVMGetInstructionOpcode(inst) {
            LLVMOpcode::LLVMFCmp => {
                let a = LLVMGetOperand(inst, 0);
                let b = LLVMGetOperand(inst, 1);
                let a_dep = a == sum_val || a == diff_inst;
                let b_dep = b == sum_val || b == diff_inst;
                let a_ok = a_dep || !is_defined_in_loop(a, block_set);
                let b_ok = b_dep || !is_defined_in_loop(b, block_set);
                (a_ok && b_ok, a_dep || b_dep)
            }
            LLVMOpcode::LLVMAnd | LLVMOpcode::LLVMOr | LLVMOpcode::LLVMXor => {
                let (ok0, ref0) = check_frem_guard_cond(
                    LLVMGetOperand(inst, 0),
                    sum_val,
                    diff_inst,
                    header,
                    block_set,
                    depth - 1,
                );
                let (ok1, ref1) = check_frem_guard_cond(
                    LLVMGetOperand(inst, 1),
                    sum_val,
                    diff_inst,
                    header,
                    block_set,
                    depth - 1,
                );
                (ok0 && ok1, ref0 || ref1)
            }
            LLVMOpcode::LLVMSelect => {
                let (ok0, ref0) = check_frem_guard_cond(
                    LLVMGetOperand(inst, 0),
                    sum_val,
                    diff_inst,
                    header,
                    block_set,
                    depth - 1,
                );
                let (ok1, ref1) = check_frem_guard_cond(
                    LLVMGetOperand(inst, 1),
                    sum_val,
                    diff_inst,
                    header,
                    block_set,
                    depth - 1,
                );
                let (ok2, ref2) = check_frem_guard_cond(
                    LLVMGetOperand(inst, 2),
                    sum_val,
                    diff_inst,
                    header,
                    block_set,
                    depth - 1,
                );
                (ok0 && ok1 && ok2, ref0 || ref1 || ref2)
            }
            _ => (false, false),
        }
    }
    let (guard_ok, guard_refs_sum) = check_frem_guard_cond(
        LLVMGetCondition(h_term),
        sum_val,
        diff_inst,
        header,
        &lp.block_set,
        8,
    );
    if !guard_ok || !guard_refs_sum {
        return false;
    }

    // Verify `sum_val = fadd(d_phi, step)` where `d_phi` loops back from `frem_res`
    // and `step` is loop-invariant.
    let sum_inst = LLVMIsAInstruction(sum_val);
    if sum_inst.is_null()
        || LLVMGetInstructionParent(sum_inst) != header
        || LLVMGetInstructionOpcode(sum_inst) != LLVMOpcode::LLVMFAdd
    {
        return false;
    }
    let a = LLVMGetOperand(sum_inst, 0);
    let b = LLVMGetOperand(sum_inst, 1);
    let (d_phi, step) = if !is_defined_in_loop(a, &lp.block_set)
        && !LLVMIsAPHINode(b).is_null()
        && LLVMGetInstructionParent(b) == header
    {
        (b, a)
    } else if !is_defined_in_loop(b, &lp.block_set)
        && !LLVMIsAPHINode(a).is_null()
        && LLVMGetInstructionParent(a) == header
    {
        (a, b)
    } else {
        return false;
    };
    if phi_incoming_for(d_phi, done) != Some(frem_res) {
        return false;
    }
    let Some(d_init) = phi_incoming_for(d_phi, lp.preheader) else {
        return false;
    };

    let fp_ty = LLVMTypeOf(d_phi);
    let (min_safe_period, max_safe_period) = match LLVMGetTypeKind(fp_ty) {
        LLVMTypeKind::LLVMFloatTypeKind => (
            LLVMConstReal(fp_ty, 1e-30),
            LLVMConstReal(fp_ty, f64::from(f32::MAX) * 0.5),
        ),
        LLVMTypeKind::LLVMDoubleTypeKind => (
            LLVMConstReal(fp_ty, 1e-300),
            LLVMConstReal(fp_ty, f64::MAX * 0.5),
        ),
        _ => return false,
    };
    let zero = LLVMConstReal(fp_ty, 0.0);

    let h_phis = header_phis(header);
    for &p in &h_phis {
        if phi_incoming_for(p, lp.preheader).is_none() || phi_incoming_for(p, done).is_none() {
            return false;
        }
    }

    // Build preheader guard + dedicated preheader `frem.pre` + single-block fast loop `frem.fast`.
    let fast_bb = LLVMInsertBasicBlockInContext(context, header, c"frem.fast".as_ptr());
    let fast_pre = LLVMInsertBasicBlockInContext(context, fast_bb, c"frem.pre".as_ptr());
    let gb = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(gb, ph_term);
    let p_lo = LLVMBuildFCmp(
        gb,
        LLVMRealPredicate::LLVMRealOGE,
        period,
        min_safe_period,
        c"fr.plo".as_ptr(),
    );
    let p_hi = LLVMBuildFCmp(
        gb,
        LLVMRealPredicate::LLVMRealOLE,
        period,
        max_safe_period,
        c"fr.phi".as_ptr(),
    );
    let p_ok = LLVMBuildAnd(gb, p_lo, p_hi, c"fr.pok".as_ptr());
    let d_ge0 = LLVMBuildFCmp(
        gb,
        LLVMRealPredicate::LLVMRealOGE,
        d_init,
        zero,
        c"fr.d0".as_ptr(),
    );
    let d_ltp = LLVMBuildFCmp(
        gb,
        LLVMRealPredicate::LLVMRealOLT,
        d_init,
        period,
        c"fr.dp".as_ptr(),
    );
    let s_ge0 = LLVMBuildFCmp(
        gb,
        LLVMRealPredicate::LLVMRealOGE,
        step,
        zero,
        c"fr.s0".as_ptr(),
    );
    let s_ltp = LLVMBuildFCmp(
        gb,
        LLVMRealPredicate::LLVMRealOLT,
        step,
        period,
        c"fr.sp".as_ptr(),
    );
    let ok1 = LLVMBuildAnd(
        gb,
        p_ok,
        LLVMBuildAnd(gb, d_ge0, d_ltp, c"fr.dok".as_ptr()),
        c"fr.ok1".as_ptr(),
    );
    let ok = LLVMBuildAnd(
        gb,
        ok1,
        LLVMBuildAnd(gb, s_ge0, s_ltp, c"fr.sok".as_ptr()),
        c"fr.ok".as_ptr(),
    );
    let gbr = LLVMBuildCondBr(gb, ok, fast_pre, header);
    mark_likely_branch(context, gbr);
    LLVMInstructionEraseFromParent(ph_term);
    LLVMPositionBuilderAtEnd(gb, fast_pre);
    LLVMBuildBr(gb, fast_bb);
    LLVMDisposeBuilder(gb);

    // Clone header PHIs, header body, and done body into `fast_bb`.
    let fb = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderAtEnd(fb, fast_bb);
    let mut vmap: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    let mut cloned_phis: Vec<(LLVMValueRef, LLVMValueRef)> = Vec::with_capacity(h_phis.len());
    for &p in &h_phis {
        let np = LLVMBuildPhi(fb, LLVMTypeOf(p), c"fr.phi".as_ptr());
        if let Some(init) = phi_incoming_for(p, lp.preheader) {
            let mut iv = [init];
            let mut ib = [fast_pre];
            LLVMAddIncoming(np, iv.as_mut_ptr(), ib.as_mut_ptr(), 1);
        }
        vmap.insert(p, np);
        cloned_phis.push((p, np));
    }

    let mut cur = LLVMGetFirstInstruction(header);
    while !cur.is_null() && cur != h_term {
        if LLVMGetInstructionOpcode(cur) != LLVMOpcode::LLVMPHI {
            let cl = LLVMInstructionClone(cur);
            let nops = LLVMGetNumOperands(cl) as u32;
            let limit = if LLVMGetInstructionOpcode(cl) == LLVMOpcode::LLVMCall {
                nops.saturating_sub(1)
            } else {
                nops
            };
            for oi in 0..limit {
                let op = LLVMGetOperand(cl, oi);
                if let Some(&m) = vmap.get(&op) {
                    LLVMSetOperand(cl, oi, m);
                }
            }
            LLVMInsertIntoBuilder(fb, cl);
            vmap.insert(cur, cl);
        }
        cur = LLVMGetNextInstruction(cur);
    }
    // Map `frem_res` directly to cloned `fast_val`!
    if let Some(&mapped_fast) = vmap.get(&fast_val) {
        vmap.insert(frem_res, mapped_fast);
    }

    let mut cur = LLVMGetFirstInstruction(done);
    while !cur.is_null() && cur != done_term {
        if LLVMGetInstructionOpcode(cur) != LLVMOpcode::LLVMPHI {
            let cl = LLVMInstructionClone(cur);
            let nops = LLVMGetNumOperands(cl) as u32;
            let limit = if LLVMGetInstructionOpcode(cl) == LLVMOpcode::LLVMCall {
                nops.saturating_sub(1)
            } else {
                nops
            };
            for oi in 0..limit {
                let op = LLVMGetOperand(cl, oi);
                if let Some(&m) = vmap.get(&op) {
                    LLVMSetOperand(cl, oi, m);
                }
            }
            LLVMInsertIntoBuilder(fb, cl);
            vmap.insert(cur, cl);
        }
        cur = LLVMGetNextInstruction(cur);
    }

    // Wire backedges of `fast_bb` PHIs and latch branch.
    for &(orig_p, new_p) in &cloned_phis {
        if let Some(back) = phi_incoming_for(orig_p, done) {
            let mapped = vmap.get(&back).copied().unwrap_or(back);
            let mut bv = [mapped];
            let mut bb_in = [fast_bb];
            LLVMAddIncoming(new_p, bv.as_mut_ptr(), bb_in.as_mut_ptr(), 1);
        }
    }
    let done_cond = LLVMGetCondition(done_term);
    let mapped_cond = vmap.get(&done_cond).copied().unwrap_or(done_cond);
    if lp.continue_on_true {
        LLVMBuildCondBr(fb, mapped_cond, fast_bb, lp.exit);
    } else {
        LLVMBuildCondBr(fb, mapped_cond, lp.exit, fast_bb);
    }
    LLVMDisposeBuilder(fb);

    wire_exit_edge(context, lp, fast_bb, |v| vmap.get(&v).copied().unwrap_or(v));
    true
}

/// Hoist invariant `frem` fast-path checks out of 3-block additive-phasor loops
/// across all `onda_process*` functions, producing single-block `frem.fast` loops
/// with dedicated `frem.pre` preheaders so downstream `delay_decouple` and
/// `distribute_sample_loops` can analyze them. Returns `(changed, fallback_headers)`.
pub(super) unsafe fn hoist_invariant_frem_loops(
    module: LLVMModuleRef,
    opt_level: LLVMCodeGenOptLevel,
) -> (bool, HashSet<LLVMBasicBlockRef>) {
    if opt_level == LLVMCodeGenOptLevel::LLVMCodeGenLevelNone {
        return (false, HashSet::new());
    }
    let context = LLVMGetModuleContext(module);
    let mut changed = false;
    let mut fallbacks: HashSet<LLVMBasicBlockRef> = HashSet::new();
    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        if is_process_function(function) {
            let mut visited: HashSet<LLVMBasicBlockRef> = HashSet::new();
            loop {
                let loops = find_innermost_loops(function);
                let mut did = false;
                for lp in &loops {
                    if !visited.insert(lp.header) {
                        continue;
                    }
                    if hoist_invariant_frem_loop(context, lp) {
                        changed = true;
                        fallbacks.insert(lp.header);
                        did = true;
                        break;
                    }
                }
                if !did {
                    break;
                }
            }
        }
        function = LLVMGetNextFunction(function);
    }
    (changed, fallbacks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hoist_invariant_frem_loop_declines_non_instruction_fadd_operands() {
        // Regression: `hoist_invariant_frem_loop` inspects the operands of
        // `sum_val = fadd a, b` to find an additive phase PHI. If either operand
        // is a non-instruction (`ConstantFP` or function `Argument`), calling
        // `LLVMGetInstructionOpcode` without checking `LLVMIsAPHINode` crashes
        // inside LLVM's `cast<Instruction>`.
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"frem_const_op_test".as_ptr(), ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let void_ty = LLVMVoidTypeInContext(ctx);
            let mut fn_params = [f32_ty, f32_ty, i32_ty];
            let fn_ty = LLVMFunctionType(void_ty, fn_params.as_mut_ptr(), 3, 0);

            let mut fmod_params = [f32_ty, f32_ty];
            let fmod_ty = LLVMFunctionType(f32_ty, fmod_params.as_mut_ptr(), 2, 0);
            let fmodf = LLVMAddFunction(module, c"fmodf".as_ptr(), fmod_ty);

            for (name, lhs_is_const) in [
                (c"onda_process_frem_rhs_const", false),
                (c"onda_process_frem_lhs_const", true),
            ] {
                let func = LLVMAddFunction(module, name.as_ptr(), fn_ty);
                let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
                let header = LLVMAppendBasicBlockInContext(ctx, func, c"header".as_ptr());
                let slow = LLVMAppendBasicBlockInContext(ctx, func, c"slow".as_ptr());
                let done = LLVMAppendBasicBlockInContext(ctx, func, c"done".as_ptr());
                let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
                let b = LLVMCreateBuilderInContext(ctx);

                let param_x = LLVMGetParam(func, 0);
                let period = LLVMGetParam(func, 1);
                let n = LLVMGetParam(func, 2);

                LLVMPositionBuilderAtEnd(b, pre);
                LLVMBuildBr(b, header);

                LLVMPositionBuilderAtEnd(b, header);
                let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
                let c_one = LLVMConstReal(f32_ty, 1.0);
                let sum = if lhs_is_const {
                    LLVMBuildFAdd(b, c_one, param_x, c"sum".as_ptr())
                } else {
                    LLVMBuildFAdd(b, param_x, c_one, c"sum".as_ptr())
                };
                let zero = LLVMConstReal(f32_ty, 0.0);
                let ge0 = LLVMBuildFCmp(
                    b,
                    LLVMRealPredicate::LLVMRealOGE,
                    sum,
                    zero,
                    c"ge0".as_ptr(),
                );
                let lt2p = LLVMBuildFCmp(
                    b,
                    LLVMRealPredicate::LLVMRealOLT,
                    sum,
                    LLVMBuildFMul(b, period, LLVMConstReal(f32_ty, 2.0), c"p2".as_ptr()),
                    c"lt2p".as_ptr(),
                );
                let guard = LLVMBuildAnd(b, ge0, lt2p, c"guard".as_ptr());
                let diff = LLVMBuildFSub(b, sum, period, c"diff".as_ptr());
                let ge_p = LLVMBuildFCmp(
                    b,
                    LLVMRealPredicate::LLVMRealOGE,
                    sum,
                    period,
                    c"gep".as_ptr(),
                );
                let fast_val = LLVMBuildSelect(b, ge_p, diff, sum, c"fast".as_ptr());
                LLVMBuildCondBr(b, guard, done, slow);

                LLVMPositionBuilderAtEnd(b, slow);
                let mut fmod_args = [sum, period];
                let slow_val = LLVMBuildCall2(
                    b,
                    fmod_ty,
                    fmodf,
                    fmod_args.as_mut_ptr(),
                    2,
                    c"slow.v".as_ptr(),
                );
                LLVMBuildBr(b, done);

                LLVMPositionBuilderAtEnd(b, done);
                let res = LLVMBuildPhi(b, f32_ty, c"res".as_ptr());
                let mut r_vs = [fast_val, slow_val];
                let mut r_bs = [header, slow];
                LLVMAddIncoming(res, r_vs.as_mut_ptr(), r_bs.as_mut_ptr(), 2);
                let iv_next = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());
                let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), iv_next];
                let mut iv_bs = [pre, done];
                LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
                let cmp = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntSLT, iv_next, n, c"c".as_ptr());
                LLVMBuildCondBr(b, cmp, header, exit);

                LLVMPositionBuilderAtEnd(b, exit);
                LLVMBuildRetVoid(b);
                LLVMDisposeBuilder(b);
            }

            let (changed, _) =
                hoist_invariant_frem_loops(module, LLVMCodeGenOptLevel::LLVMCodeGenLevelAggressive);
            assert!(
                !changed,
                "frem loop whose fadd has non-PHI/constant operands must decline cleanly"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn eliminate_fast_affine_phasors_guards_period_phasor_dynamic_trip_count() {
        use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyFunction};
        use llvm_sys::core::{LLVMDisposeMessage, LLVMPrintValueToString};

        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"phasor_period_trip".as_ptr(), ctx);
            let i64_ty = LLVMInt64TypeInContext(ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let mut params = [ptr_ty, i64_ty];
            let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), params.as_mut_ptr(), 2, 0);
            let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let out_p = LLVMGetParam(func, 0);
            let n = LLVMGetParam(func, 1);

            LLVMPositionBuilderAtEnd(b, pre);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv = LLVMBuildPhi(b, i64_ty, c"iv".as_ptr());
            let ph = LLVMBuildPhi(b, f32_ty, c"ph".as_ptr());
            let sum = LLVMBuildFAdd(b, ph, LLVMConstReal(f32_ty, 0.01), c"sum".as_ptr());
            LLVMSetFastMathFlags(sum, LLVMFastMathAllowReassoc);
            let period = LLVMConstReal(f32_ty, 1.0);
            let cond = LLVMBuildFCmp(
                b,
                LLVMRealPredicate::LLVMRealOLT,
                sum,
                period,
                c"lt".as_ptr(),
            );
            let diff = LLVMBuildFSub(b, sum, period, c"diff".as_ptr());
            let back = LLVMBuildSelect(b, cond, sum, diff, c"back".as_ptr());
            let mut oidx = [iv];
            let op = LLVMBuildInBoundsGEP2(b, f32_ty, out_p, oidx.as_mut_ptr(), 1, c"op".as_ptr());
            LLVMBuildStore(b, back, op);
            let iv_n = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i64_ty, 1, 0), c"ivn".as_ptr());
            let mut bbs = [pre, body];
            let mut iv_vs = [LLVMConstInt(i64_ty, 0, 0), iv_n];
            LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
            let mut ph_vs = [LLVMConstReal(f32_ty, 0.0), back];
            LLVMAddIncoming(ph, ph_vs.as_mut_ptr(), bbs.as_mut_ptr(), 2);
            let cont = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntNE, iv_n, n, c"c".as_ptr());
            LLVMBuildCondBr(b, cont, body, exit);

            LLVMPositionBuilderAtEnd(b, exit);
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            let loops = find_innermost_loops(func);
            assert_eq!(loops.len(), 1);
            let tuning = TargetTuning::from_hardware(32, 16, 16, true, true);
            let mut visited = HashSet::new();
            let (changed, _) =
                eliminate_fast_affine_phasors(ctx, module, &loops[0], tuning, &mut visited)
                    .expect("eliminate_fast_affine_phasors should not error");
            assert!(
                changed,
                "dynamic-trip Period phasor should rewrite with trip guard"
            );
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
                ir.contains("iv.pos")
                    && ir.contains("iv.max")
                    && ir.contains("16384")
                    && ir.contains("ph.aff.fb"),
                "dynamic-trip Eq-latch Period phasor must guard both positive trip (init != end) and <= 16384:\n{ir}"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }
}
