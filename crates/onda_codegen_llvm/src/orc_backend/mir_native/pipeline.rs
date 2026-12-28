//! Module construction, multi-stage LLVM optimization pipeline, and IR/object emission.

use std::ffi::{CStr, CString};
use std::ptr::null_mut;

use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyModule};
use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target::{
    LLVMByteOrder, LLVMCreateTargetData, LLVMDisposeTargetData, LLVMGetModuleDataLayout,
    LLVMPointerSize,
};
use llvm_sys::target_machine::{
    LLVMCodeGenFileType, LLVMCodeGenOptLevel, LLVMDisposeTargetMachine,
    LLVMTargetMachineEmitToMemoryBuffer, LLVMTargetMachineRef,
};

use super::llvm_ir_utils::{
    clone_speculative_inst_without_poison_flags, resolve_const_base_offset, store_byte_size,
    strip_casts_and_geps,
};
use super::{
    alignment_at_byte_offset, bounded_fptosi, c_name, cascade_wavefront, codegen_diagnostic,
    compute_native_layouts, delay_decouple, inline_math, loop_cost, loop_distribute, phasor_opt,
    recurrence_reassoc, settled_loop, target_tuning, vector_math, EmissionOptions, LoweredTypes,
    MirCodegenError, MirCompileOptions, MirTargetOptions, ModuleEmitter, NativeLayouts, OwnedLlvm,
};

pub(super) fn emit_native_ir(
    program: &onda_mir::OptimizedProgram,
    options: MirCompileOptions,
) -> Result<String, MirCodegenError> {
    initialize_codegen_targets();
    unsafe {
        let target_machine = super::super::jit_utils::create_host_target_machine(options.opt_level)
            .map_err(codegen_diagnostic)?;
        let target_machine = OwnedLlvm::new(target_machine, LLVMDisposeTargetMachine);
        let triple = super::super::jit_utils::target_machine_triple_string(target_machine.get())
            .map_err(codegen_diagnostic)?;
        let data_layout =
            super::super::jit_utils::target_machine_data_layout_string(target_machine.get())
                .map_err(codegen_diagnostic)?;
        let (module, context, layouts) = build_native_module(
            program,
            options.fast_math,
            options.math,
            &triple,
            &data_layout,
            target_machine.get(),
            true,
        )?;
        let _context = OwnedLlvm::new(context, LLVMContextDispose);
        let module = OwnedLlvm::new(module, LLVMDisposeModule);
        optimize_native_module(
            module.get(),
            target_machine.get(),
            super::super::jit_utils::map_opt_level(options.opt_level),
            options.fast_math,
            options.math,
            &layouts,
            program.config.block_size,
        )?;
        super::super::jit_utils::llvm_module_to_string(module.get()).map_err(codegen_diagnostic)
    }
}

pub(super) fn emit_targeted_native_ir(
    program: &onda_mir::OptimizedProgram,
    options: &MirTargetOptions,
) -> Result<String, MirCodegenError> {
    initialize_codegen_targets();
    unsafe {
        let resolved = super::super::jit_utils::resolve_target_machine_config(&options.target)
            .map_err(codegen_diagnostic)?;
        let target_machine = super::super::jit_utils::create_target_machine_from_config(&resolved)
            .map_err(codegen_diagnostic)?;
        let target_machine = OwnedLlvm::new(target_machine, LLVMDisposeTargetMachine);
        let triple = super::super::jit_utils::target_machine_triple_string(target_machine.get())
            .map_err(codegen_diagnostic)?;
        let data_layout =
            super::super::jit_utils::target_machine_data_layout_string(target_machine.get())
                .map_err(codegen_diagnostic)?;
        let (module, context, layouts) = build_native_module(
            program,
            options.fast_math,
            options.math,
            &triple,
            &data_layout,
            target_machine.get(),
            true,
        )?;
        let _context = OwnedLlvm::new(context, LLVMContextDispose);
        let module = OwnedLlvm::new(module, LLVMDisposeModule);
        optimize_native_module(
            module.get(),
            target_machine.get(),
            resolved.opt_level,
            options.fast_math,
            options.math,
            &layouts,
            program.config.block_size,
        )?;
        super::super::jit_utils::llvm_module_to_string(module.get()).map_err(codegen_diagnostic)
    }
}

pub(super) fn emit_targeted_native_object(
    program: &onda_mir::OptimizedProgram,
    options: &MirTargetOptions,
) -> Result<Vec<u8>, MirCodegenError> {
    emit_targeted_native_object_parts(program, options).map(|parts| parts.object_bytes)
}

struct TargetedNativeObjectParts {
    object_bytes: Vec<u8>,
    layouts: NativeLayouts,
    triple: String,
    cpu: String,
    features: String,
    data_layout: String,
    pointer_width_bits: u32,
    byte_order: &'static str,
}

fn emit_targeted_native_object_parts(
    program: &onda_mir::OptimizedProgram,
    options: &MirTargetOptions,
) -> Result<TargetedNativeObjectParts, MirCodegenError> {
    initialize_codegen_targets();
    unsafe {
        let resolved = super::super::jit_utils::resolve_target_machine_config(&options.target)
            .map_err(codegen_diagnostic)?;
        let target_machine = super::super::jit_utils::create_target_machine_from_config(&resolved)
            .map_err(codegen_diagnostic)?;
        let target_machine = OwnedLlvm::new(target_machine, LLVMDisposeTargetMachine);
        let triple = super::super::jit_utils::target_machine_triple_string(target_machine.get())
            .map_err(codegen_diagnostic)?;
        let data_layout =
            super::super::jit_utils::target_machine_data_layout_string(target_machine.get())
                .map_err(codegen_diagnostic)?;
        let (pointer_width_bits, byte_order) = target_data_facts(&data_layout)?;
        let (module, context, layouts) = build_native_module(
            program,
            options.fast_math,
            options.math,
            &triple,
            &data_layout,
            target_machine.get(),
            false,
        )?;
        let _context = OwnedLlvm::new(context, LLVMContextDispose);
        let module = OwnedLlvm::new(module, LLVMDisposeModule);
        optimize_native_module(
            module.get(),
            target_machine.get(),
            resolved.opt_level,
            options.fast_math,
            options.math,
            &layouts,
            program.config.block_size,
        )?;
        let object_bytes = emit_object_to_bytes(target_machine.get(), module.get())?;
        Ok(TargetedNativeObjectParts {
            object_bytes,
            layouts,
            triple,
            cpu: resolved.cpu.clone(),
            features: resolved.features.clone(),
            data_layout,
            pointer_width_bits,
            byte_order,
        })
    }
}

pub(super) fn emit_targeted_native_object_artifact(
    program: &onda_mir::OptimizedProgram,
    options: &MirTargetOptions,
) -> Result<crate::AotObjectArtifact, MirCodegenError> {
    let parts = emit_targeted_native_object_parts(program, options)?;
    validate_relocatable_object(&parts.triple, &parts.object_bytes)?;
    let event_fixed_sizes = parts
        .layouts
        .event_payloads
        .iter()
        .map(|layout| layout.fixed_size)
        .collect::<Vec<_>>();
    let mut metadata = crate::aot_artifact::build_mir_aot_metadata(
        program,
        crate::mir_metadata::MirMetadataLayoutView {
            state_offsets: &parts.layouts.state.offsets,
            param_offsets: &parts.layouts.params.offsets,
            control_output_offsets: &parts.layouts.control_offsets,
            input_bases: &parts.layouts.input_bases,
            output_bases: &parts.layouts.output_bases,
            event_fixed_sizes: &event_fixed_sizes,
        },
        options.fast_math,
        &options.target,
        parts.triple,
        parts.cpu,
        parts.features,
        parts.data_layout,
        parts.pointer_width_bits,
        parts.byte_order,
        parts.layouts.state.size,
        parts.layouts.state.alignment,
        parts.layouts.params.size,
        parts.layouts.params.alignment,
    )
    .map_err(|error| MirCodegenError::invalid(format!("MIR AOT metadata failed: {error}")))?;
    if options.math != crate::FloatMathPolicy::default() {
        metadata.compile.floating_point = Some(options.math);
    }
    Ok(crate::AotObjectArtifact {
        object_bytes: parts.object_bytes,
        metadata,
    })
}

unsafe fn target_data_facts(data_layout: &str) -> Result<(u32, &'static str), MirCodegenError> {
    let layout = CString::new(data_layout)
        .map_err(|_| MirCodegenError::llvm("LLVM target data layout contains a NUL byte"))?;
    let target_data = LLVMCreateTargetData(layout.as_ptr());
    if target_data.is_null() {
        return Err(MirCodegenError::llvm(
            "LLVMCreateTargetData returned null for the resolved target layout",
        ));
    }
    let pointer_width_bits = LLVMPointerSize(target_data)
        .checked_mul(8)
        .ok_or_else(|| MirCodegenError::llvm("LLVM pointer width overflowed u32"));
    let byte_order = match LLVMByteOrder(target_data) {
        llvm_sys::target::LLVMByteOrdering::LLVMLittleEndian => "little_endian",
        llvm_sys::target::LLVMByteOrdering::LLVMBigEndian => "big_endian",
    };
    LLVMDisposeTargetData(target_data);
    Ok((pointer_width_bits?, byte_order))
}

fn validate_relocatable_object(triple: &str, bytes: &[u8]) -> Result<(), MirCodegenError> {
    if bytes.is_empty() {
        return Err(MirCodegenError::llvm(
            "native MIR object emission returned an empty object",
        ));
    }
    if !triple.starts_with("wasm32-") && !triple.starts_with("wasm64-") {
        return Ok(());
    }
    const WASM_HEADER: &[u8] = b"\0asm\x01\0\0\0";
    if !bytes.starts_with(WASM_HEADER) {
        return Err(MirCodegenError::llvm(format!(
            "LLVM target '{triple}' did not emit a WebAssembly object"
        )));
    }
    if !wasm_has_custom_section(bytes, b"linking")? {
        return Err(MirCodegenError::llvm(
            "LLVM WebAssembly output is missing the relocatable linking section",
        ));
    }
    Ok(())
}

fn wasm_has_custom_section(bytes: &[u8], expected_name: &[u8]) -> Result<bool, MirCodegenError> {
    let mut cursor = 8;
    while cursor < bytes.len() {
        let section_id = bytes[cursor];
        cursor += 1;
        let section_size = wasm_u32_leb(bytes, &mut cursor)? as usize;
        let section_end = cursor.checked_add(section_size).ok_or_else(|| {
            MirCodegenError::llvm("WebAssembly object section size overflowed usize")
        })?;
        if section_end > bytes.len() {
            return Err(MirCodegenError::llvm(
                "WebAssembly object contains a truncated section",
            ));
        }
        if section_id == 0 {
            let mut payload_cursor = cursor;
            let name_size = wasm_u32_leb(bytes, &mut payload_cursor)? as usize;
            let name_end = payload_cursor.checked_add(name_size).ok_or_else(|| {
                MirCodegenError::llvm("WebAssembly custom-section name overflowed usize")
            })?;
            if name_end > section_end {
                return Err(MirCodegenError::llvm(
                    "WebAssembly object contains a truncated custom-section name",
                ));
            }
            if &bytes[payload_cursor..name_end] == expected_name {
                return Ok(true);
            }
        }
        cursor = section_end;
    }
    Ok(false)
}

fn wasm_u32_leb(bytes: &[u8], cursor: &mut usize) -> Result<u32, MirCodegenError> {
    let mut result = 0_u32;
    for shift in (0..35).step_by(7) {
        let byte = *bytes.get(*cursor).ok_or_else(|| {
            MirCodegenError::llvm("WebAssembly object contains a truncated LEB128 value")
        })?;
        *cursor += 1;
        if shift == 28 && byte & 0xf0 != 0 {
            return Err(MirCodegenError::llvm(
                "WebAssembly object contains an overflowing u32 LEB128 value",
            ));
        }
        result |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(result);
        }
    }
    Err(MirCodegenError::llvm(
        "WebAssembly object contains an invalid u32 LEB128 value",
    ))
}

pub(super) fn initialize_codegen_targets() {
    unsafe extern "C" {
        fn onda_initialize_codegen_targets();
    }
    // Native and cross-target compilation share LLVM's unsynchronized registry.
    // They must use the same once guard, including the first registration.
    super::super::llvm_helpers::CODEGEN_TARGETS_INIT.get_or_init(|| unsafe {
        onda_initialize_codegen_targets();
    });
}

unsafe fn emit_object_to_bytes(
    target_machine: LLVMTargetMachineRef,
    module: LLVMModuleRef,
) -> Result<Vec<u8>, MirCodegenError> {
    let mut error_message = null_mut();
    let mut memory_buffer = null_mut();
    let status = LLVMTargetMachineEmitToMemoryBuffer(
        target_machine,
        module,
        LLVMCodeGenFileType::LLVMObjectFile,
        &mut error_message,
        &mut memory_buffer,
    );
    if status != 0 {
        let detail = if error_message.is_null() {
            "unknown object emission failure".to_owned()
        } else {
            let detail = CStr::from_ptr(error_message).to_string_lossy().into_owned();
            LLVMDisposeMessage(error_message);
            detail
        };
        return Err(MirCodegenError::llvm(format!(
            "native MIR object emission failed: {detail}"
        )));
    }
    if memory_buffer.is_null() {
        if !error_message.is_null() {
            LLVMDisposeMessage(error_message);
        }
        return Err(MirCodegenError::llvm(
            "native MIR object emission returned a null memory buffer",
        ));
    }
    let start = LLVMGetBufferStart(memory_buffer).cast::<u8>();
    let size = LLVMGetBufferSize(memory_buffer);
    let bytes = if start.is_null() || size == 0 {
        Vec::new()
    } else {
        std::slice::from_raw_parts(start, size).to_vec()
    };
    LLVMDisposeMemoryBuffer(memory_buffer);
    if !error_message.is_null() {
        LLVMDisposeMessage(error_message);
    }
    Ok(bytes)
}

