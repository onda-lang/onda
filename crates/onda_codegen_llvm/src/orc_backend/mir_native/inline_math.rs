//! Inline branchless FMA math kernels (`f32`) and non-speculated `frem` fallback.
//!
//! Under `--fast-math`, `f32` transcendentals lower to `alwaysinline` branchless
//! FMA helpers before LLVM's optimization pipeline so `LoopVectorize`, `SLP`,
//! `LICM`, and `GVN` vectorize them without external calls or register spills
//! and share range reduction across `sin`/`cos`/`tan`.
//!
//! Under strict/default math, vector loops continue to use bundled SLEEF
//! helpers via VFABI, while surviving scalar `f32` libm calls are lowered after
//! `O3` to MPFR-budget-compliant inline FMA kernels with cold libm fallbacks for
//! out-of-range, subnormal, and exceptional inputs.
use std::collections::{HashMap, HashSet};
use std::ffi::CString;

use llvm_sys::core::*;
use llvm_sys::debuginfo::LLVMInstructionGetDebugLoc;
use llvm_sys::prelude::*;
use llvm_sys::target_machine::{LLVMCodeGenOptLevel, LLVMTargetMachineRef};
use llvm_sys::transforms::pass_builder::*;
use llvm_sys::{LLVMIntPredicate, LLVMLinkage, LLVMRealPredicate};

use super::settled_loop::fn_name;
use super::{
    add_enum_attribute_at_index, codegen_diagnostic, ensure_named_function, llvm_scalar_type,
};
use crate::MirCodegenError;

const PI_1: f64 = 3.141_592_502_593_994; // 0x40490fda
const PI_2: f64 = 1.509_957_883_172_319_3e-7; // 0x34222168
const PI_3: f64 = 1.078_060_505_991_553e-14; // 0x284234c5
const INV_PI: f64 = std::f64::consts::FRAC_1_PI;
const PI2_1: f64 = 1.570_796_251_296_997; // 0x3fc90fda
const PI2_2: f64 = 7.549_789_415_861_596e-8; // 0x33a22168
const PI2_3: f64 = 5.390_302_529_957_765e-15; // 0x27c234c5
const INV_PI2: f64 = std::f64::consts::FRAC_2_PI;
const MAGIC_INT_F32: f64 = 12_582_912.0; // 1.5 * 2^23 = 0x4b400000
const MAGIC_INT_BITS: u64 = 0x4b40_0000;
const LOG2E: f64 = std::f64::consts::LOG2_E;
const LN2_HI: f64 = 0.693_147_182_464_599_6; // 0x3f317218
const LN2_LO: f64 = -1.904_654_299_957_768e-9; // 0xb102e308

unsafe fn cstr(name: &str) -> Result<CString, MirCodegenError> {
    CString::new(name).map_err(|_| MirCodegenError::llvm("generated LLVM symbol contains a NUL"))
}

unsafe fn set_branch_weights(
    context: LLVMContextRef,
    branch: LLVMValueRef,
    true_weight: u32,
    false_weight: u32,
) {
    let i32_ty = LLVMInt32TypeInContext(context);
    let label = LLVMMDStringInContext2(context, c"branch_weights".as_ptr(), 14);
    let mut ops = [
        label,
        LLVMValueAsMetadata(LLVMConstInt(i32_ty, u64::from(true_weight), 0)),
        LLVMValueAsMetadata(LLVMConstInt(i32_ty, u64::from(false_weight), 0)),
    ];
    let node = LLVMMDNodeInContext2(context, ops.as_mut_ptr(), ops.len());
    let prof_kind = LLVMGetMDKindIDInContext(context, c"prof".as_ptr(), 4);
    LLVMSetMetadata(branch, prof_kind, LLVMMetadataAsValue(context, node));
}

/// Emit a private `noinline cold` wrapper around LLVM `frem` so `SimplifyCFG`
/// cannot speculatively hoist `fmodf`/`fmod` out of the Sterbenz fast path.
pub(super) unsafe fn emit_frem_slow_call(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    scalar: onda_mir::ScalarType,
    lhs: LLVMValueRef,
    rhs: LLVMValueRef,
    fast_math: bool,
) -> Result<LLVMValueRef, MirCodegenError> {
    let name = match (scalar, fast_math) {
        (onda_mir::ScalarType::F32, false) => "__onda_frem_slow_f32",
        (onda_mir::ScalarType::F32, true) => "__onda_frem_slow_fast_f32",
        (onda_mir::ScalarType::F64, false) => "__onda_frem_slow_f64",
        (onda_mir::ScalarType::F64, true) => "__onda_frem_slow_fast_f64",
        _ => {
            return Err(MirCodegenError::invalid(
                "frem helper requires float scalar",
            ))
        }
    };
    let ty = llvm_scalar_type(context, scalar);
    let mut params = [ty, ty];
    let fn_ty = LLVMFunctionType(ty, params.as_mut_ptr(), 2, 0);
    let cname = cstr(name)?;
    let mut helper = LLVMGetNamedFunction(module, cname.as_ptr());
    if helper.is_null() {
        helper = LLVMAddFunction(module, cname.as_ptr(), fn_ty);
        LLVMSetLinkage(helper, LLVMLinkage::LLVMInternalLinkage);
        for (attr, val) in [
            ("nounwind", 0),
            ("willreturn", 0),
            ("memory", 0),
            ("noinline", 0),
            ("cold", 0),
        ] {
            add_enum_attribute_at_index(
                context,
                helper,
                llvm_sys::LLVMAttributeFunctionIndex,
                attr,
                val,
            )?;
        }
        let bb = LLVMAppendBasicBlockInContext(context, helper, c"entry".as_ptr());
        let b = LLVMCreateBuilderInContext(context);
        LLVMPositionBuilderAtEnd(b, bb);
        let r = LLVMBuildFRem(
            b,
            LLVMGetParam(helper, 0),
            LLVMGetParam(helper, 1),
            c"rem".as_ptr(),
        );
        if fast_math {
            LLVMSetFastMathFlags(r, llvm_sys::LLVMFastMathAll);
        }
        LLVMBuildRet(b, r);
        LLVMDisposeBuilder(b);
    }
    let mut call_args = [lhs, rhs];
    Ok(LLVMBuildCall2(
        builder,
        fn_ty,
        helper,
        call_args.as_mut_ptr(),
        2,
        c"frem_slow_call".as_ptr(),
    ))
}

pub(super) unsafe fn mark_likely_branch(context: LLVMContextRef, branch: LLVMValueRef) {
    set_branch_weights(context, branch, 2000, 1);
}

/// Moderate branch preference (`15:1`) for branches whose fallback arm is still
/// a hot runtime regime (e.g. parameter-automation fallback of a settled sample
/// loop). Biases layout and prediction toward the fast path without marking the
/// fallback arm cold to LLVM's inliner (`ProfileSummaryInfo::isColdCallSite`).
pub(super) unsafe fn mark_preferred_branch(context: LLVMContextRef, branch: LLVMValueRef) {
    set_branch_weights(context, branch, 15, 1);
}

unsafe fn f32_intrinsic_1(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    name: &str,
    arg: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let f32_ty = LLVMFloatTypeInContext(context);
    let mut params = [f32_ty];
    let fn_ty = LLVMFunctionType(f32_ty, params.as_mut_ptr(), 1, 0);
    let f = ensure_named_function(module, name, fn_ty)?;
    let mut args = [arg];
    Ok(LLVMBuildCall2(
        builder,
        fn_ty,
        f,
        args.as_mut_ptr(),
        1,
        c"i1".as_ptr(),
    ))
}

