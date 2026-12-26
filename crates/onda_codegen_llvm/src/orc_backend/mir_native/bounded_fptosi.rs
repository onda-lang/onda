//! Bounded float-to-integer lowering (`@llvm.fptosi.sat.*` -> `fptosi`).
//!
//! Onda's MIR lowers float-to-integer casts to `@llvm.fptosi.sat.*` so out-of-range
//! and NaN inputs are always well-defined. On x86-64/AArch64, however, saturating
//! float-to-int expands to ~7–9 instructions and constant comparisons per cast,
//! which dominates delay-line interpolation workloads (`pitch_shifter`, `flute`,
//! `clarinet`, `violin`, `flanger`, `greyhole`).
//!
//! Whenever static interval analysis proves the operand lies strictly inside the
//! exact representable integer range of the destination type:
//! - If the operand is also proven non-NaN (e.g. via `minnum`/`maxnum`, ordered
//!   `fcmp`+`select`, `nnan`, or integer-originated values), replace directly with
//!   a single `fptosi` (`vcvttss2si` / `vcvttps2dq`).
//! - If the operand is a single-use `minimum(maximum(x, 0.0), hi)` (or reversed)
//!   with `0.0 <= hi <= max_exact`, rewrite to branchless ordered `fcmp+select`
//!   clamping (`vmaxss` + `vminss`) plus `fptosi` — bit-exact for all IEEE-754
//!   values including NaN (which maps to `0`).
//! - Otherwise (bounded `[lo, hi]` via NaN-propagating `minimum`/`maximum`),
//!   emit `fptosi(select(fcmp ord x, x, x, 0.0))` — 3 instructions, bit-exact.
use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target_machine::LLVMCodeGenOptLevel;
use llvm_sys::{LLVMFastMathNoNaNs, LLVMOpcode, LLVMRealPredicate, LLVMTypeKind};
use onda_mir::{FloatBounds, ScalarType, ScalarValue};

use super::settled_loop::fn_name;

unsafe fn llvm_float_scalar(ty: LLVMTypeRef) -> Option<ScalarType> {
    let elem = if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMVectorTypeKind {
        LLVMGetElementType(ty)
    } else {
        ty
    };
    match LLVMGetTypeKind(elem) {
        LLVMTypeKind::LLVMFloatTypeKind => Some(ScalarType::F32),
        LLVMTypeKind::LLVMDoubleTypeKind => Some(ScalarType::F64),
        _ => None,
    }
}

unsafe fn const_fp_val(v: LLVMValueRef) -> Option<f64> {
    if !LLVMIsAConstantFP(v).is_null() {
        let mut loses = 0;
        let c = LLVMConstRealGetDouble(v, &mut loses);
        return c.is_finite().then_some(c);
    }
    if LLVMGetTypeKind(LLVMTypeOf(v)) == LLVMTypeKind::LLVMVectorTypeKind
        && !LLVMIsAConstant(v).is_null()
    {
        let n = LLVMGetVectorSize(LLVMTypeOf(v));
        if n > 0 {
            let e0 = LLVMGetAggregateElement(v, 0);
            if !e0.is_null() && !LLVMIsAConstantFP(e0).is_null() {
                let mut loses = 0;
                let c0 = LLVMConstRealGetDouble(e0, &mut loses);
                if c0.is_finite() {
                    let mut all_same = true;
                    for i in 1..n {
                        let ei = LLVMGetAggregateElement(v, i);
                        if ei.is_null() || LLVMIsAConstantFP(ei).is_null() {
                            all_same = false;
                            break;
                        }
                        let ci = LLVMConstRealGetDouble(ei, &mut loses);
                        if ci != c0 {
                            all_same = false;
                            break;
                        }
                    }
                    if all_same {
                        return Some(c0);
                    }
                }
            }
        }
    }
    None
}

use super::llvm_ir_utils::has_single_use;

/// Match ordered clamp `select (fcmp pred, x, C), x, C` (or swapped operands)
/// returning `(inner_x, bound_const, is_lower_bound)`.
/// Ordered predicates return `false` on NaN, so selecting `C` on the `false` arm
/// guarantees the result is never NaN whenever `C` is finite.
unsafe fn match_ordered_select_clamp(inst: LLVMValueRef) -> Option<(LLVMValueRef, f64, bool)> {
    let cond = LLVMIsAInstruction(LLVMGetOperand(inst, 0));
    if cond.is_null() || LLVMGetInstructionOpcode(cond) != LLVMOpcode::LLVMFCmp {
        return None;
    }
    let t_val = LLVMGetOperand(inst, 1);
    let f_val = LLVMGetOperand(inst, 2);
    let pred = LLVMGetFCmpPredicate(cond);
    let c0 = LLVMGetOperand(cond, 0);
    let c1 = LLVMGetOperand(cond, 1);

    // Helper: canonicalize `fcmp pred, lhs, rhs` against `(t_val, f_val)`.
    // We require `f_val` to be the finite constant `C` so NaN falls into `C`.
    let c_const = const_fp_val(f_val)?;
    let x = t_val;

    if c0 == x && const_fp_val(c1) == Some(c_const) {
        return match pred {
            LLVMRealPredicate::LLVMRealOGT | LLVMRealPredicate::LLVMRealOGE => {
                Some((x, c_const, true))
            }
            LLVMRealPredicate::LLVMRealOLT | LLVMRealPredicate::LLVMRealOLE => {
                Some((x, c_const, false))
            }
            _ => None,
        };
    }
    if c1 == x && const_fp_val(c0) == Some(c_const) {
        return match pred {
            LLVMRealPredicate::LLVMRealOLT | LLVMRealPredicate::LLVMRealOLE => {
                Some((x, c_const, true))
            }
            LLVMRealPredicate::LLVMRealOGT | LLVMRealPredicate::LLVMRealOGE => {
                Some((x, c_const, false))
            }
            _ => None,
        };
    }
    None
}

