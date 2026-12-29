//! Portable SLEEF mappings with late linking of precompiled, freestanding helpers.
//! Helpers retain their numerical policy and are private to each generated module.
use super::*;
use llvm_sys::bit_reader::LLVMParseBitcodeInContext2;
use llvm_sys::linker::LLVMLinkModules2;
use llvm_sys::transforms::pass_builder::*;

#[path = "../../vector_math_spec.rs"]
mod spec;

#[derive(Clone, Copy, Default)]
pub(super) struct Library {
    variants: [Option<(&'static str, u32)>; 3],
}

impl Library {
    pub(super) unsafe fn for_target(machine: LLVMTargetMachineRef, triple: &str) -> Self {
        unsafe extern "C" {
            fn onda_vector_math_features(machine: LLVMTargetMachineRef) -> u32;
        }
        let windows = triple.contains("windows-msvc");
        let unix = triple.contains("linux") || triple.contains("apple");
        if !(unix || windows) || (windows && !triple.starts_with("x86_64-")) {
            return Self::default();
        }
        let features = onda_vector_math_features(machine);
        let mut variants = [None; 3];
        if features & 1 != 0 {
            variants[0] = Some((if features & 4 != 0 { "avx2128" } else { "sse2" }, 16));
        }
        if features & 2 != 0 {
            variants[1] = Some((if features & 4 != 0 { "avx2" } else { "avx" }, 32));
        }
        if features & 8 != 0 {
            variants[2] = Some(("avx512f", 64));
        }
        if features & 16 != 0 {
            variants[0] = Some(("advsimd", 16));
        }
        Self { variants }
    }

    pub(super) fn is_available(self) -> bool {
        self.variants.iter().any(Option::is_some)
    }

    pub(super) fn max_f32_lanes(self) -> Option<u32> {
        self.variants
            .into_iter()
            .flatten()
            .map(|(_, bytes)| bytes / 4)
            .max()
            .filter(|&lanes| lanes >= 2)
    }
}

// VFABI mappings refer to declarations by name. Keep those declarations alive
// until the vectorizer uses them, as LLVM's InjectTLIMappings pass does.
pub(super) unsafe fn preserve_variants(context: LLVMContextRef, module: LLVMModuleRef) {
    let mut functions = Vec::new();
    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        let mut len = 0;
        let name = LLVMGetValueName2(function, &mut len);
        if std::slice::from_raw_parts(name.cast::<u8>(), len).starts_with(b"Sleef_") {
            functions.push(function);
        }
        function = LLVMGetNextFunction(function);
    }
    if functions.is_empty() {
        return;
    }
    let ty = LLVMPointerTypeInContext(context, 0);
    let array = LLVMConstArray2(ty, functions.as_mut_ptr(), functions.len() as u64);
    let used = LLVMAddGlobal(module, LLVMTypeOf(array), c"llvm.compiler.used".as_ptr());
    LLVMSetInitializer(used, array);
    LLVMSetLinkage(used, LLVMLinkage::LLVMAppendingLinkage);
    LLVMSetSection(used, c"llvm.metadata".as_ptr());
}

pub(super) unsafe fn register_scalar_math(jit: LLVMOrcLLJITRef) -> Result<(), MirCodegenError> {
    use llvm_sys::orc2::{LLVMJITEvaluatedSymbol, LLVMJITSymbolFlags, LLVMJITSymbolGenericFlags};
    let mut symbols = scalar_symbols()
        .into_iter()
        .map(|(name, address)| LLVMOrcCSymbolMapPair {
            Name: LLVMOrcLLJITMangleAndIntern(jit, name.as_ptr()),
            Sym: LLVMJITEvaluatedSymbol {
                Address: address,
                Flags: LLVMJITSymbolFlags {
                    GenericFlags: LLVMJITSymbolGenericFlags::LLVMJITSymbolGenericFlagsExported
                        as u8
                        | LLVMJITSymbolGenericFlags::LLVMJITSymbolGenericFlagsCallable as u8,
                    TargetFlags: 0,
                },
            },
        })
        .collect::<Vec<_>>();
    let unit = LLVMOrcAbsoluteSymbols(symbols.as_mut_ptr(), symbols.len());
    let error = LLVMOrcJITDylibDefine(LLVMOrcLLJITGetMainJITDylib(jit), unit);
    if !error.is_null() {
        LLVMOrcDisposeMaterializationUnit(unit);
        return Err(codegen_diagnostic(
            super::super::jit_utils::llvm_error_to_diag(
                "failed to register scalar math for JIT tails",
                error,
            ),
        ));
    }
    Ok(())
}

include!(concat!(env!("OUT_DIR"), "/scalar_math_symbols.rs"));

macro_rules! kernel {
    ($isa:literal, $bits:literal) => {
        (
            $isa,
            $bits,
            include_bytes!(concat!("../../../math-kernel/", $isa, "-f", $bits, ".bc")) as &[u8],
        )
    };
}

const KERNELS: &[(&str, u32, &[u8])] = &[
    kernel!("sse2", 32),
    kernel!("sse2", 64),
    kernel!("avx", 32),
    kernel!("avx", 64),
    kernel!("avx2128", 32),
    kernel!("avx2128", 64),
    kernel!("avx2", 32),
    kernel!("avx2", 64),
    kernel!("avx512f", 32),
    kernel!("avx512f", 64),
    kernel!("advsimd", 32),
    kernel!("advsimd", 64),
];

unsafe fn function_name(function: LLVMValueRef) -> String {
    let mut len = 0;
    let name = LLVMGetValueName2(function, &mut len);
    String::from_utf8_lossy(std::slice::from_raw_parts(name.cast::<u8>(), len)).into_owned()
}

/// LLVM can introduce exp2 after VFABI mapping (notably for pow(2, x)), and
/// loop/epilogue vectorizers may choose widths narrower or wider than the
/// bundled SLEEF variants (for example `<2 x float>` epilogues on AArch64 NEON).
/// Resolve every fixed-width vector exp2 after application optimization so
/// neither another intrinsic rewrite nor fast math can alter the helper body.
unsafe fn resolve_vector_exp2(module: LLVMModuleRef, target: LLVMTargetMachineRef) {
    let triple = CStr::from_ptr(LLVMGetTarget(module)).to_string_lossy();
    let library = Library::for_target(target, &triple);
    if !library.is_available() {
        return;
    }
    let (_, accuracy, _) = spec::FUNCTIONS
        .iter()
        .find(|entry| entry.0 == "exp2")
        .unwrap();
    let context = LLVMGetModuleContext(module);
    let i32_ty = LLVMInt32TypeInContext(context);
    let intrinsic = LLVMLookupIntrinsicID(c"llvm.exp2".as_ptr(), 9);
    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        let next = LLVMGetNextFunction(function);
        if LLVMGetIntrinsicID(function) == intrinsic && !LLVMGetFirstUse(function).is_null() {
            let signature = LLVMGlobalGetValueType(function);
            let vector = LLVMGetReturnType(signature);
            if LLVMGetTypeKind(vector) == llvm_sys::LLVMTypeKind::LLVMVectorTypeKind {
                let elem_ty = LLVMGetElementType(vector);
                let scalar = match LLVMGetTypeKind(elem_ty) {
                    llvm_sys::LLVMTypeKind::LLVMFloatTypeKind => Some(('f', 4u32)),
                    llvm_sys::LLVMTypeKind::LLVMDoubleTypeKind => Some(('d', 8u32)),
                    _ => None,
                };
                if let Some((precision, bytes)) = scalar {
                    let lanes = LLVMGetVectorSize(vector);
                    let variants = library
                        .variants
                        .iter()
                        .flatten()
                        .copied()
                        .filter(|&(_, width)| width >= bytes && width % bytes == 0)
                        .collect::<Vec<_>>();
                    if let Some(&(isa, _)) =
                        variants.iter().find(|(_, width)| *width == lanes * bytes)
                    {
                        let helper = get_or_declare_sleef_exp2(
                            module, signature, precision, lanes, accuracy, isa,
                        );
                        // Keep call-site FP flags and locations; link_helpers
                        // resolves the definition and sets its private ABI.
                        LLVMReplaceAllUsesWith(function, helper);
                        if LLVMGetFirstUse(function).is_null() {
                            LLVMDeleteFunction(function);
                        }
                    } else if lanes >= 2 {
                        let chosen = variants
                            .iter()
                            .copied()
                            .filter(|&(_, width)| width / bytes >= lanes)
                            .min_by_key(|&(_, width)| width)
                            .or_else(|| variants.iter().copied().max_by_key(|&(_, width)| width));
                        if let Some((isa, variant_bytes)) = chosen {
                            let variant_lanes = variant_bytes / bytes;
                            let helper_vec_ty = LLVMVectorType(elem_ty, variant_lanes);
                            let mut helper_params = [helper_vec_ty];
                            let helper_sig =
                                LLVMFunctionType(helper_vec_ty, helper_params.as_mut_ptr(), 1, 0);
                            let helper = get_or_declare_sleef_exp2(
                                module,
                                helper_sig,
                                precision,
                                variant_lanes,
                                accuracy,
                                isa,
                            );
                            rewrite_mismatched_vector_exp2_calls(
                                context,
                                i32_ty,
                                function,
                                vector,
                                lanes,
                                helper,
                                helper_sig,
                                helper_vec_ty,
                                variant_lanes,
                            );
                            if LLVMGetFirstUse(function).is_null() {
                                LLVMDeleteFunction(function);
                            }
                        }
                    }
                }
            }
        }
        function = next;
    }
}