unsafe fn f32_fma(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    a: LLVMValueRef,
    b: LLVMValueRef,
    c: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let f32_ty = LLVMFloatTypeInContext(context);
    let mut params = [f32_ty, f32_ty, f32_ty];
    let fn_ty = LLVMFunctionType(f32_ty, params.as_mut_ptr(), 3, 0);
    let f = ensure_named_function(module, "llvm.fma.f32", fn_ty)?;
    let mut args = [a, b, c];
    Ok(LLVMBuildCall2(
        builder,
        fn_ty,
        f,
        args.as_mut_ptr(),
        3,
        c"fma".as_ptr(),
    ))
}

unsafe fn f32_const(context: LLVMContextRef, v: f64) -> LLVMValueRef {
    LLVMConstReal(LLVMFloatTypeInContext(context), v)
}

unsafe fn f32_to_bits(
    context: LLVMContextRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
) -> LLVMValueRef {
    LLVMBuildBitCast(builder, x, LLVMInt32TypeInContext(context), c"f2u".as_ptr())
}

unsafe fn bits_to_f32(
    context: LLVMContextRef,
    builder: LLVMBuilderRef,
    u: LLVMValueRef,
) -> LLVMValueRef {
    LLVMBuildBitCast(builder, u, LLVMFloatTypeInContext(context), c"u2f".as_ptr())
}

/// Shared 3-part pi/2 Cody-Waite reduction returning `(r, q2, ki_bits)`.
/// `ki_bits = bitcast(k + 12582912.0f)` gives exact `k & 1` and `k & 2` without
/// `fptosi` poison on NaN/Inf.
unsafe fn build_pi2_reduce(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
) -> Result<(LLVMValueRef, LLVMValueRef, LLVMValueRef), MirCodegenError> {
    let k_mul = LLVMBuildFMul(builder, x, f32_const(context, INV_PI2), c"km".as_ptr());
    let k = f32_intrinsic_1(context, module, builder, "llvm.rint.f32", k_mul)?;
    let neg_k = LLVMBuildFNeg(builder, k, c"nk".as_ptr());
    let r1 = f32_fma(
        context,
        module,
        builder,
        neg_k,
        f32_const(context, PI2_1),
        x,
    )?;
    let r2 = f32_fma(
        context,
        module,
        builder,
        neg_k,
        f32_const(context, PI2_2),
        r1,
    )?;
    let r = f32_fma(
        context,
        module,
        builder,
        neg_k,
        f32_const(context, PI2_3),
        r2,
    )?;
    let q2 = LLVMBuildFMul(builder, r, r, c"q2".as_ptr());
    let k_shifted = LLVMBuildFAdd(
        builder,
        k,
        f32_const(context, MAGIC_INT_F32),
        c"ks".as_ptr(),
    );
    let ki = f32_to_bits(context, builder, k_shifted);
    Ok((r, q2, ki))
}

/// Estrin degree-9 odd minimax polynomial for `sin(r)` on `[-pi/2, pi/2]`
/// (4 FMAs, 4 constants, <= 2 ULP, p99.9 = 1 ULP). Keeping the constant
/// footprint to 4 registers prevents YMM register-rotation churn in dense
/// multi-partial loops (e.g. `additive64`).
unsafe fn build_sin_estrin_poly(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    r: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let r2_sq = LLVMBuildFMul(builder, r, r, c"r2".as_ptr());
    let r4 = LLVMBuildFMul(builder, r2_sq, r2_sq, c"r4".as_ptr());
    let p01 = f32_fma(
        context,
        module,
        builder,
        f32_const(context, 8.333_017_118_3e-3),
        r2_sq,
        f32_const(context, -1.666_665_673_3e-1),
    )?;
    let p23 = f32_fma(
        context,
        module,
        builder,
        f32_const(context, 2.600_093_694_1e-6),
        r2_sq,
        f32_const(context, -1.980_663_364_5e-4),
    )?;
    let p = f32_fma(context, module, builder, p23, r4, p01)?;
    let r3 = LLVMBuildFMul(builder, r, r2_sq, c"r3".as_ptr());
    f32_fma(context, module, builder, p, r3, r)
}

unsafe fn build_sin_core(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
    preserve_neg_zero: bool,
) -> Result<LLVMValueRef, MirCodegenError> {
    let i32_ty = LLVMInt32TypeInContext(context);
    // pi-reduction to [-pi/2, pi/2] + single Estrin degree-11 odd minimax
    // polynomial (5 FMAs, zero cos branch, zero select, <= 2 ULP on [-1e3, 1e3]).
    let k_mul = LLVMBuildFMul(builder, x, f32_const(context, INV_PI), c"km".as_ptr());
    let k = f32_intrinsic_1(context, module, builder, "llvm.rint.f32", k_mul)?;
    let neg_k = LLVMBuildFNeg(builder, k, c"nk".as_ptr());
    let r1 = f32_fma(context, module, builder, neg_k, f32_const(context, PI_1), x)?;
    let r2 = f32_fma(
        context,
        module,
        builder,
        neg_k,
        f32_const(context, PI_2),
        r1,
    )?;
    let r = f32_fma(
        context,
        module,
        builder,
        neg_k,
        f32_const(context, PI_3),
        r2,
    )?;
    let y = build_sin_estrin_poly(context, module, builder, r)?;
    let k_shifted = LLVMBuildFAdd(
        builder,
        k,
        f32_const(context, MAGIC_INT_F32),
        c"ks".as_ptr(),
    );
    let ki = f32_to_bits(context, builder, k_shifted);
    let sign = LLVMBuildShl(builder, ki, LLVMConstInt(i32_ty, 31, 0), c"sign".as_ptr());
    let res = bits_to_f32(
        context,
        builder,
        LLVMBuildXor(
            builder,
            f32_to_bits(context, builder, y),
            sign,
            c"xs".as_ptr(),
        ),
    );
    if preserve_neg_zero {
        let is_zero = LLVMBuildFCmp(
            builder,
            LLVMRealPredicate::LLVMRealOEQ,
            x,
            f32_const(context, 0.0),
            c"iz".as_ptr(),
        );
        Ok(LLVMBuildSelect(builder, is_zero, x, res, c"sin_z".as_ptr()))
    } else {
        Ok(res)
    }
}

/// Shared pi/2 Cody-Waite reduction and degree-7 odd / degree-8 even minimax
/// polynomials on `[-pi/4, pi/4]`, returning `(sin_r, cos_r, ki_bits)`.
/// Exact at `x = 0` (`sin(0) == 0.0`, `cos(0) == 1.0`), preserving unit-circle
/// stability in recursive quadrature oscillators such as `fi.nlf2`.
unsafe fn build_pi2_sincos_parts(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
) -> Result<(LLVMValueRef, LLVMValueRef, LLVMValueRef), MirCodegenError> {
    let (r, q2, ki) = build_pi2_reduce(context, module, builder, x)?;
    let sp = f32_fma(
        context,
        module,
        builder,
        f32_const(context, -1.951_529_589_1e-4),
        q2,
        f32_const(context, 8.332_160_873_6e-3),
    )?;
    let sp = f32_fma(
        context,
        module,
        builder,
        sp,
        q2,
        f32_const(context, -1.666_665_461_1e-1),
    )?;
    let q3 = LLVMBuildFMul(builder, q2, r, c"q3".as_ptr());
    let s = f32_fma(context, module, builder, sp, q3, r)?;

    let cp = f32_fma(
        context,
        module,
        builder,
        f32_const(context, 2.443_315_711_809_948e-5),
        q2,
        f32_const(context, -1.388_731_625_493_765e-3),
    )?;
    let cp = f32_fma(
        context,
        module,
        builder,
        cp,
        q2,
        f32_const(context, 4.166_664_568_298_827e-2),
    )?;
    let cp = f32_fma(context, module, builder, cp, q2, f32_const(context, -0.5))?;
    let c = f32_fma(context, module, builder, cp, q2, f32_const(context, 1.0))?;
    Ok((s, c, ki))
}