unsafe fn match_rounding_intrinsic(inst: LLVMValueRef) -> Option<(&'static str, LLVMValueRef)> {
    if inst.is_null() || LLVMGetInstructionOpcode(inst) != LLVMOpcode::LLVMCall {
        return None;
    }
    let name = fn_name(LLVMGetCalledValue(inst));
    let kind = if name.starts_with("llvm.round.")
        || name.starts_with("llvm.rint.")
        || name.starts_with("llvm.nearbyint.")
    {
        "round"
    } else if name.starts_with("llvm.floor.") {
        "floor"
    } else if name.starts_with("llvm.ceil.") {
        "ceil"
    } else if name.starts_with("llvm.trunc.") {
        "trunc"
    } else {
        return None;
    };
    Some((kind, LLVMGetOperand(inst, 0)))
}

unsafe fn fp_bounds(v: LLVMValueRef, depth: u8) -> FloatBounds {
    if let Some(c) = const_fp_val(v) {
        return match llvm_float_scalar(LLVMTypeOf(v)) {
            Some(ScalarType::F32) => FloatBounds::from_scalar(ScalarValue::F32(c as f32)),
            _ => FloatBounds::constant(c),
        };
    }
    if depth == 0 {
        return FloatBounds::default();
    }
    let inst = LLVMIsAInstruction(v);
    if inst.is_null() {
        return FloatBounds::default();
    }
    let op = LLVMGetInstructionOpcode(inst);
    let fmf_nnan = match op {
        LLVMOpcode::LLVMFAdd
        | LLVMOpcode::LLVMFSub
        | LLVMOpcode::LLVMFMul
        | LLVMOpcode::LLVMFDiv
        | LLVMOpcode::LLVMFRem
        | LLVMOpcode::LLVMFNeg
        | LLVMOpcode::LLVMSelect
        | LLVMOpcode::LLVMCall => (LLVMGetFastMathFlags(inst) & LLVMFastMathNoNaNs) != 0,
        _ => false,
    };

    match op {
        LLVMOpcode::LLVMSIToFP => {
            let Some(dst_scalar) = llvm_float_scalar(LLVMTypeOf(inst)) else {
                return FloatBounds::default();
            };
            let src_ty = LLVMTypeOf(LLVMGetOperand(inst, 0));
            let elem = if LLVMGetTypeKind(src_ty) == LLVMTypeKind::LLVMVectorTypeKind {
                LLVMGetElementType(src_ty)
            } else {
                src_ty
            };
            if LLVMGetTypeKind(elem) == LLVMTypeKind::LLVMIntegerTypeKind {
                let w = LLVMGetIntTypeWidth(elem);
                if (1..=63).contains(&w) {
                    let bound = 1i64 << (w - 1);
                    return FloatBounds::from_int_range(-bound, bound - 1, dst_scalar);
                }
                if w == 64 {
                    return FloatBounds::from_int_range(i64::MIN, i64::MAX, dst_scalar);
                }
            }
            FloatBounds::new(None, None, true)
        }
        LLVMOpcode::LLVMUIToFP => {
            let Some(dst_scalar) = llvm_float_scalar(LLVMTypeOf(inst)) else {
                return FloatBounds::default();
            };
            let src_ty = LLVMTypeOf(LLVMGetOperand(inst, 0));
            let elem = if LLVMGetTypeKind(src_ty) == LLVMTypeKind::LLVMVectorTypeKind {
                LLVMGetElementType(src_ty)
            } else {
                src_ty
            };
            if LLVMGetTypeKind(elem) == LLVMTypeKind::LLVMIntegerTypeKind {
                let w = LLVMGetIntTypeWidth(elem);
                if (1..=63).contains(&w) {
                    let hi = ((1u64 << w) - 1) as i64;
                    return FloatBounds::from_int_range(0, hi, dst_scalar);
                }
            }
            FloatBounds::new(Some(0.0), None, true)
        }
        LLVMOpcode::LLVMFPExt | LLVMOpcode::LLVMExtractElement => {
            fp_bounds(LLVMGetOperand(inst, 0), depth - 1)
        }
        LLVMOpcode::LLVMFPTrunc => {
            let b = fp_bounds(LLVMGetOperand(inst, 0), depth - 1);
            match llvm_float_scalar(LLVMTypeOf(inst)) {
                Some(ScalarType::F32) => b.trunc_to_f32(),
                Some(ScalarType::F64) => b,
                _ => FloatBounds::default(),
            }
        }
        LLVMOpcode::LLVMFNeg => {
            let a = fp_bounds(LLVMGetOperand(inst, 0), depth - 1);
            a.negate().with_not_nan(a.not_nan() || fmf_nnan)
        }
        LLVMOpcode::LLVMFAdd => {
            let Some(scalar) = llvm_float_scalar(LLVMTypeOf(inst)) else {
                return FloatBounds::default();
            };
            let a = fp_bounds(LLVMGetOperand(inst, 0), depth - 1);
            let b = fp_bounds(LLVMGetOperand(inst, 1), depth - 1);
            let res = a.add(b, scalar);
            res.with_not_nan(res.not_nan() || fmf_nnan)
        }
        LLVMOpcode::LLVMFSub => {
            let Some(scalar) = llvm_float_scalar(LLVMTypeOf(inst)) else {
                return FloatBounds::default();
            };
            let lhs = LLVMGetOperand(inst, 0);
            let rhs = LLVMGetOperand(inst, 1);
            let a = fp_bounds(lhs, depth - 1);
            let b = fp_bounds(rhs, depth - 1);
            let base = a.sub(b, scalar);
            let base = base.with_not_nan(base.not_nan() || fmf_nnan);
            // Fractional-part subtractions (`x - round/floor/ceil/trunc(x)` and negations)
            // are strictly bounded for every finite IEEE-754 float (and NaN on ±Inf/NaN).
            let frac = if let Some((kind, orig)) = match_rounding_intrinsic(LLVMIsAInstruction(rhs))
            {
                (orig == lhs).then(|| {
                    let (flo, fhi) = match kind {
                        "round" => (-0.5, 0.5),
                        "floor" => (0.0, 1.0),
                        "ceil" => (-1.0, 0.0),
                        _ => (-1.0, 1.0),
                    };
                    let fnn = fmf_nnan || (a.not_nan() && a.lo().is_some() && a.hi().is_some());
                    FloatBounds::new(Some(flo), Some(fhi), fnn)
                })
            } else if let Some((kind, orig)) = match_rounding_intrinsic(LLVMIsAInstruction(lhs)) {
                (orig == rhs).then(|| {
                    let (flo, fhi) = match kind {
                        "round" => (-0.5, 0.5),
                        "floor" => (-1.0, 0.0),
                        "ceil" => (0.0, 1.0),
                        _ => (-1.0, 1.0),
                    };
                    let fnn = fmf_nnan || (b.not_nan() && b.lo().is_some() && b.hi().is_some());
                    FloatBounds::new(Some(flo), Some(fhi), fnn)
                })
            } else {
                None
            };
            if let Some(frac) = frac {
                base.intersect(frac)
            } else {
                base
            }
        }
        LLVMOpcode::LLVMFMul => {
            let Some(scalar) = llvm_float_scalar(LLVMTypeOf(inst)) else {
                return FloatBounds::default();
            };
            let a = fp_bounds(LLVMGetOperand(inst, 0), depth - 1);
            let b = fp_bounds(LLVMGetOperand(inst, 1), depth - 1);
            let res = a.mul(b, scalar);
            res.with_not_nan(res.not_nan() || fmf_nnan)
        }
        LLVMOpcode::LLVMSelect => {
            if let Some((x, c, is_lo)) = match_ordered_select_clamp(inst) {
                let xb = fp_bounds(x, depth - 1);
                return if is_lo {
                    // `select (fcmp ogt x, c), x, c`: when `x` may be NaN, the
                    // false arm returns `c`, so `c` is always reachable even if
                    // `xb.lo() > c`.
                    let lo = if xb.not_nan() {
                        xb.lo().map_or(c, |l| l.max(c))
                    } else {
                        c
                    };
                    FloatBounds::new(Some(lo), xb.hi().map(|h| h.max(c)), true)
                } else {
                    // `select (fcmp olt x, c), x, c`: when `x` may be NaN, the
                    // false arm returns `c`, so `c` is always reachable even if
                    // `xb.hi() < c`.
                    let hi = if xb.not_nan() {
                        xb.hi().map_or(c, |h| h.min(c))
                    } else {
                        c
                    };
                    FloatBounds::new(xb.lo().map(|l| l.min(c)), Some(hi), true)
                };
            }
            let a = fp_bounds(LLVMGetOperand(inst, 1), depth - 1);
            let b = fp_bounds(LLVMGetOperand(inst, 2), depth - 1);
            let joined = a.join(b);
            joined.with_not_nan(joined.not_nan() || fmf_nnan)
        }
        LLVMOpcode::LLVMCall => {
            let name = fn_name(LLVMGetCalledValue(inst));
            if name.starts_with("llvm.minnum.") {
                let a = fp_bounds(LLVMGetOperand(inst, 0), depth - 1);
                let b = fp_bounds(LLVMGetOperand(inst, 1), depth - 1);
                let not_nan = fmf_nnan || a.not_nan() || b.not_nan();
                // `minnum(x, y)` returns the non-NaN operand if one is NaN, so an
                // upper bound from a non-NaN operand always holds even if the
                // other operand is NaN. When neither operand is proven non-NaN,
                // either operand's non-NaN value may be returned if the other is NaN.
                let hi = match (
                    a.hi().filter(|_| a.not_nan()),
                    b.hi().filter(|_| b.not_nan()),
                ) {
                    (Some(ah), Some(bh)) => Some(ah.min(bh)),
                    (Some(ah), None) => Some(ah),
                    (None, Some(bh)) => Some(bh),
                    (None, None) => a.hi().zip(b.hi()).map(|(x, y)| x.max(y)),
                };
                let lo = a.lo().zip(b.lo()).map(|(x, y)| x.min(y));
                FloatBounds::new(lo, hi, not_nan)
            } else if name.starts_with("llvm.maxnum.") {
                let a = fp_bounds(LLVMGetOperand(inst, 0), depth - 1);
                let b = fp_bounds(LLVMGetOperand(inst, 1), depth - 1);
                let not_nan = fmf_nnan || a.not_nan() || b.not_nan();
                let lo = match (
                    a.lo().filter(|_| a.not_nan()),
                    b.lo().filter(|_| b.not_nan()),
                ) {
                    (Some(al), Some(bl)) => Some(al.max(bl)),
                    (Some(al), None) => Some(al),
                    (None, Some(bl)) => Some(bl),
                    (None, None) => a.lo().zip(b.lo()).map(|(x, y)| x.min(y)),
                };
                let hi = a.hi().zip(b.hi()).map(|(x, y)| x.max(y));
                FloatBounds::new(lo, hi, not_nan)
            } else if name.starts_with("llvm.minimum.") {
                let a = fp_bounds(LLVMGetOperand(inst, 0), depth - 1);
                let b = fp_bounds(LLVMGetOperand(inst, 1), depth - 1);
                let hi = match (a.hi(), b.hi()) {
                    (Some(ah), Some(bh)) => Some(ah.min(bh)),
                    (Some(ah), None) => Some(ah),
                    (None, Some(bh)) => Some(bh),
                    (None, None) => None,
                };
                let lo = a.lo().zip(b.lo()).map(|(x, y)| x.min(y));
                FloatBounds::new(lo, hi, fmf_nnan || (a.not_nan() && b.not_nan()))
            } else if name.starts_with("llvm.maximum.") {
                let a = fp_bounds(LLVMGetOperand(inst, 0), depth - 1);
                let b = fp_bounds(LLVMGetOperand(inst, 1), depth - 1);
                let lo = match (a.lo(), b.lo()) {
                    (Some(al), Some(bl)) => Some(al.max(bl)),
                    (Some(al), None) => Some(al),
                    (None, Some(bl)) => Some(bl),
                    (None, None) => None,
                };
                let hi = a.hi().zip(b.hi()).map(|(x, y)| x.max(y));
                FloatBounds::new(lo, hi, fmf_nnan || (a.not_nan() && b.not_nan()))
            } else if name.starts_with("llvm.floor.") {
                let a = fp_bounds(LLVMGetOperand(inst, 0), depth - 1);
                FloatBounds::new(
                    a.lo().map(f64::floor),
                    a.hi().map(f64::floor),
                    fmf_nnan || a.not_nan(),
                )
            } else if name.starts_with("llvm.ceil.") {
                let a = fp_bounds(LLVMGetOperand(inst, 0), depth - 1);
                FloatBounds::new(
                    a.lo().map(f64::ceil),
                    a.hi().map(f64::ceil),
                    fmf_nnan || a.not_nan(),
                )
            } else if name.starts_with("llvm.trunc.") {
                let a = fp_bounds(LLVMGetOperand(inst, 0), depth - 1);
                FloatBounds::new(
                    a.lo().map(f64::trunc),
                    a.hi().map(f64::trunc),
                    fmf_nnan || a.not_nan(),
                )
            } else if name.starts_with("llvm.round.") {
                let a = fp_bounds(LLVMGetOperand(inst, 0), depth - 1);
                FloatBounds::new(
                    a.lo().map(f64::round),
                    a.hi().map(f64::round),
                    fmf_nnan || a.not_nan(),
                )
            } else if name.starts_with("llvm.rint.") || name.starts_with("llvm.nearbyint.") {
                let a = fp_bounds(LLVMGetOperand(inst, 0), depth - 1);
                FloatBounds::new(
                    a.lo().map(f64::floor),
                    a.hi().map(f64::ceil),
                    fmf_nnan || a.not_nan(),
                )
            } else if name.starts_with("llvm.fabs.") {
                let a = fp_bounds(LLVMGetOperand(inst, 0), depth - 1);
                let hi = a.lo().zip(a.hi()).map(|(l, h)| l.abs().max(h.abs()));
                FloatBounds::new(Some(0.0), hi, fmf_nnan || a.not_nan())
            } else {
                FloatBounds::new(None, None, fmf_nnan)
            }
        }
        _ => FloatBounds::default(),
    }
}

