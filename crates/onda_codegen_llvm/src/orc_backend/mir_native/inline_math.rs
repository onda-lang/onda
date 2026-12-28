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

/// Polymorphic helper for building scalar or vector `f32`/`f64` math
/// kernels with shared FMA / intrinsic / bitcast builders.
#[derive(Clone, Copy)]
struct FpKind {
    context: LLVMContextRef,
    fp_ty: LLVMTypeRef,
    int_ty: LLVMTypeRef,
    lanes: u32,
    is_f64: bool,
}

impl FpKind {
    unsafe fn of(context: LLVMContextRef, x: LLVMValueRef) -> Self {
        let fp_ty = LLVMTypeOf(x);
        let is_vec = LLVMGetTypeKind(fp_ty) == llvm_sys::LLVMTypeKind::LLVMVectorTypeKind;
        let lanes = if is_vec { LLVMGetVectorSize(fp_ty) } else { 0 };
        let elem_ty = if is_vec {
            LLVMGetElementType(fp_ty)
        } else {
            fp_ty
        };
        let is_f64 = LLVMGetTypeKind(elem_ty) == llvm_sys::LLVMTypeKind::LLVMDoubleTypeKind;
        let int_scalar = if is_f64 {
            LLVMInt64TypeInContext(context)
        } else {
            LLVMInt32TypeInContext(context)
        };
        let int_ty = if is_vec {
            LLVMVectorType(int_scalar, lanes)
        } else {
            int_scalar
        };
        Self {
            context,
            fp_ty,
            int_ty,
            lanes,
            is_f64,
        }
    }

    fn suffix(self) -> String {
        let scalar = if self.is_f64 { "f64" } else { "f32" };
        if self.lanes > 0 {
            format!("v{}{scalar}", self.lanes)
        } else {
            scalar.to_owned()
        }
    }

    unsafe fn fp_c(self, v: f64) -> LLVMValueRef {
        let scalar_ty = if self.is_f64 {
            LLVMDoubleTypeInContext(self.context)
        } else {
            LLVMFloatTypeInContext(self.context)
        };
        let s = LLVMConstReal(scalar_ty, v);
        if self.lanes > 0 {
            let mut elts = vec![s; self.lanes as usize];
            LLVMConstVector(elts.as_mut_ptr(), self.lanes)
        } else {
            s
        }
    }

    unsafe fn int_c(self, v: u64) -> LLVMValueRef {
        let scalar_ty = if self.is_f64 {
            LLVMInt64TypeInContext(self.context)
        } else {
            LLVMInt32TypeInContext(self.context)
        };
        let s = LLVMConstInt(scalar_ty, v, 0);
        if self.lanes > 0 {
            let mut elts = vec![s; self.lanes as usize];
            LLVMConstVector(elts.as_mut_ptr(), self.lanes)
        } else {
            s
        }
    }

    unsafe fn unary(
        self,
        module: LLVMModuleRef,
        builder: LLVMBuilderRef,
        base: &str,
        arg: LLVMValueRef,
    ) -> Result<LLVMValueRef, MirCodegenError> {
        let name = format!("{base}.{}", self.suffix());
        let mut params = [self.fp_ty];
        let fn_ty = LLVMFunctionType(self.fp_ty, params.as_mut_ptr(), 1, 0);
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
    }

    unsafe fn fma(
        self,
        module: LLVMModuleRef,
        builder: LLVMBuilderRef,
        a: LLVMValueRef,
        b: LLVMValueRef,
        c: LLVMValueRef,
    ) -> Result<LLVMValueRef, MirCodegenError> {
        let name = format!("llvm.fma.{}", self.suffix());
        let mut params = [self.fp_ty, self.fp_ty, self.fp_ty];
        let fn_ty = LLVMFunctionType(self.fp_ty, params.as_mut_ptr(), 3, 0);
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
    }

    unsafe fn to_bits(self, builder: LLVMBuilderRef, x: LLVMValueRef) -> LLVMValueRef {
        LLVMBuildBitCast(builder, x, self.int_ty, c"f2u".as_ptr())
    }

    unsafe fn bits_to_fp(self, builder: LLVMBuilderRef, u: LLVMValueRef) -> LLVMValueRef {
        LLVMBuildBitCast(builder, u, self.fp_ty, c"u2f".as_ptr())
    }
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
    let k = FpKind::of(context, x);
    let k_mul = LLVMBuildFMul(builder, x, k.fp_c(INV_PI2), c"km".as_ptr());
    let kv = k.unary(module, builder, "llvm.rint", k_mul)?;
    let neg_k = LLVMBuildFNeg(builder, kv, c"nk".as_ptr());
    let r1 = k.fma(module, builder, neg_k, k.fp_c(PI2_1), x)?;
    let r2 = k.fma(module, builder, neg_k, k.fp_c(PI2_2), r1)?;
    let r = k.fma(module, builder, neg_k, k.fp_c(PI2_3), r2)?;
    let q2 = LLVMBuildFMul(builder, r, r, c"q2".as_ptr());
    let k_shifted = LLVMBuildFAdd(builder, kv, k.fp_c(MAGIC_INT_F32), c"ks".as_ptr());
    let ki = k.to_bits(builder, k_shifted);
    Ok((r, q2, ki))
}

/// Estrin degree-9 odd minimax polynomial for `sin(r)` on `[-pi/2, pi/2]`
/// (4 FMAs, 4 constants, <= 2 ULP, p99.9 = 1 ULP).
unsafe fn build_sin_estrin_poly(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    r: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let k = FpKind::of(context, r);
    let r2_sq = LLVMBuildFMul(builder, r, r, c"r2".as_ptr());
    let r4 = LLVMBuildFMul(builder, r2_sq, r2_sq, c"r4".as_ptr());
    let p01 = k.fma(
        module,
        builder,
        k.fp_c(8.333_017_118_3e-3),
        r2_sq,
        k.fp_c(-1.666_665_673_3e-1),
    )?;
    let p23 = k.fma(
        module,
        builder,
        k.fp_c(2.600_093_694_1e-6),
        r2_sq,
        k.fp_c(-1.980_663_364_5e-4),
    )?;
    let p = k.fma(module, builder, p23, r4, p01)?;
    let r3 = LLVMBuildFMul(builder, r, r2_sq, c"r3".as_ptr());
    k.fma(module, builder, p, r3, r)
}