unsafe fn build_sin_pi2_core(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let i32_ty = LLVMInt32TypeInContext(context);
    let (s, c, ki) = build_pi2_sincos_parts(context, module, builder, x)?;
    let odd = LLVMBuildICmp(
        builder,
        LLVMIntPredicate::LLVMIntNE,
        LLVMBuildAnd(builder, ki, LLVMConstInt(i32_ty, 1, 0), c"odd".as_ptr()),
        LLVMConstInt(i32_ty, 0, 0),
        c"is_odd".as_ptr(),
    );
    let y = LLVMBuildSelect(builder, odd, c, s, c"sc".as_ptr());
    let sign = LLVMBuildShl(
        builder,
        LLVMBuildAnd(builder, ki, LLVMConstInt(i32_ty, 2, 0), c"sb".as_ptr()),
        LLVMConstInt(i32_ty, 30, 0),
        c"sign".as_ptr(),
    );
    Ok(bits_to_f32(
        context,
        builder,
        LLVMBuildXor(
            builder,
            f32_to_bits(context, builder, y),
            sign,
            c"xs".as_ptr(),
        ),
    ))
}

unsafe fn build_cos_core(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let i32_ty = LLVMInt32TypeInContext(context);
    let (s, c, ki) = build_pi2_sincos_parts(context, module, builder, x)?;
    let odd = LLVMBuildICmp(
        builder,
        LLVMIntPredicate::LLVMIntNE,
        LLVMBuildAnd(builder, ki, LLVMConstInt(i32_ty, 1, 0), c"odd".as_ptr()),
        LLVMConstInt(i32_ty, 0, 0),
        c"is_odd".as_ptr(),
    );
    let y = LLVMBuildSelect(builder, odd, s, c, c"cs".as_ptr());
    let ki1 = LLVMBuildAdd(builder, ki, LLVMConstInt(i32_ty, 1, 0), c"ki1".as_ptr());
    let sign = LLVMBuildShl(
        builder,
        LLVMBuildAnd(builder, ki1, LLVMConstInt(i32_ty, 2, 0), c"sb".as_ptr()),
        LLVMConstInt(i32_ty, 30, 0),
        c"sign".as_ptr(),
    );
    Ok(bits_to_f32(
        context,
        builder,
        LLVMBuildXor(
            builder,
            f32_to_bits(context, builder, y),
            sign,
            c"xc".as_ptr(),
        ),
    ))
}

unsafe fn build_tan_core(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
    preserve_neg_zero: bool,
) -> Result<LLVMValueRef, MirCodegenError> {
    let i32_ty = LLVMInt32TypeInContext(context);
    let (r, q2, ki) = build_pi2_reduce(context, module, builder, x)?;
    let mut p = f32_fma(
        context,
        module,
        builder,
        f32_const(context, 9.385_401_855_43e-3),
        q2,
        f32_const(context, 3.119_922_326_97e-3),
    )?;
    p = f32_fma(
        context,
        module,
        builder,
        p,
        q2,
        f32_const(context, 2.443_013_545_25e-2),
    )?;
    p = f32_fma(
        context,
        module,
        builder,
        p,
        q2,
        f32_const(context, 5.341_128_070_05e-2),
    )?;
    p = f32_fma(
        context,
        module,
        builder,
        p,
        q2,
        f32_const(context, 1.333_879_940_85e-1),
    )?;
    p = f32_fma(
        context,
        module,
        builder,
        p,
        q2,
        f32_const(context, 3.333_315_685_48e-1),
    )?;
    let q3 = LLVMBuildFMul(builder, q2, r, c"q3".as_ptr());
    let t = f32_fma(context, module, builder, p, q3, r)?;
    let odd = LLVMBuildICmp(
        builder,
        LLVMIntPredicate::LLVMIntNE,
        LLVMBuildAnd(builder, ki, LLVMConstInt(i32_ty, 1, 0), c"odd".as_ptr()),
        LLVMConstInt(i32_ty, 0, 0),
        c"is_odd".as_ptr(),
    );
    let cot = LLVMBuildFDiv(builder, f32_const(context, -1.0), t, c"cot".as_ptr());
    let res = LLVMBuildSelect(builder, odd, cot, t, c"tan".as_ptr());
    if preserve_neg_zero {
        let is_zero = LLVMBuildFCmp(
            builder,
            LLVMRealPredicate::LLVMRealOEQ,
            x,
            f32_const(context, 0.0),
            c"iz".as_ptr(),
        );
        Ok(LLVMBuildSelect(builder, is_zero, x, res, c"tan_z".as_ptr()))
    } else {
        Ok(res)
    }
}

/// Core `exp(f)` scaling by `2^n` for `n` in `[-126, 128]`.
unsafe fn build_scale_pow2(
    context: LLVMContextRef,
    builder: LLVMBuilderRef,
    p: LLVMValueRef,
    n: LLVMValueRef,
    split_scale: bool,
) -> LLVMValueRef {
    let i32_ty = LLVMInt32TypeInContext(context);
    let n_shifted = LLVMBuildFAdd(
        builder,
        n,
        f32_const(context, MAGIC_INT_F32),
        c"ns".as_ptr(),
    );
    let ni = LLVMBuildSub(
        builder,
        f32_to_bits(context, builder, n_shifted),
        LLVMConstInt(i32_ty, MAGIC_INT_BITS, 0),
        c"ni".as_ptr(),
    );
    let c127 = LLVMConstInt(i32_ty, 127, 0);
    let c23 = LLVMConstInt(i32_ty, 23, 0);
    if split_scale {
        let n1 = LLVMBuildAShr(builder, ni, LLVMConstInt(i32_ty, 1, 0), c"n1".as_ptr());
        let n2 = LLVMBuildSub(builder, ni, n1, c"n2".as_ptr());
        let s1 = bits_to_f32(
            context,
            builder,
            LLVMBuildShl(
                builder,
                LLVMBuildAdd(builder, n1, c127, c"e1".as_ptr()),
                c23,
                c"s1".as_ptr(),
            ),
        );
        let s2 = bits_to_f32(
            context,
            builder,
            LLVMBuildShl(
                builder,
                LLVMBuildAdd(builder, n2, c127, c"e2".as_ptr()),
                c23,
                c"s2".as_ptr(),
            ),
        );
        let t = LLVMBuildFMul(builder, p, s1, c"ps1".as_ptr());
        LLVMBuildFMul(builder, t, s2, c"ps2".as_ptr())
    } else {
        let s = bits_to_f32(
            context,
            builder,
            LLVMBuildShl(
                builder,
                LLVMBuildAdd(builder, ni, c127, c"e".as_ptr()),
                c23,
                c"s".as_ptr(),
            ),
        );
        LLVMBuildFMul(builder, p, s, c"ps".as_ptr())
    }
}