/// Match a single-use `llvm.minimum(llvm.maximum(x, lo), hi)` or
/// `llvm.maximum(llvm.minimum(x, hi), lo)` with `lo <= hi`.
/// Returns `(x, lo_c, lo_val, hi_c, hi_val, outer_inst, inner_inst)`.
unsafe fn match_minmax_pair(
    v: LLVMValueRef,
) -> Option<(
    LLVMValueRef,
    f64,
    LLVMValueRef,
    f64,
    LLVMValueRef,
    LLVMValueRef,
    LLVMValueRef,
)> {
    let outer = LLVMIsAInstruction(v);
    if outer.is_null()
        || LLVMGetInstructionOpcode(outer) != LLVMOpcode::LLVMCall
        || !has_single_use(outer)
    {
        return None;
    }
    let outer_name = fn_name(LLVMGetCalledValue(outer));
    let o0 = LLVMGetOperand(outer, 0);
    let o1 = LLVMGetOperand(outer, 1);

    let (inner_v, outer_c_val, outer_is_min) = if outer_name.starts_with("llvm.minimum.") {
        if const_fp_val(o1).is_some() {
            (o0, o1, true)
        } else if const_fp_val(o0).is_some() {
            (o1, o0, true)
        } else {
            return None;
        }
    } else if outer_name.starts_with("llvm.maximum.") {
        if const_fp_val(o1).is_some() {
            (o0, o1, false)
        } else if const_fp_val(o0).is_some() {
            (o1, o0, false)
        } else {
            return None;
        }
    } else {
        return None;
    };

    let inner = LLVMIsAInstruction(inner_v);
    if inner.is_null()
        || LLVMGetInstructionOpcode(inner) != LLVMOpcode::LLVMCall
        || !has_single_use(inner)
    {
        return None;
    }
    let inner_name = fn_name(LLVMGetCalledValue(inner));
    let expected_inner = if outer_is_min {
        "llvm.maximum."
    } else {
        "llvm.minimum."
    };
    if !inner_name.starts_with(expected_inner) {
        return None;
    }
    let i0 = LLVMGetOperand(inner, 0);
    let i1 = LLVMGetOperand(inner, 1);
    let (x, inner_c_val) = if const_fp_val(i1).is_some() {
        (i0, i1)
    } else if const_fp_val(i0).is_some() {
        (i1, i0)
    } else {
        return None;
    };

    let (lo_c, lo_val, hi_c, hi_val) = if outer_is_min {
        (
            const_fp_val(inner_c_val)?,
            inner_c_val,
            const_fp_val(outer_c_val)?,
            outer_c_val,
        )
    } else {
        (
            const_fp_val(outer_c_val)?,
            outer_c_val,
            const_fp_val(inner_c_val)?,
            inner_c_val,
        )
    };
    if lo_c <= hi_c {
        Some((x, lo_c, lo_val, hi_c, hi_val, outer, inner))
    } else {
        None
    }
}