unsafe fn get_or_declare_sleef_exp2(
    module: LLVMModuleRef,
    signature: LLVMTypeRef,
    precision: char,
    lanes: u32,
    accuracy: &str,
    isa: &str,
) -> LLVMValueRef {
    let name = CString::new(format!("Sleef_exp2{precision}{lanes}_{accuracy}{isa}")).unwrap();
    let existing = LLVMGetNamedFunction(module, name.as_ptr());
    if !existing.is_null() {
        return existing;
    }
    LLVMAddFunction(module, name.as_ptr(), signature)
}

#[allow(clippy::too_many_arguments)]
unsafe fn rewrite_mismatched_vector_exp2_calls(
    context: LLVMContextRef,
    i32_ty: LLVMTypeRef,
    intrinsic_fn: LLVMValueRef,
    orig_vec_ty: LLVMTypeRef,
    lanes: u32,
    helper: LLVMValueRef,
    helper_sig: LLVMTypeRef,
    helper_vec_ty: LLVMTypeRef,
    variant_lanes: u32,
) {
    let mut calls = Vec::new();
    let mut usage = LLVMGetFirstUse(intrinsic_fn);
    while !usage.is_null() {
        let call = LLVMIsACallInst(LLVMGetUser(usage));
        if !call.is_null()
            && LLVMGetCalledValue(call) == intrinsic_fn
            && LLVMGetNumArgOperands(call) == 1
        {
            calls.push(call);
        }
        usage = LLVMGetNextUse(usage);
    }
    if calls.is_empty() {
        return;
    }

    let zero_pad = LLVMConstNull(orig_vec_ty);
    let helper_poison = LLVMGetPoison(helper_vec_ty);
    let builder = OwnedLlvm::new(LLVMCreateBuilderInContext(context), LLVMDisposeBuilder);

    for call in calls {
        LLVMPositionBuilderBefore(builder.get(), call);
        let dbg = llvm_sys::debuginfo::LLVMInstructionGetDebugLoc(call);
        LLVMSetCurrentDebugLocation2(builder.get(), dbg);
        let fmf = super::llvm_ir_utils::get_fast_math_flags(call);
        let is_tail = LLVMIsTailCall(call);
        let arg = LLVMGetOperand(call, 0);

        let result = if lanes < variant_lanes {
            // Pad unused lanes with +0.0 (exact, exception-free) and call the
            // narrowest bundled SLEEF variant, then truncate back to `lanes`.
            let mut pad_idx = (0..variant_lanes)
                .map(|j| LLVMConstInt(i32_ty, u64::from(j.min(lanes)), 0))
                .collect::<Vec<_>>();
            let pad_mask = LLVMConstVector(pad_idx.as_mut_ptr(), variant_lanes);
            let padded = LLVMBuildShuffleVector(
                builder.get(),
                arg,
                zero_pad,
                pad_mask,
                c"exp2.pad".as_ptr(),
            );
            let mut call_args = [padded];
            let wide_res = LLVMBuildCall2(
                builder.get(),
                helper_sig,
                helper,
                call_args.as_mut_ptr(),
                1,
                c"exp2.vec".as_ptr(),
            );
            if fmf != 0 {
                LLVMSetFastMathFlags(wide_res, fmf);
            }
            if is_tail != 0 {
                LLVMSetTailCall(wide_res, 1);
            }
            let mut trunc_idx = (0..lanes)
                .map(|j| LLVMConstInt(i32_ty, u64::from(j), 0))
                .collect::<Vec<_>>();
            let trunc_mask = LLVMConstVector(trunc_idx.as_mut_ptr(), lanes);
            LLVMBuildShuffleVector(
                builder.get(),
                wide_res,
                helper_poison,
                trunc_mask,
                c"exp2.trunc".as_ptr(),
            )
        } else {
            // Split wider vectors into `variant_lanes`-wide chunks (zero-padding
            // any trailing partial chunk) and concatenate the results.
            let chunk_count = lanes.div_ceil(variant_lanes);
            let mut chunk_results = Vec::with_capacity(chunk_count as usize);
            for chunk in 0..chunk_count {
                let start = chunk * variant_lanes;
                let mut slice_idx = (0..variant_lanes)
                    .map(|j| {
                        let lane = start + j;
                        LLVMConstInt(
                            i32_ty,
                            u64::from(if lane < lanes { lane } else { lanes }),
                            0,
                        )
                    })
                    .collect::<Vec<_>>();
                let slice_mask = LLVMConstVector(slice_idx.as_mut_ptr(), variant_lanes);
                let slice = LLVMBuildShuffleVector(
                    builder.get(),
                    arg,
                    zero_pad,
                    slice_mask,
                    c"exp2.slice".as_ptr(),
                );
                let mut call_args = [slice];
                let chunk_res = LLVMBuildCall2(
                    builder.get(),
                    helper_sig,
                    helper,
                    call_args.as_mut_ptr(),
                    1,
                    c"exp2.vec".as_ptr(),
                );
                if fmf != 0 {
                    LLVMSetFastMathFlags(chunk_res, fmf);
                }
                if is_tail != 0 {
                    LLVMSetTailCall(chunk_res, 1);
                }
                chunk_results.push(chunk_res);
            }
            if chunk_results.len() == 2 && lanes <= 2 * variant_lanes {
                let mut cat_idx = (0..lanes)
                    .map(|j| LLVMConstInt(i32_ty, u64::from(j), 0))
                    .collect::<Vec<_>>();
                let cat_mask = LLVMConstVector(cat_idx.as_mut_ptr(), lanes);
                LLVMBuildShuffleVector(
                    builder.get(),
                    chunk_results[0],
                    chunk_results[1],
                    cat_mask,
                    c"exp2.cat".as_ptr(),
                )
            } else {
                let mut init_idx = (0..lanes)
                    .map(|j| {
                        LLVMConstInt(i32_ty, u64::from(if j < variant_lanes { j } else { 0 }), 0)
                    })
                    .collect::<Vec<_>>();
                let init_mask = LLVMConstVector(init_idx.as_mut_ptr(), lanes);
                let mut acc = LLVMBuildShuffleVector(
                    builder.get(),
                    chunk_results[0],
                    helper_poison,
                    init_mask,
                    c"exp2.cat".as_ptr(),
                );
                for (chunk_idx, &chunk_res) in chunk_results.iter().enumerate().skip(1) {
                    let start = (chunk_idx as u32) * variant_lanes;
                    let end = (start + variant_lanes).min(lanes);
                    let mut widen_idx = (0..lanes)
                        .map(|j| {
                            let src = if j >= start && j < end { j - start } else { 0 };
                            LLVMConstInt(i32_ty, u64::from(src), 0)
                        })
                        .collect::<Vec<_>>();
                    let widen_mask = LLVMConstVector(widen_idx.as_mut_ptr(), lanes);
                    let widened = LLVMBuildShuffleVector(
                        builder.get(),
                        chunk_res,
                        helper_poison,
                        widen_mask,
                        c"exp2.widen".as_ptr(),
                    );
                    let mut merge_idx = (0..lanes)
                        .map(|j| {
                            let src = if j >= start && j < end { lanes + j } else { j };
                            LLVMConstInt(i32_ty, u64::from(src), 0)
                        })
                        .collect::<Vec<_>>();
                    let merge_mask = LLVMConstVector(merge_idx.as_mut_ptr(), lanes);
                    acc = LLVMBuildShuffleVector(
                        builder.get(),
                        acc,
                        widened,
                        merge_mask,
                        c"exp2.cat".as_ptr(),
                    );
                }
                acc
            }
        };

        LLVMReplaceAllUsesWith(call, result);
        LLVMInstructionEraseFromParent(call);
    }
}