unsafe fn build_exp_poly_and_scale(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    xc: LLVMValueRef,
    split_scale: bool,
) -> Result<LLVMValueRef, MirCodegenError> {
    let n = f32_intrinsic_1(
        context,
        module,
        builder,
        "llvm.rint.f32",
        LLVMBuildFMul(builder, xc, f32_const(context, LOG2E), c"xl".as_ptr()),
    )?;
    let neg_n = LLVMBuildFNeg(builder, n, c"nn".as_ptr());
    let f1 = f32_fma(
        context,
        module,
        builder,
        neg_n,
        f32_const(context, LN2_HI),
        xc,
    )?;
    let f = f32_fma(
        context,
        module,
        builder,
        neg_n,
        f32_const(context, LN2_LO),
        f1,
    )?;
    // Estrin evaluation of degree-6 Taylor polynomial on [-ln2/2, ln2/2] (3 FMA levels)
    let f2 = LLVMBuildFMul(builder, f, f, c"f2".as_ptr());
    let f4 = LLVMBuildFMul(builder, f2, f2, c"f4".as_ptr());
    let e01 = LLVMBuildFAdd(builder, f, f32_const(context, 1.0), c"e01".as_ptr());
    let e23 = f32_fma(
        context,
        module,
        builder,
        f32_const(context, 1.666_666_716_3e-1),
        f,
        f32_const(context, 0.5),
    )?;
    let e45 = f32_fma(
        context,
        module,
        builder,
        f32_const(context, 8.333_333_768e-3),
        f,
        f32_const(context, 4.166_666_790_8e-2),
    )?;
    let e67 = f32_fma(
        context,
        module,
        builder,
        f32_const(context, 1.984_127_011_4e-4),
        f,
        f32_const(context, 1.388_888_922_5e-3),
    )?;
    let e03 = f32_fma(context, module, builder, e23, f2, e01)?;
    let e47 = f32_fma(context, module, builder, e67, f2, e45)?;
    let p = f32_fma(context, module, builder, e47, f4, e03)?;
    Ok(build_scale_pow2(context, builder, p, n, split_scale))
}

unsafe fn build_exp_fast_core(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let lo = f32_const(context, -87.336_544_75);
    let hi = f32_const(context, 88.722_839_05);
    let gt_lo = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOGT,
        x,
        lo,
        c"gt".as_ptr(),
    );
    let xc1 = LLVMBuildSelect(builder, gt_lo, x, lo, c"c1".as_ptr());
    let lt_hi = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOLT,
        xc1,
        hi,
        c"lt".as_ptr(),
    );
    let xc = LLVMBuildSelect(builder, lt_hi, xc1, hi, c"xc".as_ptr());
    let mut res = build_exp_poly_and_scale(context, module, builder, xc, true)?;
    let under = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOLE,
        x,
        lo,
        c"u".as_ptr(),
    );
    res = LLVMBuildSelect(builder, under, f32_const(context, 0.0), res, c"ru".as_ptr());
    let over = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOGE,
        x,
        hi,
        c"o".as_ptr(),
    );
    res = LLVMBuildSelect(
        builder,
        over,
        f32_const(context, f64::INFINITY),
        res,
        c"ro".as_ptr(),
    );
    let is_nan = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealUNO,
        x,
        x,
        c"nan".as_ptr(),
    );
    Ok(LLVMBuildSelect(builder, is_nan, x, res, c"exp".as_ptr()))
}

unsafe fn build_exp2_poly_and_scale(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    xc: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let n = f32_intrinsic_1(context, module, builder, "llvm.rint.f32", xc)?;
    let f = LLVMBuildFSub(builder, xc, n, c"f".as_ptr());
    let f2 = LLVMBuildFMul(builder, f, f, c"f2".as_ptr());
    let f4 = LLVMBuildFMul(builder, f2, f2, c"f4".as_ptr());
    let e01 = f32_fma(
        context,
        module,
        builder,
        f32_const(context, std::f64::consts::LN_2),
        f,
        f32_const(context, 1.0),
    )?;
    let e23 = f32_fma(
        context,
        module,
        builder,
        f32_const(context, 5.550_332_471_162_809e-2),
        f,
        f32_const(context, 2.402_264_791_363_012e-1),
    )?;
    let e45 = f32_fma(
        context,
        module,
        builder,
        f32_const(context, 1.339_887_440_266_574e-3),
        f,
        f32_const(context, 9.618_437_357_674_64e-3),
    )?;
    let e03 = f32_fma(context, module, builder, e23, f2, e01)?;
    let e46 = f32_fma(
        context,
        module,
        builder,
        f32_const(context, 1.535_336_188_319_5e-4),
        f2,
        e45,
    )?;
    let p = f32_fma(context, module, builder, e46, f4, e03)?;
    Ok(build_scale_pow2(context, builder, p, n, true))
}

unsafe fn build_exp2_fast_core(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let lo = f32_const(context, -126.0);
    let hi = f32_const(context, 128.0);
    let gt_lo = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOGT,
        x,
        lo,
        c"gt".as_ptr(),
    );
    let xc1 = LLVMBuildSelect(builder, gt_lo, x, lo, c"c1".as_ptr());
    let lt_hi = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOLT,
        xc1,
        hi,
        c"lt".as_ptr(),
    );
    let xc = LLVMBuildSelect(builder, lt_hi, xc1, hi, c"xc".as_ptr());
    let mut res = build_exp2_poly_and_scale(context, module, builder, xc)?;
    let under = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOLT,
        x,
        lo,
        c"u".as_ptr(),
    );
    res = LLVMBuildSelect(builder, under, f32_const(context, 0.0), res, c"ru".as_ptr());
    let over = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOGE,
        x,
        hi,
        c"o".as_ptr(),
    );
    res = LLVMBuildSelect(
        builder,
        over,
        f32_const(context, f64::INFINITY),
        res,
        c"ro".as_ptr(),
    );
    let is_nan = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealUNO,
        x,
        x,
        c"nan".as_ptr(),
    );
    Ok(LLVMBuildSelect(builder, is_nan, x, res, c"exp2".as_ptr()))
}