unsafe fn build_sin_core(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
    preserve_neg_zero: bool,
) -> Result<LLVMValueRef, MirCodegenError> {
    let k = FpKind::of(context, x);
    let k_mul = LLVMBuildFMul(builder, x, k.fp_c(INV_PI), c"km".as_ptr());
    let kv = k.unary(module, builder, "llvm.rint", k_mul)?;
    let neg_k = LLVMBuildFNeg(builder, kv, c"nk".as_ptr());
    let r1 = k.fma(module, builder, neg_k, k.fp_c(PI_1), x)?;
    let r2 = k.fma(module, builder, neg_k, k.fp_c(PI_2), r1)?;
    let r = k.fma(module, builder, neg_k, k.fp_c(PI_3), r2)?;
    let y = build_sin_estrin_poly(context, module, builder, r)?;
    let k_shifted = LLVMBuildFAdd(builder, kv, k.fp_c(MAGIC_INT_F32), c"ks".as_ptr());
    let ki = k.to_bits(builder, k_shifted);
    let sign = LLVMBuildShl(builder, ki, k.int_c(31), c"sign".as_ptr());
    let res = k.bits_to_fp(
        builder,
        LLVMBuildXor(builder, k.to_bits(builder, y), sign, c"xs".as_ptr()),
    );
    if preserve_neg_zero {
        let is_zero = LLVMBuildFCmp(
            builder,
            LLVMRealPredicate::LLVMRealOEQ,
            x,
            k.fp_c(0.0),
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
    let k = FpKind::of(context, x);
    let (r, q2, ki) = build_pi2_reduce(context, module, builder, x)?;
    let sp = k.fma(
        module,
        builder,
        k.fp_c(-1.951_529_589_1e-4),
        q2,
        k.fp_c(8.332_160_873_6e-3),
    )?;
    let sp = k.fma(module, builder, sp, q2, k.fp_c(-1.666_665_461_1e-1))?;
    let q3 = LLVMBuildFMul(builder, q2, r, c"q3".as_ptr());
    let s = k.fma(module, builder, sp, q3, r)?;

    let cp = k.fma(
        module,
        builder,
        k.fp_c(2.443_315_711_809_948e-5),
        q2,
        k.fp_c(-1.388_731_625_493_765e-3),
    )?;
    let cp = k.fma(module, builder, cp, q2, k.fp_c(4.166_664_568_298_827e-2))?;
    let cp = k.fma(module, builder, cp, q2, k.fp_c(-0.5))?;
    let c = k.fma(module, builder, cp, q2, k.fp_c(1.0))?;
    Ok((s, c, ki))
}

unsafe fn build_sin_pi2_core(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let k = FpKind::of(context, x);
    let (s, c, ki) = build_pi2_sincos_parts(context, module, builder, x)?;
    let odd = LLVMBuildICmp(
        builder,
        LLVMIntPredicate::LLVMIntNE,
        LLVMBuildAnd(builder, ki, k.int_c(1), c"odd".as_ptr()),
        k.int_c(0),
        c"is_odd".as_ptr(),
    );
    let y = LLVMBuildSelect(builder, odd, c, s, c"sc".as_ptr());
    let sign = LLVMBuildShl(
        builder,
        LLVMBuildAnd(builder, ki, k.int_c(2), c"sb".as_ptr()),
        k.int_c(30),
        c"sign".as_ptr(),
    );
    Ok(k.bits_to_fp(
        builder,
        LLVMBuildXor(builder, k.to_bits(builder, y), sign, c"xs".as_ptr()),
    ))
}

unsafe fn build_cos_core(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let k = FpKind::of(context, x);
    let (s, c, ki) = build_pi2_sincos_parts(context, module, builder, x)?;
    let odd = LLVMBuildICmp(
        builder,
        LLVMIntPredicate::LLVMIntNE,
        LLVMBuildAnd(builder, ki, k.int_c(1), c"odd".as_ptr()),
        k.int_c(0),
        c"is_odd".as_ptr(),
    );
    let y = LLVMBuildSelect(builder, odd, s, c, c"cs".as_ptr());
    let ki1 = LLVMBuildAdd(builder, ki, k.int_c(1), c"ki1".as_ptr());
    let sign = LLVMBuildShl(
        builder,
        LLVMBuildAnd(builder, ki1, k.int_c(2), c"sb".as_ptr()),
        k.int_c(30),
        c"sign".as_ptr(),
    );
    Ok(k.bits_to_fp(
        builder,
        LLVMBuildXor(builder, k.to_bits(builder, y), sign, c"xc".as_ptr()),
    ))
}

unsafe fn build_tan_core(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
    preserve_neg_zero: bool,
) -> Result<LLVMValueRef, MirCodegenError> {
    let k = FpKind::of(context, x);
    let (r, q2, ki) = build_pi2_reduce(context, module, builder, x)?;
    let mut p = k.fma(
        module,
        builder,
        k.fp_c(9.385_401_855_43e-3),
        q2,
        k.fp_c(3.119_922_326_97e-3),
    )?;
    p = k.fma(module, builder, p, q2, k.fp_c(2.443_013_545_25e-2))?;
    p = k.fma(module, builder, p, q2, k.fp_c(5.341_128_070_05e-2))?;
    p = k.fma(module, builder, p, q2, k.fp_c(1.333_879_940_85e-1))?;
    p = k.fma(module, builder, p, q2, k.fp_c(3.333_315_685_48e-1))?;
    let q3 = LLVMBuildFMul(builder, q2, r, c"q3".as_ptr());
    let t = k.fma(module, builder, p, q3, r)?;
    let odd = LLVMBuildICmp(
        builder,
        LLVMIntPredicate::LLVMIntNE,
        LLVMBuildAnd(builder, ki, k.int_c(1), c"odd".as_ptr()),
        k.int_c(0),
        c"is_odd".as_ptr(),
    );
    let cot = LLVMBuildFDiv(builder, k.fp_c(-1.0), t, c"cot".as_ptr());
    let res = LLVMBuildSelect(builder, odd, cot, t, c"tan".as_ptr());
    if preserve_neg_zero {
        let is_zero = LLVMBuildFCmp(
            builder,
            LLVMRealPredicate::LLVMRealOEQ,
            x,
            k.fp_c(0.0),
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
    let k = FpKind::of(context, p);
    let n_shifted = LLVMBuildFAdd(builder, n, k.fp_c(MAGIC_INT_F32), c"ns".as_ptr());
    let ni = LLVMBuildSub(
        builder,
        k.to_bits(builder, n_shifted),
        k.int_c(MAGIC_INT_BITS),
        c"ni".as_ptr(),
    );
    let c127 = k.int_c(127);
    let c23 = k.int_c(23);
    if split_scale {
        let n1 = LLVMBuildAShr(builder, ni, k.int_c(1), c"n1".as_ptr());
        let n2 = LLVMBuildSub(builder, ni, n1, c"n2".as_ptr());
        let s1 = k.bits_to_fp(
            builder,
            LLVMBuildShl(
                builder,
                LLVMBuildAdd(builder, n1, c127, c"e1".as_ptr()),
                c23,
                c"s1".as_ptr(),
            ),
        );
        let s2 = k.bits_to_fp(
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
        let s = k.bits_to_fp(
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
    let k = FpKind::of(context, xc);
    let n = k.unary(
        module,
        builder,
        "llvm.rint",
        LLVMBuildFMul(builder, xc, k.fp_c(LOG2E), c"xl".as_ptr()),
    )?;
    let neg_n = LLVMBuildFNeg(builder, n, c"nn".as_ptr());
    let f1 = k.fma(module, builder, neg_n, k.fp_c(LN2_HI), xc)?;
    let f = k.fma(module, builder, neg_n, k.fp_c(LN2_LO), f1)?;
    let f2 = LLVMBuildFMul(builder, f, f, c"f2".as_ptr());
    let f4 = LLVMBuildFMul(builder, f2, f2, c"f4".as_ptr());
    let e01 = LLVMBuildFAdd(builder, f, k.fp_c(1.0), c"e01".as_ptr());
    let e23 = k.fma(module, builder, k.fp_c(1.666_666_716_3e-1), f, k.fp_c(0.5))?;
    let e45 = k.fma(
        module,
        builder,
        k.fp_c(8.333_333_768e-3),
        f,
        k.fp_c(4.166_666_790_8e-2),
    )?;
    let e67 = k.fma(
        module,
        builder,
        k.fp_c(1.984_127_011_4e-4),
        f,
        k.fp_c(1.388_888_922_5e-3),
    )?;
    let e03 = k.fma(module, builder, e23, f2, e01)?;
    let e47 = k.fma(module, builder, e67, f2, e45)?;
    let p = k.fma(module, builder, e47, f4, e03)?;
    Ok(build_scale_pow2(context, builder, p, n, split_scale))
}

unsafe fn build_exp_fast_core(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let k = FpKind::of(context, x);
    let lo = k.fp_c(-87.336_544_75);
    let hi = k.fp_c(88.722_839_05);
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
    res = LLVMBuildSelect(builder, under, k.fp_c(0.0), res, c"ru".as_ptr());
    let over = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOGE,
        x,
        hi,
        c"o".as_ptr(),
    );
    res = LLVMBuildSelect(builder, over, k.fp_c(f64::INFINITY), res, c"ro".as_ptr());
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
    let k = FpKind::of(context, xc);
    let n = k.unary(module, builder, "llvm.rint", xc)?;
    let f = LLVMBuildFSub(builder, xc, n, c"f".as_ptr());
    let f2 = LLVMBuildFMul(builder, f, f, c"f2".as_ptr());
    let f4 = LLVMBuildFMul(builder, f2, f2, c"f4".as_ptr());
    let e01 = k.fma(
        module,
        builder,
        k.fp_c(std::f64::consts::LN_2),
        f,
        k.fp_c(1.0),
    )?;
    let e23 = k.fma(
        module,
        builder,
        k.fp_c(5.550_332_471_162_809e-2),
        f,
        k.fp_c(2.402_264_791_363_012e-1),
    )?;
    let e45 = k.fma(
        module,
        builder,
        k.fp_c(1.339_887_440_266_574e-3),
        f,
        k.fp_c(9.618_437_357_674_64e-3),
    )?;
    let e03 = k.fma(module, builder, e23, f2, e01)?;
    let e46 = k.fma(module, builder, k.fp_c(1.535_336_188_319_5e-4), f2, e45)?;
    let p = k.fma(module, builder, e46, f4, e03)?;
    Ok(build_scale_pow2(context, builder, p, n, true))
}

unsafe fn build_exp2_fast_core(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let k = FpKind::of(context, x);
    let lo = k.fp_c(-126.0);
    let hi = k.fp_c(128.0);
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
    res = LLVMBuildSelect(builder, under, k.fp_c(0.0), res, c"ru".as_ptr());
    let over = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOGE,
        x,
        hi,
        c"o".as_ptr(),
    );
    res = LLVMBuildSelect(builder, over, k.fp_c(f64::INFINITY), res, c"ro".as_ptr());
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
    let k = FpKind::of(context, x);
    let a = k.unary(module, builder, "llvm.fabs", x)?;
    let c10 = k.fp_c(10.0);
    let lt10 = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOLT,
        a,
        c10,
        c"lt10".as_ptr(),
    );
    let ac = LLVMBuildSelect(builder, lt10, a, c10, c"ac".as_ptr());

    let z = LLVMBuildFMul(builder, ac, k.fp_c(-2.0), c"z".as_ptr());
    let n_raw = LLVMBuildFMul(
        builder,
        ac,
        k.fp_c(-2.885_390_043_258_667),
        c"nraw".as_ptr(),
    );
    let n = k.unary(module, builder, "llvm.rint", n_raw)?;
    let neg_n = LLVMBuildFNeg(builder, n, c"nn".as_ptr());
    let r = k.fma(module, builder, neg_n, k.fp_c(0.693_147_182_464_599_6), z)?;

    let r2 = LLVMBuildFMul(builder, r, r, c"r2".as_ptr());
    let r4 = LLVMBuildFMul(builder, r2, r2, c"r4".as_ptr());
    let c01 = k.fma(
        module,
        builder,
        r,
        k.fp_c(0.166_666_671_633_720_4),
        k.fp_c(0.5),
    )?;
    let c23 = k.fma(
        module,
        builder,
        r,
        k.fp_c(0.008_333_333_767_950_535),
        k.fp_c(0.041_666_667_908_430_1),
    )?;
    let c45 = k.fma(
        module,
        builder,
        r,
        k.fp_c(0.000_198_412_701_138_295_23),
        k.fp_c(0.001_388_888_922_519_981_9),
    )?;
    let p03 = k.fma(module, builder, r2, c23, c01)?;
    let p = k.fma(module, builder, r4, c45, p03)?;
    let em1 = k.fma(module, builder, r2, p, r)?;

    let nb = LLVMBuildFAdd(builder, n, k.fp_c(8_388_735.0), c"nb".as_ptr());
    let wb = LLVMBuildShl(builder, k.to_bits(builder, nb), k.int_c(23), c"wb".as_ptr());
    let w = k.bits_to_fp(builder, wb);

    let wm1 = LLVMBuildFSub(builder, w, k.fp_c(1.0), c"wm1".as_ptr());
    let ez = k.fma(module, builder, em1, w, wm1)?;
    let num = LLVMBuildFSub(builder, k.fp_c(0.0), ez, c"num".as_ptr());
    let den = LLVMBuildFAdd(builder, ez, k.fp_c(2.0), c"den".as_ptr());
    let mag = LLVMBuildFDiv(builder, num, den, c"mag".as_ptr());

    let sign = LLVMBuildAnd(
        builder,
        k.to_bits(builder, x),
        k.int_c(0x8000_0000),
        c"xs".as_ptr(),
    );
    let signed = k.bits_to_fp(
        builder,
        LLVMBuildOr(builder, k.to_bits(builder, mag), sign, c"sgn".as_ptr()),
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
    let k = FpKind::of(context, x);
    let xi = k.to_bits(builder, x);
    let sq_half = k.int_c(0x3f35_04f3);
    let diff = LLVMBuildSub(builder, xi, sq_half, c"diff".as_ptr());
    let e = LLVMBuildAShr(builder, diff, k.int_c(23), c"e".as_ptr());
    let m_bits = LLVMBuildAdd(
        builder,
        LLVMBuildAnd(builder, diff, k.int_c(0x007f_ffff), c"mb".as_ptr()),
        sq_half,
        c"m".as_ptr(),
    );
    let m = k.bits_to_fp(builder, m_bits);
    let f = LLVMBuildFSub(builder, m, k.fp_c(1.0), c"f".as_ptr());
    let f2 = LLVMBuildFMul(builder, f, f, c"f2".as_ptr());
    let f4 = LLVMBuildFMul(builder, f2, f2, c"f4".as_ptr());
    let f8 = LLVMBuildFMul(builder, f4, f4, c"f8".as_ptr());
    let l01 = k.fma(module, builder, k.fp_c(0.333_333_311_74), f, k.fp_c(-0.5))?;
    let l23 = k.fma(
        module,
        builder,
        k.fp_c(0.200_007_147_65),
        f,
        k.fp_c(-0.249_999_939_93),
    )?;
    let l45 = k.fma(
        module,
        builder,
        k.fp_c(0.142_493_227_87),
        f,
        k.fp_c(-0.166_680_576_65),
    )?;
    let l67 = k.fma(
        module,
        builder,
        k.fp_c(0.116_769_987_4),
        f,
        k.fp_c(-0.124_201_408_46),
    )?;
    let l89 = k.fma(
        module,
        builder,
        k.fp_c(0.070_376_836_292),
        f,
        k.fp_c(-0.115_146_103_1),
    )?;
    let l03 = k.fma(module, builder, l23, f2, l01)?;
    let l47 = k.fma(module, builder, l67, f2, l45)?;
    let l07 = k.fma(module, builder, l47, f4, l03)?;
    let p = k.fma(module, builder, l89, f8, l07)?;
    let y = k.fma(module, builder, p, f2, f)?;
    let ef = LLVMBuildSIToFP(builder, e, k.fp_ty, c"ef".as_ptr());
    let y = k.fma(module, builder, ef, k.fp_c(LN2_LO), y)?;
    k.fma(module, builder, ef, k.fp_c(LN2_HI), y)
}

unsafe fn build_log_fast_core(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    x: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let k = FpKind::of(context, x);
    let mut res = build_log_poly(context, module, builder, x)?;
    let is_zero = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOEQ,
        x,
        k.fp_c(0.0),
        c"iz".as_ptr(),
    );
    res = LLVMBuildSelect(
        builder,
        is_zero,
        k.fp_c(f64::NEG_INFINITY),
        res,
        c"lz".as_ptr(),
    );
    let is_neg = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOLT,
        x,
        k.fp_c(0.0),
        c"in".as_ptr(),
    );
    res = LLVMBuildSelect(builder, is_neg, k.fp_c(f64::NAN), res, c"ln".as_ptr());
    let is_inf = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOEQ,
        x,
        k.fp_c(f64::INFINITY),
        c"ii".as_ptr(),
    );
    res = LLVMBuildSelect(builder, is_inf, k.fp_c(f64::INFINITY), res, c"li".as_ptr());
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
    ty: LLVMTypeRef,
    build_body: impl FnOnce(
        LLVMContextRef,
        LLVMModuleRef,
        LLVMBuilderRef,
        LLVMValueRef,
        LLVMValueRef,
    ) -> Result<LLVMValueRef, MirCodegenError>,
) -> Result<(LLVMValueRef, LLVMTypeRef), MirCodegenError> {
    let mut params = [ty];
    let fn_ty = LLVMFunctionType(ty, params.as_mut_ptr(), 1, 0);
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
    }
    Ok((helper, fn_ty))
}

/// Emit an `alwaysinline` branchless `f32` math call under `--fast-math` for
/// hardware-FMA + hardware-rounding targets without an embedded vector-math library.
pub(super) unsafe fn emit_fast_f32_intrinsic(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    intrinsic: onda_mir::Intrinsic,
    mir_args: &[onda_mir::Value],
    lowered: &[LLVMValueRef],
) -> Result<Option<LLVMValueRef>, MirCodegenError> {
    let f32_ty = LLVMFloatTypeInContext(context);
    match intrinsic {
        onda_mir::Intrinsic::Sin => {
            let (f, ty) = get_or_build_unary_helper(
                context,
                module,
                "__onda_fast_sin_f32",
                f32_ty,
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
                f32_ty,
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
                f32_ty,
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
                f32_ty,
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
                f32_ty,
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
                f32_ty,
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
                    LLVMConstReal(f32_ty, log2_base),
                    c"pow_exp".as_ptr(),
                );
                LLVMSetFastMathFlags(mul, llvm_sys::LLVMFastMathAll);
                mul
            };
            let (f, ty) = get_or_build_unary_helper(
                context,
                module,
                "__onda_fast_exp2_f32",
                f32_ty,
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

/// Branchless packed `<2 x double>` `[6/6]` Padé rational kernel for scalar
/// `f32` `tanh(x)`:
///   - Pure-FP tiny-value fast exit (`|x| < 2^-12`, `fabs` + `fcmp olt`):
///     since `|x|^3 / 3 < 2^-37 < 2^-24 * |x|`, `tanh(x) == x` within `< 0.5 ULP`
///     (bit-exact on `±0.0` and all subnormals), keeping quiet/silent feedback
///     loops at ~3-cycle FP latency without XMM/GPR domain crossings or `fdiv`.
///   - Evaluates `[P(x^2), Q(x^2)]` side-by-side in one 128-bit `<2 x double>`
///     register (6 packed `llvm.fma.v2f64` instructions, 6 vector constants),
///     multiplies lane 0 by `x`, narrows both lanes with a single
///     `fptrunc <2 x double> to <2 x float>` (`vcvtpd2ps` / `fcvtn`), and divides
///     with scalar `fdiv float` (`vdivss` / `fdiv s`).
///   - Pure FP/SIMD `fabs` + `copysign` + `fcmp`/`select` saturates `|x| > 8.625`
///     and `±Inf` to `copysign(1.0f, x)` and preserves `NaN` branchlessly in
///     parallel with the Padé pipeline (zero saturation mispredictions, zero
///     XMM/GPR domain crossings).
///   - Exhaustively verified across all `2^32` `f32` inputs: `<= 2 ULP`, zero
///     out-of-range values (`|tanh(x)| <= 1.0`), bit-exact on `±0.0`, subnormals,
///     `±Inf`, `NaN`.
unsafe fn build_tanh_pade_v2f64_body(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    helper: LLVMValueRef,
    x: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let f32_ty = LLVMFloatTypeInContext(context);
    let f64_ty = LLVMDoubleTypeInContext(context);
    let i32_ty = LLVMInt32TypeInContext(context);
    let v2f64_ty = LLVMVectorType(f64_ty, 2);
    let v2f32_ty = LLVMVectorType(f32_ty, 2);

    let entry_bb = LLVMGetInsertBlock(builder);
    let pade_bb = LLVMAppendBasicBlockInContext(context, helper, c"tanh.pade".as_ptr());
    let done_bb = LLVMAppendBasicBlockInContext(context, helper, c"tanh.done".as_ptr());

    // Pure-FP fast exit for quiet/subnormal inputs (`|x| < 2^-12`). Ordered
    // `olt` routes `NaN` into `tanh.pade`, where `is_nan` preserves it.
    let kf = FpKind::of(context, x);
    let ax = kf.unary(module, builder, "llvm.fabs", x)?;
    let is_tiny = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealOLT,
        ax,
        LLVMConstReal(f32_ty, 2.0_f64.powi(-12)),
        c"t.tiny".as_ptr(),
    );
    let tiny_br = LLVMBuildCondBr(builder, is_tiny, done_bb, pade_bb);
    // Favor Padé fallthrough layout while keeping both paths warm for BFI.
    set_branch_weights(context, tiny_br, 1, 15);

    LLVMPositionBuilderAtEnd(builder, pade_bb);
    let v2d = |a: f64, b: f64| -> LLVMValueRef {
        let mut elts = [LLVMConstReal(f64_ty, a), LLVMConstReal(f64_ty, b)];
        LLVMConstVector(elts.as_mut_ptr(), 2)
    };

    // Packed `<2 x double>` `[6/6]` Padé rational evaluation.
    let xd = LLVMBuildFPExt(builder, x, f64_ty, c"t.xd".as_ptr());
    let u_s = LLVMBuildFMul(builder, xd, xd, c"t.us".as_ptr());
    let u0 = LLVMBuildInsertElement(
        builder,
        LLVMGetPoison(v2f64_ty),
        u_s,
        LLVMConstInt(i32_ty, 0, 0),
        c"t.u0".as_ptr(),
    );
    let mut splat_mask = [LLVMConstInt(i32_ty, 0, 0), LLVMConstInt(i32_ty, 0, 0)];
    let u = LLVMBuildShuffleVector(
        builder,
        u0,
        LLVMGetPoison(v2f64_ty),
        LLVMConstVector(splat_mask.as_mut_ptr(), 2),
        c"t.u".as_ptr(),
    );
    let k2d = FpKind::of(context, u);
    let u2 = LLVMBuildFMul(builder, u, u, c"t.u2".as_ptr());
    let u4 = LLVMBuildFMul(builder, u2, u2, c"t.u4".as_ptr());

    // Exact normalized depth-13 [6/6] Padé coefficients packed as <p_k, q_k>.
    let pq01 = k2d.fma(
        module,
        builder,
        v2d(1.466_666_666_666_666_7e-1, 4.8e-1),
        u,
        v2d(1.0, 1.0),
    )?;
    let pq23 = k2d.fma(
        module,
        builder,
        v2d(6.625_258_799_171_843e-5, 6.625_258_799_171_842e-4),
        u,
        v2d(5.217_391_304_347_826_5e-3, 3.188_405_797_101_449e-2),
    )?;
    let pq45 = k2d.fma(
        module,
        builder,
        v2d(5.179_706_350_792_634e-10, 1.519_380_529_565_839_3e-8),
        u,
        v2d(3.228_683_625_327_408_6e-7, 5.230_467_473_030_402e-6),
    )?;
    let pq03 = k2d.fma(module, builder, pq23, u2, pq01)?;
    let pq46 = k2d.fma(
        module,
        builder,
        v2d(1.264_885_555_749_117e-13, 1.151_045_855_731_696_6e-11),
        u2,
        pq45,
    )?;
    let pq = k2d.fma(module, builder, pq46, u4, pq03)?;

    let mut scale_elts = [LLVMGetPoison(f64_ty), LLVMConstReal(f64_ty, 1.0)];
    let scale = LLVMBuildInsertElement(
        builder,
        LLVMConstVector(scale_elts.as_mut_ptr(), 2),
        xd,
        LLVMConstInt(i32_ty, 0, 0),
        c"t.x1".as_ptr(),
    );
    let pqx = LLVMBuildFMul(builder, pq, scale, c"t.pqx".as_ptr());
    let pqf = LLVMBuildFPTrunc(builder, pqx, v2f32_ty, c"t.pqf".as_ptr());
    let num = LLVMBuildExtractElement(builder, pqf, LLVMConstInt(i32_ty, 0, 0), c"t.num".as_ptr());
    let den = LLVMBuildExtractElement(builder, pqf, LLVMConstInt(i32_ty, 1, 0), c"t.den".as_ptr());
    let pade_res = LLVMBuildFDiv(builder, num, den, c"t.div".as_ptr());

    // Branchless saturation / NaN edge handling executed in parallel in FP/SIMD.
    // `8.625f`: max_ulp = 2, oob = 0 across all f32 inputs.
    let is_sat_or_nan = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealUGT,
        ax,
        LLVMConstReal(f32_ty, 8.625),
        c"t.oor".as_ptr(),
    );
    let is_nan = LLVMBuildFCmp(
        builder,
        LLVMRealPredicate::LLVMRealUNO,
        x,
        x,
        c"t.nan".as_ptr(),
    );
    let mut copysign_params = [f32_ty, f32_ty];
    let copysign_ty = LLVMFunctionType(f32_ty, copysign_params.as_mut_ptr(), 2, 0);
    let copysign_fn = ensure_named_function(module, "llvm.copysign.f32", copysign_ty)?;
    let mut copysign_args = [LLVMConstReal(f32_ty, 1.0), x];
    let sat = LLVMBuildCall2(
        builder,
        copysign_ty,
        copysign_fn,
        copysign_args.as_mut_ptr(),
        2,
        c"t.sat".as_ptr(),
    );
    let edge_res = LLVMBuildSelect(builder, is_nan, x, sat, c"t.edge".as_ptr());
    let full_res = LLVMBuildSelect(
        builder,
        is_sat_or_nan,
        edge_res,
        pade_res,
        c"t.full".as_ptr(),
    );
    LLVMBuildBr(builder, done_bb);

    LLVMPositionBuilderAtEnd(builder, done_bb);
    let phi = LLVMBuildPhi(builder, f32_ty, c"tanh".as_ptr());
    let mut vals = [x, full_res];
    let mut bbs = [entry_bb, pade_bb];
    LLVMAddIncoming(phi, vals.as_mut_ptr(), bbs.as_mut_ptr(), 2);
    Ok(phi)
}

/// Build a branchless inline <= 2 ULP `f32` helper for scalar `tanhf` (packed
/// `<2 x double>` `[6/6]` Padé rational evaluation + parallel FP saturation).
unsafe fn build_checked_scalar_tanh(
    context: LLVMContextRef,
    module: LLVMModuleRef,
) -> Result<(LLVMValueRef, LLVMTypeRef), MirCodegenError> {
    let f32_ty = LLVMFloatTypeInContext(context);
    get_or_build_unary_helper(
        context,
        module,
        "__onda_exact_tanh_f32",
        f32_ty,
        |ctx, m, b, h, x| build_tanh_pade_v2f64_body(ctx, m, b, h, x),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SleefFastOp {
    Sin,
    Cos,
    Tan,
    Tanh,
    Exp,
    Exp2,
    Log,
}

unsafe fn build_sleef_fast_op(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    op: SleefFastOp,
    x: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    match op {
        SleefFastOp::Sin => build_sin_core(context, module, builder, x, false),
        SleefFastOp::Cos => build_cos_core(context, module, builder, x),
        SleefFastOp::Tan => build_tan_core(context, module, builder, x, false),
        SleefFastOp::Tanh => build_tanh_core(context, module, builder, x),
        SleefFastOp::Exp => build_exp_fast_core(context, module, builder, x),
        SleefFastOp::Exp2 => build_exp2_fast_core(context, module, builder, x),
        SleefFastOp::Log => build_log_fast_core(context, module, builder, x),
    }
}

fn classify_sleef_f32_helper(name: &str, fast_math: bool) -> Option<SleefFastOp> {
    let has_fma_isa = name.ends_with("avx2")
        || name.ends_with("avx2128")
        || name.ends_with("avx512f")
        || name.ends_with("advsimd");
    if !has_fma_isa {
        return None;
    }
    // Linked `@Sleef_tanhf*` targets Onda's `u35` (<= 3.5 ULP) vector-math
    // contract; `build_tanh_core` achieves <= 2.5 ULP with exact ±0.0,
    // subnormal, ±Inf, and NaN semantics, so it is valid in all math modes.
    if name.starts_with("Sleef_tanhf") {
        return Some(SleefFastOp::Tanh);
    }
    if !fast_math {
        return None;
    }
    if name.starts_with("Sleef_sinf") {
        Some(SleefFastOp::Sin)
    } else if name.starts_with("Sleef_cosf") {
        Some(SleefFastOp::Cos)
    } else if name.starts_with("Sleef_tanf") {
        Some(SleefFastOp::Tan)
    } else if name.starts_with("Sleef_expf") {
        Some(SleefFastOp::Exp)
    } else if name.starts_with("Sleef_exp2f") {
        Some(SleefFastOp::Exp2)
    } else if name.starts_with("Sleef_logf") {
        Some(SleefFastOp::Log)
    } else {
        None
    }
}

/// Rewrite paired vectorized `@Sleef_sinf*(v)` + `@Sleef_cosf*(v)`/`@Sleef_tanf*(v)`
/// calls sharing the same vector operand `v` in a basic block so `sin(v)` uses
/// the shared pi/2 Cody-Waite reduction (`build_sin_pi2_core`). After inlining
/// and GVN, both vector trig calls share a single range reduction.
unsafe fn fuse_vector_sleef_sincos_pairs(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    sin_helpers: &HashSet<LLVMValueRef>,
    cos_tan_helpers: &HashSet<LLVMValueRef>,
) -> Result<bool, MirCodegenError> {
    if sin_helpers.is_empty() || cos_tan_helpers.is_empty() {
        return Ok(false);
    }
    let mut pi2_helpers: HashMap<u32, (LLVMValueRef, LLVMTypeRef)> = HashMap::new();
    let builder = LLVMCreateBuilderInContext(context);
    let mut fused_any = false;

    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        if LLVMIsDeclaration(function) == 0 && !fn_name(function).starts_with("Sleef_") {
            let mut bb = LLVMGetFirstBasicBlock(function);
            while !bb.is_null() {
                let mut paired_args: HashSet<LLVMValueRef> = HashSet::new();
                let mut sin_calls: Vec<LLVMValueRef> = Vec::new();
                let mut inst = LLVMGetFirstInstruction(bb);
                while !inst.is_null() {
                    if LLVMGetInstructionOpcode(inst) == llvm_sys::LLVMOpcode::LLVMCall {
                        let callee = LLVMGetCalledValue(inst);
                        if cos_tan_helpers.contains(&callee) {
                            paired_args.insert(LLVMGetOperand(inst, 0));
                        } else if sin_helpers.contains(&callee) {
                            sin_calls.push(inst);
                        }
                    }
                    inst = LLVMGetNextInstruction(inst);
                }
                for call in sin_calls {
                    let arg = LLVMGetOperand(call, 0);
                    if !paired_args.contains(&arg) {
                        continue;
                    }
                    let vec_ty = LLVMTypeOf(arg);
                    let lanes = LLVMGetVectorSize(vec_ty);
                    let (helper, helper_ty) = if let Some(&pair) = pi2_helpers.get(&lanes) {
                        pair
                    } else {
                        let name = format!("__onda_fast_sin_pi2_v{lanes}f32");
                        let pair = get_or_build_unary_helper(
                            context,
                            module,
                            &name,
                            vec_ty,
                            |ctx, m, b, _, x| build_sin_pi2_core(ctx, m, b, x),
                        )?;
                        pi2_helpers.insert(lanes, pair);
                        pair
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
                        c"vsin_sc".as_ptr(),
                    );
                    let fmf = LLVMGetFastMathFlags(call);
                    if fmf != 0 {
                        LLVMSetFastMathFlags(replacement, fmf);
                    }
                    LLVMReplaceAllUsesWith(call, replacement);
                    LLVMInstructionEraseFromParent(call);
                    fused_any = true;
                }
                bb = LLVMGetNextBasicBlock(bb);
            }
        }
        function = LLVMGetNextFunction(function);
    }
    LLVMDisposeBuilder(builder);
    Ok(fused_any)
}

/// Upgrade linked hardware-FMA `@Sleef_*` vector helpers and surviving math
/// calls (`tanhf` in default/fast mode; scalar & vector LLVM math intrinsics
/// under `--fast-math`) after Stage 3 `O3` + SLEEF linking, then run a single
/// `always-inline` + cleanup pass.
pub(super) unsafe fn inline_surviving_scalar_math(
    module: LLVMModuleRef,
    target_machine: LLVMTargetMachineRef,
    opt_level: LLVMCodeGenOptLevel,
    tuning: super::target_tuning::TargetTuning,
    fast_math: bool,
    strict_math: bool,
) -> Result<(), MirCodegenError> {
    if opt_level == LLVMCodeGenOptLevel::LLVMCodeGenLevelNone || !tuning.supports_inline_math() {
        return Ok(());
    }
    let context = LLVMGetModuleContext(module);
    let f32_ty = LLVMFloatTypeInContext(context);
    let mut scalar_tanh_decl: Option<LLVMValueRef> = None;
    let mut fast_math_decls: Vec<(LLVMValueRef, SleefFastOp, LLVMTypeRef)> = Vec::new();
    let mut vec_helpers: Vec<(LLVMValueRef, SleefFastOp)> = Vec::new();
    let mut sin_helpers: HashSet<LLVMValueRef> = HashSet::new();
    let mut cos_tan_helpers: HashSet<LLVMValueRef> = HashSet::new();

    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        let name = fn_name(function);
        if LLVMIsDeclaration(function) != 0 && !LLVMGetFirstUse(function).is_null() {
            let sig = LLVMGlobalGetValueType(function);
            let ret_ty = LLVMGetReturnType(sig);
            if LLVMCountParamTypes(sig) == 1 {
                if ret_ty == f32_ty {
                    if !strict_math && name == "tanhf" {
                        scalar_tanh_decl = Some(function);
                    } else if fast_math {
                        let op = match name.as_str() {
                            "tanf" => Some(SleefFastOp::Tan),
                            "exp2f" | "llvm.exp2.f32" => Some(SleefFastOp::Exp2),
                            "expf" | "llvm.exp.f32" => Some(SleefFastOp::Exp),
                            "logf" | "llvm.log.f32" => Some(SleefFastOp::Log),
                            "sinf" | "llvm.sin.f32" => Some(SleefFastOp::Sin),
                            "cosf" | "llvm.cos.f32" => Some(SleefFastOp::Cos),
                            _ => None,
                        };
                        if let Some(op) = op {
                            fast_math_decls.push((function, op, f32_ty));
                        }
                    }
                } else if fast_math
                    && LLVMGetTypeKind(ret_ty) == llvm_sys::LLVMTypeKind::LLVMVectorTypeKind
                    && LLVMGetElementType(ret_ty) == f32_ty
                {
                    // LLVM's `LoopVectorize` / `InstCombine` occasionally lowers
                    // fast-math `@logf` / `@expf` / `@sinf` to `@llvm.{log,exp,sin}.v*f32`
                    // instead of `@Sleef_*`, which x86 legalizes into scalar libcalls.
                    // Replace surviving vector math intrinsics with our branchless FMA kernels.
                    let op = if name.starts_with("llvm.log.v") {
                        Some(SleefFastOp::Log)
                    } else if name.starts_with("llvm.exp.v") {
                        Some(SleefFastOp::Exp)
                    } else if name.starts_with("llvm.exp2.v") {
                        Some(SleefFastOp::Exp2)
                    } else if name.starts_with("llvm.sin.v") {
                        Some(SleefFastOp::Sin)
                    } else if name.starts_with("llvm.cos.v") {
                        Some(SleefFastOp::Cos)
                    } else {
                        None
                    };
                    if let Some(op) = op {
                        fast_math_decls.push((function, op, ret_ty));
                    }
                }
            }
        } else if LLVMIsDeclaration(function) == 0 {
            if let Some(op) = classify_sleef_f32_helper(&name, fast_math) {
                let sig = LLVMGlobalGetValueType(function);
                let ret_ty = LLVMGetReturnType(sig);
                if LLVMCountParamTypes(sig) == 1
                    && LLVMGetTypeKind(ret_ty) == llvm_sys::LLVMTypeKind::LLVMVectorTypeKind
                    && LLVMGetElementType(ret_ty) == f32_ty
                {
                    match op {
                        SleefFastOp::Sin => {
                            sin_helpers.insert(function);
                        }
                        SleefFastOp::Cos | SleefFastOp::Tan => {
                            cos_tan_helpers.insert(function);
                        }
                        _ => {}
                    }
                    vec_helpers.push((function, op));
                }
            }
        }
        function = LLVMGetNextFunction(function);
    }
    if scalar_tanh_decl.is_none() && fast_math_decls.is_empty() && vec_helpers.is_empty() {
        return Ok(());
    }

    let mut replaced = false;
    let mut replaced_fast_scalar = false;
    if fast_math && fuse_vector_sleef_sincos_pairs(context, module, &sin_helpers, &cos_tan_helpers)?
    {
        replaced = true;
    }

    // Upgrade linked hardware-FMA `@Sleef_*f*` helper bodies in-place to our
    // branchless FMA vector kernels. Keep `@Sleef_tanhf*` calls intact in
    // default mode (for policy verification), and mark upgraded helpers
    // `alwaysinline` under `--fast-math` to eliminate call overhead in vector loops.
    let noinline_kind = LLVMGetEnumAttributeKindForName(c"noinline".as_ptr(), 8);
    let alwaysinline_kind = LLVMGetEnumAttributeKindForName(c"alwaysinline".as_ptr(), 12);
    let alwaysinline_attr = LLVMCreateEnumAttribute(context, alwaysinline_kind, 0);
    for (helper, op) in vec_helpers {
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
        let arg = LLVMGetParam(helper, 0);
        let res = build_sleef_fast_op(context, module, b, op, arg)?;
        LLVMBuildRet(b, res);
        LLVMDisposeBuilder(b);
        if fast_math {
            LLVMRemoveEnumAttributeAtIndex(
                helper,
                llvm_sys::LLVMAttributeFunctionIndex,
                noinline_kind,
            );
            LLVMAddAttributeAtIndex(
                helper,
                llvm_sys::LLVMAttributeFunctionIndex,
                alwaysinline_attr,
            );
        }
        replaced = true;
    }

    // Replace surviving scalar `@tanhf` calls with `__onda_exact_tanh_f32`
    // (branchless packed `<2 x double>` [P, Q] Padé). Each scalar call saturates
    // one 128-bit SIMD register without branch mispredictions or XMM/GPR hops,
    // and independent stereo calls run in parallel across both FMA ports.
    if let Some(decl) = scalar_tanh_decl {
        let mut calls = Vec::new();
        let mut usage = LLVMGetFirstUse(decl);
        while !usage.is_null() {
            let call = LLVMIsACallInst(LLVMGetUser(usage));
            if !call.is_null() && LLVMGetCalledValue(call) == decl {
                let bb = LLVMGetInstructionParent(call);
                let parent_fn = LLVMGetBasicBlockParent(bb);
                if !fn_name(parent_fn).starts_with("__onda_exact_") {
                    calls.push(call);
                }
            }
            usage = LLVMGetNextUse(usage);
        }
        if !calls.is_empty() {
            let (helper, helper_ty) = build_checked_scalar_tanh(context, module)?;
            let builder = LLVMCreateBuilderInContext(context);
            for call in calls {
                LLVMPositionBuilderBefore(builder, call);
                let dbg = LLVMInstructionGetDebugLoc(call);
                LLVMSetCurrentDebugLocation2(builder, dbg);
                let mut args = [LLVMGetOperand(call, 0)];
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
    }

    // Under `--fast-math`, inline surviving vector LLVM math intrinsics
    // (`@llvm.{log,exp,exp2,sin,cos}.v*f32`, which x86 legalizes into scalar
    // libcalls) and non-loop (block-rate/preheader) scalar math calls.
    // Avoid inlining scalar `expf`/`cosf`/`sinf`/`logf`/`tanf` polynomials
    // inside loops: inside hot or branchy scalar loops (e.g. modulated pitch
    // shifters, cold coefficient-update branches in compressors/reverbs),
    // expanding 10+ FMA scalar polynomials + constants inflates register
    // pressure (causing 2x–3x stack spills) and loses to libm's table-based
    // scalar routines.
    unsafe fn block_is_in_any_loop(start: LLVMBasicBlockRef) -> bool {
        let mut seen: HashSet<LLVMBasicBlockRef> = HashSet::new();
        let mut queue = std::collections::VecDeque::new();
        let term = LLVMGetBasicBlockTerminator(start);
        if term.is_null() {
            return false;
        }
        let n_succ = LLVMGetNumSuccessors(term);
        for si in 0..n_succ {
            let succ = LLVMGetSuccessor(term, si);
            if succ == start {
                return true;
            }
            if seen.insert(succ) {
                queue.push_back(succ);
            }
        }
        while let Some(bb) = queue.pop_front() {
            let t = LLVMGetBasicBlockTerminator(bb);
            if t.is_null() {
                continue;
            }
            let ns = LLVMGetNumSuccessors(t);
            for si in 0..ns {
                let succ = LLVMGetSuccessor(t, si);
                if succ == start {
                    return true;
                }
                if seen.insert(succ) {
                    queue.push_back(succ);
                }
            }
        }
        false
    }
    let mut in_loop_cache: HashMap<LLVMBasicBlockRef, bool> = HashMap::new();
    let mut cos_tan_bb_args: HashSet<(LLVMBasicBlockRef, LLVMValueRef)> = HashSet::new();
    for &(decl, op, ty) in &fast_math_decls {
        if !matches!(op, SleefFastOp::Cos | SleefFastOp::Tan) {
            continue;
        }
        let is_vec = LLVMGetTypeKind(ty) == llvm_sys::LLVMTypeKind::LLVMVectorTypeKind;
        let mut usage = LLVMGetFirstUse(decl);
        while !usage.is_null() {
            let call = LLVMIsACallInst(LLVMGetUser(usage));
            if !call.is_null() && LLVMGetCalledValue(call) == decl {
                let bb = LLVMGetInstructionParent(call);
                if is_vec
                    || !*in_loop_cache
                        .entry(bb)
                        .or_insert_with(|| block_is_in_any_loop(bb))
                {
                    cos_tan_bb_args.insert((bb, LLVMGetOperand(call, 0)));
                }
            }
            usage = LLVMGetNextUse(usage);
        }
    }
    for (decl, op, ty) in fast_math_decls {
        let is_vec = LLVMGetTypeKind(ty) == llvm_sys::LLVMTypeKind::LLVMVectorTypeKind;
        let mut calls = Vec::new();
        let mut usage = LLVMGetFirstUse(decl);
        while !usage.is_null() {
            let call = LLVMIsACallInst(LLVMGetUser(usage));
            if !call.is_null() && LLVMGetCalledValue(call) == decl {
                let bb = LLVMGetInstructionParent(call);
                let parent_fn = LLVMGetBasicBlockParent(bb);
                let pname = fn_name(parent_fn);
                if !pname.starts_with("__onda_fast_")
                    && !pname.starts_with("__onda_exact_")
                    && (is_vec
                        || !*in_loop_cache
                            .entry(bb)
                            .or_insert_with(|| block_is_in_any_loop(bb)))
                {
                    calls.push(call);
                }
            }
            usage = LLVMGetNextUse(usage);
        }
        if calls.is_empty() {
            continue;
        }
        let op_tag = match op {
            SleefFastOp::Sin => "sin",
            SleefFastOp::Cos => "cos",
            SleefFastOp::Tan => "tan",
            SleefFastOp::Exp => "exp",
            SleefFastOp::Exp2 => "exp2",
            SleefFastOp::Log => "log",
            SleefFastOp::Tanh => {
                unreachable!("tanh is dispatched via vec_helpers / scalar_tanh_decl")
            }
        };
        let ty_suffix = if is_vec {
            format!("v{}f32", LLVMGetVectorSize(ty))
        } else {
            "f32".to_owned()
        };
        let mut default_helper: Option<(LLVMValueRef, LLVMTypeRef)> = None;
        let mut sin_pi2_helper: Option<(LLVMValueRef, LLVMTypeRef)> = None;
        let builder = LLVMCreateBuilderInContext(context);
        for call in calls {
            let arg = LLVMGetOperand(call, 0);
            let use_sin_pi2 = op == SleefFastOp::Sin
                && cos_tan_bb_args.contains(&(LLVMGetInstructionParent(call), arg));
            let (helper, helper_ty) = if use_sin_pi2 {
                if let Some(pair) = sin_pi2_helper {
                    pair
                } else {
                    let hname = format!("__onda_fast_sin_pi2_{ty_suffix}");
                    let pair = get_or_build_unary_helper(
                        context,
                        module,
                        &hname,
                        ty,
                        |ctx, m, b, _, x| build_sin_pi2_core(ctx, m, b, x),
                    )?;
                    sin_pi2_helper = Some(pair);
                    pair
                }
            } else if let Some(pair) = default_helper {
                pair
            } else {
                let hname = format!("__onda_fast_{op_tag}_{ty_suffix}");
                let pair =
                    get_or_build_unary_helper(context, module, &hname, ty, |ctx, m, b, _, x| {
                        build_sleef_fast_op(ctx, m, b, op, x)
                    })?;
                default_helper = Some(pair);
                pair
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
                c"ifm".as_ptr(),
            );
            let fmf = LLVMGetFastMathFlags(call);
            if fmf != 0 {
                LLVMSetFastMathFlags(replacement, fmf);
            }
            LLVMReplaceAllUsesWith(call, replacement);
            LLVMInstructionEraseFromParent(call);
            replaced = true;
            if !is_vec {
                replaced_fast_scalar = true;
            }
        }
        LLVMDisposeBuilder(builder);
    }

    if replaced {
        let options = LLVMCreatePassBuilderOptions();
        super::pipeline::apply_licm_tuning(options, tuning, None);
        // Only run `slp-vectorizer` when `--fast-math` inlined straight-line
        // scalar `tanf`/`exp2f` calls; running it unconditionally after
        // `cascade_wavefront` would re-SLP-vectorize un-SLP'd serial cascades.
        let passes = if replaced_fast_scalar {
            c"always-inline,function(instcombine<no-verify-fixpoint>,gvn,slp-vectorizer,loop-mssa(licm),dce),globaldce"
        } else {
            c"always-inline,function(instcombine<no-verify-fixpoint>,gvn,loop-mssa(licm),dce),globaldce"
        };
        let error = LLVMRunPasses(module, passes.as_ptr(), target_machine, options);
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
/// operand `x` (used on targets without hardware FMA / vector math where
/// `__onda_fast_*_f32` helpers are emitted upfront).
pub(super) unsafe fn fuse_fast_sincos_pairs(
    module: LLVMModuleRef,
    opt_level: LLVMCodeGenOptLevel,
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
    let f32_ty = LLVMFloatTypeInContext(context);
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
                            let pair = get_or_build_unary_helper(
                                context,
                                module,
                                "__onda_fast_sin_pi2_f32",
                                f32_ty,
                                |ctx, m, b, _, x| build_sin_pi2_core(ctx, m, b, x),
                            )?;
                            sin_pi2 = Some(pair);
                            pair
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