/// Link only ISA/precision modules actually used by the vectorizers. Application
/// optimization runs first so fast-math flags cannot reach SLEEF's arithmetic.
pub(super) unsafe fn link_helpers(
    module: LLVMModuleRef,
    target: LLVMTargetMachineRef,
) -> Result<(), MirCodegenError> {
    resolve_vector_exp2(module, target);
    let used = LLVMGetNamedGlobal(module, c"llvm.compiler.used".as_ptr());
    if !used.is_null() {
        LLVMDeleteGlobal(used);
    }
    let mut needed = std::collections::BTreeSet::new();
    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        let name = function_name(function);
        if name.starts_with("Sleef_") && !LLVMGetFirstUse(function).is_null() {
            let ty = LLVMGetReturnType(LLVMGlobalGetValueType(function));
            let bits = match LLVMGetTypeKind(LLVMGetElementType(ty)) {
                llvm_sys::LLVMTypeKind::LLVMFloatTypeKind => 32,
                _ => 64,
            };
            let index = KERNELS
                .iter()
                .position(|(isa, precision, _)| name.ends_with(isa) && bits == *precision)
                .ok_or_else(|| {
                    MirCodegenError::llvm(format!("missing bundled math kernel: {name}"))
                })?;
            needed.insert(index);
        }
        // The mappings are no longer needed and may refer to discarded variants.
        let mut usage = LLVMGetFirstUse(function);
        while !usage.is_null() {
            let call = LLVMIsACallInst(LLVMGetUser(usage));
            if !call.is_null() {
                let key = "vector-function-abi-variant";
                LLVMRemoveCallSiteStringAttribute(
                    call,
                    llvm_sys::LLVMAttributeFunctionIndex,
                    key.as_ptr().cast(),
                    key.len() as u32,
                );
            }
            usage = LLVMGetNextUse(usage);
        }
        function = LLVMGetNextFunction(function);
    }
    for &index in &needed {
        let bytes = KERNELS[index].2;
        let buffer = LLVMCreateMemoryBufferWithMemoryRangeCopy(
            bytes.as_ptr().cast(),
            bytes.len(),
            c"onda-sleef".as_ptr(),
        );
        let mut kernel = null_mut();
        let status = LLVMParseBitcodeInContext2(LLVMGetModuleContext(module), buffer, &mut kernel);
        LLVMDisposeMemoryBuffer(buffer);
        if status != 0 {
            return Err(MirCodegenError::llvm(
                "failed to parse bundled SLEEF bitcode",
            ));
        }
        // Kernels contain only fixed-width vectors, constants and LLVM intrinsics.
        // Their private signatures use the destination ABI, never a host C ABI.
        LLVMSetTarget(kernel, LLVMGetTarget(module));
        LLVMSetDataLayout(kernel, LLVMGetDataLayoutStr(module));
        if LLVMLinkModules2(module, kernel) != 0 {
            return Err(MirCodegenError::llvm(
                "failed to link bundled SLEEF bitcode",
            ));
        }
    }
    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        let next = LLVMGetNextFunction(function);
        if function_name(function).starts_with("Sleef_") {
            if LLVMIsDeclaration(function) != 0 {
                if !LLVMGetFirstUse(function).is_null() {
                    return Err(MirCodegenError::llvm("unresolved bundled SLEEF helper"));
                }
                LLVMDeleteFunction(function);
                function = next;
                continue;
            }
            LLVMSetLinkage(function, LLVMLinkage::LLVMInternalLinkage);
            let cc = llvm_sys::LLVMCallConv::LLVMFastCallConv as u32;
            LLVMSetFunctionCallConv(function, cc);
            let mut usage = LLVMGetFirstUse(function);
            while !usage.is_null() {
                let call = LLVMIsACallInst(LLVMGetUser(usage));
                if !call.is_null() {
                    LLVMSetInstructionCallConv(call, cc);
                }
                usage = LLVMGetNextUse(usage);
            }
        }
        function = next;
    }
    if !needed.is_empty() {
        let options = LLVMCreatePassBuilderOptions();
        let error = LLVMRunPasses(module, c"globaldce".as_ptr(), target, options);
        LLVMDisposePassBuilderOptions(options);
        if !error.is_null() {
            return Err(codegen_diagnostic(
                super::super::jit_utils::llvm_error_to_diag(
                    "failed to discard unused SLEEF helpers",
                    error,
                ),
            ));
        }
    }
    Ok(())
}