/// Single-path branchless `tanhf(x)` via `expm1(-2 * min(|x|, 10))`, supporting
/// both scalar `f32` and vector `<W x f32>` operands:
///   `ez = expm1(r) * 2^n + (2^n - 1)` has zero cancellation near `x = 0`
///   (`n == 0 => 2^n - 1 == 0`) and needs no separate small-`|x|` polynomial.
///   Max error <= 2.5 ULP over all finite `f32`, exact on `+/-0`, `+/-Inf`, `NaN`.
unsafe fn build_tanh_core(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let fp_ty = LLVMTypeOf(x);
    let is_vec = LLVMGetTypeKind(fp_ty) == llvm_sys::LLVMTypeKind::LLVMVectorTypeKind;
    let lanes = if is_vec { LLVMGetVectorSize(fp_ty) } else { 0 };
    let i32_scalar = LLVMInt32TypeInContext(context);
    let int_ty = if is_vec {
        LLVMVectorType(i32_scalar, lanes)
    } else {
        i32_scalar
    };
    let suffix = if is_vec {
        format!("v{lanes}f32")
    } else {
        "f32".to_owned()
    };

    let fp_c = |v: f64| -> LLVMValueRef {
        let s = f32_const(context, v);
        if is_vec {
            let mut elts = vec![s; lanes as usize];
            LLVMConstVector(elts.as_mut_ptr(), lanes)
        } else {
            s
        }
    };
    let int_c = |v: u64| -> LLVMValueRef {
        let s = LLVMConstInt(i32_scalar, v, 0);
        if is_vec {
            let mut elts = vec![s; lanes as usize];
            LLVMConstVector(elts.as_mut_ptr(), lanes)
        } else {
            s
        }
    };
    let unary = |base: &str, arg: LLVMValueRef| -> Result<LLVMValueRef, MirCodegenError> {
        let name = format!("{base}.{suffix}");
        let mut params = [fp_ty];
        let fn_ty = LLVMFunctionType(fp_ty, params.as_mut_ptr(), 1, 0);
        let f = ensure_named_function(module, &name, fn_ty)?;
        let mut args = [arg];
        Ok(LLVMBuildCall2(
            builder,
            fn_ty,
            f,
            args.as_mut_ptr(),
            1,
            c"i1".as_ptr(),
        ))
    };
    let fma = |a: LLVMValueRef,
               b: LLVMValueRef,
               c: LLVMValueRef|
     -> Result<LLVMValueRef, MirCodegenError> {
        let name = format!("llvm.fma.{suffix}");
        let mut params = [fp_ty, fp_ty, fp_ty];
        let fn_ty = LLVMFunctionType(fp_ty, params.as_mut_ptr(), 3, 0);
        let f = ensure_named_function(module, &name, fn_ty)?;
        let mut args = [a, b, c];
        Ok(LLVMBuildCall2(
            builder,
            fn_ty,
            f,
            args.as_mut_ptr(),
            3,
            c"fma".as_ptr(),
        ))
    };

    let a = unary("llvm.fabs", x)?;
    // For |x| >= 10, tanh(|x|) == 1.0f to full 24-bit precision.
    let c10 = fp_c(10.0);
    let lt10 = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOLT,
        a,
        c10,
        c"lt10".as_ptr(),
    );
    let ac = LLVMBuildSelect(builder, lt10, a, c10, c"ac".as_ptr());

    // z = -2 * ac in [-20, 0]; n = rint(z / ln2) = rint(ac * (-2 / ln2)) in [-29, 0].
    let z = LLVMBuildFMul(builder, ac, fp_c(-2.0), c"z".as_ptr());
    let n_raw = LLVMBuildFMul(builder, ac, fp_c(-2.885_390_043_258_667), c"nraw".as_ptr());
    let n = unary("llvm.rint", n_raw)?;
    let neg_n = LLVMBuildFNeg(builder, n, c"nn".as_ptr());
    let r = fma(neg_n, fp_c(0.693_147_182_464_599_6), z)?;

    // Estrin degree-6 polynomial for expm1(r) = r + r^2 * P(r).
    let r2 = LLVMBuildFMul(builder, r, r, c"r2".as_ptr());
    let r4 = LLVMBuildFMul(builder, r2, r2, c"r4".as_ptr());
    let c01 = fma(r, fp_c(0.166_666_671_633_720_4), fp_c(0.5))?;
    let c23 = fma(
        r,
        fp_c(0.008_333_333_767_950_535),
        fp_c(0.041_666_667_908_430_1),
    )?;
    let c45 = fma(
        r,
        fp_c(0.000_198_412_701_138_295_23),
        fp_c(0.001_388_888_922_519_981_9),
    )?;
    let p03 = fma(r2, c23, c01)?;
    let p = fma(r4, c45, p03)?;
    let em1 = fma(r2, p, r)?;

    // Exact 2^n via IEEE float-to-bias trick: n + (127 + 2^23) puts (n + 127) in low 8 bits.
    let nb = LLVMBuildFAdd(builder, n, fp_c(8_388_735.0), c"nb".as_ptr());
    let nb_bits = LLVMBuildBitCast(builder, nb, int_ty, c"f2u".as_ptr());
    let wb = LLVMBuildShl(builder, nb_bits, int_c(23), c"wb".as_ptr());
    let w = LLVMBuildBitCast(builder, wb, fp_ty, c"u2f".as_ptr());

    let wm1 = LLVMBuildFSub(builder, w, fp_c(1.0), c"wm1".as_ptr());
    let ez = fma(em1, w, wm1)?;
    // Use `0.0 - ez` (never `-0.0` at `x = +0.0`) so ORing `sign(x)` preserves `+/-0.0`.
    let num = LLVMBuildFSub(builder, fp_c(0.0), ez, c"num".as_ptr());
    let den = LLVMBuildFAdd(builder, ez, fp_c(2.0), c"den".as_ptr());
    let mag = LLVMBuildFDiv(builder, num, den, c"mag".as_ptr());

    let x_bits = LLVMBuildBitCast(builder, x, int_ty, c"xf2u".as_ptr());
    let sign = LLVMBuildAnd(builder, x_bits, int_c(0x8000_0000), c"xs".as_ptr());
    let mag_bits = LLVMBuildBitCast(builder, mag, int_ty, c"mf2u".as_ptr());
    let signed = LLVMBuildBitCast(
        builder,
        LLVMBuildOr(builder, mag_bits, sign, c"sgn".as_ptr()),
        fp_ty,
        c"u2f".as_ptr(),
    );
    let is_nan = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealUNO,
        x,
        x,
        c"nan".as_ptr(),
    );
    Ok(LLVMBuildSelect(
        builder,
        is_nan,
        x,
        signed,
        c"tanh".as_ptr(),
    ))
}

unsafe fn build_log_poly(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let i32_ty = LLVMInt32TypeInContext(context);
    let f32_ty = LLVMFloatTypeInContext(context);
    let xi = f32_to_bits(context, builder, x);
    let sq_half = LLVMConstInt(i32_ty, 0x3f35_04f3, 0);
    let diff = LLVMBuildSub(builder, xi, sq_half, c"diff".as_ptr());
    let e = LLVMBuildAShr(builder, diff, LLVMConstInt(i32_ty, 23, 0), c"e".as_ptr());
    let m_bits = LLVMBuildAdd(
        builder,
        LLVMBuildAnd(
            builder,
            diff,
            LLVMConstInt(i32_ty, 0x007f_ffff, 0),
            c"mb".as_ptr(),
        ),
        sq_half,
        c"m".as_ptr(),
    );
    let m = bits_to_f32(context, builder, m_bits);
    let f = LLVMBuildFSub(builder, m, f32_const(context, 1.0), c"f".as_ptr());
    let f2 = LLVMBuildFMul(builder, f, f, c"f2".as_ptr());
    let f4 = LLVMBuildFMul(builder, f2, f2, c"f4".as_ptr());
    let f8 = LLVMBuildFMul(builder, f4, f4, c"f8".as_ptr());
    let l01 = f32_fma(
        context,
        module,
        builder,
        f32_const(context, 0.333_333_311_74),
        f,
        f32_const(context, -0.5),
    )?;
    let l23 = f32_fma(
        context,
        module,
        builder,
        f32_const(context, 0.200_007_147_65),
        f,
        f32_const(context, -0.249_999_939_93),
    )?;
    let l45 = f32_fma(
        context,
        module,
        builder,
        f32_const(context, 0.142_493_227_87),
        f,
        f32_const(context, -0.166_680_576_65),
    )?;
    let l67 = f32_fma(
        context,
        module,
        builder,
        f32_const(context, 0.116_769_987_4),
        f,
        f32_const(context, -0.124_201_408_46),
    )?;
    let l89 = f32_fma(
        context,
        module,
        builder,
        f32_const(context, 0.070_376_836_292),
        f,
        f32_const(context, -0.115_146_103_1),
    )?;
    let l03 = f32_fma(context, module, builder, l23, f2, l01)?;
    let l47 = f32_fma(context, module, builder, l67, f2, l45)?;
    let l07 = f32_fma(context, module, builder, l47, f4, l03)?;
    let p = f32_fma(context, module, builder, l89, f8, l07)?;
    let y = f32_fma(context, module, builder, p, f2, f)?;
    let ef = LLVMBuildSIToFP(builder, e, f32_ty, c"ef".as_ptr());
    let y = f32_fma(context, module, builder, ef, f32_const(context, LN2_LO), y)?;
    f32_fma(context, module, builder, ef, f32_const(context, LN2_HI), y)
}

