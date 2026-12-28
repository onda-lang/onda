//! Pass 1b: Chunk-decoupling of pure-history large power-of-2 ring-buffer
//! writes (`buf[w] = in1[k]`) with symbolic tap-lag upper-bound proofs.

use std::collections::{HashMap, HashSet};

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::{LLVMFastMathNoNaNs, LLVMIntPredicate, LLVMOpcode, LLVMRealPredicate, LLVMTypeKind};
use onda_mir::{FloatBounds, ScalarType};

use super::super::inline_math::mark_likely_branch;
use super::super::llvm_ir_utils::{
    attach_parallel_loop_metadata, const_i64_val, const_scalar_fp_val, const_u64_val,
    get_fast_math_flags, has_external_use_in_other_block,
};
use super::super::loop_distribute::{
    classify_mem_access, match_canonical_iv, AudioAliasGuardPlan, MemAccess,
};
use super::super::settled_loop::{
    can_wire_exit_edge, fn_name, header_phis, is_defined_in_loop, is_pure_math_callee_name,
    phi_incoming_for, wire_exit_edge, SimpleLoop,
};
use super::super::target_tuning::TargetTuning;
use super::ring_utils::{
    emit_ring_slice_copy, match_linear_audio_load, match_state_array_gep, match_wrapping_index_phi,
    StateArrayGep, WrapIndexInfo,
};
use crate::MirCodegenError;

#[derive(Clone)]
pub(super) enum TapUpperBound {
    Const(f64),
    AffineFp {
        inv: LLVMValueRef,
        scale: f64,
        bias: f64,
        /// Optional unconditional constant upper bound (from clamping intrinsics
        /// such as `llvm.minnum`/`llvm.minimum`), valid without any preheader guard.
        const_ub: Option<f64>,
        /// `(d_init, step, period)` triples requiring `0 <= d_init < period && 0 <= step < period && period >= min_safe`.
        phasor_guards: Vec<(LLVMValueRef, LLVMValueRef, LLVMValueRef)>,
    },
}

/// Match a loop-carried additive wrap phasor in either canonical form:
/// - `d = select(olt(sum, period), sum, fsub(sum, period))` (or `oge` swapped)
/// - `d = fsub(sum, select(olt(sum, period), 0.0, period))` (InstCombine form)
///
/// Accepts either the PHI `d_phi` or its wrapped backedge, returning `(d_init, step, period)`.
unsafe fn match_wrap_phasor_fp(
    v: LLVMValueRef,
    lp: &SimpleLoop,
) -> Option<(LLVMValueRef, LLVMValueRef, LLVMValueRef)> {
    let inst = LLVMIsAInstruction(v);
    if inst.is_null() || LLVMGetInstructionParent(inst) != lp.header {
        return None;
    }
    let (d_phi, back) = match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMPHI => {
            let b = phi_incoming_for(inst, lp.header)?;
            let bi = LLVMIsAInstruction(b);
            if bi.is_null()
                || LLVMGetInstructionParent(bi) != lp.header
                || !matches!(
                    LLVMGetInstructionOpcode(bi),
                    LLVMOpcode::LLVMSelect | LLVMOpcode::LLVMFSub
                )
            {
                return None;
            }
            (inst, bi)
        }
        LLVMOpcode::LLVMSelect | LLVMOpcode::LLVMFSub => {
            // Find the header PHI whose backedge is `inst`.
            let mut found = None;
            for p in header_phis(lp.header) {
                if phi_incoming_for(p, lp.header) == Some(inst) {
                    found = Some(p);
                    break;
                }
            }
            (found?, inst)
        }
        _ => return None,
    };
    let d_init = phi_incoming_for(d_phi, lp.preheader)?;
    let (sum, period) = match LLVMGetInstructionOpcode(back) {
        LLVMOpcode::LLVMSelect => {
            let cond = LLVMIsAInstruction(LLVMGetOperand(back, 0));
            if cond.is_null()
                || LLVMGetInstructionParent(cond) != lp.header
                || LLVMGetInstructionOpcode(cond) != LLVMOpcode::LLVMFCmp
            {
                return None;
            }
            let pred = LLVMGetFCmpPredicate(cond);
            let c0 = LLVMGetOperand(cond, 0);
            let c1 = LLVMGetOperand(cond, 1);
            let t_val = LLVMGetOperand(back, 1);
            let f_val = LLVMGetOperand(back, 2);
            let (sum, period, diff_val) = match pred {
                LLVMRealPredicate::LLVMRealOLT | LLVMRealPredicate::LLVMRealULT => {
                    if t_val != c0 {
                        return None;
                    }
                    (c0, c1, f_val)
                }
                LLVMRealPredicate::LLVMRealOGE | LLVMRealPredicate::LLVMRealUGE => {
                    if f_val != c0 {
                        return None;
                    }
                    (c0, c1, t_val)
                }
                _ => return None,
            };
            if is_defined_in_loop(period, &lp.block_set) {
                return None;
            }
            let diff = LLVMIsAInstruction(diff_val);
            if diff.is_null()
                || LLVMGetInstructionOpcode(diff) != LLVMOpcode::LLVMFSub
                || LLVMGetOperand(diff, 0) != sum
                || LLVMGetOperand(diff, 1) != period
            {
                return None;
            }
            (sum, period)
        }
        LLVMOpcode::LLVMFSub => {
            // InstCombine form: `fsub(sum, select(olt(sum, period), 0.0, period))`
            // or `fsub(sum, select(oge(sum, period), period, 0.0))`.
            let sum = LLVMGetOperand(back, 0);
            let sel = LLVMIsAInstruction(LLVMGetOperand(back, 1));
            if sel.is_null()
                || LLVMGetInstructionParent(sel) != lp.header
                || LLVMGetInstructionOpcode(sel) != LLVMOpcode::LLVMSelect
            {
                return None;
            }
            let cond = LLVMIsAInstruction(LLVMGetOperand(sel, 0));
            if cond.is_null()
                || LLVMGetInstructionParent(cond) != lp.header
                || LLVMGetInstructionOpcode(cond) != LLVMOpcode::LLVMFCmp
                || LLVMGetOperand(cond, 0) != sum
            {
                return None;
            }
            let period = LLVMGetOperand(cond, 1);
            if is_defined_in_loop(period, &lp.block_set) {
                return None;
            }
            let t_val = LLVMGetOperand(sel, 1);
            let f_val = LLVMGetOperand(sel, 2);
            let ok = match LLVMGetFCmpPredicate(cond) {
                LLVMRealPredicate::LLVMRealOLT | LLVMRealPredicate::LLVMRealULT => {
                    const_scalar_fp_val(t_val) == Some(0.0) && f_val == period
                }
                LLVMRealPredicate::LLVMRealOGE | LLVMRealPredicate::LLVMRealUGE => {
                    t_val == period && const_scalar_fp_val(f_val) == Some(0.0)
                }
                _ => false,
            };
            if !ok {
                return None;
            }
            (sum, period)
        }
        _ => return None,
    };
    let sum_inst = LLVMIsAInstruction(sum);
    if sum_inst.is_null() || LLVMGetInstructionOpcode(sum_inst) != LLVMOpcode::LLVMFAdd {
        return None;
    }
    let a = LLVMGetOperand(sum_inst, 0);
    let b = LLVMGetOperand(sum_inst, 1);
    let step = if a == d_phi && !is_defined_in_loop(b, &lp.block_set) {
        b
    } else if b == d_phi && !is_defined_in_loop(a, &lp.block_set) {
        a
    } else {
        return None;
    };
    Some((d_init, step, period))
}