pub(super) unsafe fn apply_licm_tuning(
    options: llvm_sys::transforms::pass_builder::LLVMPassBuilderOptionsRef,
    tuning: target_tuning::TargetTuning,
    opt_cap: Option<u32>,
) {
    if let Some(cap) = opt_cap {
        llvm_sys::transforms::pass_builder::LLVMPassBuilderOptionsSetLicmMssaOptCap(options, cap);
    }
    if let Some(cap) = tuning.licm_promotion_cap() {
        llvm_sys::transforms::pass_builder::LLVMPassBuilderOptionsSetLicmMssaNoAccForPromotionCap(
            options, cap,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn optimize_native_module(
    module: LLVMModuleRef,
    target_machine: LLVMTargetMachineRef,
    opt_level: LLVMCodeGenOptLevel,
    fast_math: bool,
    math: crate::FloatMathPolicy,
    layouts: &NativeLayouts,
    block_size: u32,
) -> Result<(), MirCodegenError> {
    let state_size = layouts.state.size;
    let state_align = layouts.state.alignment;
    let params_size = layouts.params.size;
    let params_align = layouts.params.alignment;
    let multi_channel_io = layouts.input_count + layouts.output_count >= 4;
    let unit_interval_state_offsets = &layouts.unit_interval_state_offsets;
    let has_state = state_size > 0;
    let triple = CStr::from_ptr(LLVMGetTarget(module)).to_string_lossy();
    let target_tuning = target_tuning::TargetTuning::for_target(target_machine, &triple);
    let strict_math = !fast_math && !math.reassociate && !math.contract && !math.no_signed_zeros;
    if target_tuning.supports_inline_math() {
        inline_math::fuse_fast_sincos_pairs(module, opt_level)?;
    }
    let mut ran_stage1 = false;
    let mut stage2_changed = false;
    if (has_state || multi_channel_io)
        && matches!(
            opt_level,
            LLVMCodeGenOptLevel::LLVMCodeGenLevelDefault
                | LLVMCodeGenOptLevel::LLVMCodeGenLevelAggressive
        )
    {
        // Run LLVM's O2/O3 module simplification pipeline (`thinlto-pre-link<O*>`)
        // as Stage 1: full inlining, SROA, CFG/LICM, GVN, CVP, and full-unrolling
        // of small constant inner loops, WITHOUT `LoopVectorize`, `SLPVectorizer`,
        // or runtime/partial `LoopUnroll`. Note that `LLVMRunPasses` with
        // `default<O2>`/`default<O3>` ignores `SetLoopVectorization(0)` /
        // `SetSLPVectorization(0)` (its parser unconditionally resets both to 1
        // for O2/O3 while keeping `SetLoopInterleaving(0)`, which would vectorize
        // inner loops in Stage 1 with `IC=1`!). Using `thinlto-pre-link<O*>`
        // avoids duplicating the late vectorization/unrolling pipeline and leaves
        // clean scalar loops for Stage 2 DSP passes and Stage 3.
        let options = llvm_sys::transforms::pass_builder::LLVMCreatePassBuilderOptions();
        apply_licm_tuning(options, target_tuning, None);
        let pre_pipeline = match opt_level {
            LLVMCodeGenOptLevel::LLVMCodeGenLevelDefault => c"thinlto-pre-link<O2>",
            _ => c"thinlto-pre-link<O3>",
        };
        let error = llvm_sys::transforms::pass_builder::LLVMRunPasses(
            module,
            pre_pipeline.as_ptr(),
            target_machine,
            options,
        );
        llvm_sys::transforms::pass_builder::LLVMDisposePassBuilderOptions(options);
        if !error.is_null() {
            return Err(codegen_diagnostic(
                super::super::jit_utils::llvm_error_to_diag(
                    "failed to run pre-settled canonicalization pipeline",
                    error,
                ),
            ));
        }
        ran_stage1 = true;
        if has_state && collapse_unit_vector_inner_loops(module, target_machine, target_tuning)? {
            stage2_changed = true;
            #[cfg(debug_assertions)]
            verify_module(module)?;
        }
        if !has_state {
            if settled_loop::parallelize_stateless_pointwise_loops(
                module,
                target_machine,
                opt_level,
                block_size,
            )? {
                stage2_changed = true;
                #[cfg(debug_assertions)]
                verify_module(module)?;
            }
        } else {
            if settled_loop::optimize_settled_loops(
                module,
                target_machine,
                opt_level,
                fast_math,
                block_size,
                target_tuning,
            )? {
                stage2_changed = true;
                #[cfg(debug_assertions)]
                verify_module(module)?;
                // Hoist newly loop-invariant expressions (e.g. settled parameter
                // gains/coefficients) out of `settled.0` before SCC distribution so
                // they are never buffered per-sample across stages.
                let licm_opts = llvm_sys::transforms::pass_builder::LLVMCreatePassBuilderOptions();
                apply_licm_tuning(licm_opts, target_tuning, Some(512));
                let licm_err = llvm_sys::transforms::pass_builder::LLVMRunPasses(
                    module,
                    c"function(instcombine<no-verify-fixpoint>,simplifycfg,loop-simplify,lcssa,loop-mssa(licm),dce)"
                        .as_ptr(),
                    target_machine,
                    licm_opts,
                );
                llvm_sys::transforms::pass_builder::LLVMDisposePassBuilderOptions(licm_opts);
                if !licm_err.is_null() {
                    return Err(codegen_diagnostic(
                        super::super::jit_utils::llvm_error_to_diag(
                            "failed to hoist post-settled invariants",
                            licm_err,
                        ),
                    ));
                }
            }
            if recurrence_reassoc::decouple_monotone_ftz_recurrences(
                module,
                opt_level,
                block_size,
                fast_math,
                unit_interval_state_offsets,
            ) {
                stage2_changed = true;
                #[cfg(debug_assertions)]
                verify_module(module)?;
            }
            let (frem_hoisted, frem_fallbacks) =
                phasor_opt::hoist_invariant_frem_loops(module, opt_level);
            if frem_hoisted {
                stage2_changed = true;
                #[cfg(debug_assertions)]
                verify_module(module)?;
            }
            let (decoupled, dd_fallbacks) = delay_decouple::decouple_sample_delays(
                module,
                target_machine,
                opt_level,
                block_size,
                target_tuning,
                &frem_fallbacks,
            )?;
            if decoupled {
                stage2_changed = true;
                #[cfg(debug_assertions)]
                verify_module(module)?;
                let clean_opts = llvm_sys::transforms::pass_builder::LLVMCreatePassBuilderOptions();
                apply_licm_tuning(clean_opts, target_tuning, Some(512));
                let clean_err = llvm_sys::transforms::pass_builder::LLVMRunPasses(
                    module,
                    c"function(instcombine<no-verify-fixpoint>,simplifycfg,loop-simplify,lcssa,loop-mssa(licm),dce)"
                        .as_ptr(),
                    target_machine,
                    clean_opts,
                );
                llvm_sys::transforms::pass_builder::LLVMDisposePassBuilderOptions(clean_opts);
                if !clean_err.is_null() {
                    return Err(codegen_diagnostic(
                        super::super::jit_utils::llvm_error_to_diag(
                            "failed to canonicalize decoupled delay loops",
                            clean_err,
                        ),
                    ));
                }
            }
            if if_convert_cheap_loop_diamonds(module, target_machine)? {
                stage2_changed = true;
                #[cfg(debug_assertions)]
                verify_module(module)?;
            }
            if split_invariant_select_loads(
                module,
                state_size,
                state_align,
                params_size,
                params_align,
            ) {
                stage2_changed = true;
                #[cfg(debug_assertions)]
                verify_module(module)?;
            }
            if loop_distribute::distribute_sample_loops(
                module,
                target_machine,
                opt_level,
                block_size,
                target_tuning,
                &dd_fallbacks,
            )? {
                stage2_changed = true;
                #[cfg(debug_assertions)]
                verify_module(module)?;
            }
        }
    }
    loop_cost::clear_deferred_unroll_metadata(module);
    if bounded_fptosi::lower_bounded_fptosi(module, opt_level, false) {
        stage2_changed = true;
    }
    if ran_stage1 {
        super::super::jit_utils::run_stage3_optimization_pipeline(
            module,
            target_machine,
            opt_level,
            target_tuning.licm_promotion_cap(),
            stage2_changed,
            disable_unroll_on_vector_math_loops,
        )
        .map_err(codegen_diagnostic)?;
    } else {
        super::super::jit_utils::run_stage3_optimization_pipeline(
            module,
            target_machine,
            opt_level,
            target_tuning.licm_promotion_cap(),
            true,
            disable_unroll_on_vector_math_loops,
        )
        .map_err(codegen_diagnostic)?;
    }
    vector_math::link_helpers(module, target_machine)?;
    bounded_fptosi::lower_bounded_fptosi(module, opt_level, true);
    // Under `--fast-math` (and `--strict-math` vector SLEEF upgrades), all inlined
    // helpers are branchless and `--fast-math` runs post-inline `slp-vectorizer`,
    // so run `inline_surviving_scalar_math` BEFORE `cascade_wavefront` and
    // `recurrence_reassoc` so `slp-vectorizer` cannot re-pack `unslp.*` cascades
    // or insert dependent `<2 x float>` SLP islands (`diode_ladder`, `biquad8`).
    // Under `FloatMathMode::Default`, `__onda_exact_tanh_f32` introduces a small-x
    // branch (turning a 1-block loop into 2 blocks) and does not run `slp-vectorizer`,
    // so run it AFTER `cascade_wavefront` so serial cascades still see a single block.
    if fast_math || strict_math {
        inline_math::inline_surviving_scalar_math(
            module,
            target_machine,
            opt_level,
            target_tuning,
            fast_math,
            strict_math,
        )?;
    }
    cascade_wavefront::optimize_cascades(module, target_machine, opt_level, target_tuning)?;
    recurrence_reassoc::minimize_recurrence_height(module, opt_level, target_tuning);
    if !fast_math && !strict_math {
        inline_math::inline_surviving_scalar_math(
            module,
            target_machine,
            opt_level,
            target_tuning,
            fast_math,
            strict_math,
        )?;
    }
    sink_overhoisted_state_loads(module, opt_level, target_tuning);
    finalize_specialized_process_dispatch(module, opt_level);
    verify_module(module)
}

/// Collapses clean, single-block, strictly-nested innermost inner loops whose
/// constant trip count is a power of two fitting in a single native SIMD vector
/// (`2..=target_tuning.native_f32_lanes()`, e.g. 8-wide TPT-SVF banks in `filter_bank`)
/// right after Stage 1 (`thinlto-pre-link<O*>`). Without this, large unit-vector
/// inner loops exceed Stage 1's full-unroll cost threshold and remain nested inside
/// the outer sample loop during Stage 2, preventing `settled_loop`, `delay_decouple`,
/// and `loop_distribute` from analyzing or splitting the outer sample loop.
unsafe fn collapse_unit_vector_inner_loops(
    module: LLVMModuleRef,
    target_machine: LLVMTargetMachineRef,
    target_tuning: target_tuning::TargetTuning,
) -> Result<bool, MirCodegenError> {
    let max_lanes = u64::from(target_tuning.native_f32_lanes());
    if max_lanes < 2 {
        return Ok(false);
    }
    let context = LLVMGetModuleContext(module);
    let loop_md_kind = LLVMGetMDKindIDInContext(context, c"llvm.loop".as_ptr(), 9);
    let mut tagged_any = false;

    let mut func = LLVMGetFirstFunction(module);
    while !func.is_null() {
        if super::llvm_ir_utils::is_process_function(func) {
            let loops = settled_loop::find_innermost_loops(func);
            for lp in loops {
                if lp.blocks.len() != 1 || lp.header != lp.latch {
                    continue;
                }
                let term = LLVMGetBasicBlockTerminator(lp.latch);
                if term.is_null() || !LLVMGetMetadata(term, loop_md_kind).is_null() {
                    continue;
                }
                let tc = if let Some(iv) = loop_distribute::match_canonical_iv(&lp) {
                    let Some(tc) = iv.const_trip_count() else {
                        continue;
                    };
                    tc
                } else {
                    let Some(tc) = match_const_preinc_trip_count(&lp) else {
                        continue;
                    };
                    tc
                };
                if tc < 2 || tc > max_lanes || !tc.is_power_of_two() {
                    continue;
                }
                // Require strict nesting inside an outer loop: `lp.header` must be
                // reachable from `lp.exit` in the function CFG.
                let mut seen = std::collections::HashSet::new();
                let mut q = std::collections::VecDeque::new();
                seen.insert(lp.exit);
                q.push_back(lp.exit);
                let mut enclosed_in_outer_loop = false;
                while let Some(cur_bb) = q.pop_front() {
                    if cur_bb == lp.header || cur_bb == lp.preheader {
                        enclosed_in_outer_loop = true;
                        break;
                    }
                    let cur_term = LLVMGetBasicBlockTerminator(cur_bb);
                    if cur_term.is_null() {
                        continue;
                    }
                    let n_succ = LLVMGetNumSuccessors(cur_term);
                    for si in 0..n_succ {
                        let succ = LLVMGetSuccessor(cur_term, si);
                        if seen.insert(succ) {
                            q.push_back(succ);
                        }
                    }
                }
                if !enclosed_in_outer_loop {
                    continue;
                }
                // Only collapse straight-line arithmetic/memory inner loops (no libm
                // or opaque calls that might fail vectorization or need scalar handling),
                // and cap forced width by the loop's widest data element so `f64`/`i64`
                // loops stay within one native SIMD register (avoiding double-pumped
                // `<8 x double>` on 256-bit AVX2).
                let mut calls_ok = true;
                let mut max_elem_bytes = 4u32;
                let note_data_type = |ty: LLVMTypeRef, max_eb: &mut u32| {
                    let elem = if LLVMGetTypeKind(ty) == llvm_sys::LLVMTypeKind::LLVMVectorTypeKind
                    {
                        LLVMGetElementType(ty)
                    } else {
                        ty
                    };
                    match LLVMGetTypeKind(elem) {
                        llvm_sys::LLVMTypeKind::LLVMDoubleTypeKind => {
                            *max_eb = (*max_eb).max(8);
                        }
                        llvm_sys::LLVMTypeKind::LLVMIntegerTypeKind => {
                            let bytes = LLVMGetIntTypeWidth(elem).div_ceil(8);
                            if bytes >= 8 {
                                *max_eb = (*max_eb).max(8);
                            }
                        }
                        _ => {}
                    }
                };
                let mut inst = LLVMGetFirstInstruction(lp.header);
                while !inst.is_null() {
                    let op = LLVMGetInstructionOpcode(inst);
                    match op {
                        llvm_sys::LLVMOpcode::LLVMLoad => {
                            note_data_type(LLVMTypeOf(inst), &mut max_elem_bytes);
                        }
                        llvm_sys::LLVMOpcode::LLVMStore => {
                            note_data_type(
                                LLVMTypeOf(LLVMGetOperand(inst, 0)),
                                &mut max_elem_bytes,
                            );
                        }
                        llvm_sys::LLVMOpcode::LLVMFAdd
                        | llvm_sys::LLVMOpcode::LLVMFSub
                        | llvm_sys::LLVMOpcode::LLVMFMul
                        | llvm_sys::LLVMOpcode::LLVMFDiv
                        | llvm_sys::LLVMOpcode::LLVMFRem
                        | llvm_sys::LLVMOpcode::LLVMFNeg
                        | llvm_sys::LLVMOpcode::LLVMFCmp
                        | llvm_sys::LLVMOpcode::LLVMFPExt
                        | llvm_sys::LLVMOpcode::LLVMFPTrunc
                        | llvm_sys::LLVMOpcode::LLVMSIToFP
                        | llvm_sys::LLVMOpcode::LLVMUIToFP => {
                            note_data_type(LLVMTypeOf(inst), &mut max_elem_bytes);
                            let n_ops = LLVMGetNumOperands(inst) as u32;
                            for oi in 0..n_ops {
                                note_data_type(
                                    LLVMTypeOf(LLVMGetOperand(inst, oi)),
                                    &mut max_elem_bytes,
                                );
                            }
                        }
                        llvm_sys::LLVMOpcode::LLVMCall => {
                            let callee = LLVMGetCalledValue(inst);
                            let name = settled_loop::fn_name(callee);
                            let vectorizable_intrinsic = LLVMGetIntrinsicID(callee) != 0
                                && (name.starts_with("llvm.fma.")
                                    || name.starts_with("llvm.fmuladd.")
                                    || name.starts_with("llvm.fabs.")
                                    || name.starts_with("llvm.minnum.")
                                    || name.starts_with("llvm.maxnum.")
                                    || name.starts_with("llvm.minimum.")
                                    || name.starts_with("llvm.maximum.")
                                    || name.starts_with("llvm.sqrt.")
                                    || name.starts_with("llvm.floor.")
                                    || name.starts_with("llvm.ceil.")
                                    || name.starts_with("llvm.round.")
                                    || name.starts_with("llvm.trunc.")
                                    || name.starts_with("llvm.rint.")
                                    || name.starts_with("llvm.copysign."));
                            if !vectorizable_intrinsic {
                                calls_ok = false;
                                break;
                            }
                            note_data_type(LLVMTypeOf(inst), &mut max_elem_bytes);
                        }
                        llvm_sys::LLVMOpcode::LLVMInvoke
                        | llvm_sys::LLVMOpcode::LLVMCallBr
                        | llvm_sys::LLVMOpcode::LLVMAtomicRMW
                        | llvm_sys::LLVMOpcode::LLVMAtomicCmpXchg
                        | llvm_sys::LLVMOpcode::LLVMFence => {
                            calls_ok = false;
                            break;
                        }
                        _ => {}
                    }
                    inst = LLVMGetNextInstruction(inst);
                }
                if !calls_ok {
                    continue;
                }
                let max_lanes_for_loop =
                    u64::from(target_tuning.native_lanes_for_elem_bytes(max_elem_bytes));
                if tc > max_lanes_for_loop {
                    continue;
                }
                loop_cost::set_loop_vectorize_width(context, term, tc as u32);
                tagged_any = true;
            }
        }
        func = LLVMGetNextFunction(func);
    }

    if !tagged_any {
        return Ok(false);
    }

    let options = llvm_sys::transforms::pass_builder::LLVMCreatePassBuilderOptions();
    apply_licm_tuning(options, target_tuning, Some(512));
    let error = llvm_sys::transforms::pass_builder::LLVMRunPasses(
        module,
        c"function(loop-vectorize<interleave-forced-only;vectorize-forced-only>,instcombine<no-verify-fixpoint>,simplifycfg,loop(loop-deletion),dse,sroa,gvn,dse,loop-simplify,lcssa,loop-mssa(licm),instcombine<no-verify-fixpoint>,dce)"
            .as_ptr(),
        target_machine,
        options,
    );
    llvm_sys::transforms::pass_builder::LLVMDisposePassBuilderOptions(options);
    if !error.is_null() {
        return Err(codegen_diagnostic(
            super::super::jit_utils::llvm_error_to_diag(
                "failed to collapse unit-vector inner loops",
                error,
            ),
        ));
    }
    Ok(true)
}

/// Match a single-block loop whose latch compares the pre-increment induction PHI
/// against a constant last index (`phi = [0, pre], [add(phi, 1), bb]`,
/// `icmp eq/ne phi, last` -> exact trip count `last + 1`), which Stage 1
/// `InstCombine` emits for counted loops like `for k in 0..8:`.
unsafe fn match_const_preinc_trip_count(lp: &settled_loop::SimpleLoop) -> Option<u64> {
    if lp.blocks.len() != 1 || lp.header != lp.latch || lp.exit_from != lp.latch {
        return None;
    }
    let bb = lp.header;
    let term = LLVMGetBasicBlockTerminator(bb);
    if term.is_null()
        || LLVMGetInstructionOpcode(term) != llvm_sys::LLVMOpcode::LLVMBr
        || LLVMGetNumSuccessors(term) != 2
    {
        return None;
    }
    let cmp = LLVMIsAInstruction(LLVMGetCondition(term));
    if cmp.is_null()
        || LLVMGetInstructionOpcode(cmp) != llvm_sys::LLVMOpcode::LLVMICmp
        || LLVMGetInstructionParent(cmp) != bb
    {
        return None;
    }
    let pred = LLVMGetICmpPredicate(cmp);
    let exits_on_eq = (pred == llvm_sys::LLVMIntPredicate::LLVMIntEQ && !lp.continue_on_true)
        || (pred == llvm_sys::LLVMIntPredicate::LLVMIntNE && lp.continue_on_true);
    if !exits_on_eq {
        return None;
    }
    let c0 = LLVMGetOperand(cmp, 0);
    let c1 = LLVMGetOperand(cmp, 1);
    let (phi, last_val) = if !LLVMIsAConstantInt(c1).is_null() {
        (c0, c1)
    } else if !LLVMIsAConstantInt(c0).is_null() {
        (c1, c0)
    } else {
        return None;
    };
    let phi_inst = LLVMIsAInstruction(phi);
    if phi_inst.is_null()
        || LLVMGetInstructionOpcode(phi_inst) != llvm_sys::LLVMOpcode::LLVMPHI
        || LLVMGetInstructionParent(phi_inst) != bb
    {
        return None;
    }
    let init = settled_loop::phi_incoming_for(phi_inst, lp.preheader)?;
    let back = settled_loop::phi_incoming_for(phi_inst, bb)?;
    if LLVMIsAConstantInt(init).is_null() || LLVMConstIntGetZExtValue(init) != 0 {
        return None;
    }
    let back_inst = LLVMIsAInstruction(back);
    if back_inst.is_null()
        || LLVMGetInstructionOpcode(back_inst) != llvm_sys::LLVMOpcode::LLVMAdd
        || LLVMGetInstructionParent(back_inst) != bb
    {
        return None;
    }
    let a = LLVMGetOperand(back_inst, 0);
    let b = LLVMGetOperand(back_inst, 1);
    let step_is_one =
        (a == phi && !LLVMIsAConstantInt(b).is_null() && LLVMConstIntGetZExtValue(b) == 1)
            || (b == phi && !LLVMIsAConstantInt(a).is_null() && LLVMConstIntGetZExtValue(a) == 1);
    if !step_is_one {
        return None;
    }
    let last = LLVMConstIntGetZExtValue(last_val);
    last.checked_add(1)
}

/// If-converts small pure-arithmetic 2-arm diamonds inside innermost sample
/// loops (`cond ? (<=5 pure FP/int ops) : (<=5 pure FP/int ops)`) into
/// branchless `select`s before `split_invariant_select_loads` and
/// `loop_distribute`.
///
/// LLVM's `SimplifyCFG` defaults to `bonus-inst-threshold=1`, which leaves
/// 3-op asymmetric envelope branches (such as `std::smoothing::LagUD` when one
/// side is constant-folded and `InstCombine` swaps `fmul` operands) as CFG
/// branches in Default/Fast math — blocking `loop_distribute` and causing
/// audio-driven branch mispredictions.
unsafe fn if_convert_cheap_loop_diamonds(
    module: LLVMModuleRef,
    target_machine: LLVMTargetMachineRef,
) -> Result<bool, MirCodegenError> {
    let context = LLVMGetModuleContext(module);
    let mut changed_any = false;

    let is_speculatable_pure_op = |inst: LLVMValueRef| -> bool {
        let op = LLVMGetInstructionOpcode(inst);
        match op {
            llvm_sys::LLVMOpcode::LLVMFAdd
            | llvm_sys::LLVMOpcode::LLVMFSub
            | llvm_sys::LLVMOpcode::LLVMFMul
            | llvm_sys::LLVMOpcode::LLVMFNeg
            | llvm_sys::LLVMOpcode::LLVMFCmp
            | llvm_sys::LLVMOpcode::LLVMSelect
            | llvm_sys::LLVMOpcode::LLVMAdd
            | llvm_sys::LLVMOpcode::LLVMSub
            | llvm_sys::LLVMOpcode::LLVMMul
            | llvm_sys::LLVMOpcode::LLVMAnd
            | llvm_sys::LLVMOpcode::LLVMOr
            | llvm_sys::LLVMOpcode::LLVMXor
            | llvm_sys::LLVMOpcode::LLVMICmp
            | llvm_sys::LLVMOpcode::LLVMSIToFP
            | llvm_sys::LLVMOpcode::LLVMUIToFP
            | llvm_sys::LLVMOpcode::LLVMZExt
            | llvm_sys::LLVMOpcode::LLVMSExt
            | llvm_sys::LLVMOpcode::LLVMTrunc
            | llvm_sys::LLVMOpcode::LLVMFPExt
            | llvm_sys::LLVMOpcode::LLVMFPTrunc => true,
            llvm_sys::LLVMOpcode::LLVMCall => {
                let callee = LLVMGetCalledValue(inst);
                if LLVMGetIntrinsicID(callee) == 0 {
                    return false;
                }
                let name = settled_loop::fn_name(callee);
                name.starts_with("llvm.fma.")
                    || name.starts_with("llvm.fmuladd.")
                    || name.starts_with("llvm.fabs.")
                    || name.starts_with("llvm.minnum.")
                    || name.starts_with("llvm.maxnum.")
                    || name.starts_with("llvm.minimum.")
                    || name.starts_with("llvm.maximum.")
                    || name.starts_with("llvm.copysign.")
            }
            _ => false,
        }
    };

    let collect_pure_arm =
        |arm_bb: LLVMBasicBlockRef, merge_bb: LLVMBasicBlockRef| -> Option<Vec<LLVMValueRef>> {
            let term = LLVMGetBasicBlockTerminator(arm_bb);
            if term.is_null()
                || LLVMGetInstructionOpcode(term) != llvm_sys::LLVMOpcode::LLVMBr
                || LLVMGetNumSuccessors(term) != 1
                || LLVMGetSuccessor(term, 0) != merge_bb
            {
                return None;
            }
            let mut insts = Vec::new();
            let mut cur = LLVMGetFirstInstruction(arm_bb);
            while !cur.is_null() && cur != term {
                if LLVMGetInstructionOpcode(cur) == llvm_sys::LLVMOpcode::LLVMPHI
                    || !is_speculatable_pure_op(cur)
                {
                    return None;
                }
                let mut u = LLVMGetFirstUse(cur);
                while !u.is_null() {
                    let ui = LLVMIsAInstruction(LLVMGetUser(u));
                    if ui.is_null() {
                        return None;
                    }
                    let up = LLVMGetInstructionParent(ui);
                    if up != arm_bb
                        && !(up == merge_bb
                            && LLVMGetInstructionOpcode(ui) == llvm_sys::LLVMOpcode::LLVMPHI)
                    {
                        return None;
                    }
                    u = LLVMGetNextUse(u);
                }
                insts.push(cur);
                if insts.len() > 5 {
                    return None;
                }
                cur = LLVMGetNextInstruction(cur);
            }
            Some(insts)
        };

    let mut func = LLVMGetFirstFunction(module);
    while !func.is_null() {
        if super::llvm_ir_utils::is_process_function(func) {
            let mut fn_changed = false;
            for _ in 0..8 {
                // Build predecessor counts across `func`.
                let mut pred_counts: std::collections::HashMap<LLVMBasicBlockRef, usize> =
                    std::collections::HashMap::new();
                let mut scan_bb = LLVMGetFirstBasicBlock(func);
                while !scan_bb.is_null() {
                    let t = LLVMGetBasicBlockTerminator(scan_bb);
                    if !t.is_null() {
                        let ns = LLVMGetNumSuccessors(t);
                        for si in 0..ns {
                            *pred_counts.entry(LLVMGetSuccessor(t, si)).or_insert(0) += 1;
                        }
                    }
                    scan_bb = LLVMGetNextBasicBlock(scan_bb);
                }

                let loops = settled_loop::find_innermost_loops(func);
                let mut converted_one = false;
                for lp in loops {
                    if lp.blocks.len() < 3 || lp.blocks.len() > 24 {
                        continue;
                    }
                    for &pred_bb in &lp.blocks {
                        let term = LLVMGetBasicBlockTerminator(pred_bb);
                        if term.is_null()
                            || LLVMGetInstructionOpcode(term) != llvm_sys::LLVMOpcode::LLVMBr
                            || LLVMGetNumSuccessors(term) != 2
                        {
                            continue;
                        }
                        let then_bb = LLVMGetSuccessor(term, 0);
                        let else_bb = LLVMGetSuccessor(term, 1);
                        if then_bb == else_bb
                            || then_bb == lp.header
                            || else_bb == lp.header
                            || !lp.block_set.contains(&then_bb)
                            || !lp.block_set.contains(&else_bb)
                            || pred_counts.get(&then_bb).copied() != Some(1)
                            || pred_counts.get(&else_bb).copied() != Some(1)
                        {
                            continue;
                        }
                        let then_term = LLVMGetBasicBlockTerminator(then_bb);
                        let else_term = LLVMGetBasicBlockTerminator(else_bb);
                        if then_term.is_null()
                            || else_term.is_null()
                            || LLVMGetInstructionOpcode(then_term) != llvm_sys::LLVMOpcode::LLVMBr
                            || LLVMGetInstructionOpcode(else_term) != llvm_sys::LLVMOpcode::LLVMBr
                            || LLVMGetNumSuccessors(then_term) != 1
                            || LLVMGetNumSuccessors(else_term) != 1
                        {
                            continue;
                        }
                        let merge_bb = LLVMGetSuccessor(then_term, 0);
                        if merge_bb != LLVMGetSuccessor(else_term, 0)
                            || !lp.block_set.contains(&merge_bb)
                            || merge_bb == lp.header
                            || merge_bb == pred_bb
                            || merge_bb == then_bb
                            || merge_bb == else_bb
                        {
                            continue;
                        }
                        let (Some(then_insts), Some(else_insts)) = (
                            collect_pure_arm(then_bb, merge_bb),
                            collect_pure_arm(else_bb, merge_bb),
                        ) else {
                            continue;
                        };
                        if then_insts.len() + else_insts.len() > 8 {
                            continue;
                        }
                        // Ensure every PHI in `merge_bb` has both `then_bb` and `else_bb`.
                        let merge_phis = settled_loop::header_phis(merge_bb);
                        let mut phi_pairs = Vec::with_capacity(merge_phis.len());
                        let mut phis_ok = true;
                        for &phi in &merge_phis {
                            let Some(tv) = settled_loop::phi_incoming_for(phi, then_bb) else {
                                phis_ok = false;
                                break;
                            };
                            let Some(ev) = settled_loop::phi_incoming_for(phi, else_bb) else {
                                phis_ok = false;
                                break;
                            };
                            phi_pairs.push((phi, tv, ev));
                        }
                        if !phis_ok {
                            continue;
                        }

                        let cond = LLVMGetCondition(term);
                        let b =
                            OwnedLlvm::new(LLVMCreateBuilderInContext(context), LLVMDisposeBuilder);
                        LLVMPositionBuilderBefore(b.get(), term);

                        let clone_arm = |insts: &[LLVMValueRef]| -> std::collections::HashMap<
                            LLVMValueRef,
                            LLVMValueRef,
                        > {
                            let mut map = std::collections::HashMap::with_capacity(insts.len());
                            for &orig in insts {
                                let cloned = clone_speculative_inst_without_poison_flags(
                                    b.get(),
                                    orig,
                                    &map,
                                );
                                map.insert(orig, cloned);
                            }
                            map
                        };

                        let tmap = clone_arm(&then_insts);
                        let emap = clone_arm(&else_insts);
                        let merge_sole_preds = pred_counts.get(&merge_bb).copied() == Some(2);

                        for (phi, tv, ev) in phi_pairs {
                            let tv_m = tmap.get(&tv).copied().unwrap_or(tv);
                            let ev_m = emap.get(&ev).copied().unwrap_or(ev);
                            let sel = if tv_m == ev_m {
                                tv_m
                            } else {
                                LLVMBuildSelect(b.get(), cond, tv_m, ev_m, c"ifcv.sel".as_ptr())
                            };
                            if merge_sole_preds && LLVMCountIncoming(phi) == 2 {
                                LLVMReplaceAllUsesWith(phi, sel);
                                LLVMInstructionEraseFromParent(phi);
                            } else {
                                let pb = OwnedLlvm::new(
                                    LLVMCreateBuilderInContext(context),
                                    LLVMDisposeBuilder,
                                );
                                LLVMPositionBuilderBefore(pb.get(), phi);
                                let fresh =
                                    LLVMBuildPhi(pb.get(), LLVMTypeOf(phi), c"ifcv.p".as_ptr());
                                let n = LLVMCountIncoming(phi);
                                let mut vals = Vec::with_capacity(n as usize);
                                let mut bbs = Vec::with_capacity(n as usize);
                                for i in 0..n {
                                    let ib = LLVMGetIncomingBlock(phi, i);
                                    if ib == then_bb || ib == else_bb {
                                        continue;
                                    }
                                    vals.push(LLVMGetIncomingValue(phi, i));
                                    bbs.push(ib);
                                }
                                vals.push(sel);
                                bbs.push(pred_bb);
                                LLVMAddIncoming(
                                    fresh,
                                    vals.as_mut_ptr(),
                                    bbs.as_mut_ptr(),
                                    vals.len() as u32,
                                );
                                LLVMReplaceAllUsesWith(phi, fresh);
                                LLVMInstructionEraseFromParent(phi);
                            }
                        }

                        LLVMBuildBr(b.get(), merge_bb);
                        LLVMInstructionEraseFromParent(term);
                        super::llvm_ir_utils::erase_basic_block_safely(then_bb);
                        super::llvm_ir_utils::erase_basic_block_safely(else_bb);

                        converted_one = true;
                        fn_changed = true;
                        break;
                    }
                    if converted_one {
                        break;
                    }
                }
                if !converted_one {
                    break;
                }
            }
            if fn_changed {
                super::llvm_ir_utils::run_function_passes(
                    func,
                    c"simplifycfg,instcombine<no-verify-fixpoint>,loop-simplify,lcssa",
                    target_machine,
                    "failed to simplify if-converted loop diamonds",
                )?;
                changed_any = true;
            }
        }
        func = LLVMGetNextFunction(func);
    }
    Ok(changed_any)
}

/// Splits `load T, ptr (select i1 %cond, ptr %p1, ptr %p2)` inside single-block
/// innermost sample loops into `select i1 %cond, T (preheader load %p1), T (preheader load %p2)`
/// whenever both `%p1` and `%p2` are in-bounds constant-offset pointers into read-only
/// `%params` or untouched `%state` slots (e.g. attack/release pole selection in `exciter`).
/// This eliminates a per-sample memory load and removes the `MemAccess::Unknown` barrier
/// that otherwise blocks `loop_distribute`.
unsafe fn split_invariant_select_loads(
    module: LLVMModuleRef,
    state_size: usize,
    state_align: usize,
    params_size: usize,
    params_align: usize,
) -> bool {
    let context = LLVMGetModuleContext(module);
    let data_layout = LLVMGetModuleDataLayout(module);
    let mut changed = false;
    let mut func = LLVMGetFirstFunction(module);
    while !func.is_null() {
        if super::llvm_ir_utils::is_process_function(func) && LLVMCountParams(func) >= 4 {
            let state_param = LLVMGetParam(func, 0);
            let params_param = LLVMGetParam(func, 1);
            let audio_in_param = LLVMGetParam(func, 2);
            let audio_out_param = LLVMGetParam(func, 3);
            let loops = settled_loop::find_innermost_loops(func);
            for lp in loops {
                if lp.blocks.len() != 1 {
                    continue;
                }
                let pre_term = LLVMGetBasicBlockTerminator(lp.preheader);
                if pre_term.is_null() || LLVMGetNumSuccessors(pre_term) != 1 {
                    continue;
                }
                let bb = lp.header;
                // Collect all byte intervals written to `%state` inside `bb`.
                let mut state_unsafe = false;
                let mut written_state_ranges: Vec<(u64, u64)> = Vec::new();
                let mut scan = LLVMGetFirstInstruction(bb);
                while !scan.is_null() {
                    match LLVMGetInstructionOpcode(scan) {
                        llvm_sys::LLVMOpcode::LLVMStore => {
                            let stored_val = LLVMGetOperand(scan, 0);
                            let dest_ptr = LLVMGetOperand(scan, 1);
                            let underlying = strip_casts_and_geps(dest_ptr);
                            if !is_ptr_disjoint_from_state(
                                underlying,
                                params_param,
                                audio_in_param,
                                audio_out_param,
                            ) {
                                if underlying == state_param {
                                    if let (Some((_, off)), Some(sz)) = (
                                        resolve_const_base_offset(data_layout, dest_ptr),
                                        store_byte_size(data_layout, LLVMTypeOf(stored_val)),
                                    ) {
                                        if off >= 0 {
                                            let start = off as u64;
                                            if let Some(end) = start.checked_add(sz) {
                                                written_state_ranges.push((start, end));
                                            } else {
                                                state_unsafe = true;
                                            }
                                        } else {
                                            state_unsafe = true;
                                        }
                                    } else {
                                        state_unsafe = true;
                                    }
                                } else {
                                    state_unsafe = true;
                                }
                            }
                        }
                        llvm_sys::LLVMOpcode::LLVMCall => {
                            let cname = settled_loop::fn_name(LLVMGetCalledValue(scan));
                            if !is_memory_readnone_intrinsic_call(scan)
                                && !settled_loop::is_pure_math_callee_name(&cname)
                            {
                                state_unsafe = true;
                            }
                        }
                        llvm_sys::LLVMOpcode::LLVMInvoke
                        | llvm_sys::LLVMOpcode::LLVMCallBr
                        | llvm_sys::LLVMOpcode::LLVMAtomicRMW
                        | llvm_sys::LLVMOpcode::LLVMAtomicCmpXchg
                        | llvm_sys::LLVMOpcode::LLVMFence => {
                            state_unsafe = true;
                        }
                        _ => {}
                    }
                    scan = LLVMGetNextInstruction(scan);
                }

                let safe_invariant_ptr_align =
                    |ptr: LLVMValueRef, load_bytes: u64| -> Option<u32> {
                        if settled_loop::is_defined_in_loop(ptr, &lp.block_set) {
                            return None;
                        }
                        let (base, off) = resolve_const_base_offset(data_layout, ptr)?;
                        if off < 0 {
                            return None;
                        }
                        let start = off as u64;
                        let end = start.checked_add(load_bytes)?;
                        let offset_usize = usize::try_from(start).ok()?;
                        if base == params_param && end <= params_size as u64 {
                            Some(alignment_at_byte_offset(params_align.max(1), offset_usize) as u32)
                        } else if base == state_param
                            && !state_unsafe
                            && end <= state_size as u64
                            && !written_state_ranges
                                .iter()
                                .any(|&(ws, we)| start < we && ws < end)
                        {
                            Some(alignment_at_byte_offset(state_align.max(1), offset_usize) as u32)
                        } else {
                            None
                        }
                    };

                let mut to_rewrite = Vec::new();
                let mut inst = LLVMGetFirstInstruction(bb);
                while !inst.is_null() {
                    if LLVMGetInstructionOpcode(inst) == llvm_sys::LLVMOpcode::LLVMLoad
                        && LLVMGetVolatile(inst) == 0
                        && LLVMGetOrdering(inst)
                            == llvm_sys::LLVMAtomicOrdering::LLVMAtomicOrderingNotAtomic
                    {
                        let ptr = LLVMGetOperand(inst, 0);
                        let sel = LLVMIsAInstruction(ptr);
                        if !sel.is_null()
                            && LLVMGetInstructionOpcode(sel) == llvm_sys::LLVMOpcode::LLVMSelect
                        {
                            if let Some(load_bytes) = store_byte_size(data_layout, LLVMTypeOf(inst))
                            {
                                let p1 = LLVMGetOperand(sel, 1);
                                let p2 = LLVMGetOperand(sel, 2);
                                if let (Some(a1), Some(a2)) = (
                                    safe_invariant_ptr_align(p1, load_bytes),
                                    safe_invariant_ptr_align(p2, load_bytes),
                                ) {
                                    to_rewrite.push((inst, sel, p1, a1, p2, a2));
                                }
                            }
                        }
                    }
                    inst = LLVMGetNextInstruction(inst);
                }
                if to_rewrite.is_empty() {
                    continue;
                }
                let pre_b = OwnedLlvm::new(LLVMCreateBuilderInContext(context), LLVMDisposeBuilder);
                let lp_b = OwnedLlvm::new(LLVMCreateBuilderInContext(context), LLVMDisposeBuilder);
                LLVMPositionBuilderBefore(pre_b.get(), pre_term);
                for (ld_inst, sel_inst, p1, a1, p2, a2) in to_rewrite {
                    let ty = LLVMTypeOf(ld_inst);
                    let orig_align = LLVMGetAlignment(ld_inst);
                    let v1 = LLVMBuildLoad2(pre_b.get(), ty, p1, c"selsplit.t".as_ptr());
                    let v2 = LLVMBuildLoad2(pre_b.get(), ty, p2, c"selsplit.f".as_ptr());
                    let align1 = if orig_align > 0 {
                        orig_align.min(a1)
                    } else {
                        a1
                    }
                    .max(1);
                    let align2 = if orig_align > 0 {
                        orig_align.min(a2)
                    } else {
                        a2
                    }
                    .max(1);
                    LLVMSetAlignment(v1, align1);
                    LLVMSetAlignment(v2, align2);
                    LLVMPositionBuilderBefore(lp_b.get(), ld_inst);
                    let dbg = llvm_sys::debuginfo::LLVMInstructionGetDebugLoc(ld_inst);
                    LLVMSetCurrentDebugLocation2(lp_b.get(), dbg);
                    let cond = LLVMGetOperand(sel_inst, 0);
                    let repl = LLVMBuildSelect(lp_b.get(), cond, v1, v2, c"selsplit.v".as_ptr());
                    LLVMReplaceAllUsesWith(ld_inst, repl);
                    LLVMInstructionEraseFromParent(ld_inst);
                    if LLVMGetFirstUse(sel_inst).is_null() {
                        LLVMInstructionEraseFromParent(sel_inst);
                    }
                    changed = true;
                }
            }
        }
        func = LLVMGetNextFunction(func);
    }
    changed
}

/// Attaches `llvm.loop.unroll.disable` to innermost vector loops calling opaque
/// external vector transcendental declarations (`@Sleef_*` or `@llvm.{sin,cos,tan,tanh,exp,exp2,log,pow}.v*`)
/// right before Stage-3 `LoopUnroll`. Without this, `LoopUnroll` sees ~2-instruction
/// external call declarations and full-unrolls 8x–32x copies of what later expand into
/// ~25-instruction FMA vector kernels (`additive64`, `compressor`, `tanh_drive`),
/// blowing out YMM registers and I-cache.
unsafe fn disable_unroll_on_vector_math_loops(module: LLVMModuleRef) {
    let context = LLVMGetModuleContext(module);
    let mut func = LLVMGetFirstFunction(module);
    while !func.is_null() {
        if LLVMIsDeclaration(func) == 0 {
            let loops = settled_loop::find_innermost_loops(func);
            for lp in loops {
                let mut has_runtime_vec_math_call = false;
                'scan: for &bb in &lp.blocks {
                    let mut inst = LLVMGetFirstInstruction(bb);
                    while !inst.is_null() {
                        if LLVMGetInstructionOpcode(inst) == llvm_sys::LLVMOpcode::LLVMCall {
                            let callee = LLVMGetCalledValue(inst);
                            let name = settled_loop::fn_name(callee);
                            let is_sleef = name.starts_with("Sleef_");
                            let is_vec_transcendental = LLVMGetTypeKind(LLVMTypeOf(inst))
                                == llvm_sys::LLVMTypeKind::LLVMVectorTypeKind
                                && (name.starts_with("llvm.sin.v")
                                    || name.starts_with("llvm.cos.v")
                                    || name.starts_with("llvm.tan.v")
                                    || name.starts_with("llvm.tanh.v")
                                    || name.starts_with("llvm.exp.v")
                                    || name.starts_with("llvm.exp2.v")
                                    || name.starts_with("llvm.log.v")
                                    || name.starts_with("llvm.log2.v")
                                    || name.starts_with("llvm.log10.v")
                                    || name.starts_with("llvm.pow.v"));
                            if is_sleef || is_vec_transcendental {
                                // Only disable unrolling when at least one operand depends on
                                // runtime data (loads, parameters, non-constant PHIs). Pure
                                // constant-index trig loops (`sin(f32(i) * 0.1)`) should still
                                // unroll so every call constant-folds away completely.
                                let n_args = LLVMGetNumOperands(inst).saturating_sub(1) as u32;
                                let all_const_foldable = (0..n_args).all(|ai| {
                                    is_const_iv_derived(LLVMGetOperand(inst, ai), &lp, 16)
                                });
                                if !all_const_foldable {
                                    has_runtime_vec_math_call = true;
                                    break 'scan;
                                }
                            }
                        }
                        inst = LLVMGetNextInstruction(inst);
                    }
                }
                if has_runtime_vec_math_call {
                    let term = LLVMGetBasicBlockTerminator(lp.latch);
                    if !term.is_null() {
                        loop_cost::add_loop_metadata_tag(context, term, "llvm.loop.unroll.disable");
                    }
                }
            }
        }
        func = LLVMGetNextFunction(func);
    }
}

/// Returns `true` if `val` is built solely from compile-time constants and
/// constant-initialized integer induction PHIs of `lp` (so full-unrolling `lp`
/// will constant-fold any pure math call on `val`).
unsafe fn is_const_iv_derived(val: LLVMValueRef, lp: &settled_loop::SimpleLoop, depth: u8) -> bool {
    if !LLVMIsAConstant(val).is_null() {
        return true;
    }
    if depth == 0 {
        return false;
    }
    let inst = LLVMIsAInstruction(val);
    if inst.is_null() {
        return false;
    }
    match LLVMGetInstructionOpcode(inst) {
        llvm_sys::LLVMOpcode::LLVMPHI => {
            if LLVMGetInstructionParent(inst) != lp.header {
                return false;
            }
            let ty = LLVMTypeOf(inst);
            let is_int_or_int_vec = LLVMGetTypeKind(ty)
                == llvm_sys::LLVMTypeKind::LLVMIntegerTypeKind
                || (LLVMGetTypeKind(ty) == llvm_sys::LLVMTypeKind::LLVMVectorTypeKind
                    && LLVMGetTypeKind(LLVMGetElementType(ty))
                        == llvm_sys::LLVMTypeKind::LLVMIntegerTypeKind);
            if !is_int_or_int_vec {
                return false;
            }
            let Some(init) = settled_loop::phi_incoming_for(inst, lp.preheader) else {
                return false;
            };
            let Some(back) = settled_loop::phi_incoming_for(inst, lp.latch) else {
                return false;
            };
            if LLVMIsAConstant(init).is_null() {
                return false;
            }
            let binst = LLVMIsAInstruction(back);
            if binst.is_null() || LLVMGetInstructionOpcode(binst) != llvm_sys::LLVMOpcode::LLVMAdd {
                return false;
            }
            let a = LLVMGetOperand(binst, 0);
            let b = LLVMGetOperand(binst, 1);
            (a == inst && !LLVMIsAConstant(b).is_null())
                || (b == inst && !LLVMIsAConstant(a).is_null())
        }
        llvm_sys::LLVMOpcode::LLVMLoad
        | llvm_sys::LLVMOpcode::LLVMCall
        | llvm_sys::LLVMOpcode::LLVMInvoke => false,
        _ => {
            let n = LLVMGetNumOperands(inst) as u32;
            (0..n).all(|oi| is_const_iv_derived(LLVMGetOperand(inst, oi), lp, depth - 1))
        }
    }
}

/// Finalizes specialized process dispatch (`onda_process` -> `onda_process.full`
/// and `onda_process.segmented`) after Stage 1–3 IPO and DSP passes finish:
/// 1. Restores `internal` linkage and default visibility on `.full`/`.segmented`
///    now that all 12-parameter DSP passes have finished.
/// 2. Undoes `IPSCCP`/`DeadArgumentElimination` `poison` argument substitution
///    and `SimplifyCFG` `common.ret` merging (both `phi`-merged and constant-
///    folded `ret i32 0`) so both dispatch arms end in direct `tail call` + `ret`.
/// 3. At `opt_level != O0`, trims trailing unused parameters (`prefix_len..12`)
///    from `.full` and `.segmented` while keeping the exact C-ABI parameter
///    prefix (`0..prefix_len`), enabling a zero-frame 7-instruction sibling
///    tail-call dispatcher across Linux x86-64, Windows x64, and macOS ARM64
///    without dead stack-argument loads, pre-dispatch XMM6–15 spills, or
///    32-byte-realignment TCO failures.
unsafe fn finalize_specialized_process_dispatch(
    module: LLVMModuleRef,
    opt_level: LLVMCodeGenOptLevel,
) {
    let proc_fn = LLVMGetNamedFunction(module, c"onda_process".as_ptr());
    let trim_trailing = opt_level != LLVMCodeGenOptLevel::LLVMCodeGenLevelNone;
    // If Stage 1–3 O3 proved `onda_process.segmented` never reads `flags`
    // (param 6), the processor's behavior is independent of `flags`, so drop
    // the `flags == PROCESSOR_FULL_BLOCK` check in `onda_process` to avoid a
    // stack-argument load (`[rsp+8]` on Linux x64 / `[rsp+0x38]` on Windows
    // x64) and an extra branch on every process call.
    if trim_trailing && !proc_fn.is_null() && LLVMIsDeclaration(proc_fn) == 0 {
        let seg_fn = LLVMGetNamedFunction(module, c"onda_process.segmented".as_ptr());
        if !seg_fn.is_null()
            && LLVMIsDeclaration(seg_fn) == 0
            && LLVMCountParams(seg_fn) > 6
            && LLVMGetFirstUse(LLVMGetParam(seg_fn, 6)).is_null()
        {
            drop_dead_flags_dispatch_check(proc_fn);
        }
    }
    for helper_name in [c"onda_process.full", c"onda_process.segmented"] {
        let helper = LLVMGetNamedFunction(module, helper_name.as_ptr());
        if helper.is_null() || LLVMIsDeclaration(helper) != 0 {
            continue;
        }
        LLVMSetVisibility(helper, llvm_sys::LLVMVisibility::LLVMDefaultVisibility);
        LLVMSetLinkage(helper, llvm_sys::LLVMLinkage::LLVMInternalLinkage);
        if proc_fn.is_null() || LLVMIsDeclaration(proc_fn) != 0 {
            continue;
        }
        let direct_calls = restore_direct_process_tail_calls(module, proc_fn, helper);
        if trim_trailing && !direct_calls.is_empty() {
            trim_trailing_unused_process_params(
                module,
                proc_fn,
                helper,
                helper_name,
                &direct_calls,
            );
        }
    }
}

unsafe fn drop_dead_flags_dispatch_check(proc_fn: LLVMValueRef) {
    if LLVMCountParams(proc_fn) <= 6 {
        return;
    }
    let flags_param = LLVMGetParam(proc_fn, 6);
    let entry = LLVMGetEntryBasicBlock(proc_fn);
    if entry.is_null() {
        return;
    }
    let mut inst = LLVMGetFirstInstruction(entry);
    while !inst.is_null() {
        let next = LLVMGetNextInstruction(inst);
        if LLVMGetInstructionOpcode(inst) == llvm_sys::LLVMOpcode::LLVMICmp
            && LLVMGetICmpPredicate(inst) == llvm_sys::LLVMIntPredicate::LLVMIntEQ
            && LLVMGetNumOperands(inst) == 2
        {
            let op0 = LLVMGetOperand(inst, 0);
            let op1 = LLVMGetOperand(inst, 1);
            let other_cmp = if op0 == flags_param {
                Some(op1)
            } else if op1 == flags_param {
                Some(op0)
            } else {
                None
            };
            let is_eq_full_block = other_cmp.is_some_and(|c| {
                !LLVMIsAConstantInt(c).is_null()
                    && LLVMConstIntGetZExtValue(c) == onda_mir::PROCESSOR_FULL_BLOCK as u64
            });
            if !is_eq_full_block {
                inst = next;
                continue;
            }
            if let Some(and_inst) = super::llvm_ir_utils::single_inst_user(inst) {
                if LLVMGetInstructionOpcode(and_inst) == llvm_sys::LLVMOpcode::LLVMAnd
                    && LLVMGetNumOperands(and_inst) == 2
                {
                    let lhs = LLVMGetOperand(and_inst, 0);
                    let rhs = LLVMGetOperand(and_inst, 1);
                    let other = if lhs == inst { rhs } else { lhs };
                    LLVMReplaceAllUsesWith(and_inst, other);
                    LLVMInstructionEraseFromParent(and_inst);
                    LLVMInstructionEraseFromParent(inst);
                    return;
                }
            }
        }
        inst = next;
    }
}

unsafe fn restore_direct_process_tail_calls(
    module: LLVMModuleRef,
    proc_fn: LLVMValueRef,
    helper: LLVMValueRef,
) -> Vec<LLVMValueRef> {
    let n_params = LLVMCountParams(proc_fn);
    if n_params == 0 || LLVMCountParams(helper) != n_params {
        return Vec::new();
    }
    let context = LLVMGetModuleContext(module);
    let mut direct_calls = Vec::new();
    let mut bb = LLVMGetFirstBasicBlock(proc_fn);
    while !bb.is_null() {
        let mut inst = LLVMGetFirstInstruction(bb);
        while !inst.is_null() {
            if LLVMGetInstructionOpcode(inst) == llvm_sys::LLVMOpcode::LLVMCall
                && LLVMGetCalledValue(inst) == helper
                && LLVMGetNumArgOperands(inst) == n_params
            {
                for i in 0..n_params {
                    LLVMSetOperand(inst, i, LLVMGetParam(proc_fn, i));
                }
                LLVMSetTailCall(inst, 1);
                direct_calls.push(inst);

                // If `SimplifyCFG` merged `ret i32 %status` into a shared
                // return block (`common.ret` with either a `phi` + `ret` or a
                // constant-folded `ret i32 0`), split `ret i32 %status` back
                // into this block so LLVM lowers the call as a sibling jump.
                let term = LLVMGetBasicBlockTerminator(bb);
                let next = LLVMGetNextInstruction(inst);
                if next == term
                    && !term.is_null()
                    && LLVMGetInstructionOpcode(term) == llvm_sys::LLVMOpcode::LLVMBr
                    && LLVMGetNumSuccessors(term) == 1
                {
                    let merge_bb = LLVMGetSuccessor(term, 0);
                    let merge_first = LLVMGetFirstInstruction(merge_bb);
                    let merge_term = LLVMGetBasicBlockTerminator(merge_bb);
                    if !merge_first.is_null()
                        && merge_first == merge_term
                        && LLVMGetInstructionOpcode(merge_term) == llvm_sys::LLVMOpcode::LLVMRet
                        && LLVMGetNumOperands(merge_term) == 1
                        && (LLVMGetFirstUse(inst).is_null()
                            || (LLVMGetOperand(merge_term, 0) == inst
                                && super::llvm_ir_utils::has_single_use(inst)))
                    {
                        let b = LLVMCreateBuilderInContext(context);
                        LLVMPositionBuilderBefore(b, term);
                        let dbg = llvm_sys::debuginfo::LLVMInstructionGetDebugLoc(term);
                        LLVMSetCurrentDebugLocation2(b, dbg);
                        LLVMBuildRet(b, inst);
                        LLVMInstructionEraseFromParent(term);
                        LLVMDisposeBuilder(b);
                        if !block_has_predecessors(proc_fn, merge_bb) {
                            super::llvm_ir_utils::erase_basic_block_safely(merge_bb);
                        }
                        break;
                    } else if !merge_first.is_null()
                        && LLVMGetInstructionOpcode(merge_first) == llvm_sys::LLVMOpcode::LLVMPHI
                        && LLVMGetNextInstruction(merge_first) == merge_term
                        && !merge_term.is_null()
                        && LLVMGetInstructionOpcode(merge_term) == llvm_sys::LLVMOpcode::LLVMRet
                        && LLVMGetNumOperands(merge_term) == 1
                        && LLVMGetOperand(merge_term, 0) == merge_first
                        && super::llvm_ir_utils::has_single_use(inst)
                    {
                        let incoming_count = LLVMCountIncoming(merge_first);
                        let mut kept_vals = Vec::with_capacity(incoming_count as usize);
                        let mut kept_bbs = Vec::with_capacity(incoming_count as usize);
                        let mut matched_edge = false;
                        for idx in 0..incoming_count {
                            let inc_bb = LLVMGetIncomingBlock(merge_first, idx);
                            let inc_val = LLVMGetIncomingValue(merge_first, idx);
                            if inc_bb == bb && inc_val == inst {
                                matched_edge = true;
                            } else {
                                kept_vals.push(inc_val);
                                kept_bbs.push(inc_bb);
                            }
                        }
                        if matched_edge {
                            let b = LLVMCreateBuilderInContext(context);
                            LLVMPositionBuilderBefore(b, term);
                            let dbg = llvm_sys::debuginfo::LLVMInstructionGetDebugLoc(term);
                            LLVMSetCurrentDebugLocation2(b, dbg);
                            LLVMBuildRet(b, inst);
                            LLVMInstructionEraseFromParent(term);

                            if kept_vals.is_empty() {
                                LLVMDisposeBuilder(b);
                                if !block_has_predecessors(proc_fn, merge_bb) {
                                    super::llvm_ir_utils::erase_basic_block_safely(merge_bb);
                                }
                            } else if kept_vals.len() == 1 {
                                LLVMReplaceAllUsesWith(merge_first, kept_vals[0]);
                                LLVMInstructionEraseFromParent(merge_first);
                                LLVMDisposeBuilder(b);
                            } else {
                                LLVMPositionBuilderBefore(b, merge_first);
                                let new_phi = LLVMBuildPhi(
                                    b,
                                    LLVMTypeOf(merge_first),
                                    c"common.ret.op".as_ptr(),
                                );
                                LLVMAddIncoming(
                                    new_phi,
                                    kept_vals.as_mut_ptr(),
                                    kept_bbs.as_mut_ptr(),
                                    kept_vals.len() as u32,
                                );
                                LLVMReplaceAllUsesWith(merge_first, new_phi);
                                LLVMInstructionEraseFromParent(merge_first);
                                LLVMDisposeBuilder(b);
                            }
                            break;
                        }
                    }
                }
            }
            inst = LLVMGetNextInstruction(inst);
        }
        bb = LLVMGetNextBasicBlock(bb);
    }
    direct_calls
}

unsafe fn block_has_predecessors(func: LLVMValueRef, target: LLVMBasicBlockRef) -> bool {
    let mut bb = LLVMGetFirstBasicBlock(func);
    while !bb.is_null() {
        let term = LLVMGetBasicBlockTerminator(bb);
        if !term.is_null() {
            let n = LLVMGetNumSuccessors(term);
            for i in 0..n {
                if LLVMGetSuccessor(term, i) == target {
                    return true;
                }
            }
        }
        bb = LLVMGetNextBasicBlock(bb);
    }
    false
}

unsafe fn copy_function_attr_index(
    src: LLVMValueRef,
    dst: LLVMValueRef,
    index: llvm_sys::LLVMAttributeIndex,
) {
    let count = LLVMGetAttributeCountAtIndex(src, index) as usize;
    if count == 0 {
        return;
    }
    let mut attrs = vec![null_mut(); count];
    LLVMGetAttributesAtIndex(src, index, attrs.as_mut_ptr());
    for attr in attrs {
        LLVMAddAttributeAtIndex(dst, index, attr);
    }
}

/// Trim trailing unused parameters (`prefix_len..n_params`) from an internal
/// `onda_process.{full,segmented}` helper when every user is a direct call from
/// `onda_process`, preserving the exact C-ABI parameter prefix (`0..prefix_len`)
/// so all targets emit zero-frame sibling tail jumps without copying dead stack
/// arguments.
unsafe fn trim_trailing_unused_process_params(
    module: LLVMModuleRef,
    proc_fn: LLVMValueRef,
    helper: LLVMValueRef,
    helper_name: &CStr,
    direct_calls: &[LLVMValueRef],
) {
    // Ensure every use of `helper` is in `direct_calls` (no address-taken uses).
    let mut use_count = 0usize;
    let mut u = LLVMGetFirstUse(helper);
    while !u.is_null() {
        let user = LLVMGetUser(u);
        if !direct_calls.contains(&user) {
            return;
        }
        use_count += 1;
        u = LLVMGetNextUse(u);
    }
    if use_count != direct_calls.len() {
        return;
    }

    let n_params = LLVMCountParams(helper);
    let prefix_len = (0..n_params)
        .rev()
        .find(|&i| !LLVMGetFirstUse(LLVMGetParam(helper, i)).is_null())
        .map_or(0, |i| i + 1);
    if prefix_len >= n_params {
        return;
    }

    let orig_fn_ty = LLVMGlobalGetValueType(helper);
    let ret_ty = LLVMGetReturnType(orig_fn_ty);
    let mut new_param_tys = Vec::with_capacity(prefix_len as usize);
    for i in 0..prefix_len {
        new_param_tys.push(LLVMTypeOf(LLVMGetParam(helper, i)));
    }
    let new_fn_ty = LLVMFunctionType(ret_ty, new_param_tys.as_mut_ptr(), prefix_len, 0);

    // Temporarily rename `helper` so the trimmed function gets the exact name.
    let tmp_name = format!("{}.old", helper_name.to_string_lossy());
    LLVMSetValueName2(helper, tmp_name.as_ptr().cast(), tmp_name.len());

    let new_fn = LLVMAddFunction(module, helper_name.as_ptr(), new_fn_ty);
    LLVMSetLinkage(new_fn, llvm_sys::LLVMLinkage::LLVMInternalLinkage);
    LLVMSetVisibility(new_fn, llvm_sys::LLVMVisibility::LLVMDefaultVisibility);
    LLVMSetFunctionCallConv(new_fn, LLVMGetFunctionCallConv(helper));
    LLVMSetUnnamedAddress(new_fn, LLVMGetUnnamedAddress(helper));
    copy_function_attr_index(helper, new_fn, llvm_sys::LLVMAttributeFunctionIndex);
    copy_function_attr_index(helper, new_fn, llvm_sys::LLVMAttributeReturnIndex);
    for i in 0..prefix_len {
        copy_function_attr_index(helper, new_fn, i + 1);
    }
    let sp = llvm_sys::debuginfo::LLVMGetSubprogram(helper);
    if !sp.is_null() {
        llvm_sys::debuginfo::LLVMSetSubprogram(new_fn, sp);
        llvm_sys::debuginfo::LLVMSetSubprogram(helper, null_mut());
    }

    for i in 0..prefix_len {
        LLVMReplaceAllUsesWith(LLVMGetParam(helper, i), LLVMGetParam(new_fn, i));
    }

    let mut bbs = Vec::new();
    let mut bb = LLVMGetFirstBasicBlock(helper);
    while !bb.is_null() {
        bbs.push(bb);
        bb = LLVMGetNextBasicBlock(bb);
    }
    for bb in bbs {
        LLVMRemoveBasicBlockFromParent(bb);
        LLVMAppendExistingBasicBlock(new_fn, bb);
    }

    let context = LLVMGetModuleContext(module);
    let b = LLVMCreateBuilderInContext(context);
    for &call in direct_calls {
        LLVMPositionBuilderBefore(b, call);
        let dbg = llvm_sys::debuginfo::LLVMInstructionGetDebugLoc(call);
        LLVMSetCurrentDebugLocation2(b, dbg);
        let mut args = Vec::with_capacity(prefix_len as usize);
        for i in 0..prefix_len {
            args.push(LLVMGetParam(proc_fn, i));
        }
        let mut name_len = 0usize;
        let name_ptr = LLVMGetValueName2(call, &mut name_len);
        let call_name = if name_ptr.is_null() || name_len == 0 {
            CString::default()
        } else {
            let bytes = std::slice::from_raw_parts(name_ptr.cast::<u8>(), name_len);
            CString::new(bytes).unwrap_or_default()
        };
        let new_call = LLVMBuildCall2(
            b,
            new_fn_ty,
            new_fn,
            args.as_mut_ptr(),
            prefix_len,
            call_name.as_ptr(),
        );
        LLVMSetTailCall(new_call, 1);
        LLVMReplaceAllUsesWith(call, new_call);
        LLVMInstructionEraseFromParent(call);
    }
    LLVMDisposeBuilder(b);
    LLVMDeleteFunction(helper);
}

pub(super) unsafe fn build_native_module(
    program: &onda_mir::OptimizedProgram,
    fast_math: bool,
    math: crate::FloatMathPolicy,
    target_triple: &str,
    data_layout: &str,
    target_machine: LLVMTargetMachineRef,
    source_locations: bool,
) -> Result<(LLVMModuleRef, LLVMContextRef, NativeLayouts), MirCodegenError> {
    // Keep target-profitable scheduling out of portable MIR: Binaryen cannot
    // yet exploit these loops and would pay for code growth or extra traversals.
    let preserve_fp_order = !fast_math && !math.reassociate;
    let (scheduled, _) = onda_mir::schedule_vector_loops_with_scratch(program, preserve_fp_order)
        .map_err(|errors| {
        MirCodegenError::invalid(
            errors
                .into_iter()
                .map(|error| error.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
    })?;
    let program = scheduled.as_ref();
    let context = LLVMContextCreate();
    if context.is_null() {
        return Err(MirCodegenError::llvm("failed to create LLVM context"));
    }
    let context = OwnedLlvm::new(context, LLVMContextDispose);
    let module_name = c_name("onda_mir_module")?;
    let module = LLVMModuleCreateWithNameInContext(module_name.as_ptr(), context.get());
    if module.is_null() {
        return Err(MirCodegenError::llvm("failed to create LLVM MIR module"));
    }
    let module = OwnedLlvm::new(module, LLVMDisposeModule);
    let triple = c_name(target_triple)?;
    let layout = c_name(data_layout)?;
    LLVMSetTarget(module.get(), triple.as_ptr());
    LLVMSetDataLayout(module.get(), layout.as_ptr());
    let types = LoweredTypes::build(context.get(), program)?;
    let mut layouts = compute_native_layouts(program, &types, data_layout)?;
    let ranges = program.ranges();
    for index in 0..program.state.len() {
        if ranges
            .state_float(onda_mir::StateId::new(index as u32))
            .is_unit_interval()
        {
            if let Ok(offset) = i64::try_from(layouts.state.offsets[index]) {
                layouts.unit_interval_state_offsets.insert(offset);
            }
        }
    }
    unsafe extern "C" {
        fn onda_expensive_short_masked_memory(machine: LLVMTargetMachineRef) -> bool;
    }
    let emitter = ModuleEmitter::new(
        program,
        context.get(),
        module.get(),
        &types,
        &layouts,
        EmissionOptions {
            fast_math,
            math,
            vector_math: vector_math::Library::for_target(target_machine, target_triple),
            target_tuning: target_tuning::TargetTuning::for_target(target_machine, target_triple),
            source_locations,
            scalar_short_memory_loops: onda_expensive_short_masked_memory(target_machine),
        },
    )?;
    emitter.emit()?;
    drop(emitter); // Finalize line tables before verification/optimization.
    vector_math::preserve_variants(context.get(), module.get());
    verify_module(module.get())?;
    Ok((module.release(), context.release(), layouts))
}

pub(super) unsafe fn verify_module(module: LLVMModuleRef) -> Result<(), MirCodegenError> {
    let mut message = null_mut();
    let failed = LLVMVerifyModule(
        module,
        LLVMVerifierFailureAction::LLVMReturnStatusAction,
        &mut message,
    );
    if failed == 0 {
        if !message.is_null() {
            LLVMDisposeMessage(message);
        }
        return Ok(());
    }
    let detail = if message.is_null() {
        "unknown LLVM verifier failure".to_owned()
    } else {
        let detail = CStr::from_ptr(message).to_string_lossy().into_owned();
        LLVMDisposeMessage(message);
        detail
    };
    Err(MirCodegenError::llvm(format!(
        "native MIR LLVM verification failed: {detail}"
    )))
}

/// Sinks excess single-use loop-invariant FP/SIMD loads from aligned `%state`
/// or `readonly %params` back into single-block sample loops when LLVM's LICM
/// hoists more live FP/vector values than the target SIMD register file can
/// hold (for example, fully unrolled 64-lane `f64`/`f32` smoothing banks).
///
/// Leaving 20–48 hoisted vector loads live across a 16-register loop forces the
/// register allocator to copy `[rdi + off]` into an unaligned `[rsp + spill]`
/// stack frame in the prologue and reload from `[rsp]` every sample. Sinking
/// the excess loads right before their single in-loop use eliminates both the
/// prologue copy and stack spills, and lets x86-64 fold aligned `[rdi + off]`
/// directly into `vmulpd`/`vfmadd*` memory operands.
unsafe fn sink_overhoisted_state_loads(
    module: LLVMModuleRef,
    opt_level: LLVMCodeGenOptLevel,
    target_tuning: target_tuning::TargetTuning,
) {
    if opt_level == LLVMCodeGenOptLevel::LLVMCodeGenLevelNone {
        return;
    }
    let reg_budget = target_tuning.hoisted_load_reg_budget();
    let context = LLVMGetModuleContext(module);
    let data_layout = LLVMGetModuleDataLayout(module);
    let i8_ty = LLVMInt8TypeInContext(context);
    let i64_ty = LLVMInt64TypeInContext(context);
    let md_kinds = [
        LLVMGetMDKindIDInContext(context, c"tbaa".as_ptr(), 4),
        LLVMGetMDKindIDInContext(context, c"alias.scope".as_ptr(), 11),
        LLVMGetMDKindIDInContext(context, c"noalias".as_ptr(), 7),
        LLVMGetMDKindIDInContext(context, c"invariant.load".as_ptr(), 14),
    ];

    for name in [
        c"onda_process",
        c"onda_process.full",
        c"onda_process.segmented",
    ] {
        let func = LLVMGetNamedFunction(module, name.as_ptr());
        if func.is_null() || LLVMIsDeclaration(func) != 0 || LLVMCountParams(func) < 4 {
            continue;
        }
        sink_overhoisted_loads_in_function(
            func,
            reg_budget,
            context,
            data_layout,
            i8_ty,
            i64_ty,
            &md_kinds,
        );
    }
}

unsafe fn sink_overhoisted_loads_in_function(
    func: LLVMValueRef,
    reg_budget: usize,
    context: LLVMContextRef,
    data_layout: llvm_sys::target::LLVMTargetDataRef,
    i8_ty: LLVMTypeRef,
    i64_ty: LLVMTypeRef,
    md_kinds: &[u32],
) {
    let state_param = LLVMGetParam(func, 0);
    let params_param = LLVMGetParam(func, 1);
    let audio_in_param = LLVMGetParam(func, 2);
    let audio_out_param = LLVMGetParam(func, 3);

    // Build predecessor lists for all basic blocks in `func`.
    let mut preds: std::collections::HashMap<LLVMBasicBlockRef, Vec<LLVMBasicBlockRef>> =
        std::collections::HashMap::new();
    let mut bb = LLVMGetFirstBasicBlock(func);
    while !bb.is_null() {
        preds.entry(bb).or_default();
        let term = LLVMGetBasicBlockTerminator(bb);
        if !term.is_null() {
            let n_succ = LLVMGetNumSuccessors(term);
            for i in 0..n_succ {
                let succ = LLVMGetSuccessor(term, i);
                preds.entry(succ).or_default().push(bb);
            }
        }
        bb = LLVMGetNextBasicBlock(bb);
    }

    let builder = OwnedLlvm::new(LLVMCreateBuilderInContext(context), LLVMDisposeBuilder);
    let mut loop_bb = LLVMGetFirstBasicBlock(func);
    while !loop_bb.is_null() {
        let next_bb = LLVMGetNextBasicBlock(loop_bb);
        let Some(bb_preds) = preds.get(&loop_bb) else {
            loop_bb = next_bb;
            continue;
        };
        if bb_preds.len() != 2 {
            loop_bb = next_bb;
            continue;
        }
        let preheader = if bb_preds[0] == loop_bb && bb_preds[1] != loop_bb {
            bb_preds[1]
        } else if bb_preds[1] == loop_bb && bb_preds[0] != loop_bb {
            bb_preds[0]
        } else {
            loop_bb = next_bb;
            continue;
        };

        // Walk the single-predecessor chain above `preheader` (guaranteed to
        // dominate `loop_bb` and execute on entry to `loop_bb`).
        let mut dom_chain = Vec::new();
        let mut cur = preheader;
        loop {
            dom_chain.push(cur);
            let Some(cur_preds) = preds.get(&cur) else {
                break;
            };
            if cur_preds.len() == 1 && !dom_chain.contains(&cur_preds[0]) {
                cur = cur_preds[0];
            } else {
                break;
            }
        }

        // Analyze `loop_bb` for FP/SIMD PHI pressure and memory writes.
        let mut phi_fp_count = 0usize;
        let mut loop_state_unsafe = false;
        let mut loop_written_state_ranges: Vec<(u64, u64)> = Vec::new();
        let mut inst = LLVMGetFirstInstruction(loop_bb);
        while !inst.is_null() {
            if LLVMGetInstructionOpcode(inst) == llvm_sys::LLVMOpcode::LLVMPHI {
                if fp_or_fp_vec_byte_size(LLVMTypeOf(inst)).is_some() {
                    phi_fp_count += 1;
                }
            } else {
                record_state_clobber(
                    inst,
                    state_param,
                    params_param,
                    audio_in_param,
                    audio_out_param,
                    data_layout,
                    &mut loop_written_state_ranges,
                    &mut loop_state_unsafe,
                );
            }
            inst = LLVMGetNextInstruction(inst);
        }

        // Collect single-use hoisted FP/SIMD loads from `%params` or untouched `%state`.
        // Scan `dom_chain` backwards from `preheader` toward `entry` (and backwards within
        // each block) so any `%state` store/call between a candidate load and `loop_bb`
        // prevents sinking that load past the intervening clobber.
        struct HoistedCandidate {
            load: LLVMValueRef,
            user: LLVMValueRef,
            base: LLVMValueRef,
            offset: i64,
            load_bytes: u64,
            align: u32,
            orig_ptr: LLVMValueRef,
            reverse_order: usize,
        }
        let mut candidates = Vec::new();
        let mut reverse_order = 0usize;
        let mut dom_state_unsafe = false;
        let mut dom_written_state_ranges: Vec<(u64, u64)> = Vec::new();
        for &dom_bb in &dom_chain {
            let mut di = LLVMGetLastInstruction(dom_bb);
            while !di.is_null() {
                let prev_di = LLVMGetPreviousInstruction(di);
                if LLVMGetInstructionOpcode(di) == llvm_sys::LLVMOpcode::LLVMLoad
                    && LLVMGetVolatile(di) == 0
                    && LLVMGetOrdering(di)
                        == llvm_sys::LLVMAtomicOrdering::LLVMAtomicOrderingNotAtomic
                {
                    if let Some(load_bytes) = fp_or_fp_vec_byte_size(LLVMTypeOf(di)) {
                        let first_use = LLVMGetFirstUse(di);
                        if !first_use.is_null() && LLVMGetNextUse(first_use).is_null() {
                            let user = LLVMGetUser(first_use);
                            if !user.is_null()
                                && !LLVMIsAInstruction(user).is_null()
                                && LLVMGetInstructionParent(user) == loop_bb
                                && LLVMGetInstructionOpcode(user) != llvm_sys::LLVMOpcode::LLVMPHI
                            {
                                let orig_ptr = LLVMGetOperand(di, 0);
                                if let Some((base, offset)) =
                                    resolve_const_base_offset(data_layout, orig_ptr)
                                {
                                    let allowed = if base == params_param && offset >= 0 {
                                        true
                                    } else if base == state_param
                                        && !loop_state_unsafe
                                        && !dom_state_unsafe
                                        && offset >= 0
                                    {
                                        let start = offset as u64;
                                        start.checked_add(load_bytes).is_some_and(|end| {
                                            !loop_written_state_ranges
                                                .iter()
                                                .chain(&dom_written_state_ranges)
                                                .any(|&(ws, we)| start < we && ws < end)
                                        })
                                    } else {
                                        false
                                    };
                                    if allowed {
                                        candidates.push(HoistedCandidate {
                                            load: di,
                                            user,
                                            base,
                                            offset,
                                            load_bytes,
                                            align: LLVMGetAlignment(di),
                                            orig_ptr,
                                            reverse_order,
                                        });
                                        reverse_order += 1;
                                    }
                                }
                            }
                        }
                    }
                } else {
                    record_state_clobber(
                        di,
                        state_param,
                        params_param,
                        audio_in_param,
                        audio_out_param,
                        data_layout,
                        &mut dom_written_state_ranges,
                        &mut dom_state_unsafe,
                    );
                }
                di = prev_di;
            }
        }

        let live_fp = phi_fp_count + candidates.len();
        if live_fp > reg_budget && !candidates.is_empty() {
            let excess = (live_fp - reg_budget).min(candidates.len());
            // Sink widest vectors first (highest stack-spill & split-load cost),
            // then latest-ordered loads (`smaller reverse_order`) so early slots keep free regs.
            candidates.sort_by(|a, b| {
                b.load_bytes
                    .cmp(&a.load_bytes)
                    .then_with(|| a.reverse_order.cmp(&b.reverse_order))
            });
            for cand in candidates.into_iter().take(excess) {
                LLVMPositionBuilderBefore(builder.get(), cand.user);
                let ptr = if cand.offset == 0 {
                    cand.base
                } else {
                    let mut idx = [LLVMConstInt(i64_ty, cand.offset as u64, 0)];
                    LLVMBuildInBoundsGEP2(
                        builder.get(),
                        i8_ty,
                        cand.base,
                        idx.as_mut_ptr(),
                        1,
                        c"sunk.ptr".as_ptr(),
                    )
                };
                let new_load = LLVMBuildLoad2(
                    builder.get(),
                    LLVMTypeOf(cand.load),
                    ptr,
                    c"sunk.load".as_ptr(),
                );
                if cand.align > 0 {
                    LLVMSetAlignment(new_load, cand.align);
                }
                for &kind in md_kinds {
                    let md = LLVMGetMetadata(cand.load, kind);
                    if !md.is_null() {
                        LLVMSetMetadata(new_load, kind, md);
                    }
                }
                LLVMReplaceAllUsesWith(cand.load, new_load);
                LLVMInstructionEraseFromParent(cand.load);
                // Clean up dead hoisted GEPs in `dom_chain` so they don't tie up GPRs.
                let mut dead_ptr = cand.orig_ptr;
                while !dead_ptr.is_null()
                    && !LLVMIsAGetElementPtrInst(dead_ptr).is_null()
                    && LLVMGetFirstUse(dead_ptr).is_null()
                    && dom_chain.contains(&LLVMGetInstructionParent(dead_ptr))
                {
                    let parent_ptr = LLVMGetOperand(dead_ptr, 0);
                    LLVMInstructionEraseFromParent(dead_ptr);
                    dead_ptr = parent_ptr;
                }
            }
        }

        loop_bb = next_bb;
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn record_state_clobber(
    inst: LLVMValueRef,
    state_param: LLVMValueRef,
    params_param: LLVMValueRef,
    audio_in_param: LLVMValueRef,
    audio_out_param: LLVMValueRef,
    data_layout: llvm_sys::target::LLVMTargetDataRef,
    written_state_ranges: &mut Vec<(u64, u64)>,
    state_unsafe: &mut bool,
) {
    match LLVMGetInstructionOpcode(inst) {
        llvm_sys::LLVMOpcode::LLVMStore => {
            let stored_val = LLVMGetOperand(inst, 0);
            let dest_ptr = LLVMGetOperand(inst, 1);
            let underlying = strip_casts_and_geps(dest_ptr);
            if !is_ptr_disjoint_from_state(
                underlying,
                params_param,
                audio_in_param,
                audio_out_param,
            ) {
                if underlying == state_param {
                    if let (Some((_, off)), Some(sz)) = (
                        resolve_const_base_offset(data_layout, dest_ptr),
                        store_byte_size(data_layout, LLVMTypeOf(stored_val)),
                    ) {
                        if off >= 0 {
                            let start = off as u64;
                            if let Some(end) = start.checked_add(sz) {
                                written_state_ranges.push((start, end));
                            } else {
                                *state_unsafe = true;
                            }
                        } else {
                            *state_unsafe = true;
                        }
                    } else {
                        *state_unsafe = true;
                    }
                } else {
                    *state_unsafe = true;
                }
            }
        }
        llvm_sys::LLVMOpcode::LLVMCall => {
            if !is_memory_readnone_intrinsic_call(inst) {
                *state_unsafe = true;
            }
        }
        llvm_sys::LLVMOpcode::LLVMInvoke
        | llvm_sys::LLVMOpcode::LLVMCallBr
        | llvm_sys::LLVMOpcode::LLVMAtomicRMW
        | llvm_sys::LLVMOpcode::LLVMAtomicCmpXchg
        | llvm_sys::LLVMOpcode::LLVMFence => {
            *state_unsafe = true;
        }
        _ => {}
    }
}

unsafe fn fp_or_fp_vec_byte_size(ty: LLVMTypeRef) -> Option<u64> {
    match LLVMGetTypeKind(ty) {
        llvm_sys::LLVMTypeKind::LLVMFloatTypeKind => Some(4),
        llvm_sys::LLVMTypeKind::LLVMDoubleTypeKind => Some(8),
        llvm_sys::LLVMTypeKind::LLVMVectorTypeKind => {
            let elem = LLVMGetElementType(ty);
            let lanes = u64::from(LLVMGetVectorSize(ty));
            match LLVMGetTypeKind(elem) {
                llvm_sys::LLVMTypeKind::LLVMFloatTypeKind => lanes.checked_mul(4),
                llvm_sys::LLVMTypeKind::LLVMDoubleTypeKind => lanes.checked_mul(8),
                _ => None,
            }
        }
        _ => None,
    }
}

unsafe fn is_ptr_disjoint_from_state(
    underlying: LLVMValueRef,
    params_param: LLVMValueRef,
    audio_in_param: LLVMValueRef,
    audio_out_param: LLVMValueRef,
) -> bool {
    if underlying.is_null() {
        return false;
    }
    if !LLVMIsAAllocaInst(underlying).is_null()
        || underlying == params_param
        || underlying == audio_in_param
        || underlying == audio_out_param
    {
        return true;
    }
    if !LLVMIsALoadInst(underlying).is_null() {
        let src = strip_casts_and_geps(LLVMGetOperand(underlying, 0));
        return src == audio_in_param || src == audio_out_param;
    }
    false
}

unsafe fn is_memory_readnone_intrinsic_call(call: LLVMValueRef) -> bool {
    let callee = LLVMGetCalledValue(call);
    if callee.is_null() {
        return false;
    }
    let mut len = 0usize;
    let ptr = LLVMGetValueName2(callee, &mut len);
    if ptr.is_null() || len == 0 {
        return false;
    }
    let name =
        std::str::from_utf8(std::slice::from_raw_parts(ptr.cast::<u8>(), len)).unwrap_or_default();
    const PURE_INTRINSIC_PREFIXES: &[&str] = &[
        "llvm.fma.",
        "llvm.fmuladd.",
        "llvm.fabs.",
        "llvm.copysign.",
        "llvm.maxnum.",
        "llvm.minnum.",
        "llvm.maximum.",
        "llvm.minimum.",
        "llvm.floor.",
        "llvm.ceil.",
        "llvm.rint.",
        "llvm.nearbyint.",
        "llvm.round.",
        "llvm.trunc.",
        "llvm.sqrt.",
        "llvm.exp",
        "llvm.log",
        "llvm.sin",
        "llvm.cos",
        "llvm.pow",
        "llvm.smax.",
        "llvm.smin.",
        "llvm.umax.",
        "llvm.umin.",
        "llvm.abs.",
        "llvm.fshl.",
        "llvm.fshr.",
        "llvm.vector.reduce.",
        "llvm.experimental.noalias.scope.decl",
        "llvm.assume",
        "llvm.dbg.",
    ];
    PURE_INTRINSIC_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyFunction};

    #[test]
    fn split_invariant_select_loads_clamps_hoisted_alignment_per_pointer() {
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"sel_align_test".as_ptr(), ctx);
            LLVMSetDataLayout(
                module,
                c"e-m:e-p270:32:32-p271:32:32-p272:64:64-i64:64-f80:128-n8:16:32:64-S128".as_ptr(),
            );
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let i8_ty = LLVMInt8TypeInContext(ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let i64_ty = LLVMInt64TypeInContext(ctx);
            let f64_ty = LLVMDoubleTypeInContext(ctx);
            let mut params = [ptr_ty, ptr_ty, ptr_ty, ptr_ty, i32_ty];
            let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), params.as_mut_ptr(), 5, 0);
            let func = LLVMAddFunction(module, c"onda_process_sel_align".as_ptr(), fn_ty);

            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let state_p = LLVMGetParam(func, 0);
            let out_p = LLVMGetParam(func, 3);
            let n_param = LLVMGetParam(func, 4);

            LLVMPositionBuilderAtEnd(b, pre);
            let mut off0 = [LLVMConstInt(i64_ty, 0, 0)];
            let p1 = LLVMBuildGEP2(b, i8_ty, state_p, off0.as_mut_ptr(), 1, c"p1".as_ptr());
            let mut off4 = [LLVMConstInt(i64_ty, 4, 0)];
            let p2 = LLVMBuildGEP2(b, i8_ty, state_p, off4.as_mut_ptr(), 1, c"p2".as_ptr());
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
            let cond = LLVMBuildICmp(
                b,
                llvm_sys::LLVMIntPredicate::LLVMIntEQ,
                iv,
                LLVMConstInt(i32_ty, 0, 0),
                c"cond".as_ptr(),
            );
            let sel = LLVMBuildSelect(b, cond, p1, p2, c"sel".as_ptr());
            let ld = LLVMBuildLoad2(b, f64_ty, sel, c"ld".as_ptr());
            LLVMSetAlignment(ld, 8);
            let mut out_idx = [iv];
            let op = LLVMBuildGEP2(b, f64_ty, out_p, out_idx.as_mut_ptr(), 1, c"op".as_ptr());
            LLVMBuildStore(b, ld, op);
            let iv_next = LLVMBuildAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());
            let mut iv_v = [LLVMConstInt(i32_ty, 0, 0), iv_next];
            let mut iv_b = [pre, body];
            LLVMAddIncoming(iv, iv_v.as_mut_ptr(), iv_b.as_mut_ptr(), 2);
            let done = LLVMBuildICmp(
                b,
                llvm_sys::LLVMIntPredicate::LLVMIntEQ,
                iv_next,
                n_param,
                c"done".as_ptr(),
            );
            LLVMBuildCondBr(b, done, exit, body);

            LLVMPositionBuilderAtEnd(b, exit);
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            assert!(split_invariant_select_loads(module, 64, 16, 0, 1));
            assert_eq!(
                LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0
            );

            // Inspect alignments on hoisted `selsplit.t` (`state + 0`) and `selsplit.f` (`state + 4`).
            let mut saw_t = None;
            let mut saw_f = None;
            let mut cur = LLVMGetFirstInstruction(pre);
            while !cur.is_null() {
                if LLVMGetInstructionOpcode(cur) == llvm_sys::LLVMOpcode::LLVMLoad {
                    let mut len = 0usize;
                    let nptr = LLVMGetValueName2(cur, &mut len);
                    let name =
                        std::str::from_utf8(std::slice::from_raw_parts(nptr.cast::<u8>(), len))
                            .unwrap_or("");
                    if name.starts_with("selsplit.t") {
                        saw_t = Some(LLVMGetAlignment(cur));
                    } else if name.starts_with("selsplit.f") {
                        saw_f = Some(LLVMGetAlignment(cur));
                    }
                }
                cur = LLVMGetNextInstruction(cur);
            }
            assert_eq!(saw_t, Some(8), "state+0 should retain align 8");
            assert_eq!(
                saw_f,
                Some(4),
                "state+4 must clamp alignment to 4 instead of copying align 8"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn sink_overhoisted_loads_respects_intervening_dom_chain_state_clobber() {
        use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyFunction};
        use llvm_sys::target::LLVMGetModuleDataLayout;

        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"sink_clobber_test".as_ptr(), ctx);
            LLVMSetDataLayout(module, c"e-m:e-p:64:64-i64:64-n8:16:32:64-S128".as_ptr());
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let i8_ty = LLVMInt8TypeInContext(ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let i64_ty = LLVMInt64TypeInContext(ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);

            // Build `onda_process` where `entry` loads `%old_x` (`state+0`) and
            // `%safe_y` (`state+4`), then stores to `state+0` before entering `body`.
            // With `reg_budget = 1`, `%safe_y` should sink into `body`, while `%old_x`
            // MUST remain in `entry` before the intervening store.
            let mut params = [ptr_ty, ptr_ty, ptr_ty, ptr_ty, i32_ty];
            let fn_ty = LLVMFunctionType(LLVMVoidTypeInContext(ctx), params.as_mut_ptr(), 5, 0);
            let func = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
            let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let state_p = LLVMGetParam(func, 0);
            let params_p = LLVMGetParam(func, 1);
            let out_p = LLVMGetParam(func, 3);
            let n_param = LLVMGetParam(func, 4);

            LLVMPositionBuilderAtEnd(b, entry);
            let old_x = LLVMBuildLoad2(b, f32_ty, state_p, c"old_x".as_ptr());
            let mut off4 = [LLVMConstInt(i64_ty, 4, 0)];
            let p4 = LLVMBuildInBoundsGEP2(b, i8_ty, state_p, off4.as_mut_ptr(), 1, c"p4".as_ptr());
            let safe_y = LLVMBuildLoad2(b, f32_ty, p4, c"safe_y".as_ptr());
            LLVMBuildStore(b, LLVMConstReal(f32_ty, 99.0), state_p);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
            let acc = LLVMBuildPhi(b, f32_ty, c"acc".as_ptr());
            let t1 = LLVMBuildFAdd(b, acc, old_x, c"t1".as_ptr());
            let t2 = LLVMBuildFAdd(b, t1, safe_y, c"t2".as_ptr());
            let mut out_idx = [iv];
            let op = LLVMBuildGEP2(b, f32_ty, out_p, out_idx.as_mut_ptr(), 1, c"op".as_ptr());
            LLVMBuildStore(b, t2, op);
            let iv_next = LLVMBuildAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());
            let mut iv_v = [LLVMConstInt(i32_ty, 0, 0), iv_next];
            let mut iv_b = [entry, body];
            LLVMAddIncoming(iv, iv_v.as_mut_ptr(), iv_b.as_mut_ptr(), 2);
            let mut acc_v = [LLVMConstReal(f32_ty, 0.0), t2];
            let mut acc_b = [entry, body];
            LLVMAddIncoming(acc, acc_v.as_mut_ptr(), acc_b.as_mut_ptr(), 2);
            let done = LLVMBuildICmp(
                b,
                llvm_sys::LLVMIntPredicate::LLVMIntEQ,
                iv_next,
                n_param,
                c"done".as_ptr(),
            );
            LLVMBuildCondBr(b, done, exit, body);

            LLVMPositionBuilderAtEnd(b, exit);
            LLVMBuildRetVoid(b);

            let dl = LLVMGetModuleDataLayout(module);
            sink_overhoisted_loads_in_function(func, 1, ctx, dl, i8_ty, i64_ty, &[]);
            assert_eq!(
                LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0
            );

            // `%old_x` must stay in `entry`; `%safe_y` must be sunk into `body`.
            let mut entry_loads = 0usize;
            let mut cur = LLVMGetFirstInstruction(entry);
            while !cur.is_null() {
                if LLVMGetInstructionOpcode(cur) == llvm_sys::LLVMOpcode::LLVMLoad {
                    entry_loads += 1;
                }
                cur = LLVMGetNextInstruction(cur);
            }
            let mut body_loads = 0usize;
            cur = LLVMGetFirstInstruction(body);
            while !cur.is_null() {
                if LLVMGetInstructionOpcode(cur) == llvm_sys::LLVMOpcode::LLVMLoad {
                    body_loads += 1;
                }
                cur = LLVMGetNextInstruction(cur);
            }
            assert_eq!(entry_loads, 1, "clobbered %state+0 load must stay in entry");
            assert_eq!(
                body_loads, 1,
                "unclobbered %state+4 load should sink into body"
            );

            // Variant 2: non-readnone call in `entry` after a `%state` load blocks sinking
            // `%state` loads, while `%params` loads remain safe to sink.
            let mut helper_params = [ptr_ty];
            let helper_ty =
                LLVMFunctionType(LLVMVoidTypeInContext(ctx), helper_params.as_mut_ptr(), 1, 0);
            let helper = LLVMAddFunction(module, c"mutate_state".as_ptr(), helper_ty);
            let func2 = LLVMAddFunction(module, c"onda_process_call".as_ptr(), fn_ty);
            let e2 = LLVMAppendBasicBlockInContext(ctx, func2, c"entry".as_ptr());
            let b2 = LLVMAppendBasicBlockInContext(ctx, func2, c"body".as_ptr());
            let x2 = LLVMAppendBasicBlockInContext(ctx, func2, c"exit".as_ptr());
            let s2 = LLVMGetParam(func2, 0);
            let p2 = LLVMGetParam(func2, 1);
            let o2 = LLVMGetParam(func2, 3);
            let n2 = LLVMGetParam(func2, 4);

            LLVMPositionBuilderAtEnd(b, e2);
            let st_ld = LLVMBuildLoad2(b, f32_ty, s2, c"st_ld".as_ptr());
            let pr_ld = LLVMBuildLoad2(b, f32_ty, p2, c"pr_ld".as_ptr());
            let mut h_args = [s2];
            LLVMBuildCall2(b, helper_ty, helper, h_args.as_mut_ptr(), 1, c"".as_ptr());
            LLVMBuildBr(b, b2);

            LLVMPositionBuilderAtEnd(b, b2);
            let iv2 = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
            let acc2 = LLVMBuildPhi(b, f32_ty, c"acc".as_ptr());
            let u1 = LLVMBuildFAdd(b, acc2, st_ld, c"u1".as_ptr());
            let u2 = LLVMBuildFAdd(b, u1, pr_ld, c"u2".as_ptr());
            let mut o2_idx = [iv2];
            let op2 = LLVMBuildGEP2(b, f32_ty, o2, o2_idx.as_mut_ptr(), 1, c"op".as_ptr());
            LLVMBuildStore(b, u2, op2);
            let iv2_n = LLVMBuildAdd(b, iv2, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());
            let mut iv2_v = [LLVMConstInt(i32_ty, 0, 0), iv2_n];
            let mut iv2_b = [e2, b2];
            LLVMAddIncoming(iv2, iv2_v.as_mut_ptr(), iv2_b.as_mut_ptr(), 2);
            let mut acc2_v = [LLVMConstReal(f32_ty, 0.0), u2];
            let mut acc2_b = [e2, b2];
            LLVMAddIncoming(acc2, acc2_v.as_mut_ptr(), acc2_b.as_mut_ptr(), 2);
            let done2 = LLVMBuildICmp(
                b,
                llvm_sys::LLVMIntPredicate::LLVMIntEQ,
                iv2_n,
                n2,
                c"done".as_ptr(),
            );
            LLVMBuildCondBr(b, done2, x2, b2);

            LLVMPositionBuilderAtEnd(b, x2);
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            let _ = params_p;
            sink_overhoisted_loads_in_function(func2, 1, ctx, dl, i8_ty, i64_ty, &[]);
            assert_eq!(
                LLVMVerifyFunction(func2, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0
            );
            let mut e2_loads = 0usize;
            cur = LLVMGetFirstInstruction(e2);
            while !cur.is_null() {
                if LLVMGetInstructionOpcode(cur) == llvm_sys::LLVMOpcode::LLVMLoad {
                    e2_loads += 1;
                }
                cur = LLVMGetNextInstruction(cur);
            }
            let mut b2_loads = 0usize;
            cur = LLVMGetFirstInstruction(b2);
            while !cur.is_null() {
                if LLVMGetInstructionOpcode(cur) == llvm_sys::LLVMOpcode::LLVMLoad {
                    b2_loads += 1;
                }
                cur = LLVMGetNextInstruction(cur);
            }
            assert_eq!(
                e2_loads, 1,
                "%state load before mutating call must stay in entry"
            );
            assert_eq!(
                b2_loads, 1,
                "readonly %params load may still sink into body"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn restore_direct_process_tail_calls_splits_common_ret_without_uaf() {
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"tail_call_split_test".as_ptr(), ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let mut param_tys = [i32_ty];
            let fn_ty = LLVMFunctionType(i32_ty, param_tys.as_mut_ptr(), 1, 0);

            // Case 1: constant-folded `common.ret` (`br label %common.ret` -> `ret i32 0`)
            let helper1 = LLVMAddFunction(module, c"onda_process.full".as_ptr(), fn_ty);
            let h1_bb = LLVMAppendBasicBlockInContext(ctx, helper1, c"entry".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);
            LLVMPositionBuilderAtEnd(b, h1_bb);
            LLVMBuildRet(b, LLVMConstInt(i32_ty, 0, 0));

            let proc1 = LLVMAddFunction(module, c"onda_process".as_ptr(), fn_ty);
            let p1_entry = LLVMAppendBasicBlockInContext(ctx, proc1, c"entry".as_ptr());
            let p1_arm = LLVMAppendBasicBlockInContext(ctx, proc1, c"arm".as_ptr());
            let p1_merge = LLVMAppendBasicBlockInContext(ctx, proc1, c"common.ret".as_ptr());

            LLVMPositionBuilderAtEnd(b, p1_entry);
            let is_zero = LLVMBuildICmp(
                b,
                llvm_sys::LLVMIntPredicate::LLVMIntEQ,
                LLVMGetParam(proc1, 0),
                LLVMConstInt(i32_ty, 0, 0),
                c"is_zero".as_ptr(),
            );
            LLVMBuildCondBr(b, is_zero, p1_arm, p1_merge);

            LLVMPositionBuilderAtEnd(b, p1_arm);
            let mut args1 = [LLVMGetPoison(i32_ty)];
            LLVMBuildCall2(b, fn_ty, helper1, args1.as_mut_ptr(), 1, c"call1".as_ptr());
            LLVMBuildBr(b, p1_merge);

            LLVMPositionBuilderAtEnd(b, p1_merge);
            LLVMBuildRet(b, LLVMConstInt(i32_ty, 0, 0));

            let calls1 = restore_direct_process_tail_calls(module, proc1, helper1);
            assert_eq!(calls1.len(), 1);
            assert_eq!(
                LLVMVerifyFunction(proc1, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0
            );
            assert_eq!(
                LLVMGetInstructionOpcode(LLVMGetBasicBlockTerminator(p1_arm)),
                llvm_sys::LLVMOpcode::LLVMRet
            );

            // Case 2: phi-merged `common.ret` (`phi i32 [ %call2, %arm ], [ 1, %entry ]` -> `ret`)
            let helper2 = LLVMAddFunction(module, c"onda_process.segmented".as_ptr(), fn_ty);
            let h2_bb = LLVMAppendBasicBlockInContext(ctx, helper2, c"entry".as_ptr());
            LLVMPositionBuilderAtEnd(b, h2_bb);
            LLVMBuildRet(b, LLVMGetParam(helper2, 0));

            let proc2 = LLVMAddFunction(module, c"onda_process_phi".as_ptr(), fn_ty);
            let p2_entry = LLVMAppendBasicBlockInContext(ctx, proc2, c"entry".as_ptr());
            let p2_arm = LLVMAppendBasicBlockInContext(ctx, proc2, c"arm".as_ptr());
            let p2_merge = LLVMAppendBasicBlockInContext(ctx, proc2, c"common.ret".as_ptr());

            LLVMPositionBuilderAtEnd(b, p2_entry);
            let is_zero2 = LLVMBuildICmp(
                b,
                llvm_sys::LLVMIntPredicate::LLVMIntEQ,
                LLVMGetParam(proc2, 0),
                LLVMConstInt(i32_ty, 0, 0),
                c"is_zero".as_ptr(),
            );
            LLVMBuildCondBr(b, is_zero2, p2_arm, p2_merge);

            LLVMPositionBuilderAtEnd(b, p2_arm);
            let mut args2 = [LLVMGetPoison(i32_ty)];
            let call2 = LLVMBuildCall2(b, fn_ty, helper2, args2.as_mut_ptr(), 1, c"call2".as_ptr());
            LLVMBuildBr(b, p2_merge);

            LLVMPositionBuilderAtEnd(b, p2_merge);
            let phi = LLVMBuildPhi(b, i32_ty, c"ret.phi".as_ptr());
            let mut phi_vals = [call2, LLVMConstInt(i32_ty, 1, 0)];
            let mut phi_bbs = [p2_arm, p2_entry];
            LLVMAddIncoming(phi, phi_vals.as_mut_ptr(), phi_bbs.as_mut_ptr(), 2);
            LLVMBuildRet(b, phi);
            LLVMDisposeBuilder(b);

            let calls2 = restore_direct_process_tail_calls(module, proc2, helper2);
            assert_eq!(calls2.len(), 1);
            assert_eq!(
                LLVMVerifyFunction(proc2, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0
            );
            assert_eq!(
                LLVMGetInstructionOpcode(LLVMGetBasicBlockTerminator(p2_arm)),
                llvm_sys::LLVMOpcode::LLVMRet
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }
}