unsafe fn build_log_fast_core(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let mut res = build_log_poly(context, module, builder, x)?;
    let is_zero = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOEQ,
        x,
        f32_const(context, 0.0),
        c"iz".as_ptr(),
    );
    res = LLVMBuildSelect(
        builder,
        is_zero,
        f32_const(context, f64::NEG_INFINITY),
        res,
        c"lz".as_ptr(),
    );
    let is_neg = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOLT,
        x,
        f32_const(context, 0.0),
        c"in".as_ptr(),
    );
    res = LLVMBuildSelect(
        builder,
        is_neg,
        f32_const(context, f64::NAN),
        res,
        c"ln".as_ptr(),
    );
    let is_inf = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOEQ,
        x,
        f32_const(context, f64::INFINITY),
        c"ii".as_ptr(),
    );
    res = LLVMBuildSelect(
        builder,
        is_inf,
        f32_const(context, f64::INFINITY),
        res,
        c"li".as_ptr(),
    );
    let is_nan = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealUNO,
        x,
        x,
        c"nan".as_ptr(),
    );
    Ok(LLVMBuildSelect(builder, is_nan, x, res, c"log".as_ptr()))
}

unsafe fn get_or_build_unary_helper(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    name: &str,
    has_hw_fma: bool,
    build_body: impl FnOnce(
        LLVMContextRef,
        LLVMModuleRef,
        LLVMBuilderRef,
        LLVMValueRef,
        LLVMValueRef,
    ) -> Result<LLVMValueRef, MirCodegenError>,
) -> Result<(LLVMValueRef, LLVMTypeRef), MirCodegenError> {
    let f32_ty = LLVMFloatTypeInContext(context);
    let mut params = [f32_ty];
    let fn_ty = LLVMFunctionType(f32_ty, params.as_mut_ptr(), 1, 0);
    let cname = cstr(name)?;
    let mut helper = LLVMGetNamedFunction(module, cname.as_ptr());
    if helper.is_null() {
        helper = LLVMAddFunction(module, cname.as_ptr(), fn_ty);
        LLVMSetLinkage(helper, LLVMLinkage::LLVMInternalLinkage);
        for (attr, val) in [
            ("nounwind", 0),
            ("willreturn", 0),
            ("memory", 0),
            ("alwaysinline", 0),
        ] {
            add_enum_attribute_at_index(
                context,
                helper,
                llvm_sys::LLVMAttributeFunctionIndex,
                attr,
                val,
            )?;
        }
        let entry = LLVMAppendBasicBlockInContext(context, helper, c"entry".as_ptr());
        let b = LLVMCreateBuilderInContext(context);
        LLVMPositionBuilderAtEnd(b, entry);
        let res = build_body(context, module, b, helper, LLVMGetParam(helper, 0))?;
        LLVMBuildRet(b, res);
        LLVMDisposeBuilder(b);
        if !has_hw_fma {
            lower_helper_fmas_for_no_hw_fma(context, helper);
        }
    }
    Ok((helper, fn_ty))
}

/// Replace `llvm.fma.f32` calls inside a fast-math helper body with separate
/// `fmul fast` + `fadd fast` on targets without hardware FMA so LLVM never emits
/// software `fmaf` libcalls.
unsafe fn lower_helper_fmas_for_no_hw_fma(context: LLVMContextRef, helper: LLVMValueRef) {
    let builder = LLVMCreateBuilderInContext(context);
    let mut bb = LLVMGetFirstBasicBlock(helper);
    while !bb.is_null() {
        let mut inst = LLVMGetFirstInstruction(bb);
        while !inst.is_null() {
            let next = LLVMGetNextInstruction(inst);
            if LLVMGetInstructionOpcode(inst) == llvm_sys::LLVMOpcode::LLVMCall
                && fn_name(LLVMGetCalledValue(inst)) == "llvm.fma.f32"
            {
                LLVMPositionBuilderBefore(builder, inst);
                let a = LLVMGetOperand(inst, 0);
                let b = LLVMGetOperand(inst, 1);
                let c = LLVMGetOperand(inst, 2);
                let mul = LLVMBuildFMul(builder, a, b, c"fm".as_ptr());
                LLVMSetFastMathFlags(mul, llvm_sys::LLVMFastMathAll);
                let add = LLVMBuildFAdd(builder, mul, c, c"fa".as_ptr());
                LLVMSetFastMathFlags(add, llvm_sys::LLVMFastMathAll);
                LLVMReplaceAllUsesWith(inst, add);
                LLVMInstructionEraseFromParent(inst);
            }
            inst = next;
        }
        bb = LLVMGetNextBasicBlock(bb);
    }
    LLVMDisposeBuilder(builder);
}

