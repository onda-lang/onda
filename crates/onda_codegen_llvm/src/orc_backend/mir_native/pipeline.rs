//! Module construction, multi-stage LLVM optimization pipeline, and IR/object emission.

use std::ffi::{CStr, CString};
use std::ptr::null_mut;

use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyModule};
use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target::{
    LLVMByteOrder, LLVMCreateTargetData, LLVMDisposeTargetData, LLVMPointerSize,
};
use llvm_sys::target_machine::{
    LLVMCodeGenFileType, LLVMCodeGenOptLevel, LLVMDisposeTargetMachine,
    LLVMTargetMachineEmitToMemoryBuffer, LLVMTargetMachineRef,
};

use super::{
    bounded_fptosi, c_name, cascade_wavefront, codegen_diagnostic, compute_native_layouts,
    delay_decouple, inline_math, loop_cost, loop_distribute, phasor_opt, recurrence_reassoc,
    settled_loop, target_tuning, vector_math, EmissionOptions, LoweredTypes, MirCodegenError,
    MirCompileOptions, MirTargetOptions, ModuleEmitter, NativeLayouts, OwnedLlvm,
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
            layouts.state.size > 0,
            layouts.input_count + layouts.output_count >= 4,
            program.config.block_size,
            &layouts.unit_interval_state_offsets,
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
            layouts.state.size > 0,
            layouts.input_count + layouts.output_count >= 4,
            program.config.block_size,
            &layouts.unit_interval_state_offsets,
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
            layouts.state.size > 0,
            layouts.input_count + layouts.output_count >= 4,
            program.config.block_size,
            &layouts.unit_interval_state_offsets,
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

#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn optimize_native_module(
    module: LLVMModuleRef,
    target_machine: LLVMTargetMachineRef,
    opt_level: LLVMCodeGenOptLevel,
    fast_math: bool,
    has_state: bool,
    multi_channel_io: bool,
    block_size: u32,
    unit_interval_state_offsets: &std::collections::HashSet<i64>,
) -> Result<(), MirCodegenError> {
    let triple = CStr::from_ptr(LLVMGetTarget(module)).to_string_lossy();
    let target_tuning = target_tuning::TargetTuning::for_target(target_machine, &triple);
    inline_math::fuse_fast_sincos_pairs(module, opt_level, target_tuning.has_hw_fma())?;
    if (has_state || multi_channel_io)
        && matches!(
            opt_level,
            LLVMCodeGenOptLevel::LLVMCodeGenLevelDefault
                | LLVMCodeGenOptLevel::LLVMCodeGenLevelAggressive
        )
    {
        // Run LLVM's standard O3 scalar/inlining/CFG/LICM/full-unroll
        // canonicalization with vectorization and interleaving disabled so
        // `optimize_settled_loops` / `parallelize_stateless_pointwise_loops`
        // observe unvectorized scalar loops with small inner loops already unrolled.
        let options = llvm_sys::transforms::pass_builder::LLVMCreatePassBuilderOptions();
        llvm_sys::transforms::pass_builder::LLVMPassBuilderOptionsSetLoopVectorization(options, 0);
        llvm_sys::transforms::pass_builder::LLVMPassBuilderOptionsSetLoopInterleaving(options, 0);
        llvm_sys::transforms::pass_builder::LLVMPassBuilderOptionsSetSLPVectorization(options, 0);
        llvm_sys::transforms::pass_builder::LLVMPassBuilderOptionsSetLicmMssaOptCap(options, 512);
        let pre_pipeline = match opt_level {
            LLVMCodeGenOptLevel::LLVMCodeGenLevelDefault => c"default<O2>",
            _ => c"default<O3>",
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
        if !has_state {
            if settled_loop::parallelize_stateless_pointwise_loops(
                module,
                target_machine,
                opt_level,
                block_size,
            )? {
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
            )? {
                #[cfg(debug_assertions)]
                verify_module(module)?;
                // Hoist newly loop-invariant expressions (e.g. settled parameter
                // gains/coefficients) out of `settled.0` before SCC distribution so
                // they are never buffered per-sample across stages.
                let licm_opts = llvm_sys::transforms::pass_builder::LLVMCreatePassBuilderOptions();
                llvm_sys::transforms::pass_builder::LLVMPassBuilderOptionsSetLicmMssaOptCap(
                    licm_opts, 512,
                );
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
                unit_interval_state_offsets,
            ) {
                #[cfg(debug_assertions)]
                verify_module(module)?;
            }
            let (frem_hoisted, frem_fallbacks) =
                phasor_opt::hoist_invariant_frem_loops(module, opt_level);
            if frem_hoisted {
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
                #[cfg(debug_assertions)]
                verify_module(module)?;
                let clean_opts = llvm_sys::transforms::pass_builder::LLVMCreatePassBuilderOptions();
                llvm_sys::transforms::pass_builder::LLVMPassBuilderOptionsSetLicmMssaOptCap(
                    clean_opts, 512,
                );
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
            if loop_distribute::distribute_sample_loops(
                module,
                target_machine,
                opt_level,
                block_size,
                target_tuning,
                &dd_fallbacks,
            )? {
                #[cfg(debug_assertions)]
                verify_module(module)?;
            }
        }
    }
    loop_cost::clear_deferred_unroll_metadata(module);
    bounded_fptosi::lower_bounded_fptosi(module, opt_level, false);
    super::super::jit_utils::run_default_pass_pipeline(module, target_machine, opt_level)
        .map_err(codegen_diagnostic)?;
    vector_math::link_helpers(module, target_machine)?;
    inline_math::inline_surviving_scalar_math(module, target_machine, opt_level, target_tuning)?;
    bounded_fptosi::lower_bounded_fptosi(module, opt_level, true);
    cascade_wavefront::optimize_cascades(module, target_machine, opt_level, target_tuning)?;
    recurrence_reassoc::minimize_recurrence_height(module, opt_level);
    verify_module(module)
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