pub(super) unsafe fn emit_call(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    library: Library,
    intrinsic: onda_mir::Intrinsic,
    scalar: ScalarType,
    args: &mut [LLVMValueRef],
) -> Result<Option<LLVMValueRef>, MirCodegenError> {
    let base = match intrinsic {
        onda_mir::Intrinsic::Sin => "sin",
        onda_mir::Intrinsic::Cos => "cos",
        onda_mir::Intrinsic::Tan => "tan",
        onda_mir::Intrinsic::Tanh => "tanh",
        onda_mir::Intrinsic::Atan => "atan",
        onda_mir::Intrinsic::Atan2 => "atan2",
        onda_mir::Intrinsic::Exp => "exp",
        onda_mir::Intrinsic::Log => "log",
        onda_mir::Intrinsic::Pow => "pow",
        _ => return Ok(None),
    };
    emit_base_call(context, module, builder, library, base, scalar, args).map(Some)
}

pub(super) unsafe fn emit_exp2_call(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    library: Library,
    scalar: ScalarType,
    arg: LLVMValueRef,
) -> Result<LLVMValueRef, MirCodegenError> {
    let mut args = [arg];
    emit_base_call(context, module, builder, library, "exp2", scalar, &mut args)
}

unsafe fn emit_base_call(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    builder: LLVMBuilderRef,
    library: Library,
    base: &str,
    scalar: ScalarType,
    args: &mut [LLVMValueRef],
) -> Result<LLVMValueRef, MirCodegenError> {
    let name = if scalar == ScalarType::F32 {
        format!("{base}f")
    } else {
        base.to_owned()
    };
    let ty = llvm_scalar_type(context, scalar);
    let mut params = vec![ty; args.len()];
    let function_type = LLVMFunctionType(ty, params.as_mut_ptr(), params.len() as u32, 0);
    let function = ensure_named_function(module, &name, function_type)?;
    // Onda does not expose errno or floating exception flags. Pure math calls
    // can therefore be moved and vectorized without observable memory effects.
    for (attribute, value) in [("nounwind", 0), ("willreturn", 0), ("memory", 0)] {
        add_enum_attribute_at_index(
            context,
            function,
            llvm_sys::LLVMAttributeFunctionIndex,
            attribute,
            value,
        )?;
    }
    let call = LLVMBuildCall2(
        builder,
        function_type,
        function,
        args.as_mut_ptr(),
        args.len() as u32,
        c"math".as_ptr(),
    );
    let signature = "v".repeat(args.len());
    let (_, accuracy, _) = spec::FUNCTIONS
        .iter()
        .find(|entry| entry.0 == base)
        .unwrap();
    let mut mappings = Vec::new();
    for (isa, bytes) in library.variants.into_iter().flatten() {
        let lanes = bytes / if scalar == ScalarType::F32 { 4 } else { 8 };
        let precision = if scalar == ScalarType::F32 { 'f' } else { 'd' };
        let symbol = format!("Sleef_{base}{precision}{lanes}_{accuracy}{isa}");
        let vector_type = LLVMVectorType(ty, lanes);
        let mut params = vec![vector_type; args.len()];
        let function_type =
            LLVMFunctionType(vector_type, params.as_mut_ptr(), params.len() as u32, 0);
        let function = ensure_named_function(module, &symbol, function_type)?;
        for attribute in ["nounwind", "willreturn", "memory"] {
            add_enum_attribute_at_index(
                context,
                function,
                llvm_sys::LLVMAttributeFunctionIndex,
                attribute,
                0,
            )?;
        }
        mappings.push(format!("_ZGV_LLVM_N{lanes}{signature}_{name}({symbol})"));
    }
    let mappings = mappings.join(",");
    let key = "vector-function-abi-variant";
    let attribute = LLVMCreateStringAttribute(
        context,
        key.as_ptr().cast(),
        key.len() as u32,
        mappings.as_ptr().cast(),
        mappings.len() as u32,
    );
    LLVMAddCallSiteAttribute(call, llvm_sys::LLVMAttributeFunctionIndex, attribute);
    Ok(call)
}