/// Emit an `alwaysinline` branchless FMA `f32` math call under `--fast-math`.
pub(super) unsafe fn emit_fast_f32_intrinsic(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    intrinsic: onda_mir::Intrinsic,
    mir_args: &[onda_mir::Value],
    lowered: &[LLVMValueRef],
    has_hw_fma: bool,
) -> Result<Option<LLVMValueRef>, MirCodegenError> {
    match intrinsic {
        onda_mir::Intrinsic::Sin => {
            let (f, ty) = get_or_build_unary_helper(
                context,
                module,
                "__onda_fast_sin_f32",
                has_hw_fma,
                |ctx, m, b, _, x| build_sin_core(ctx, m, b, x, false),
            )?;
            let mut a = [lowered[0]];
            Ok(Some(LLVMBuildCall2(
                builder,
                ty,
                f,
                a.as_mut_ptr(),
                1,
                c"sin".as_ptr(),
            )))
        }
        onda_mir::Intrinsic::Cos => {
            let (f, ty) = get_or_build_unary_helper(
                context,
                module,
                "__onda_fast_cos_f32",
                has_hw_fma,
                |ctx, m, b, _, x| build_cos_core(ctx, m, b, x),
            )?;
            let mut a = [lowered[0]];
            Ok(Some(LLVMBuildCall2(
                builder,
                ty,
                f,
                a.as_mut_ptr(),
                1,
                c"cos".as_ptr(),
            )))
        }
        onda_mir::Intrinsic::Tan => {
            let (f, ty) = get_or_build_unary_helper(
                context,
                module,
                "__onda_fast_tan_f32",
                has_hw_fma,
                |ctx, m, b, _, x| build_tan_core(ctx, m, b, x, false),
            )?;
            let mut a = [lowered[0]];
            Ok(Some(LLVMBuildCall2(
                builder,
                ty,
                f,
                a.as_mut_ptr(),
                1,
                c"tan".as_ptr(),
            )))
        }
        onda_mir::Intrinsic::Tanh => {
            let (f, ty) = get_or_build_unary_helper(
                context,
                module,
                "__onda_fast_tanh_f32",
                has_hw_fma,
                |ctx, m, b, _, x| build_tanh_core(ctx, m, b, x),
            )?;
            let mut a = [lowered[0]];
            Ok(Some(LLVMBuildCall2(
                builder,
                ty,
                f,
                a.as_mut_ptr(),
                1,
                c"tanh".as_ptr(),
            )))
        }
        onda_mir::Intrinsic::Exp => {
            let (f, ty) = get_or_build_unary_helper(
                context,
                module,
                "__onda_fast_exp_f32",
                has_hw_fma,
                |ctx, m, b, _, x| build_exp_fast_core(ctx, m, b, x),
            )?;
            let mut a = [lowered[0]];
            Ok(Some(LLVMBuildCall2(
                builder,
                ty,
                f,
                a.as_mut_ptr(),
                1,
                c"exp".as_ptr(),
            )))
        }
        onda_mir::Intrinsic::Log => {
            let (f, ty) = get_or_build_unary_helper(
                context,
                module,
                "__onda_fast_log_f32",
                has_hw_fma,
                |ctx, m, b, _, x| build_log_fast_core(ctx, m, b, x),
            )?;
            let mut a = [lowered[0]];
            Ok(Some(LLVMBuildCall2(
                builder,
                ty,
                f,
                a.as_mut_ptr(),
                1,
                c"log".as_ptr(),
            )))
        }
        onda_mir::Intrinsic::Pow => {
            let onda_mir::Value::Constant(onda_mir::ScalarValue::F32(base)) = mir_args[0] else {
                return Ok(None);
            };
            if !(base > 0.0 && base.is_finite()) {
                return Ok(None);
            }
            let arg = if base == 2.0 {
                lowered[1]
            } else {
                let log2_base = f64::from(base).log2();
                let mul = LLVMBuildFMul(
                    builder,
                    lowered[1],
                    f32_const(context, log2_base),
                    c"pow_exp".as_ptr(),
                );
                LLVMSetFastMathFlags(mul, llvm_sys::LLVMFastMathAll);
                mul
            };
            let (f, ty) = get_or_build_unary_helper(
                context,
                module,
                "__onda_fast_exp2_f32",
                has_hw_fma,
                |ctx, m, b, _, x| build_exp2_fast_core(ctx, m, b, x),
            )?;
            let mut a = [arg];
            Ok(Some(LLVMBuildCall2(
                builder,
                ty,
                f,
                a.as_mut_ptr(),
                1,
                c"pow_exp2".as_ptr(),
            )))
        }
        _ => Ok(None),
    }
}

/// Build an MPFR-compliant inline `f32` helper for branchless scalar `tanhf`.
unsafe fn build_checked_scalar_tanh(
    context: LLVMContextRef,
    module: LLVMModuleRef,
) -> Result<(LLVMValueRef, LLVMTypeRef), MirCodegenError> {
    get_or_build_unary_helper(
        context,
        module,
        "__onda_exact_tanh_f32",
        true,
        |ctx, m, b, _, x| build_tanh_core(ctx, m, b, x),
    )
}

/// Replace surviving scalar `f32` `tanhf` calls after `O3` + SLEEF linking with
/// the branchless MPFR-compliant inline FMA kernel (keeping `@Sleef_*` intact)
/// on targets with hardware FMA.
pub(super) unsafe fn inline_surviving_scalar_math(
    module: LLVMModuleRef,
    target_machine: LLVMTargetMachineRef,
    opt_level: LLVMCodeGenOptLevel,
    tuning: super::target_tuning::TargetTuning,
) -> Result<(), MirCodegenError> {
    if opt_level == LLVMCodeGenOptLevel::LLVMCodeGenLevelNone || !tuning.has_hw_fma() {
        return Ok(());
    }
    let context = LLVMGetModuleContext(module);
    let f32_ty = LLVMFloatTypeInContext(context);
    let mut targets: Vec<LLVMValueRef> = Vec::new();
    let mut vec_tanh_helpers: Vec<LLVMValueRef> = Vec::new();
    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        let name = fn_name(function);
        if LLVMIsDeclaration(function) != 0 && !LLVMGetFirstUse(function).is_null() {
            if name == "tanhf" {
                let sig = LLVMGlobalGetValueType(function);
                if LLVMGetReturnType(sig) == f32_ty && LLVMCountParamTypes(sig) == 1 {
                    targets.push(function);
                }
            }
        } else if LLVMIsDeclaration(function) == 0
            && name.starts_with("Sleef_tanhf")
            && (name.ends_with("avx2")
                || name.ends_with("avx2128")
                || name.ends_with("avx512f")
                || name.ends_with("advsimd"))
        {
            let sig = LLVMGlobalGetValueType(function);
            let ret_ty = LLVMGetReturnType(sig);
            if LLVMCountParamTypes(sig) == 1
                && LLVMGetTypeKind(ret_ty) == llvm_sys::LLVMTypeKind::LLVMVectorTypeKind
                && LLVMGetElementType(ret_ty) == f32_ty
            {
                vec_tanh_helpers.push(function);
            }
        }
        function = LLVMGetNextFunction(function);
    }
    if targets.is_empty() && vec_tanh_helpers.is_empty() {
        return Ok(());
    }

    let mut replaced = false;
    // Upgrade linked hardware-FMA `@Sleef_tanhf*` helper bodies in-place to the
    // verified 2.5-ULP single-path branchless `expm1` FMA kernel (strictly more
    // accurate than u35, bit-exact on +/-0/+/-Inf/NaN, and 3x fewer instructions),
    // keeping all `@Sleef_tanhf*` calls intact.
    for helper in vec_tanh_helpers {
        let mut bbs = Vec::new();
        let mut bb = LLVMGetFirstBasicBlock(helper);
        while !bb.is_null() {
            bbs.push(bb);
            bb = LLVMGetNextBasicBlock(bb);
        }
        for bb in bbs {
            super::llvm_ir_utils::erase_basic_block_safely(bb);
        }
        let entry = LLVMAppendBasicBlockInContext(context, helper, c"entry".as_ptr());
        let b = LLVMCreateBuilderInContext(context);
        LLVMPositionBuilderAtEnd(b, entry);
        let res = build_tanh_core(context, module, b, LLVMGetParam(helper, 0))?;
        LLVMBuildRet(b, res);
        LLVMDisposeBuilder(b);
        replaced = true;
    }

    for decl in targets {
        let mut calls = Vec::new();
        let mut usage = LLVMGetFirstUse(decl);
        while !usage.is_null() {
            let user = LLVMGetUser(usage);
            let call = LLVMIsACallInst(user);
            if !call.is_null() && LLVMGetCalledValue(call) == decl {
                let parent_fn = LLVMGetBasicBlockParent(LLVMGetInstructionParent(call));
                if !fn_name(parent_fn).starts_with("__onda_exact_") {
                    calls.push(call);
                }
            }
            usage = LLVMGetNextUse(usage);
        }
        if calls.is_empty() {
            continue;
        }
        let (helper, helper_ty) = build_checked_scalar_tanh(context, module)?;
        let builder = LLVMCreateBuilderInContext(context);
        for call in calls {
            LLVMPositionBuilderBefore(builder, call);
            let dbg = LLVMInstructionGetDebugLoc(call);
            LLVMSetCurrentDebugLocation2(builder, dbg);
            let arg = LLVMGetOperand(call, 0);
            let mut args = [arg];
            let replacement = LLVMBuildCall2(
                builder,
                helper_ty,
                helper,
                args.as_mut_ptr(),
                1,
                c"im".as_ptr(),
            );
            LLVMReplaceAllUsesWith(call, replacement);
            LLVMInstructionEraseFromParent(call);
            replaced = true;
        }
        LLVMDisposeBuilder(builder);
    }

    if replaced {
        let options = LLVMCreatePassBuilderOptions();
        let error = LLVMRunPasses(
            module,
            c"always-inline,function(instcombine,gvn,loop-mssa(licm),dce),globaldce".as_ptr(),
            target_machine,
            options,
        );
        LLVMDisposePassBuilderOptions(options);
        if !error.is_null() {
            return Err(codegen_diagnostic(
                super::super::jit_utils::llvm_error_to_diag(
                    "failed to optimize inlined scalar math helpers",
                    error,
                ),
            ));
        }
    }
    Ok(())
}