pub(super) unsafe fn symbolic_fp_ub(
    v: LLVMValueRef,
    lp: &SimpleLoop,
    depth: u8,
) -> Option<TapUpperBound> {
    if let Some(c) = const_scalar_fp_val(v) {
        return Some(TapUpperBound::Const(c));
    }
    if depth == 0 {
        return None;
    }
    if !is_defined_in_loop(v, &lp.block_set) {
        return Some(TapUpperBound::AffineFp {
            inv: v,
            scale: 1.0,
            bias: 0.0,
            const_ub: None,
            phasor_guards: Vec::new(),
        });
    }
    if let Some((d_init, step, period)) = match_wrap_phasor_fp(v, lp) {
        return Some(TapUpperBound::AffineFp {
            inv: period,
            scale: 1.0,
            bias: 0.0,
            const_ub: None,
            phasor_guards: vec![(d_init, step, period)],
        });
    }
    let inst = LLVMIsAInstruction(v);
    if inst.is_null() {
        return None;
    }
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMFAdd => {
            let scalar = match LLVMGetTypeKind(LLVMTypeOf(inst)) {
                LLVMTypeKind::LLVMFloatTypeKind => ScalarType::F32,
                LLVMTypeKind::LLVMDoubleTypeKind => ScalarType::F64,
                _ => return None,
            };
            let a = symbolic_fp_ub(LLVMGetOperand(inst, 0), lp, depth - 1)?;
            let b = symbolic_fp_ub(LLVMGetOperand(inst, 1), lp, depth - 1)?;
            let add_ub = |x: f64, y: f64| -> Option<f64> {
                FloatBounds::new(Some(x), Some(x), true)
                    .add(FloatBounds::new(Some(y), Some(y), true), scalar)
                    .hi()
            };
            match (a, b) {
                (TapUpperBound::Const(ca), TapUpperBound::Const(cb)) => {
                    Some(TapUpperBound::Const(add_ub(ca, cb)?))
                }
                (
                    TapUpperBound::AffineFp {
                        inv,
                        scale,
                        bias,
                        const_ub,
                        phasor_guards,
                    },
                    TapUpperBound::Const(c),
                )
                | (
                    TapUpperBound::Const(c),
                    TapUpperBound::AffineFp {
                        inv,
                        scale,
                        bias,
                        const_ub,
                        phasor_guards,
                    },
                ) => Some(TapUpperBound::AffineFp {
                    inv,
                    scale,
                    bias: add_ub(bias, c)?,
                    const_ub: const_ub.and_then(|x| add_ub(x, c)),
                    phasor_guards,
                }),
                (
                    TapUpperBound::AffineFp {
                        inv: ia,
                        scale: sa,
                        bias: ba,
                        const_ub: ca,
                        mut phasor_guards,
                    },
                    TapUpperBound::AffineFp {
                        inv: ib,
                        scale: sb,
                        bias: bb,
                        const_ub: cb,
                        phasor_guards: gb,
                    },
                ) if ia == ib => {
                    for g in gb {
                        if !phasor_guards.contains(&g) {
                            phasor_guards.push(g);
                        }
                    }
                    Some(TapUpperBound::AffineFp {
                        inv: ia,
                        scale: add_ub(sa, sb)?,
                        bias: add_ub(ba, bb)?,
                        const_ub: ca.zip(cb).and_then(|(xa, xb)| add_ub(xa, xb)),
                        phasor_guards,
                    })
                }
                _ => None,
            }
        }
        LLVMOpcode::LLVMCall => {
            let cname = fn_name(LLVMGetCalledValue(inst));
            let fmf_nnan = (get_fast_math_flags(inst) & LLVMFastMathNoNaNs) != 0;
            if cname.starts_with("llvm.minimum.") {
                let o0 = LLVMGetOperand(inst, 0);
                let o1 = LLVMGetOperand(inst, 1);
                let tighten_const_ub = |ub: TapUpperBound, c: f64| match ub {
                    TapUpperBound::Const(x) => TapUpperBound::Const(x.min(c)),
                    TapUpperBound::AffineFp {
                        inv,
                        scale,
                        bias,
                        const_ub,
                        phasor_guards,
                    } => TapUpperBound::AffineFp {
                        inv,
                        scale,
                        bias,
                        const_ub: Some(const_ub.map_or(c, |x| x.min(c))),
                        phasor_guards,
                    },
                };
                // `minimum(NaN, c) = NaN` (which `fptosi.sat` maps to `0`), so
                // both `c` and the inner symbolic bound are valid upper bounds.
                if let Some(c) = const_scalar_fp_val(o1) {
                    return symbolic_fp_ub(o0, lp, depth - 1)
                        .or(Some(TapUpperBound::Const(c)))
                        .map(|ub| tighten_const_ub(ub, c));
                }
                if let Some(c) = const_scalar_fp_val(o0) {
                    return symbolic_fp_ub(o1, lp, depth - 1)
                        .or(Some(TapUpperBound::Const(c)))
                        .map(|ub| tighten_const_ub(ub, c));
                }
                None
            } else if cname.starts_with("llvm.minnum.") {
                let o0 = LLVMGetOperand(inst, 0);
                let o1 = LLVMGetOperand(inst, 1);
                // `minnum(NaN, c) = c`, so `c` is always a valid upper bound;
                // tightening below `c` with `symbolic_fp_ub(other)` is only sound
                // when `other` is proven non-NaN (or `nnan` is set).
                let check_minnum = |other: LLVMValueRef, c: f64| -> Option<TapUpperBound> {
                    let other_nn =
                        fmf_nnan || symbolic_fp_lb(other, depth - 1).is_some_and(|(_, nn)| nn);
                    if other_nn {
                        return symbolic_fp_ub(other, lp, depth - 1)
                            .or(Some(TapUpperBound::Const(c)))
                            .map(|ub| match ub {
                                TapUpperBound::Const(x) => TapUpperBound::Const(x.min(c)),
                                TapUpperBound::AffineFp {
                                    inv,
                                    scale,
                                    bias,
                                    const_ub,
                                    phasor_guards,
                                } => TapUpperBound::AffineFp {
                                    inv,
                                    scale,
                                    bias,
                                    const_ub: Some(const_ub.map_or(c, |x| x.min(c))),
                                    phasor_guards,
                                },
                            });
                    }
                    Some(TapUpperBound::Const(c))
                };
                if let Some(c) = const_scalar_fp_val(o1) {
                    return check_minnum(o0, c);
                }
                if let Some(c) = const_scalar_fp_val(o0) {
                    return check_minnum(o1, c);
                }
                None
            } else if cname.starts_with("llvm.maximum.") || cname.starts_with("llvm.maxnum.") {
                let o0 = LLVMGetOperand(inst, 0);
                let o1 = LLVMGetOperand(inst, 1);
                // `max(x, c)` with `c <= 0`: upper bound is `max(ub(x), c)`.
                // For `AffineFp { inv, scale, bias }` (with `inv >= 0, scale >= 0`),
                // raising `bias` to `bias.max(c)` guarantees `inv * scale + bias >= c`.
                let clamp_const_lb = |ub: TapUpperBound, c: f64| match ub {
                    TapUpperBound::Const(x) => TapUpperBound::Const(x.max(c)),
                    TapUpperBound::AffineFp {
                        inv,
                        scale,
                        bias,
                        const_ub,
                        phasor_guards,
                    } => TapUpperBound::AffineFp {
                        inv,
                        scale,
                        bias: bias.max(c),
                        const_ub: const_ub.map(|x| x.max(c)),
                        phasor_guards,
                    },
                };
                if let Some(c) = const_scalar_fp_val(o1) {
                    if c <= 0.0 {
                        return symbolic_fp_ub(o0, lp, depth - 1).map(|ub| clamp_const_lb(ub, c));
                    }
                }
                if let Some(c) = const_scalar_fp_val(o0) {
                    if c <= 0.0 {
                        return symbolic_fp_ub(o1, lp, depth - 1).map(|ub| clamp_const_lb(ub, c));
                    }
                }
                None
            } else if cname.starts_with("llvm.floor.") {
                symbolic_fp_ub(LLVMGetOperand(inst, 0), lp, depth - 1)
            } else if cname.starts_with("llvm.trunc.") {
                match symbolic_fp_ub(LLVMGetOperand(inst, 0), lp, depth - 1)? {
                    TapUpperBound::Const(x) => Some(TapUpperBound::Const(x.trunc())),
                    TapUpperBound::AffineFp {
                        inv,
                        scale,
                        bias,
                        const_ub,
                        phasor_guards,
                    } => Some(TapUpperBound::AffineFp {
                        inv,
                        scale,
                        bias: bias.max(0.0),
                        const_ub: const_ub.map(|x| x.trunc()),
                        phasor_guards,
                    }),
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Compute a sound constant lower bound `(lb, not_nan)` on a floating-point value
/// inside `lp`. When `not_nan` is `false`, `lb` holds for all non-NaN outcomes,
/// while a `NaN` input may still propagate into `llvm.fptosi.sat.*` and yield `0`.
unsafe fn symbolic_fp_lb(v: LLVMValueRef, depth: u8) -> Option<(f64, bool)> {
    if let Some(c) = const_scalar_fp_val(v) {
        return Some((c, true));
    }
    if depth == 0 {
        return None;
    }
    let inst = LLVMIsAInstruction(v);
    if inst.is_null() {
        return None;
    }
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMCall => {
            let cname = fn_name(LLVMGetCalledValue(inst));
            let fmf_nnan = (get_fast_math_flags(inst) & LLVMFastMathNoNaNs) != 0;
            if cname.starts_with("llvm.maxnum.") {
                let o0 = LLVMGetOperand(inst, 0);
                let o1 = LLVMGetOperand(inst, 1);
                let lb0 = symbolic_fp_lb(o0, depth - 1);
                let lb1 = symbolic_fp_lb(o1, depth - 1);
                // `maxnum(NaN, y) = y`, so an operand only lower-bounds the other
                // when proven non-NaN (or `nnan` is set).
                match (lb0, lb1) {
                    (Some((a, nna)), Some((b, nnb))) => match (fmf_nnan || nna, fmf_nnan || nnb) {
                        (true, true) => Some((a.max(b), true)),
                        (true, false) => Some((a, true)),
                        (false, true) => Some((b, true)),
                        (false, false) => Some((a.min(b), false)),
                    },
                    (Some((a, nna)), None) if fmf_nnan || nna => Some((a, true)),
                    (None, Some((b, nnb))) if fmf_nnan || nnb => Some((b, true)),
                    _ => None,
                }
            } else if cname.starts_with("llvm.maximum.") {
                let o0 = LLVMGetOperand(inst, 0);
                let o1 = LLVMGetOperand(inst, 1);
                let lb0 = symbolic_fp_lb(o0, depth - 1);
                let lb1 = symbolic_fp_lb(o1, depth - 1);
                match (lb0, lb1) {
                    (Some((a, nna)), Some((b, nnb))) => Some((a.max(b), fmf_nnan || (nna && nnb))),
                    (Some((a, _)), None) => Some((a, fmf_nnan)),
                    (None, Some((b, _))) => Some((b, fmf_nnan)),
                    (None, None) => None,
                }
            } else if cname.starts_with("llvm.minimum.") || cname.starts_with("llvm.minnum.") {
                let o0 = LLVMGetOperand(inst, 0);
                let o1 = LLVMGetOperand(inst, 1);
                let (lb0, nna) = symbolic_fp_lb(o0, depth - 1)?;
                let (lb1, nnb) = symbolic_fp_lb(o1, depth - 1)?;
                let not_nan = if cname.starts_with("llvm.minnum.") {
                    fmf_nnan || nna || nnb
                } else {
                    fmf_nnan || (nna && nnb)
                };
                Some((lb0.min(lb1), not_nan))
            } else if cname.starts_with("llvm.floor.") {
                let (lb, nn) = symbolic_fp_lb(LLVMGetOperand(inst, 0), depth - 1)?;
                Some((lb.floor(), fmf_nnan || nn))
            } else if cname.starts_with("llvm.trunc.") {
                let (lb, nn) = symbolic_fp_lb(LLVMGetOperand(inst, 0), depth - 1)?;
                Some((lb.trunc(), fmf_nnan || nn))
            } else {
                None
            }
        }
        LLVMOpcode::LLVMFAdd => {
            let scalar = match LLVMGetTypeKind(LLVMTypeOf(inst)) {
                LLVMTypeKind::LLVMFloatTypeKind => ScalarType::F32,
                LLVMTypeKind::LLVMDoubleTypeKind => ScalarType::F64,
                _ => return None,
            };
            let (a, nna) = symbolic_fp_lb(LLVMGetOperand(inst, 0), depth - 1)?;
            let (b, nnb) = symbolic_fp_lb(LLVMGetOperand(inst, 1), depth - 1)?;
            let fmf_nnan = (LLVMGetFastMathFlags(inst) & LLVMFastMathNoNaNs) != 0;
            let sum = FloatBounds::new(Some(a), Some(a), nna)
                .add(FloatBounds::new(Some(b), Some(b), nnb), scalar);
            Some((sum.lo()?, fmf_nnan || (nna && nnb)))
        }
        _ => None,
    }
}

/// Prove a lower bound `lb` and upper bound `ub` on an integer tap expression
/// such that `lb <= tap <= ub` on every iteration (assuming any `phasor_guards`
/// hold and `inv >= 0`). Non-negativity is proven when `lb >= 0.0`.
pub(super) unsafe fn prove_nonneg_tap_ub(
    v: LLVMValueRef,
    lp: &SimpleLoop,
    max_safe: f64,
    depth: u8,
) -> Option<(f64, TapUpperBound)> {
    if let Some(c) = const_i64_val(v) {
        return Some((c as f64, TapUpperBound::Const(c as f64)));
    }
    if depth == 0 {
        return None;
    }
    let inst = LLVMIsAInstruction(v);
    if inst.is_null() {
        return None;
    }
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMZExt => {
            let (lb, ub) = prove_nonneg_tap_ub(LLVMGetOperand(inst, 0), lp, max_safe, depth - 1)?;
            // Zero-extending a negative signed integer wraps to a huge unsigned value.
            if lb < 0.0 {
                return None;
            }
            Some((lb, ub))
        }
        LLVMOpcode::LLVMAdd => {
            let a = LLVMGetOperand(inst, 0);
            let b = LLVMGetOperand(inst, 1);
            let (inner, c) = if let Some(cv) = const_i64_val(b) {
                (a, cv)
            } else {
                let cv = const_i64_val(a)?;
                (b, cv)
            };
            let bits = LLVMGetIntTypeWidth(LLVMTypeOf(inst));
            if bits != 32 && bits != 64 {
                return None;
            }
            // Reject constants that cannot be represented exactly in `f64`.
            const MAX_EXACT_I64: i64 = 1i64 << 52;
            if bits == 64 && c.abs() > MAX_EXACT_I64 {
                return None;
            }
            let (lb, ub) = prove_nonneg_tap_ub(inner, lp, max_safe, depth - 1)?;
            let c_f64 = c as f64;
            let has_nsw = LLVMGetNSW(inst) != 0;
            if !has_nsw {
                let (min_s, max_s) = if bits == 32 {
                    (i32::MIN as f64, i32::MAX as f64)
                } else {
                    (-(MAX_EXACT_I64 as f64), MAX_EXACT_I64 as f64)
                };
                if lb < min_s || lb + c_f64 < min_s {
                    return None;
                }
                match ub {
                    TapUpperBound::Const(x)
                    | TapUpperBound::AffineFp {
                        const_ub: Some(x), ..
                    } if x <= max_s && x + c_f64 <= max_s => {}
                    // Without `nsw` or an unconditional `const_ub`, `AffineFp` cannot be
                    // locally proven non-wrapping because an outer `smin` could discard
                    // the preheader guard.
                    _ => return None,
                }
            }
            let ub2 = match ub {
                TapUpperBound::Const(x) => TapUpperBound::Const(x + c_f64),
                TapUpperBound::AffineFp {
                    inv,
                    scale,
                    bias,
                    const_ub,
                    phasor_guards,
                } => TapUpperBound::AffineFp {
                    inv,
                    scale,
                    bias: bias + c_f64,
                    const_ub: const_ub.map(|x| x + c_f64),
                    phasor_guards,
                },
            };
            Some((lb + c_f64, ub2))
        }
        LLVMOpcode::LLVMFPToSI => {
            let op0 = LLVMGetOperand(inst, 0);
            let fp_ub = symbolic_fp_ub(op0, lp, depth - 1)?;
            let fp_lb = symbolic_fp_lb(op0, depth - 1)
                .map(|(lb, _)| lb.trunc())
                .unwrap_or(f64::NEG_INFINITY);
            Some((fp_lb, fp_ub))
        }
        LLVMOpcode::LLVMCall => {
            let cname = fn_name(LLVMGetCalledValue(inst));
            if cname.starts_with("llvm.fptosi.sat.") {
                let op0 = LLVMGetOperand(inst, 0);
                let fp_ub = symbolic_fp_ub(op0, lp, depth - 1)?;
                let (fp_lb, not_nan) = match symbolic_fp_lb(op0, depth - 1) {
                    Some((lb, nn)) => {
                        let t = lb.trunc();
                        (if nn { t } else { t.min(0.0) }, nn)
                    }
                    None => (f64::NEG_INFINITY, false),
                };
                // `llvm.fptosi.sat(NaN) == 0`, so a potentially-NaN operand also
                // requires `ub >= 0.0` (not just `lb <= 0.0`).
                let fp_ub = if not_nan {
                    fp_ub
                } else {
                    match fp_ub {
                        TapUpperBound::Const(x) => TapUpperBound::Const(x.max(0.0)),
                        TapUpperBound::AffineFp {
                            inv,
                            scale,
                            bias,
                            const_ub,
                            phasor_guards,
                        } => TapUpperBound::AffineFp {
                            inv,
                            scale,
                            bias: bias.max(0.0),
                            const_ub: const_ub.map(|x| x.max(0.0)),
                            phasor_guards,
                        },
                    }
                };
                Some((fp_lb, fp_ub))
            } else if cname.starts_with("llvm.smax.") {
                let o0 = LLVMGetOperand(inst, 0);
                let o1 = LLVMGetOperand(inst, 1);
                let (inner, c) = if let Some(cv) = const_i64_val(o1) {
                    (o0, cv)
                } else {
                    let cv = const_i64_val(o0)?;
                    (o1, cv)
                };
                if c < 0 {
                    return None;
                }
                let (lb, ub) = prove_nonneg_tap_ub(inner, lp, max_safe, depth - 1)?;
                let ub2 = match ub {
                    TapUpperBound::Const(x) => TapUpperBound::Const(x.max(c as f64)),
                    TapUpperBound::AffineFp {
                        inv,
                        scale,
                        bias,
                        const_ub,
                        phasor_guards,
                    } => TapUpperBound::AffineFp {
                        inv,
                        scale,
                        bias: bias.max(c as f64),
                        const_ub: const_ub.map(|x| x.max(c as f64)),
                        phasor_guards,
                    },
                };
                Some((lb.max(c as f64), ub2))
            } else if cname.starts_with("llvm.umin.") {
                let o0 = LLVMGetOperand(inst, 0);
                let o1 = LLVMGetOperand(inst, 1);
                let (inner, c_u64) = if let Some(cv) = const_u64_val(o1) {
                    (o0, cv)
                } else {
                    let cv = const_u64_val(o0)?;
                    (o1, cv)
                };
                let c_f64 = c_u64 as f64;
                // If the unsigned constant clamp itself already fits in `[0, max_safe]`,
                // `umin(inner, c)` is unconditionally in `[0, c]`.
                if c_f64 <= max_safe {
                    return Some((0.0, TapUpperBound::Const(c_f64)));
                }
                // Tightening `umin(inner, c)` below `c` via `ub(inner)` is only sound
                // when `inner` is proven non-negative (`lb >= 0.0`); negative signed
                // values wrap to `>= 2^(W-1)` under unsigned comparison and evaluate to `c`.
                let (lb, ub) = prove_nonneg_tap_ub(inner, lp, max_safe, depth - 1)?;
                if lb < 0.0 {
                    return None;
                }
                let lb_out = lb.min(c_f64);
                let ub_out = match ub {
                    TapUpperBound::Const(x) => TapUpperBound::Const(x.min(c_f64)),
                    TapUpperBound::AffineFp {
                        inv,
                        scale,
                        bias,
                        const_ub,
                        phasor_guards,
                    } => TapUpperBound::AffineFp {
                        inv,
                        scale,
                        bias,
                        const_ub: Some(const_ub.map_or(c_f64, |x| x.min(c_f64))),
                        phasor_guards,
                    },
                };
                Some((lb_out, ub_out))
            } else if cname.starts_with("llvm.smin.") {
                let o0 = LLVMGetOperand(inst, 0);
                let o1 = LLVMGetOperand(inst, 1);
                let (inner, c) = if let Some(cv) = const_i64_val(o1) {
                    (o0, cv)
                } else {
                    let cv = const_i64_val(o0)?;
                    (o1, cv)
                };
                let (lb, ub) = prove_nonneg_tap_ub(inner, lp, max_safe, depth - 1)?;
                let c_f64 = c as f64;
                let lb_out = lb.min(c_f64);
                let ub_out = match ub {
                    TapUpperBound::Const(x) => TapUpperBound::Const(x.min(c_f64)),
                    TapUpperBound::AffineFp {
                        inv,
                        scale,
                        bias,
                        const_ub,
                        phasor_guards,
                    } => {
                        if c >= 0 && c_f64 <= max_safe {
                            TapUpperBound::Const(c_f64)
                        } else {
                            TapUpperBound::AffineFp {
                                inv,
                                scale,
                                bias,
                                const_ub: Some(const_ub.map_or(c_f64, |x| x.min(c_f64))),
                                phasor_guards,
                            }
                        }
                    }
                };
                Some((lb_out, ub_out))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Match `and(sub(w_phi, tap), M - 1)` for a power-of-2 ring buffer of length `M`.
unsafe fn match_dynamic_ring_sub(
    idx_val: LLVMValueRef,
    w_phi: LLVMValueRef,
    period: u64,
    bb: LLVMBasicBlockRef,
) -> Option<LLVMValueRef> {
    let mask = period - 1;
    let inst = LLVMIsAInstruction(idx_val);
    if inst.is_null()
        || LLVMGetInstructionParent(inst) != bb
        || LLVMGetInstructionOpcode(inst) != LLVMOpcode::LLVMAnd
    {
        return None;
    }
    let a = LLVMGetOperand(inst, 0);
    let b = LLVMGetOperand(inst, 1);
    let inner = if const_u64_val(b) == Some(mask) {
        a
    } else if const_u64_val(a) == Some(mask) {
        b
    } else {
        return None;
    };
    let inner_inst = LLVMIsAInstruction(inner);
    if inner_inst.is_null()
        || LLVMGetInstructionParent(inner_inst) != bb
        || LLVMGetInstructionOpcode(inner_inst) != LLVMOpcode::LLVMSub
        || LLVMGetOperand(inner_inst, 0) != w_phi
    {
        return None;
    }
    Some(LLVMGetOperand(inner_inst, 1))
}

/// Pass 1b: Chunk-decouple a pure-history large power-of-2 ring buffer write
/// (`buf[w] = in1[k]`, zero feedback into `buf`, reads at `buf[(w - tap) & (M - 1)]`
/// with `0 <= tap <= M - CHUNK_SIZE`) by pre-copying 64 samples of `in1` into `buf`
/// before each chunk (`pitch_shifter`). This makes `buf` read-only inside `dd.inner`
/// and eliminates the wrapping-index recurrence so `loop_distribute` can vectorize
/// all tap reads, interpolation, and crossfading in 8-wide SIMD.
pub(super) unsafe fn decouple_pure_history_ring_write(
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
    let ph_term = LLVMGetBasicBlockTerminator(lp.preheader);
    if ph_term.is_null()
        || LLVMGetInstructionOpcode(ph_term) != LLVMOpcode::LLVMBr
        || LLVMGetNumSuccessors(ph_term) != 1
    {
        return Ok((false, false));
    }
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

    // Find a power-of-2 wrapping index PHI with period >= chunk_size.
    let all_phis = header_phis(bb);
    let mut candidate_widx: Option<WrapIndexInfo> = None;
    for &p in &all_phis {
        if p == iv.phi {
            continue;
        }
        if let Some(info) = match_wrapping_index_phi(p, lp) {
            if info.period.is_power_of_two()
                && info.period >= chunk_size
                && !has_external_use_in_other_block(p, bb)
            {
                if candidate_widx.is_some() {
                    return Ok((false, false));
                }
                candidate_widx = Some(info);
            }
        }
    }
    let Some(widx) = candidate_widx else {
        return Ok((false, false));
    };

    // Scan loop body: require exactly one store `buf[w] = in1[k]`, zero other
    // state writes, and at least one dynamic read `buf[(w - tap) & (M - 1)]`
    // occurring strictly after the store.
    let mut ring_store: Option<(LLVMValueRef, StateArrayGep, LLVMValueRef)> = None;
    let mut ring_taps: Vec<LLVMValueRef> = Vec::new();
    let mut saw_store = false;
    let mut out_bases: Vec<(LLVMValueRef, u64)> = Vec::new();
    let mut extra_audio_reads: Vec<(LLVMValueRef, u64)> = Vec::new();
    let mut other_state_loads: Vec<(i64, i64)> = Vec::new();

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
                        if ring_store.is_some() || !out_bases.is_empty() {
                            return Ok((false, false));
                        }
                        ring_store = Some((inst, sag, val));
                        saw_store = true;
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
                            offset: None,
                        } => {
                            if let Some(&(_, prev_eb)) = out_bases.iter().find(|&&(b, _)| b == base)
                            {
                                if prev_eb != elem_bytes {
                                    return Ok((false, false));
                                }
                            } else {
                                out_bases.push((base, elem_bytes));
                            }
                        }
                        _ => return Ok((false, false)),
                    }
                }
            }
            LLVMOpcode::LLVMLoad => {
                let ptr = LLVMGetOperand(inst, 0);
                if let Some(sag) = match_state_array_gep(ptr, state_param) {
                    if let Some((_, st_sag, _)) = ring_store {
                        if sag.state_off == st_sag.state_off {
                            if !saw_store
                                || sag.arr_len != widx.period
                                || sag.elem_ty != st_sag.elem_ty
                            {
                                return Ok((false, false));
                            }
                            let Some(tap) =
                                match_dynamic_ring_sub(sag.idx_val, widx.phi, widx.period, bb)
                            else {
                                return Ok((false, false));
                            };
                            ring_taps.push(tap);
                        } else {
                            other_state_loads
                                .push((sag.state_off, (sag.arr_len * sag.elem_bytes) as i64));
                        }
                    } else if sag.arr_len == widx.period {
                        // Load from the ring before the store: bail out.
                        return Ok((false, false));
                    } else {
                        other_state_loads
                            .push((sag.state_off, (sag.arr_len * sag.elem_bytes) as i64));
                    }
                } else {
                    let Some(acc) =
                        classify_mem_access(inst, false, iv.phi, lp, state_param, param_param)
                    else {
                        return Ok((false, false));
                    };
                    match acc {
                        MemAccess::ReadOnly | MemAccess::LocalAlloca(_) => {}
                        MemAccess::StateRegion { root_off, byte_len } => {
                            other_state_loads.push((root_off, byte_len));
                        }
                        MemAccess::AudioInput {
                            base,
                            elem_bytes,
                            offset: None,
                        } => {
                            if let Some(&(_, prev_eb)) =
                                extra_audio_reads.iter().find(|&&(b, _)| b == base)
                            {
                                if prev_eb != elem_bytes {
                                    return Ok((false, false));
                                }
                            } else {
                                extra_audio_reads.push((base, elem_bytes));
                            }
                        }
                        MemAccess::AudioInput { .. }
                        | MemAccess::AudioOutput { .. }
                        | MemAccess::Unknown => {
                            return Ok((false, false));
                        }
                    }
                }
            }
            _ => {}
        }
        inst = LLVMGetNextInstruction(inst);
    }

    let Some((st_inst, sag, st_val)) = ring_store else {
        return Ok((false, false));
    };
    if ring_taps.is_empty() {
        return Ok((false, false));
    }
    let Some((in_base, in_start_off, in_eb)) =
        match_linear_audio_load(st_val, &iv, lp, state_param, param_param)
    else {
        return Ok((false, false));
    };
    if in_eb != sag.elem_bytes || in_start_off.is_some() {
        return Ok((false, false));
    }
    let ring_bytes = (sag.arr_len * sag.elem_bytes) as i64;
    if other_state_loads.iter().any(|&(lo, ll)| {
        sag.state_off < lo.saturating_add(ll) && lo < sag.state_off.saturating_add(ring_bytes)
    }) {
        return Ok((false, false));
    }
    let mut all_reads: Vec<(LLVMValueRef, u64)> = Vec::with_capacity(1 + extra_audio_reads.len());
    all_reads.push((in_base, in_eb));
    all_reads.extend_from_slice(&extra_audio_reads);
    let Some(audio_guard) = AudioAliasGuardPlan::new(&out_bases, &all_reads, &iv, None) else {
        return Ok((false, false));
    };
    // Verify `widx.back` has no in-block users other than `widx.phi` so skipping
    // `widx.back` when cloning `dd.ph.inner` never leaves a stale reference.
    {
        let mut u = LLVMGetFirstUse(widx.back);
        while !u.is_null() {
            let uinst = LLVMIsAInstruction(LLVMGetUser(u));
            if !uinst.is_null() && LLVMGetInstructionParent(uinst) == bb && uinst != widx.phi {
                return Ok((false, false));
            }
            u = LLVMGetNextUse(u);
        }
    }
    // Require `st_val` (`load in1[k]`) to be consumed only by `st_inst` so
    // `dd.inner` never reads `in_base` (100% safe even when `in1 == out1`).
    let first_use = LLVMGetFirstUse(st_val);
    if first_use.is_null()
        || !LLVMGetNextUse(first_use).is_null()
        || LLVMGetUser(first_use) != st_inst
    {
        return Ok((false, false));
    }

    // Prove every tap satisfies `0 <= tap <= M - chunk_size`.
    let max_safe = (widx.period - chunk_size) as f64;
    let mut ub_checks: Vec<(LLVMValueRef, f64, f64)> = Vec::new();
    let mut phasor_guards: Vec<(LLVMValueRef, LLVMValueRef, LLVMValueRef)> = Vec::new();
    for &tap in &ring_taps {
        let Some((lb, ub)) = prove_nonneg_tap_ub(tap, lp, max_safe, 8) else {
            return Ok((false, false));
        };
        if lb < 0.0 {
            return Ok((false, false));
        }
        match ub {
            TapUpperBound::Const(c) => {
                if c > max_safe {
                    return Ok((false, false));
                }
            }
            TapUpperBound::AffineFp {
                inv,
                scale,
                bias,
                phasor_guards: pg,
                ..
            } => {
                if scale < 0.0 {
                    return Ok((false, false));
                }
                for g in pg {
                    if !phasor_guards.contains(&g) {
                        phasor_guards.push(g);
                    }
                }
                if !ub_checks.iter().any(|&(i, s, b)| {
                    i == inv && (s - scale).abs() < 1e-12 && (b - bias).abs() < 1e-12
                }) {
                    ub_checks.push((inv, scale, bias));
                }
            }
        }
    }

    // Collect remaining loop-carried scalar PHIs (e.g. `d` in `pitch_shifter`).
    let mut other_phis: Vec<(LLVMValueRef, LLVMValueRef, LLVMValueRef)> = Vec::new();
    for &p in &all_phis {
        if p == iv.phi || p == widx.phi {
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

    // Validate scalar FP types for all phasor guards and symbolic bounds before mutating IR.
    for &(_, _, period) in &phasor_guards {
        if !matches!(
            LLVMGetTypeKind(LLVMTypeOf(period)),
            LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind
        ) {
            return Ok((false, false));
        }
    }
    for &(inv, _, _) in &ub_checks {
        if !matches!(
            LLVMGetTypeKind(LLVMTypeOf(inv)),
            LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind
        ) {
            return Ok((false, false));
        }
    }

    let i64_ty = LLVMInt64TypeInContext(context);
    let m = widx.period;
    let mask = m - 1;

    let dd_chunk = LLVMAppendBasicBlockInContext(context, function, c"dd.ph.chunk".as_ptr());
    let dd_inner = LLVMAppendBasicBlockInContext(context, function, c"dd.ph.inner".as_ptr());
    let dd_post = LLVMAppendBasicBlockInContext(context, function, c"dd.ph.post".as_ptr());
    let dd_exit = LLVMAppendBasicBlockInContext(context, function, c"dd.ph.exit".as_ptr());

    // 1. Preheader guard: `N >= 1 && w_init < M && all symbolic tap upper bounds <= M - 64`.
    let b = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(b, ph_term);
    let w_init_i64 = if LLVMGetIntTypeWidth(widx.ty) == 64 {
        widx.init
    } else {
        LLVMBuildZExt(b, widx.init, i64_ty, c"ph.w0".as_ptr())
    };
    let mut guard = LLVMBuildAnd(
        b,
        iv.build_positive_trip_guard(b),
        LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntULT,
            w_init_i64,
            LLVMConstInt(i64_ty, m, 0),
            c"ph.wok".as_ptr(),
        ),
        c"ph.ok0".as_ptr(),
    );
    for &(d_init, step, period) in &phasor_guards {
        let fp_ty = LLVMTypeOf(period);
        let (min_safe, max_safe_p) = match LLVMGetTypeKind(fp_ty) {
            LLVMTypeKind::LLVMFloatTypeKind => (
                LLVMConstReal(fp_ty, 1e-30),
                LLVMConstReal(fp_ty, f64::from(f32::MAX) * 0.5),
            ),
            _ => (
                LLVMConstReal(fp_ty, 1e-300),
                LLVMConstReal(fp_ty, f64::MAX * 0.5),
            ),
        };
        let zero = LLVMConstReal(fp_ty, 0.0);
        let c1_lo = LLVMBuildFCmp(
            b,
            LLVMRealPredicate::LLVMRealOGE,
            period,
            min_safe,
            c"ph.plo".as_ptr(),
        );
        let c1_hi = LLVMBuildFCmp(
            b,
            LLVMRealPredicate::LLVMRealOLE,
            period,
            max_safe_p,
            c"ph.phi".as_ptr(),
        );
        let c1 = LLVMBuildAnd(b, c1_lo, c1_hi, c"ph.pok".as_ptr());
        let c2 = LLVMBuildFCmp(
            b,
            LLVMRealPredicate::LLVMRealOGE,
            d_init,
            zero,
            c"ph.d0".as_ptr(),
        );
        let c3 = LLVMBuildFCmp(
            b,
            LLVMRealPredicate::LLVMRealOLT,
            d_init,
            period,
            c"ph.dp".as_ptr(),
        );
        let c4 = LLVMBuildFCmp(
            b,
            LLVMRealPredicate::LLVMRealOGE,
            step,
            zero,
            c"ph.s0".as_ptr(),
        );
        let c5 = LLVMBuildFCmp(
            b,
            LLVMRealPredicate::LLVMRealOLT,
            step,
            period,
            c"ph.sp".as_ptr(),
        );
        let pg_ok = LLVMBuildAnd(
            b,
            c1,
            LLVMBuildAnd(
                b,
                LLVMBuildAnd(b, c2, c3, c"ph.dok".as_ptr()),
                LLVMBuildAnd(b, c4, c5, c"ph.sok".as_ptr()),
                c"ph.dsok".as_ptr(),
            ),
            c"ph.pgok".as_ptr(),
        );
        guard = LLVMBuildAnd(b, guard, pg_ok, c"ph.okp".as_ptr());
    }
    for &(inv, scale, bias) in &ub_checks {
        let fp_ty = LLVMTypeOf(inv);
        let zero = LLVMConstReal(fp_ty, 0.0);
        let inv_ge0 = LLVMBuildFCmp(
            b,
            LLVMRealPredicate::LLVMRealOGE,
            inv,
            zero,
            c"ph.ige0".as_ptr(),
        );
        // Check `scale * inv + bias <= max_safe` conservatively with at least a
        // 1-sample and 8-ULP margin (covering depth-8 `f32` `fadd` rounding even
        // at extreme ring sizes `period >= 2^25` where `max_safe - 1.0` rounds up).
        let safe_ub = if LLVMGetTypeKind(fp_ty) == LLVMTypeKind::LLVMFloatTypeKind {
            let mut lim = (max_safe - 1.0) as f32;
            while f64::from(lim) > max_safe - 1.0 || f64::from(lim) >= max_safe {
                lim = lim.next_down();
            }
            for _ in 0..8 {
                lim = lim.next_down();
            }
            f64::from(lim)
        } else {
            max_safe - 1.0
        };
        let scaled = if (scale - 1.0).abs() < 1e-12 {
            inv
        } else {
            LLVMBuildFMul(b, inv, LLVMConstReal(fp_ty, scale), c"ph.sc".as_ptr())
        };
        let expr = if bias.abs() < 1e-12 {
            scaled
        } else {
            LLVMBuildFAdd(b, scaled, LLVMConstReal(fp_ty, bias), c"ph.ub".as_ptr())
        };
        let ub_ok = LLVMBuildFCmp(
            b,
            LLVMRealPredicate::LLVMRealOLE,
            expr,
            LLVMConstReal(fp_ty, safe_ub),
            c"ph.ubok".as_ptr(),
        );
        guard = LLVMBuildAnd(
            b,
            guard,
            LLVMBuildAnd(b, inv_ge0, ub_ok, c"ph.ubg".as_ptr()),
            c"ph.oku".as_ptr(),
        );
    }
    // Chunk pre-copying of `in_base` into `buf` before `dd.ph.inner` writes `out_bases`
    // requires same-width `in_base == out` or `|in_base - out| >= trip * elem_bytes`.
    // Erase `ph_term` first so multi-channel pairwise fallback blocks can split cleanly.
    LLVMInstructionEraseFromParent(ph_term);
    LLVMPositionBuilderAtEnd(b, lp.preheader);
    if let Some(ag) = audio_guard.emit(context, module, b, &iv) {
        guard = LLVMBuildAnd(b, guard, ag, c"ph.aok".as_ptr());
    }
    let guard_exit_bb = LLVMGetInsertBlock(b);
    let gbr = LLVMBuildCondBr(b, guard, dd_chunk, bb);
    mark_likely_branch(context, gbr);

    // 2. `dd.ph.chunk`: compute `chunk_len = min(N - chunk_start, 64)` and copy
    //    `in_base[start + chunk_start .. +chunk_len]` into `buf[w_chunk..]`.
    LLVMPositionBuilderAtEnd(b, dd_chunk);
    let chunk_start = LLVMBuildPhi(b, iv.ty, c"ph.cs".as_ptr());
    let mut cs0_v = [iv.init];
    let mut cs0_b = [guard_exit_bb];
    LLVMAddIncoming(chunk_start, cs0_v.as_mut_ptr(), cs0_b.as_mut_ptr(), 1);

    let w_chunk = LLVMBuildPhi(b, widx.ty, c"ph.wc".as_ptr());
    let mut w0_v = [widx.init];
    let mut w0_b = [guard_exit_bb];
    LLVMAddIncoming(w_chunk, w0_v.as_mut_ptr(), w0_b.as_mut_ptr(), 1);

    let mut other_chunk_phis: Vec<LLVMValueRef> = Vec::with_capacity(other_phis.len());
    for &(_, init, _) in &other_phis {
        let p = LLVMBuildPhi(b, LLVMTypeOf(init), c"ph.oc".as_ptr());
        let mut iv_v = [init];
        let mut iv_b = [guard_exit_bb];
        LLVMAddIncoming(p, iv_v.as_mut_ptr(), iv_b.as_mut_ptr(), 1);
        other_chunk_phis.push(p);
    }

    let rem = LLVMBuildSub(b, iv.end, chunk_start, c"ph.rem".as_ptr());
    let c_chunk = LLVMConstInt(iv.ty, chunk_size, 0);
    let lt_chunk = LLVMBuildICmp(
        b,
        LLVMIntPredicate::LLVMIntULT,
        rem,
        c_chunk,
        c"ph.ltc".as_ptr(),
    );
    let chunk_len = LLVMBuildSelect(b, lt_chunk, rem, c_chunk, c"ph.clen".as_ptr());
    let chunk_len_i64 = if LLVMGetIntTypeWidth(iv.ty) == 64 {
        chunk_len
    } else {
        LLVMBuildZExt(b, chunk_len, i64_ty, c"ph.cl64".as_ptr())
    };
    let w_chunk_i64 = if LLVMGetIntTypeWidth(widx.ty) == 64 {
        w_chunk
    } else {
        LLVMBuildZExt(b, w_chunk, i64_ty, c"ph.wc64".as_ptr())
    };
    let in_off = if let Some(off) = in_start_off {
        LLVMBuildAdd(b, off, chunk_start, c"ph.ioff".as_ptr())
    } else {
        chunk_start
    };
    let mut in_idx = [in_off];
    let in_chunk_ptr = LLVMBuildGEP2(
        b,
        sag.elem_ty,
        in_base,
        in_idx.as_mut_ptr(),
        1,
        c"ph.inp".as_ptr(),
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
        w_chunk_i64,
        chunk_len_i64,
        in_chunk_ptr,
        false,
    )?;
    LLVMPositionBuilderAtEnd(b, pre_done);
    LLVMBuildBr(b, dd_inner);

    // 3. `dd.ph.inner`: clone loop body without `in1` load / `buf[w]` store / `w` recurrence.
    LLVMPositionBuilderAtEnd(b, dd_inner);
    let k_in = LLVMBuildPhi(b, iv.ty, c"ph.k".as_ptr());
    let mut k0_v = [LLVMConstInt(iv.ty, 0, 0)];
    let mut k0_b = [pre_done];
    LLVMAddIncoming(k_in, k0_v.as_mut_ptr(), k0_b.as_mut_ptr(), 1);

    let mut other_inner_phis: Vec<LLVMValueRef> = Vec::with_capacity(other_phis.len());
    for &cp in &other_chunk_phis {
        let p = LLVMBuildPhi(b, LLVMTypeOf(cp), c"ph.oi".as_ptr());
        let mut iv_v = [cp];
        let mut iv_b = [pre_done];
        LLVMAddIncoming(p, iv_v.as_mut_ptr(), iv_b.as_mut_ptr(), 1);
        other_inner_phis.push(p);
    }

    let global_k = iv.build_iv_add(b, chunk_start, k_in, c"ph.gk");
    let k_in_w = if LLVMTypeOf(k_in) == widx.ty {
        k_in
    } else {
        LLVMBuildIntCast2(b, k_in, widx.ty, 0, c"ph.kw".as_ptr())
    };
    let w_in = LLVMBuildAnd(
        b,
        LLVMBuildAdd(b, w_chunk, k_in_w, c"ph.wadd".as_ptr()),
        LLVMConstInt(widx.ty, mask, 0),
        c"ph.win".as_ptr(),
    );

    let mut inner_map: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    iv.insert_mapped(b, bb, global_k, &mut inner_map);
    inner_map.insert(widx.phi, w_in);
    for (qi, &(orig_p, _, _)) in other_phis.iter().enumerate() {
        inner_map.insert(orig_p, other_inner_phis[qi]);
    }

    // Identify dead instructions solely supporting `st_inst`, `st_val`, or `widx.back`.
    let mut skip_set: HashSet<LLVMValueRef> = HashSet::new();
    skip_set.insert(iv.phi);
    skip_set.insert(iv.back);
    skip_set.insert(iv.latch_cmp);
    skip_set.insert(iv.latch_br);
    skip_set.insert(widx.phi);
    skip_set.insert(widx.back);
    skip_set.insert(st_inst);
    skip_set.insert(st_val);
    let st_gep = LLVMGetOperand(st_inst, 1);
    let first_u = LLVMGetFirstUse(st_gep);
    if !first_u.is_null() && LLVMGetNextUse(first_u).is_null() && LLVMGetUser(first_u) == st_inst {
        skip_set.insert(st_gep);
    }
    let in_gep = LLVMGetOperand(st_val, 0);
    let first_in_u = LLVMGetFirstUse(in_gep);
    if !first_in_u.is_null()
        && LLVMGetNextUse(first_in_u).is_null()
        && LLVMGetUser(first_in_u) == st_val
    {
        skip_set.insert(in_gep);
    }

    let mut cur = LLVMGetFirstInstruction(bb);
    while !cur.is_null() {
        if skip_set.contains(&cur) || LLVMGetInstructionOpcode(cur) == LLVMOpcode::LLVMPHI {
            cur = LLVMGetNextInstruction(cur);
            continue;
        }
        let cloned = LLVMInstructionClone(cur);
        let nops = LLVMGetNumOperands(cloned) as u32;
        let limit = if LLVMGetInstructionOpcode(cloned) == LLVMOpcode::LLVMCall {
            nops.saturating_sub(1)
        } else {
            nops
        };
        for oi in 0..limit {
            let opnd = LLVMGetOperand(cloned, oi);
            if let Some(&mapped) = inner_map.get(&opnd) {
                LLVMSetOperand(cloned, oi, mapped);
            }
        }
        LLVMInsertIntoBuilder(b, cloned);
        inner_map.insert(cur, cloned);
        cur = LLVMGetNextInstruction(cur);
    }

    let k_in_next = LLVMBuildNSWAdd(b, k_in, LLVMConstInt(iv.ty, 1, 0), c"ph.kn".as_ptr());
    let mut kn_v = [k_in_next];
    let mut kn_b = [dd_inner];
    LLVMAddIncoming(k_in, kn_v.as_mut_ptr(), kn_b.as_mut_ptr(), 1);
    for (qi, &(_, _, back)) in other_phis.iter().enumerate() {
        let mapped_back = inner_map.get(&back).copied().unwrap_or(back);
        let mut bv = [mapped_back];
        let mut bb_in = [dd_inner];
        LLVMAddIncoming(other_inner_phis[qi], bv.as_mut_ptr(), bb_in.as_mut_ptr(), 1);
    }
    let inner_done = LLVMBuildICmp(
        b,
        LLVMIntPredicate::LLVMIntEQ,
        k_in_next,
        chunk_len,
        c"ph.id".as_ptr(),
    );
    let inner_br = LLVMBuildCondBr(b, inner_done, dd_post, dd_inner);

    let is_pure_simd_inner = other_phis.is_empty();
    if is_pure_simd_inner {
        attach_parallel_loop_metadata(context, dd_inner, inner_br)?;
    }

    // 4. `dd.ph.post`: advance `w_chunk`, `other_chunk_phis`, and `chunk_start`.
    LLVMPositionBuilderAtEnd(b, dd_post);
    let cl_w = if LLVMTypeOf(chunk_len) == widx.ty {
        chunk_len
    } else {
        LLVMBuildIntCast2(b, chunk_len, widx.ty, 0, c"ph.clw".as_ptr())
    };
    let w_next = LLVMBuildAnd(
        b,
        LLVMBuildAdd(b, w_chunk, cl_w, c"ph.wsum".as_ptr()),
        LLVMConstInt(widx.ty, mask, 0),
        c"ph.wn".as_ptr(),
    );
    let mut wn_v = [w_next];
    let mut wn_b = [dd_post];
    LLVMAddIncoming(w_chunk, wn_v.as_mut_ptr(), wn_b.as_mut_ptr(), 1);

    let mut other_exit_vals: Vec<LLVMValueRef> = Vec::with_capacity(other_phis.len());
    for (qi, &(_, _, back)) in other_phis.iter().enumerate() {
        let mapped_back = inner_map.get(&back).copied().unwrap_or(back);
        other_exit_vals.push(mapped_back);
        let mut bv = [mapped_back];
        let mut bb_in = [dd_post];
        LLVMAddIncoming(other_chunk_phis[qi], bv.as_mut_ptr(), bb_in.as_mut_ptr(), 1);
    }
    let chunk_next = iv.build_iv_add(b, chunk_start, chunk_len, c"ph.cn");
    let mut cn_v = [chunk_next];
    let mut cn_b = [dd_post];
    LLVMAddIncoming(chunk_start, cn_v.as_mut_ptr(), cn_b.as_mut_ptr(), 1);
    let all_done = LLVMBuildICmp(
        b,
        LLVMIntPredicate::LLVMIntEQ,
        chunk_next,
        iv.end,
        c"ph.done".as_ptr(),
    );
    LLVMBuildCondBr(b, all_done, dd_exit, dd_chunk);

    // 5. `dd.ph.exit`: wire exit PHIs in `lp.exit`.
    LLVMPositionBuilderAtEnd(b, dd_exit);
    LLVMBuildBr(b, lp.exit);
    let mut exit_map: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    exit_map.insert(iv.back, chunk_next);
    exit_map.insert(widx.back, w_next);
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