#[cfg(test)]
mod tests {
    use super::*;
    use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyModule};
    use llvm_sys::target_machine::{
        LLVMCodeGenFileType, LLVMDisposeTargetMachine, LLVMTargetMachineEmitToMemoryBuffer,
    };

    #[test]
    fn resolve_vector_exp2_handles_narrow_exact_and_wide_vectors() {
        super::super::pipeline::initialize_codegen_targets();
        unsafe {
            let config = super::super::super::jit_utils::resolve_target_machine_config(
                &crate::TargetConfig {
                    cpu: crate::TargetCpu::Explicit("apple-m1".to_owned()),
                    ..crate::TargetConfig::for_triple("aarch64-apple-darwin")
                },
            )
            .expect("resolve aarch64 target config");
            let tm = OwnedLlvm::new(
                super::super::super::jit_utils::create_target_machine_from_config(&config)
                    .expect("create aarch64 target machine"),
                LLVMDisposeTargetMachine,
            );
            let triple = super::super::super::jit_utils::target_machine_triple_string(tm.get())
                .expect("triple");
            let data_layout =
                super::super::super::jit_utils::target_machine_data_layout_string(tm.get())
                    .expect("data layout");

            let ctx = OwnedLlvm::new(LLVMContextCreate(), LLVMContextDispose);
            let module = OwnedLlvm::new(
                LLVMModuleCreateWithNameInContext(c"resolve_vector_exp2_test".as_ptr(), ctx.get()),
                LLVMDisposeModule,
            );
            let triple_c = CString::new(triple).unwrap();
            let layout_c = CString::new(data_layout).unwrap();
            LLVMSetTarget(module.get(), triple_c.as_ptr());
            LLVMSetDataLayout(module.get(), layout_c.as_ptr());

            let f32_ty = LLVMFloatTypeInContext(ctx.get());
            let f64_ty = LLVMDoubleTypeInContext(ctx.get());
            let b = OwnedLlvm::new(LLVMCreateBuilderInContext(ctx.get()), LLVMDisposeBuilder);

            // Exercise narrow (<4), exact (4), 2-chunk (5, 8), and multi-chunk (16, 6x f64)
            // `@llvm.exp2.v*` intrinsics against AArch64 NEON (`advsimd`: v4f32 / v2f64).
            let cases: &[(&str, LLVMTypeRef, u32, usize, &str)] = &[
                ("narrow_v2f32", f32_ty, 2, 1, "Sleef_exp2f4_u10advsimd"),
                ("narrow_v3f32", f32_ty, 3, 1, "Sleef_exp2f4_u10advsimd"),
                ("exact_v4f32", f32_ty, 4, 1, "Sleef_exp2f4_u10advsimd"),
                ("split_v5f32", f32_ty, 5, 2, "Sleef_exp2f4_u10advsimd"),
                ("split_v8f32", f32_ty, 8, 2, "Sleef_exp2f4_u10advsimd"),
                ("split_v16f32", f32_ty, 16, 4, "Sleef_exp2f4_u10advsimd"),
                ("split_v6f64", f64_ty, 6, 3, "Sleef_exp2d2_u10advsimd"),
            ];

            let mut wrappers = Vec::new();
            for &(wrapper_name, elem_ty, lanes, expected_calls, expected_helper) in cases {
                let vec_ty = LLVMVectorType(elem_ty, lanes);
                let mut params = [vec_ty];
                let fn_ty = LLVMFunctionType(vec_ty, params.as_mut_ptr(), 1, 0);
                let suffix = if elem_ty == f32_ty { "f32" } else { "f64" };
                let intr_name = CString::new(format!("llvm.exp2.v{lanes}{suffix}")).unwrap();
                let intr_fn = LLVMAddFunction(module.get(), intr_name.as_ptr(), fn_ty);

                let wrapper_c = CString::new(wrapper_name).unwrap();
                let wrapper = LLVMAddFunction(module.get(), wrapper_c.as_ptr(), fn_ty);
                let entry = LLVMAppendBasicBlockInContext(ctx.get(), wrapper, c"entry".as_ptr());
                LLVMPositionBuilderAtEnd(b.get(), entry);
                let mut args = [LLVMGetParam(wrapper, 0)];
                let call = LLVMBuildCall2(
                    b.get(),
                    fn_ty,
                    intr_fn,
                    args.as_mut_ptr(),
                    1,
                    c"res".as_ptr(),
                );
                LLVMBuildRet(b.get(), call);
                wrappers.push((wrapper_name, wrapper, expected_calls, expected_helper));
            }

            link_helpers(module.get(), tm.get()).expect("link_helpers should resolve all widths");

            let mut verify_msg = null_mut();
            let verify_failed = LLVMVerifyModule(
                module.get(),
                LLVMVerifierFailureAction::LLVMReturnStatusAction,
                &mut verify_msg,
            );
            if verify_failed != 0 {
                let detail = if verify_msg.is_null() {
                    String::new()
                } else {
                    let s = CStr::from_ptr(verify_msg).to_string_lossy().into_owned();
                    LLVMDisposeMessage(verify_msg);
                    s
                };
                panic!("LLVM verification failed after resolve_vector_exp2:\n{detail}");
            }
            if !verify_msg.is_null() {
                LLVMDisposeMessage(verify_msg);
            }

            let ir = super::super::super::jit_utils::llvm_module_to_string(module.get())
                .expect("module to string");
            assert!(
                !ir.contains("@llvm.exp2."),
                "all vector @llvm.exp2 intrinsics should be resolved and deleted:\n{ir}"
            );

            for (wrapper_name, wrapper, expected_calls, expected_helper) in wrappers {
                let mut helper_calls = 0usize;
                let mut bb = LLVMGetFirstBasicBlock(wrapper);
                while !bb.is_null() {
                    let mut inst = LLVMGetFirstInstruction(bb);
                    while !inst.is_null() {
                        if LLVMGetInstructionOpcode(inst) == llvm_sys::LLVMOpcode::LLVMCall {
                            let callee_name = function_name(LLVMGetCalledValue(inst));
                            assert_eq!(
                                callee_name, expected_helper,
                                "{wrapper_name}: unexpected callee {callee_name}"
                            );
                            assert_eq!(
                                LLVMGetInstructionCallConv(inst),
                                llvm_sys::LLVMCallConv::LLVMFastCallConv as u32,
                                "{wrapper_name}: expected fastcc on SLEEF call"
                            );
                            helper_calls += 1;
                        }
                        inst = LLVMGetNextInstruction(inst);
                    }
                    bb = LLVMGetNextBasicBlock(bb);
                }
                assert_eq!(
                    helper_calls, expected_calls,
                    "{wrapper_name}: expected {expected_calls} calls to {expected_helper}, got {helper_calls}"
                );
            }

            // Verify AArch64 machine lowering accepts every padded/chunked shuffle and call.
            let mut emit_err = null_mut();
            let mut mem_buf = null_mut();
            let emit_status = LLVMTargetMachineEmitToMemoryBuffer(
                tm.get(),
                module.get(),
                LLVMCodeGenFileType::LLVMObjectFile,
                &mut emit_err,
                &mut mem_buf,
            );
            assert_eq!(emit_status, 0, "AArch64 object emission failed");
            assert!(!mem_buf.is_null() && LLVMGetBufferSize(mem_buf) > 0);
            LLVMDisposeMemoryBuffer(mem_buf);
            if !emit_err.is_null() {
                LLVMDisposeMessage(emit_err);
            }
        }
    }
}