/// Match a single-use `llvm.minimum(y, hi_val)` where `y` is already lower-bounded
/// at `>= 0.0` (e.g. `extractelement(llvm.maximum(v, 0.0), lane)` in `flanger`).
unsafe fn match_nonneg_upper_min(
    v: LLVMValueRef,
) -> Option<(LLVMValueRef, f64, LLVMValueRef, LLVMValueRef)> {
    let outer = LLVMIsAInstruction(v);
    if outer.is_null()
        || LLVMGetInstructionOpcode(outer) != LLVMOpcode::LLVMCall
        || !has_single_use(outer)
    {
        return None;
    }
    if !fn_name(LLVMGetCalledValue(outer)).starts_with("llvm.minimum.") {
        return None;
    }
    let o0 = LLVMGetOperand(outer, 0);
    let o1 = LLVMGetOperand(outer, 1);
    let (y, hi_val, hi_c) = if let Some(c) = const_fp_val(o1) {
        (o0, o1, c)
    } else {
        let c = const_fp_val(o0)?;
        (o1, o0, c)
    };
    if hi_c < 0.0 {
        return None;
    }
    let yb = fp_bounds(y, 4);
    if yb.lo().is_some_and(|l| l >= 0.0) {
        Some((y, hi_c, hi_val, outer))
    } else {
        None
    }
}