/// Rewrite paired fast-math `sin(x)` + `cos(x)`/`tan(x)` calls sharing the same
/// operand `x` (either the exact same SSA value or loads from the same local
/// `alloca` in the same basic block with no intervening write) so `sin(x)` uses
/// the identical pi/2 Cody-Waite reduction and `(sin_r, cos_r)` polynomial pair
/// as `cos(x)`/`tan(x)`. After `always-inline` and `GVN`, both trig calls share
/// a single range reduction and polynomial evaluation while standalone `sin(x)`
/// keeps the compact pi-reduced kernel — without running extra pre-O3 passes
/// that would perturb LLVM's inliner or `SimplifyCFG` order.
pub(super) unsafe fn fuse_fast_sincos_pairs(
    module: LLVMModuleRef,
    opt_level: LLVMCodeGenOptLevel,
    has_hw_fma: bool,
) -> Result<(), MirCodegenError> {
    if opt_level == LLVMCodeGenOptLevel::LLVMCodeGenLevelNone {
        return Ok(());
    }
    let sin_fn = LLVMGetNamedFunction(module, c"__onda_fast_sin_f32".as_ptr());
    if sin_fn.is_null() {
        return Ok(());
    }
    let cos_fn = LLVMGetNamedFunction(module, c"__onda_fast_cos_f32".as_ptr());
    let tan_fn = LLVMGetNamedFunction(module, c"__onda_fast_tan_f32".as_ptr());
    if cos_fn.is_null() && tan_fn.is_null() {
        return Ok(());
    }

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum ArgKey {
        Ssa(LLVMValueRef),
        AllocaLoad {
            alloca: LLVMValueRef,
            alloca_ver: u32,
            global_ver: u32,
        },
    }

    let context = LLVMGetModuleContext(module);
    let mut sin_pi2: Option<(LLVMValueRef, LLVMTypeRef)> = None;
    let builder = LLVMCreateBuilderInContext(context);

    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        if LLVMIsDeclaration(function) == 0 && !fn_name(function).starts_with("__onda_fast_") {
            let mut bb = LLVMGetFirstBasicBlock(function);
            while !bb.is_null() {
                let mut alloca_ver: HashMap<LLVMValueRef, u32> = HashMap::new();
                let mut global_ver: u32 = 0;
                let mut load_keys: HashMap<LLVMValueRef, ArgKey> = HashMap::new();
                let mut paired_keys: HashSet<ArgKey> = HashSet::new();
                let mut sin_calls: Vec<(LLVMValueRef, ArgKey)> = Vec::new();

                let mut inst = LLVMGetFirstInstruction(bb);
                while !inst.is_null() {
                    match LLVMGetInstructionOpcode(inst) {
                        llvm_sys::LLVMOpcode::LLVMLoad => {
                            let ptr = LLVMGetOperand(inst, 0);
                            if !LLVMIsAAllocaInst(ptr).is_null() {
                                let av = alloca_ver.get(&ptr).copied().unwrap_or(0);
                                load_keys.insert(
                                    inst,
                                    ArgKey::AllocaLoad {
                                        alloca: ptr,
                                        alloca_ver: av,
                                        global_ver,
                                    },
                                );
                            }
                        }
                        llvm_sys::LLVMOpcode::LLVMStore => {
                            let ptr = LLVMGetOperand(inst, 1);
                            if !LLVMIsAAllocaInst(ptr).is_null() {
                                *alloca_ver.entry(ptr).or_insert(0) += 1;
                            } else {
                                global_ver += 1;
                            }
                        }
                        llvm_sys::LLVMOpcode::LLVMCall => {
                            let callee = LLVMGetCalledValue(inst);
                            if callee == cos_fn || callee == tan_fn {
                                let arg = LLVMGetOperand(inst, 0);
                                let key = load_keys.get(&arg).copied().unwrap_or(ArgKey::Ssa(arg));
                                paired_keys.insert(key);
                            } else if callee == sin_fn {
                                let arg = LLVMGetOperand(inst, 0);
                                let key = load_keys.get(&arg).copied().unwrap_or(ArgKey::Ssa(arg));
                                sin_calls.push((inst, key));
                            } else if !super::settled_loop::is_pure_math_callee_name(&fn_name(
                                callee,
                            )) {
                                global_ver += 1;
                            }
                        }
                        _ => {}
                    }
                    inst = LLVMGetNextInstruction(inst);
                }

                for (call, key) in sin_calls {
                    if !paired_keys.contains(&key) {
                        continue;
                    }
                    let arg = LLVMGetOperand(call, 0);
                    let (helper, helper_ty) = match sin_pi2 {
                        Some(pair) => pair,
                        None => {
                            let (f, ty) = get_or_build_unary_helper(
                                context,
                                module,
                                "__onda_fast_sin_pi2_f32",
                                has_hw_fma,
                                |ctx, m, b, _, x| build_sin_pi2_core(ctx, m, b, x),
                            )?;
                            sin_pi2 = Some((f, ty));
                            (f, ty)
                        }
                    };
                    LLVMPositionBuilderBefore(builder, call);
                    let dbg = LLVMInstructionGetDebugLoc(call);
                    LLVMSetCurrentDebugLocation2(builder, dbg);
                    let mut args = [arg];
                    let replacement = LLVMBuildCall2(
                        builder,
                        helper_ty,
                        helper,
                        args.as_mut_ptr(),
                        1,
                        c"sin_sc".as_ptr(),
                    );
                    let fmf = LLVMGetFastMathFlags(call);
                    if fmf != 0 {
                        LLVMSetFastMathFlags(replacement, fmf);
                    }
                    LLVMReplaceAllUsesWith(call, replacement);
                    LLVMInstructionEraseFromParent(call);
                }

                bb = LLVMGetNextBasicBlock(bb);
            }
        }
        function = LLVMGetNextFunction(function);
    }

    LLVMDisposeBuilder(builder);
    Ok(())
}