unsafe fn exact_signed_bounds(fp_ty: LLVMTypeRef, int_ty: LLVMTypeRef) -> Option<(f64, f64)> {
    let from = llvm_float_scalar(fp_ty)?;
    let int_elem = if LLVMGetTypeKind(int_ty) == LLVMTypeKind::LLVMVectorTypeKind {
        LLVMGetElementType(int_ty)
    } else {
        int_ty
    };
    if LLVMGetTypeKind(int_elem) != LLVMTypeKind::LLVMIntegerTypeKind {
        return None;
    }
    let to = match LLVMGetIntTypeWidth(int_elem) {
        32 => ScalarType::I32,
        64 => ScalarType::I64,
        _ => return None,
    };
    onda_mir::exact_signed_int_bounds(from, to)
}

/// Replace provably in-range `@llvm.fptosi.sat.*` calls with `fptosi`.
/// When `post_o3` is true (after Stage 3 `InstCombine`), also lowers non-zero-floored
/// `minimum(maximum(x, lo), hi)` clamps using `vmaxss + vminss + fptosi + cmovp`
/// without `InstCombine` sinking `fptosi` under the `ord` check.
pub(super) unsafe fn lower_bounded_fptosi(
    module: LLVMModuleRef,
    opt_level: LLVMCodeGenOptLevel,
    post_o3: bool,
) -> bool {
    if opt_level == LLVMCodeGenOptLevel::LLVMCodeGenLevelNone {
        return false;
    }
    let context = LLVMGetModuleContext(module);
    let builder = LLVMCreateBuilderInContext(context);
    let mut changed = false;

    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        if LLVMIsDeclaration(function) == 0 {
            let mut bb = LLVMGetFirstBasicBlock(function);
            while !bb.is_null() {
                let mut inst = LLVMGetFirstInstruction(bb);
                while !inst.is_null() {
                    let next = LLVMGetNextInstruction(inst);
                    if LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMCall {
                        let callee = LLVMGetCalledValue(inst);
                        if fn_name(callee).starts_with("llvm.fptosi.sat.") {
                            let arg = LLVMGetOperand(inst, 0);
                            let arg_ty = LLVMTypeOf(arg);
                            let res_ty = LLVMTypeOf(inst);
                            if let Some((min_ok, max_ok)) = exact_signed_bounds(arg_ty, res_ty) {
                                let bounds = fp_bounds(arg, 6);
                                if let (Some(lo), Some(hi)) = (bounds.lo(), bounds.hi()) {
                                    if lo >= min_ok && hi <= max_ok {
                                        LLVMPositionBuilderBefore(builder, inst);
                                        if bounds.not_nan() {
                                            let cvt = LLVMBuildFPToSI(
                                                builder,
                                                arg,
                                                res_ty,
                                                c"f2i".as_ptr(),
                                            );
                                            LLVMReplaceAllUsesWith(inst, cvt);
                                            LLVMInstructionEraseFromParent(inst);
                                            changed = true;
                                            inst = next;
                                            continue;
                                        }
                                        if post_o3 {
                                            if let Some((
                                                x,
                                                lo_c,
                                                lo_val,
                                                hi_c,
                                                hi_val,
                                                outer,
                                                inner,
                                            )) = match_minmax_pair(arg)
                                            {
                                                if lo_c >= min_ok && hi_c <= max_ok {
                                                    let gt = LLVMBuildFCmp(
                                                        builder,
                                                        LLVMRealPredicate::LLVMRealOGT,
                                                        x,
                                                        lo_val,
                                                        c"cgt".as_ptr(),
                                                    );
                                                    let c_lo = LLVMBuildSelect(
                                                        builder,
                                                        gt,
                                                        x,
                                                        lo_val,
                                                        c"clo".as_ptr(),
                                                    );
                                                    let lt = LLVMBuildFCmp(
                                                        builder,
                                                        LLVMRealPredicate::LLVMRealOLT,
                                                        c_lo,
                                                        hi_val,
                                                        c"clt".as_ptr(),
                                                    );
                                                    let c_hi = LLVMBuildSelect(
                                                        builder,
                                                        lt,
                                                        c_lo,
                                                        hi_val,
                                                        c"chi".as_ptr(),
                                                    );
                                                    let iv = LLVMBuildFPToSI(
                                                        builder,
                                                        c_hi,
                                                        res_ty,
                                                        c"f2i".as_ptr(),
                                                    );
                                                    let res = if lo_c == 0.0 {
                                                        iv
                                                    } else {
                                                        let zero_fp = LLVMConstNull(arg_ty);
                                                        let ord = LLVMBuildFCmp(
                                                            builder,
                                                            LLVMRealPredicate::LLVMRealORD,
                                                            x,
                                                            zero_fp,
                                                            c"cord".as_ptr(),
                                                        );
                                                        let zero_i = LLVMConstNull(res_ty);
                                                        LLVMBuildSelect(
                                                            builder,
                                                            ord,
                                                            iv,
                                                            zero_i,
                                                            c"f2i0".as_ptr(),
                                                        )
                                                    };
                                                    LLVMReplaceAllUsesWith(inst, res);
                                                    LLVMInstructionEraseFromParent(inst);
                                                    if LLVMGetFirstUse(outer).is_null() {
                                                        LLVMInstructionEraseFromParent(outer);
                                                    }
                                                    if LLVMGetFirstUse(inner).is_null() {
                                                        LLVMInstructionEraseFromParent(inner);
                                                    }
                                                    changed = true;
                                                    inst = next;
                                                    continue;
                                                }
                                            }
                                            if let Some((y, hi_c, hi_val, outer)) =
                                                match_nonneg_upper_min(arg)
                                            {
                                                if hi_c <= max_ok {
                                                    let zero = LLVMConstNull(arg_ty);
                                                    let gt0 = LLVMBuildFCmp(
                                                        builder,
                                                        LLVMRealPredicate::LLVMRealOGT,
                                                        y,
                                                        zero,
                                                        c"cgt0".as_ptr(),
                                                    );
                                                    let c_lo = LLVMBuildSelect(
                                                        builder,
                                                        gt0,
                                                        y,
                                                        zero,
                                                        c"clo".as_ptr(),
                                                    );
                                                    let lth = LLVMBuildFCmp(
                                                        builder,
                                                        LLVMRealPredicate::LLVMRealOLT,
                                                        c_lo,
                                                        hi_val,
                                                        c"clth".as_ptr(),
                                                    );
                                                    let c_hi = LLVMBuildSelect(
                                                        builder,
                                                        lth,
                                                        c_lo,
                                                        hi_val,
                                                        c"chi".as_ptr(),
                                                    );
                                                    let c = LLVMBuildFPToSI(
                                                        builder,
                                                        c_hi,
                                                        res_ty,
                                                        c"f2i".as_ptr(),
                                                    );
                                                    LLVMReplaceAllUsesWith(inst, c);
                                                    LLVMInstructionEraseFromParent(inst);
                                                    if LLVMGetFirstUse(outer).is_null() {
                                                        LLVMInstructionEraseFromParent(outer);
                                                    }
                                                    changed = true;
                                                    inst = next;
                                                    continue;
                                                }
                                            }
                                            // General bit-exact fallback for bounded values
                                            // that may still be NaN (e.g. `extractelement` of
                                            // vector `minimum(maximum(x, lo), hi)`): NaN maps
                                            // to `0`, ordered in-range values convert directly.
                                            let zero_fp = LLVMConstNull(arg_ty);
                                            let ord = LLVMBuildFCmp(
                                                builder,
                                                LLVMRealPredicate::LLVMRealORD,
                                                arg,
                                                zero_fp,
                                                c"cord".as_ptr(),
                                            );
                                            let safe_arg = LLVMBuildSelect(
                                                builder,
                                                ord,
                                                arg,
                                                zero_fp,
                                                c"csafe".as_ptr(),
                                            );
                                            let cvt = LLVMBuildFPToSI(
                                                builder,
                                                safe_arg,
                                                res_ty,
                                                c"f2i".as_ptr(),
                                            );
                                            LLVMReplaceAllUsesWith(inst, cvt);
                                            LLVMInstructionEraseFromParent(inst);
                                            changed = true;
                                            inst = next;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    inst = next;
                }
                bb = LLVMGetNextBasicBlock(bb);
            }
        }
        function = LLVMGetNextFunction(function);
    }

    if changed {
        let mut decl = LLVMGetFirstFunction(module);
        while !decl.is_null() {
            let next = LLVMGetNextFunction(decl);
            if LLVMIsDeclaration(decl) != 0
                && fn_name(decl).starts_with("llvm.fptosi.sat.")
                && LLVMGetFirstUse(decl).is_null()
            {
                LLVMDeleteFunction(decl);
            }
            decl = next;
        }
    }

    LLVMDisposeBuilder(builder);
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minnum_and_maxnum_bounds_stay_sound_when_operands_may_be_nan() {
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"bounds_test".as_ptr(), ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let mut fn_params = [f32_ty, f32_ty];
            let fn_ty = LLVMFunctionType(f32_ty, fn_params.as_mut_ptr(), 2, 0);
            let func = LLVMAddFunction(module, c"test_fn".as_ptr(), fn_ty);
            let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);
            LLVMPositionBuilderAtEnd(b, entry);

            let mut bin_params = [f32_ty, f32_ty];
            let bin_ty = LLVMFunctionType(f32_ty, bin_params.as_mut_ptr(), 2, 0);
            let minimum = LLVMAddFunction(module, c"llvm.minimum.f32".as_ptr(), bin_ty);
            let maximum = LLVMAddFunction(module, c"llvm.maximum.f32".as_ptr(), bin_ty);
            let minnum = LLVMAddFunction(module, c"llvm.minnum.f32".as_ptr(), bin_ty);
            let maxnum = LLVMAddFunction(module, c"llvm.maxnum.f32".as_ptr(), bin_ty);

            let p0 = LLVMGetParam(func, 0);
            let p1 = LLVMGetParam(func, 1);

            // `a <= 1e12` (may be NaN), `b <= 100.0` (may be NaN):
            // `minnum(a, b)` can return `1e12` when `b = NaN`, so `hi` must be `>= 1e12`.
            let mut a_args = [p0, LLVMConstReal(f32_ty, 1.0e12)];
            let a = LLVMBuildCall2(b, bin_ty, minimum, a_args.as_mut_ptr(), 2, c"a".as_ptr());
            let mut b_args = [p1, LLVMConstReal(f32_ty, 100.0)];
            let bv = LLVMBuildCall2(b, bin_ty, minimum, b_args.as_mut_ptr(), 2, c"b".as_ptr());
            let mut mn_args = [a, bv];
            let mn = LLVMBuildCall2(b, bin_ty, minnum, mn_args.as_mut_ptr(), 2, c"mn".as_ptr());
            let mn_bounds = fp_bounds(mn, 8);
            assert!(
                mn_bounds.hi().is_none_or(|h| h >= 1.0e12_f32 as f64),
                "minnum of two may-NaN operands must not tighten hi to 100.0 (got {mn_bounds:?})"
            );

            // Symmetric `maxnum`: `c >= -1e12` (may be NaN), `d >= -100.0` (may be NaN):
            // `maxnum(c, d)` can return `-1e12` when `d = NaN`, so `lo` must be `<= -1e12`.
            let mut c_args = [p0, LLVMConstReal(f32_ty, -1.0e12)];
            let c = LLVMBuildCall2(b, bin_ty, maximum, c_args.as_mut_ptr(), 2, c"c".as_ptr());
            let mut d_args = [p1, LLVMConstReal(f32_ty, -100.0)];
            let d = LLVMBuildCall2(b, bin_ty, maximum, d_args.as_mut_ptr(), 2, c"d".as_ptr());
            let mut mx_args = [c, d];
            let mx = LLVMBuildCall2(b, bin_ty, maxnum, mx_args.as_mut_ptr(), 2, c"mx".as_ptr());
            let mx_bounds = fp_bounds(mx, 8);
            assert!(
                mx_bounds.lo().is_none_or(|l| l <= -1.0e12_f32 as f64),
                "maxnum of two may-NaN operands must not tighten lo to -100.0 (got {mx_bounds:?})"
            );

            LLVMBuildRet(b, mn);
            LLVMDisposeBuilder(b);
            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn ordered_select_clamp_bounds_stay_sound_when_input_may_be_nan() {
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"select_nan_test".as_ptr(), ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let mut fn_params = [f32_ty];
            let fn_ty = LLVMFunctionType(i32_ty, fn_params.as_mut_ptr(), 1, 0);
            let func = LLVMAddFunction(module, c"onda_process_sel_nan".as_ptr(), fn_ty);
            let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);
            LLVMPositionBuilderAtEnd(b, entry);

            let mut bin_params = [f32_ty, f32_ty];
            let bin_ty = LLVMFunctionType(f32_ty, bin_params.as_mut_ptr(), 2, 0);
            let minimum = LLVMAddFunction(module, c"llvm.minimum.f32".as_ptr(), bin_ty);
            let maximum = LLVMAddFunction(module, c"llvm.maximum.f32".as_ptr(), bin_ty);
            let mut sat_params = [f32_ty];
            let sat_ty = LLVMFunctionType(i32_ty, sat_params.as_mut_ptr(), 1, 0);
            let fptosi_sat = LLVMAddFunction(module, c"llvm.fptosi.sat.i32.f32".as_ptr(), sat_ty);

            let p0 = LLVMGetParam(func, 0);
            // `x` is bounded in `[0.0, 100.0]` when non-NaN, but `minimum`/`maximum`
            // propagate NaN so `x` has `not_nan = false`.
            let mut lo_args = [p0, LLVMConstReal(f32_ty, 0.0)];
            let x_ge0 = LLVMBuildCall2(b, bin_ty, maximum, lo_args.as_mut_ptr(), 2, c"x0".as_ptr());
            let mut hi_args = [x_ge0, LLVMConstReal(f32_ty, 100.0)];
            let x = LLVMBuildCall2(b, bin_ty, minimum, hi_args.as_mut_ptr(), 2, c"x".as_ptr());

            // 1. Upper-clamp select with out-of-i32-range constant `2^31`:
            //    `select (fcmp olt x, 2^31), x, 2^31` returns `2^31` when `x = NaN`.
            let c_hi = LLVMConstReal(f32_ty, 2_147_483_648.0);
            let cmp_lt = LLVMBuildFCmp(b, LLVMRealPredicate::LLVMRealOLT, x, c_hi, c"lt".as_ptr());
            let sel_hi = LLVMBuildSelect(b, cmp_lt, x, c_hi, c"sel.hi".as_ptr());
            let hi_bounds = fp_bounds(sel_hi, 8);
            assert!(
                hi_bounds.hi().is_none_or(|h| h >= 2_147_483_648.0),
                "ordered upper-clamp select on may-NaN input must include clamp constant (got {hi_bounds:?})"
            );

            // 2. Lower-clamp select with out-of-i32-range constant `-1e12`:
            //    `select (fcmp ogt x, -1e12), x, -1e12` returns `-1e12` when `x = NaN`.
            let c_lo = LLVMConstReal(f32_ty, -1.0e12);
            let cmp_gt = LLVMBuildFCmp(b, LLVMRealPredicate::LLVMRealOGT, x, c_lo, c"gt".as_ptr());
            let sel_lo = LLVMBuildSelect(b, cmp_gt, x, c_lo, c"sel.lo".as_ptr());
            let lo_bounds = fp_bounds(sel_lo, 8);
            assert!(
                lo_bounds.lo().is_none_or(|l| l <= -1.0e12_f32 as f64),
                "ordered lower-clamp select on may-NaN input must include clamp constant (got {lo_bounds:?})"
            );

            // Neither saturating conversion may be lowered to bare `fptosi`.
            let mut sat1_args = [sel_hi];
            let sat1 = LLVMBuildCall2(
                b,
                sat_ty,
                fptosi_sat,
                sat1_args.as_mut_ptr(),
                1,
                c"sat1".as_ptr(),
            );
            let mut sat2_args = [sel_lo];
            let sat2 = LLVMBuildCall2(
                b,
                sat_ty,
                fptosi_sat,
                sat2_args.as_mut_ptr(),
                1,
                c"sat2".as_ptr(),
            );
            let sum = LLVMBuildAdd(b, sat1, sat2, c"sum".as_ptr());
            LLVMBuildRet(b, sum);
            LLVMDisposeBuilder(b);

            assert!(
                !lower_bounded_fptosi(module, LLVMCodeGenOptLevel::LLVMCodeGenLevelAggressive, true),
                "lower_bounded_fptosi must not lower saturating casts whose ordered-select clamp can yield out-of-range constant on NaN"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }
}
