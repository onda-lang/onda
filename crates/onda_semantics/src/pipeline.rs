use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use onda_frontend::Span;

use crate::aggregate_layout::validate_aggregate_structure;
use crate::callable_validation::validate_owner_callable_bindings;
use crate::processor_lowering::{
    coerce_typed_delegates, coerce_typed_events, collect_runtime_state_roots,
    desugar_materialized_processors, guard_pinned_initializers, internal_proc_index_call_signature,
    lower_graph_blocks, materialize_generic_processors, prepare_processors_for_graph_inspection,
    proc_runtime_analysis_options, validated_sample_oversample_factor, ProcLoweringShape,
    ProcessorDesugarResult, TopLevelProcRewriteMeta, TOP_LEVEL_INIT_ALL_NAME,
};
use crate::*;

mod const_artifacts;
mod const_call_validation;
mod const_declaration_types;
mod const_dependencies;
mod const_evaluation;
mod const_interpreter;
mod const_materialization;
mod const_resolver;
mod const_rewriting;
mod const_validation;
mod data_permissions;
mod declaration_metadata;
mod def_body_typing;
mod def_monomorphization;
mod integer_ranges;
mod latency;
mod nominal_specialization;
mod post_analysis;
mod preparation;
mod processor_hook_dependencies;
mod program_assembly;
mod runtime_defaults;
mod runtime_materialization;
mod tuple_assignments;
use runtime_materialization::materialize_reachable_typed_defs;

use const_artifacts::*;
use const_call_validation::*;
use const_declaration_types::*;
use const_dependencies::*;
use const_evaluation::*;
use const_materialization::*;
pub(crate) use const_resolver::ConstScope;
use const_resolver::*;
use const_rewriting::*;
use const_validation::*;
use declaration_metadata::*;
pub(crate) use integer_ranges::*;
use post_analysis::*;
use preparation::*;
mod namespace_flattening;
use crate::task_lowering::validate_task_source_model;
use namespace_flattening::flatten_namespaces_for_semantics;

pub fn analyze(program: Program) -> Result<TypedProgram, Vec<Diagnostic>> {
    analyze_with_options(program, AnalysisOptions::default())
}

/// Resolves executable-root configuration declarations without analyzing or
/// lowering the runtime program.
pub fn inspect_compile_constants(
    program: Program,
    options: AnalysisOptions,
    inputs: &CompileInputs,
) -> Result<Vec<CompileConstDescriptor>, Vec<Diagnostic>> {
    let (mut program, artifacts) =
        preprocess_program_for_analysis_with_inputs(program, options, inputs)?;
    let mut errors = Vec::new();
    let artifacts = coerce_consts_and_expand_counts(&mut program, artifacts, options, &mut errors);
    evaluate_asserts(&mut program, options, &mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }
    let descriptors = compile_const_descriptors(&program, &artifacts, &mut errors);
    if errors.is_empty() {
        Ok(descriptors)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
pub(crate) struct ConstLoweringInputs {
    pub(crate) program: Program,
    pub(crate) arrays: HashMap<String, TypedArrayInfo>,
    pub(crate) scalars: HashMap<String, PrimitiveType>,
    pub(crate) scope: std::rc::Rc<ConstScope>,
}

#[cfg(test)]
pub(crate) fn preprocess_const_semantics_for_lowering(
    program: Program,
    options: AnalysisOptions,
) -> Result<ConstLoweringInputs, Vec<Diagnostic>> {
    let (mut program, artifacts) =
        preprocess_program_for_analysis_with_inputs(program, options, &CompileInputs::default())?;

    let mut errors = Vec::new();
    let mut const_artifacts =
        coerce_consts_and_expand_counts(&mut program, artifacts, options, &mut errors);
    normalize_init_and_graph_metadata(&mut program, &mut const_artifacts, options, &mut errors);
    let const_symbols = const_symbol_set(&const_artifacts);
    reject_const_shadowing_in_program(&program, &const_symbols, &mut errors);
    reject_const_assignments_in_program(&program, &const_symbols, &mut errors);
    evaluate_asserts(&mut program, options, &mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }
    program
        .blocks
        .retain(|block| !matches!(block, Block::Def(def) if def.is_const));
    Ok(ConstLoweringInputs {
        program,
        scalars: const_scalar_type_map(&const_artifacts),
        scope: ConstScope::new(&const_artifacts),
        arrays: const_artifacts.const_array_infos,
    })
}

pub fn lower_graphs_for_inspection_with_options(
    program: Program,
    options: AnalysisOptions,
) -> Result<Program, Vec<Diagnostic>> {
    lower_graphs_for_inspection_with_options_and_inputs(program, options, &CompileInputs::default())
}

pub fn lower_graphs_for_inspection_with_options_and_inputs(
    program: Program,
    options: AnalysisOptions,
    inputs: &CompileInputs,
) -> Result<Program, Vec<Diagnostic>> {
    let (mut program, artifacts) =
        preprocess_program_for_analysis_with_inputs(program, options, inputs)?;

    let mut errors = Vec::new();
    let mut const_artifacts =
        coerce_consts_and_expand_counts(&mut program, artifacts, options, &mut errors);
    let const_symbols = const_symbol_set(&const_artifacts);
    reject_const_shadowing_in_program(&program, &const_symbols, &mut errors);
    reject_const_assignments_in_program(&program, &const_symbols, &mut errors);
    evaluate_asserts(&mut program, options, &mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }
    program
        .blocks
        .retain(|block| !matches!(block, Block::Def(def) if def.is_const));
    prepare_processors_for_graph_inspection(&mut program, &mut errors);
    normalize_materialized_processor_metadata(
        &mut program,
        &mut const_artifacts,
        options,
        &mut errors,
    );
    if !errors.is_empty() {
        return Err(errors);
    }
    latency::ResolvedLatencies::resolve(&mut program, &const_artifacts, options, &mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }
    normalize_init_and_graph_metadata(&mut program, &mut const_artifacts, options, &mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }
    let const_scalars = const_scalar_type_map(&const_artifacts);
    let const_scope = ConstScope::new(&const_artifacts);
    lower_graph_blocks(
        &mut program,
        options,
        &const_artifacts.const_array_infos,
        &const_scalars,
        Some(&const_scope),
        &mut errors,
    );
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(program)
}

pub fn analyze_with_options(
    program: Program,
    options: AnalysisOptions,
) -> Result<TypedProgram, Vec<Diagnostic>> {
    analyze_with_options_and_inputs(program, options, &CompileInputs::default())
}

/// Analyzes a program under one immutable set of host-selected compile
/// constants. Omitted declarations use their source initializers.
pub fn analyze_with_options_and_inputs(
    program: Program,
    options: AnalysisOptions,
    inputs: &CompileInputs,
) -> Result<TypedProgram, Vec<Diagnostic>> {
    let original_last_block_loc = program
        .blocks
        .iter()
        .rev()
        .map(Block::loc)
        .find(|loc| !loc.is_zero());
    let (mut program, artifacts) =
        preprocess_program_for_analysis_with_inputs(program, options, inputs)?;
    let enums = program
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Enum(def) => Some(def.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    annotate_print_origins(&mut program);

    let mut errors = Vec::new();
    validate_owner_callable_bindings(&program, &mut errors);
    let mut const_artifacts =
        coerce_consts_and_expand_counts(&mut program, artifacts, options, &mut errors);
    let const_scalar_types = const_scalar_type_map(&const_artifacts);
    let mut const_scalar_names = const_scalar_types.keys().cloned().collect::<Vec<_>>();
    const_scalar_names.sort();
    let mut const_def_names = const_artifacts
        .const_defs
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    const_def_names.sort();
    let const_symbols = const_symbol_set(&const_artifacts);
    reject_const_shadowing_in_program(&program, &const_symbols, &mut errors);
    reject_const_assignments_in_program(&program, &const_symbols, &mut errors);
    evaluate_asserts(&mut program, options, &mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }
    program
        .blocks
        .retain(|block| !matches!(block, Block::Def(def) if def.is_const));
    validate_task_source_model(&program, &mut errors);
    validate_pinned_bindings(&program, &mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }
    let smoothing_templates = crate::input_smoothing::templates(&program);
    materialize_generic_processors(&mut program, &mut errors);
    normalize_materialized_processor_metadata(
        &mut program,
        &mut const_artifacts,
        options,
        &mut errors,
    );
    if !errors.is_empty() {
        return Err(errors);
    }
    let resolved_latencies =
        latency::ResolvedLatencies::resolve(&mut program, &const_artifacts, options, &mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }
    normalize_init_and_graph_metadata(&mut program, &mut const_artifacts, options, &mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }
    let latency_samples = resolved_latencies.entry_samples();
    let const_scalar_types = const_scalar_type_map(&const_artifacts);
    let const_scope = ConstScope::new(&const_artifacts);
    let mut declared_proc_integer_ranges = HashMap::new();
    for proc_def in program.blocks.iter_mut().filter_map(|block| match block {
        Block::Proc(proc_def) => Some(proc_def),
        _ => None,
    }) {
        // Canonicalize source processor declarations before desugaring or
        // specialization clones them into generated initializer functions.
        rewrite_integer_binding_ranges_in_list(
            &mut proc_def.init.body,
            &HashMap::new(),
            options,
            &mut errors,
        );
        let mut ranges = HashMap::new();
        collect_integer_binding_range_assignments(&proc_def.init.body, &mut ranges);
        if !ranges.is_empty() {
            declared_proc_integer_ranges.insert(proc_def.name.clone(), ranges);
        }
    }
    let ProcessorDesugarResult {
        mut program,
        mut runtime_def_names,
        generated_inline_hints,
        mut def_sample_oversample_factors,
        proc_step_oversample_meta,
        mut proc_instance_oversample_factors,
        proc_api,
        lowering_shapes,
        top_level_proc_rewrite,
        pinned_proc_fields,
        compiler_owned_proc_fields,
        compiler_scratch_proc_fields,
        mut top_level_delegates,
        authored_instance_roots,
        interface_names,
        input_smoothing_aliases,
        processor_views,
    } = desugar_materialized_processors(
        program,
        &smoothing_templates,
        options,
        &const_artifacts.const_array_infos,
        &const_scalar_types,
        Some(&const_scope),
        &mut errors,
    );
    let proc_api = std::rc::Rc::new(proc_api);
    let processor_views = std::rc::Rc::new(RefCell::new(processor_views));
    let transient_init_views = normalize_indexed_member_assignments(&mut program);
    let mut pinned_state_roots = program
        .block(BlockKind::Init)
        .and_then(|block| match block {
            Block::Init(init) => Some(init.pinned_roots.iter().cloned()),
            _ => None,
        })
        .into_iter()
        .flatten()
        .collect::<HashSet<_>>();
    let mut compiler_owned_state_roots = HashSet::new();
    let mut compiler_scratch_state_roots = program
        .block(BlockKind::Init)
        .and_then(|block| match block {
            Block::Init(init) => Some(init.compiler_scratch_roots.iter().cloned()),
            _ => None,
        })
        .into_iter()
        .flatten()
        .collect::<HashSet<_>>();
    if let Some(Block::Block(block)) = program.block(BlockKind::Block) {
        compiler_scratch_state_roots.extend(block.compiler_scratch_roots.iter().cloned());
    }
    for (instance, proc_instance) in &top_level_proc_rewrite.global_proc_instances {
        if let Some(fields) = pinned_proc_fields.get(&proc_instance.proc_name) {
            pinned_state_roots.extend(fields.iter().map(|field| format!("{instance}.{field}")));
        }
        if let Some(fields) = compiler_owned_proc_fields.get(&proc_instance.proc_name) {
            compiler_owned_state_roots
                .extend(fields.iter().map(|field| format!("{instance}.{field}")));
        }
        if let Some(fields) = compiler_scratch_proc_fields.get(&proc_instance.proc_name) {
            compiler_scratch_state_roots
                .extend(fields.iter().map(|field| format!("{instance}.{field}")));
        }
    }

    let mut seen_singleton = HashSet::new();
    for block in &program.blocks {
        let kind = block.kind();
        if matches!(
            kind,
            BlockKind::Enum
                | BlockKind::Def
                | BlockKind::Struct
                | BlockKind::Proc
                | BlockKind::Const
        ) {
            continue;
        }
        if !seen_singleton.insert(kind) {
            errors.push(Diagnostic::semantic_span(
                format!("duplicate block '{:?}'", kind).to_lowercase(),
                block.loc(),
            ));
        }
    }

    let ins_explicit = program.block(BlockKind::Ins).is_some();
    let raw_ins = match program.block(BlockKind::Ins) {
        Some(Block::Ins(v)) => v.decls.clone(),
        _ => Vec::new(),
    };
    let audio_outs_explicit = program.block(BlockKind::Outs).is_some();
    let raw_outs = match program.block(BlockKind::Outs) {
        Some(Block::Outs(v)) => v.decls.clone(),
        _ => Vec::new(),
    };
    let control_outs_explicit = program.block(BlockKind::KOuts).is_some();
    let raw_kouts = match program.block(BlockKind::KOuts) {
        Some(Block::KOuts(v)) => v.decls.clone(),
        _ => Vec::new(),
    };
    let outs_explicit = audio_outs_explicit || control_outs_explicit;
    let params_block = program
        .block(BlockKind::Params)
        .and_then(|block| match block {
            Block::Params(v) => Some(v),
            _ => None,
        });
    let params_explicit = params_block.is_some();
    let raw_params = params_block.map(|v| v.decls.clone()).unwrap_or_default();
    let explicit_param_prefix = params_block.map(|v| v.deferred_prefix.as_str());
    let params_block_is_kins = matches!(explicit_param_prefix, Some("kin"));
    let mut events = match program.block(BlockKind::Events) {
        Some(Block::Events(v)) => v.events.clone(),
        _ => Vec::new(),
    };
    let buffers = match program.block(BlockKind::Buffers) {
        Some(Block::Buffers(v)) => v.decls.clone(),
        _ => Vec::new(),
    };
    let mut struct_defs_raw = program
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::Struct(s) => Some(s.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut defs = program
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::Def(def) => Some(def.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();

    for def in &mut defs {
        if !def.type_params.is_empty() {
            let mut seen = HashSet::new();
            for tp in &def.type_params {
                if !seen.insert(tp.clone()) {
                    errors.push(Diagnostic::semantic_span(
                        format!("duplicate type parameter '{}' in def '{}'", tp, def.name),
                        def.loc.clone(),
                    ));
                }
            }
        }
    }

    let (init_default_decl_ty, mut init) = match program.block(BlockKind::Init) {
        Some(Block::Init(v)) => (v.default_ty.clone(), v.body.clone()),
        _ => (None, Vec::new()),
    };
    let mut block_pre = Vec::new();
    let mut block_post = Vec::new();
    let mut nested_block_sample = None;
    if let Some(Block::Block(exec)) = program.block(BlockKind::Block) {
        block_pre = exec.pre.clone();
        block_post = exec.post.clone();
        nested_block_sample = exec.sample.clone();
    }
    let block_section_without_sample =
        program.block(BlockKind::Block).is_some() && nested_block_sample.is_none();
    let top_sample = match program.block(BlockKind::Sample) {
        Some(Block::Sample(v)) => Some(v.clone()),
        _ => None,
    };
    let has_top_sample_block = top_sample.is_some();
    let sample_conflict_loc = top_sample
        .as_ref()
        .and_then(|sample| sample.loc.cloned())
        .or_else(|| {
            nested_block_sample
                .as_ref()
                .and_then(|sample| sample.loc.cloned())
        });

    let sample_block = match (nested_block_sample, top_sample) {
        (Some(_), Some(_)) => {
            errors.push(Diagnostic::semantic_span(
                "sample block cannot be declared both at top-level and inside block",
                sample_conflict_loc.as_ref(),
            ));
            SampleBlock {
                loc: Default::default(),
                oversample_factor: None,
                body: Vec::new(),
            }
        }
        (Some(v), None) => v,
        (None, Some(v)) => v,
        (None, None) => SampleBlock {
            loc: Default::default(),
            oversample_factor: None,
            body: Vec::new(),
        },
    };
    let sample_oversample_factor = validated_sample_oversample_factor(
        sample_block.oversample_factor.as_ref(),
        options,
        "sample block",
        &mut errors,
    );
    let mut sample = sample_block.body;

    let missing_sample_loc = original_last_block_loc.as_ref();
    if sample.is_empty()
        && program.block(BlockKind::Block).is_none()
        && requires_entry_sample(&program)
    {
        let missing_entry_message = if control_outs_explicit && !audio_outs_explicit {
            "missing required 'block' section"
        } else {
            "missing required 'sample' block"
        };
        errors.push(
            Diagnostic::semantic_span(missing_entry_message, missing_sample_loc).compiler_only(),
        );
    }
    nominal_specialization::qualify_namespaced_program_symbols(
        &program,
        &const_artifacts,
        &mut struct_defs_raw,
        &mut defs,
        &mut init,
        &mut block_pre,
        &mut block_post,
        &mut sample,
        &mut events,
        &mut errors,
    );

    // Resolve executable layouts only once their owner's effective context is known.
    for body in [&mut block_pre, &mut block_post] {
        normalize_body_metadata(body, &[], &mut const_artifacts, options, &mut errors);
    }
    normalize_body_metadata(
        &mut sample,
        &[],
        &mut const_artifacts,
        proc_runtime_analysis_options(options, sample_oversample_factor),
        &mut errors,
    );
    for event in &mut events {
        normalize_body_metadata(
            &mut event.body,
            &[],
            &mut const_artifacts,
            options,
            &mut errors,
        );
    }

    let nominal_specialization::SpecializedGenericStructs {
        template_names: generic_struct_template_names,
        templates: generic_struct_templates,
        inference: generic_struct_inference,
    } = nominal_specialization::specialize_program_generic_structs(
        &mut struct_defs_raw,
        &mut defs,
        &mut init,
        &mut block_pre,
        &mut block_post,
        &mut sample,
        &mut events,
        &mut top_level_delegates,
        &runtime_def_names,
        &raw_ins,
        &raw_outs,
        &raw_kouts,
        &raw_params,
        &const_scalar_types,
        &mut const_artifacts,
        &const_scope,
        options,
        &mut errors,
    );
    order_struct_defs_for_field_dependencies(&mut struct_defs_raw);

    let init_ranges =
        rewrite_integer_binding_ranges_in_list(&mut init, &HashMap::new(), options, &mut errors);
    let mut runtime_ranges =
        rewrite_integer_binding_ranges_in_list(&mut block_pre, &init_ranges, options, &mut errors);
    rewrite_integer_binding_ranges_in_list(
        &mut sample,
        &runtime_ranges,
        proc_runtime_analysis_options(options, sample_oversample_factor),
        &mut errors,
    );
    rewrite_integer_binding_ranges_in_list(&mut block_post, &runtime_ranges, options, &mut errors);
    for event in &mut events {
        let inherited = integer_binding_ranges_outside_params(
            &runtime_ranges,
            event.params.iter().map(|param| &param.name),
        );
        rewrite_integer_binding_ranges_in_list(&mut event.body, &inherited, options, &mut errors);
    }
    let mut proc_state_ranges = HashMap::new();
    for owner in lowering_shapes.keys() {
        let mut ranges = HashMap::new();
        collect_flattened_proc_integer_ranges(
            owner,
            "",
            &declared_proc_integer_ranges,
            &lowering_shapes,
            &mut HashSet::new(),
            &mut ranges,
        );
        if !ranges.is_empty() {
            proc_state_ranges.insert(owner.clone(), ranges);
        }
    }
    for def in &defs {
        let Some(operation) = processor_views
            .borrow()
            .operation(&def.name)
            .cloned()
            .filter(|operation| {
                operation.projection.edges.is_empty()
                    && operation.kind == crate::processor_views::ProcessorOperation::Init
            })
        else {
            continue;
        };
        let proc_ranges = proc_state_ranges
            .entry(operation.projection.owner)
            .or_default();
        collect_integer_binding_range_assignments(&def.body, proc_ranges);
    }
    check_local_port_duplicates(&raw_ins, "input", &mut errors);
    check_local_port_duplicates(&raw_outs, "output", &mut errors);
    check_local_port_duplicates(&raw_kouts, "control output", &mut errors);
    check_local_param_duplicates(&raw_params, &mut errors);
    check_control_output_reserved_audio_names(&raw_kouts, "control output", &mut errors);

    let inferred_io = infer_numbered_io_from_sample(&sample);
    let mut inferred_owner_names = IoInference::default();
    for stmt in &init {
        infer_io_from_stmt(stmt, &mut inferred_owner_names);
    }
    for stmt in &block_pre {
        infer_io_from_stmt(stmt, &mut inferred_owner_names);
    }
    for stmt in &sample {
        infer_io_from_stmt(stmt, &mut inferred_owner_names);
    }
    for stmt in &block_post {
        infer_io_from_stmt(stmt, &mut inferred_owner_names);
    }
    for event in &events {
        for stmt in &event.body {
            infer_io_from_stmt(stmt, &mut inferred_owner_names);
        }
    }
    let inferred_param_prefix = match explicit_param_prefix {
        Some("kin") => {
            if inferred_owner_names.max_param > 0 {
                errors.push(Diagnostic::semantic_span(
                    "implicit paramN parameters cannot be mixed with a kins block; use kinN names with kins",
                    Span::ZERO,
                ));
            }
            "kin"
        }
        Some(_) => {
            if inferred_owner_names.max_kin > 0 {
                errors.push(Diagnostic::semantic_span(
                    "implicit kinN parameters cannot be mixed with a params block; use paramN names with params",
                    Span::ZERO,
                ));
            }
            "param"
        }
        None if inferred_owner_names.max_kin > 0 && inferred_owner_names.max_param == 0 => "kin",
        None => {
            if inferred_owner_names.max_kin > 0 && inferred_owner_names.max_param > 0 {
                errors.push(Diagnostic::semantic_span(
                    "implicit kinN and paramN parameters cannot be mixed in the same top-level program",
                    Span::ZERO,
                ));
            }
            "param"
        }
    };
    let inferred_param_max = if inferred_param_prefix == "kin" {
        inferred_owner_names.max_kin
    } else {
        inferred_owner_names.max_param
    };
    let params =
        normalize_numbered_param_decls(&raw_params, inferred_param_prefix, inferred_param_max);

    let ins_ports = normalize_numbered_port_decls(&raw_ins, "in", inferred_io.max_in);
    let mut audio_out_ports = normalize_numbered_port_decls(&raw_outs, "out", inferred_io.max_out);
    for port in &mut audio_out_ports {
        port.output_timing = Some(OutputTiming::Sample);
    }
    let mut control_out_ports =
        normalize_numbered_port_decls(&raw_kouts, "kout", inferred_owner_names.max_kout);
    for port in &mut control_out_ports {
        port.output_timing = Some(OutputTiming::Block);
    }
    check_port_name_conflicts(
        &audio_out_ports,
        "output",
        &control_out_ports,
        "control output",
        &mut errors,
    );
    let input_declared_names = ins_ports.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
    let mut output_declared_names = audio_out_ports
        .iter()
        .map(|p| p.name.clone())
        .collect::<Vec<_>>();
    output_declared_names.extend(control_out_ports.iter().map(|p| p.name.clone()));
    let (ins, in_types, in_arrays, in_defaults, in_ranges) =
        expand_port_decls(&ins_ports, "input", options, &mut errors);
    let (outs, out_types, out_arrays, _out_defaults, _out_ranges) =
        expand_port_decls(&audio_out_ports, "output", options, &mut errors);
    let (
        control_outs,
        control_out_types,
        control_out_arrays,
        _control_out_defaults,
        _control_out_ranges,
    ) = expand_port_decls(&control_out_ports, "control output", options, &mut errors);
    if !outs.is_empty() && block_section_without_sample && !has_top_sample_block {
        let block_loc = program
            .block(BlockKind::Block)
            .map(Block::loc)
            .unwrap_or_default();
        errors.push(
            Diagnostic::semantic_span(
                "block section with sample-rate outputs must include nested 'sample' block",
                block_loc,
            )
            .compiler_only(),
        );
    }

    let (typed_params, param_arrays) = coerce_params(&params, options, &mut errors);
    let port_index_params = uniform_port_index_info_from_types(
        params_explicit,
        typed_params.len(),
        typed_params.iter().map(|param| param.ty),
    );
    let port_index_ins = uniform_port_index_info_from_names(ins_explicit, &ins, &in_types);
    let mut dynamic_param_array_names = HashSet::<String>::new();
    if port_index_params.is_some() {
        dynamic_param_array_names.insert("params".to_owned());
        if params_block_is_kins {
            dynamic_param_array_names.insert("kins".to_owned());
        }
    }
    let typed_buffers = coerce_buffers(&buffers, options, &mut errors);
    let param_types = typed_params
        .iter()
        .map(|p| (p.name.clone(), p.ty))
        .collect::<HashMap<_, _>>();
    let param_ranges = typed_params
        .iter()
        .filter(|p| !p.name.contains('['))
        .filter_map(|p| p.range.map(|r| (p.name.clone(), r)))
        .collect::<HashMap<_, _>>();
    let mut occupied_temp_names = HashSet::<String>::new();
    occupied_temp_names.extend(input_declared_names.iter().cloned());
    occupied_temp_names.extend(output_declared_names.iter().cloned());
    occupied_temp_names.extend(params.iter().map(|p| p.name.clone()));
    occupied_temp_names.extend(typed_buffers.iter().map(|b| b.name.clone()));

    let mut make_unique_temp = |base: String| -> String {
        if occupied_temp_names.insert(base.clone()) {
            return base;
        }
        let mut idx = 1usize;
        loop {
            let candidate = format!("{base}_{idx}");
            if occupied_temp_names.insert(candidate.clone()) {
                return candidate;
            }
            idx += 1;
        }
    };

    let mut input_names = in_ranges
        .keys()
        .filter(|name| !input_smoothing_aliases.contains_key(*name))
        .cloned()
        .collect::<Vec<_>>();
    input_names.sort();
    let (input_aliases, input_hoists) =
        build_top_level_range_clamp_entry(&input_names, &in_ranges, |name| {
            make_unique_temp(format!(
                "__onda_clamped_in__{}",
                sanitize_symbol_component(name)
            ))
        });

    let mut param_names_sorted = param_ranges.keys().cloned().collect::<Vec<_>>();
    param_names_sorted.sort();
    let (param_aliases, param_hoists) =
        build_top_level_range_clamp_entry(&param_names_sorted, &param_ranges, |name| {
            make_unique_temp(format!(
                "__onda_clamped_param__{}",
                sanitize_symbol_component(name)
            ))
        });
    let init_param_hoists = param_hoists.clone();
    let no_shadowed_names = HashSet::new();

    let mut process_clamp_usage = TopLevelRangeClampUsage::default();
    for stmt in &mut block_pre {
        rewrite_top_level_range_clamps_in_stmt(
            stmt,
            &input_aliases,
            &param_aliases,
            &no_shadowed_names,
            false,
            true,
            &mut process_clamp_usage,
        );
    }
    for stmt in &mut sample {
        rewrite_top_level_range_clamps_in_stmt(
            stmt,
            &input_aliases,
            &param_aliases,
            &no_shadowed_names,
            true,
            true,
            &mut process_clamp_usage,
        );
    }
    for stmt in &mut block_post {
        rewrite_top_level_range_clamps_in_stmt(
            stmt,
            &input_aliases,
            &param_aliases,
            &no_shadowed_names,
            false,
            true,
            &mut process_clamp_usage,
        );
    }

    let process_param_hoists =
        used_top_level_range_clamp_hoists(param_hoists, &process_clamp_usage.aliases);
    if !process_param_hoists.is_empty() {
        let mut rewritten = process_param_hoists;
        rewritten.append(&mut block_pre);
        block_pre = rewritten;
    }
    let process_input_hoists =
        used_top_level_range_clamp_hoists(input_hoists, &process_clamp_usage.aliases);
    if !process_input_hoists.is_empty() {
        let mut rewritten = process_input_hoists;
        rewritten.append(&mut sample);
        sample = rewritten;
    }

    let mut init_clamp_usage = TopLevelRangeClampUsage::default();
    for stmt in &mut init {
        rewrite_top_level_range_clamps_in_stmt(
            stmt,
            &HashMap::new(),
            &param_aliases,
            &no_shadowed_names,
            false,
            true,
            &mut init_clamp_usage,
        );
    }
    let mut used_init_hoists =
        used_top_level_range_clamp_hoists(init_param_hoists, &init_clamp_usage.aliases);
    if !used_init_hoists.is_empty() {
        used_init_hoists.append(&mut init);
        init = used_init_hoists;
    }

    for event in &mut events {
        let (event_param_aliases, event_param_hoists) =
            build_top_level_range_clamp_entry(&param_names_sorted, &param_ranges, |name| {
                make_unique_temp(format!(
                    "__onda_clamped_event_{}_param__{}",
                    sanitize_symbol_component(&event.name),
                    sanitize_symbol_component(name)
                ))
            });
        let mut event_clamp_usage = TopLevelRangeClampUsage::default();
        let shadowed_names = event
            .params
            .iter()
            .map(|param| param.name.clone())
            .collect::<HashSet<_>>();
        for stmt in &mut event.body {
            rewrite_top_level_range_clamps_in_stmt(
                stmt,
                &HashMap::new(),
                &event_param_aliases,
                &shadowed_names,
                false,
                true,
                &mut event_clamp_usage,
            );
        }
        let mut used_event_hoists =
            used_top_level_range_clamp_hoists(event_param_hoists, &event_clamp_usage.aliases);
        if !used_event_hoists.is_empty() {
            used_event_hoists.append(&mut event.body);
            event.body = used_event_hoists;
        }
    }

    let mut all_declared = HashSet::new();
    check_unique_set(
        &input_declared_names,
        "input",
        &mut all_declared,
        &mut errors,
    );
    check_unique_set(
        &output_declared_names,
        "output",
        &mut all_declared,
        &mut errors,
    );
    check_unique_set(
        &params.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
        "param",
        &mut all_declared,
        &mut errors,
    );
    check_unique_set(
        &typed_buffers
            .iter()
            .map(|b| b.name.clone())
            .collect::<Vec<_>>(),
        "buffer",
        &mut all_declared,
        &mut errors,
    );
    check_unique_set(&const_scalar_names, "const", &mut all_declared, &mut errors);
    check_unique_set(
        &const_artifacts
            .const_array_infos
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        "const array",
        &mut all_declared,
        &mut errors,
    );
    check_unique_set(
        &const_def_names,
        "const def",
        &mut all_declared,
        &mut errors,
    );

    let mut struct_defs = HashMap::new();
    let mut seen_struct_defs = HashMap::<String, StructDef>::new();
    let mut typed_structs = Vec::new();
    let mut method_self_struct = HashMap::<String, String>::new();
    let mut callable_symbols_for_method_sugar =
        defs.iter().map(|d| d.name.clone()).collect::<HashSet<_>>();
    for s in &struct_defs_raw {
        for method in &s.methods {
            callable_symbols_for_method_sugar.insert(format!("{}.{}", s.name, method.name));
        }
    }
    for s in &struct_defs_raw {
        if s.fields.is_empty() {
            errors.push(Diagnostic::semantic_span(
                format!("struct '{}' must declare at least one data field", s.name),
                s.loc.clone(),
            ));
        }
        if is_builtin_constant_name(&s.name) {
            errors.push(Diagnostic::semantic_span(
                format!("struct name '{}' is reserved as a builtin constant", s.name),
                s.loc.clone(),
            ));
            continue;
        }
        if let Some(existing) = seen_struct_defs.get(&s.name) {
            if existing == s {
                continue;
            }
            errors.push(Diagnostic::semantic_span(
                format!("duplicate struct '{}'", s.name),
                s.loc.clone(),
            ));
            continue;
        }
        if all_declared.contains(&s.name) {
            errors.push(Diagnostic::semantic_span(
                format!("struct name '{}' conflicts with existing symbol", s.name),
                s.loc.clone(),
            ));
            continue;
        }
        if struct_defs.contains_key(&s.name) {
            errors.push(Diagnostic::semantic_span(
                format!("duplicate struct '{}'", s.name),
                s.loc.clone(),
            ));
            continue;
        }
        let typed_fields =
            coerce_struct_fields(&s.name, &s.type_params, &s.fields, options, &mut errors);
        struct_defs.insert(s.name.clone(), typed_fields.clone());
        typed_structs.push(TypedStruct {
            name: s.name.clone(),
            fields: typed_fields,
        });
        all_declared.insert(s.name.clone());
        seen_struct_defs.insert(s.name.clone(), s.clone());

        for method in lift_struct_methods(s, &mut errors) {
            if method.params.first().map(|param| param.name.as_str()) == Some("self") {
                method_self_struct.insert(method.name.clone(), s.name.clone());
            }
            defs.push(method);
        }
    }

    if let Err(error) = validate_aggregate_structure(&typed_structs) {
        errors.push(aggregate_layout_error_diagnostic(error, &struct_defs_raw));
        return Err(errors);
    }
    let validated_struct_count = typed_structs.len();

    normalize_struct_constructor_ranges_in_list(&mut init, &struct_defs);
    normalize_struct_constructor_ranges_in_list(&mut block_pre, &struct_defs);
    normalize_struct_constructor_ranges_in_list(&mut sample, &struct_defs);
    normalize_struct_constructor_ranges_in_list(&mut block_post, &struct_defs);
    for event in &mut events {
        normalize_struct_constructor_ranges_in_list(&mut event.body, &struct_defs);
    }
    for def in &mut defs {
        normalize_struct_constructor_ranges_in_list(&mut def.body, &struct_defs);
    }

    let method_resolution_return_types = infer_instance_method_return_types(
        &defs,
        &crate::def_semantics::CallTypeEnv::default(),
        &struct_defs,
    );
    let mut struct_method_symbols = method_self_struct
        .iter()
        .filter_map(|(method, owner)| (!proc_api.contains_key(owner)).then_some(method.clone()))
        .collect::<HashSet<_>>();

    let state_method_env = desugar_executable_owner_instance_method_calls(
        &mut init,
        [
            block_pre.as_mut_slice(),
            block_post.as_mut_slice(),
            sample.as_mut_slice(),
        ],
        &mut events,
        &mut defs,
        &crate::def_semantics::CallTypeEnv::default(),
        &crate::def_semantics::CallTypeEnv::default(),
        &method_resolution_return_types,
        &struct_defs,
        "",
        &struct_method_symbols,
        &callable_symbols_for_method_sugar,
    );

    // Authored defs are lexical-local. Keep compile-time data arrays available,
    // but do not let unrelated top-level ports, params, buffers, or state
    // influence their bodies. Compiler-generated executable defs select their
    // owner environment through `def_call_type_env` below.
    let mut function_env_seed = crate::def_semantics::CallTypeEnv::default();
    function_env_seed.processor_views = processor_views.clone();
    function_env_seed.processor_apis = proc_api.clone();
    function_env_seed.nominal_arrays = std::rc::Rc::new(
        lowering_shapes
            .iter()
            .map(|(owner, shape)| {
                let fields = shape
                    .nested_proc_array_slots
                    .iter()
                    .map(|(name, slots)| {
                        (
                            name.clone(),
                            crate::def_semantics::CallArrayType::nominal(
                                slots.proc_name.clone(),
                                Some(slots.len()),
                            ),
                        )
                    })
                    .collect();
                (owner.clone(), fields)
            })
            .collect(),
    );
    function_env_seed.sample_options = Some(
        crate::processor_lowering::proc_runtime_analysis_options(options, sample_oversample_factor),
    );
    let const_scalar_types = const_scalar_type_map(&const_artifacts);
    let const_scope = ConstScope::new(&const_artifacts);
    function_env_seed.bind_constants(
        &const_scalar_types,
        &const_artifacts.const_array_infos,
        Some(&const_scope),
        options,
    );
    let mut top_level_env = crate::def_semantics::CallTypeEnv::default();
    top_level_env.processor_views = processor_views.clone();
    top_level_env.sample_options = function_env_seed.sample_options;
    top_level_env.nominal_arrays = function_env_seed.nominal_arrays.clone();
    top_level_env.processor_apis = proc_api.clone();
    top_level_env.bind_constants(
        &const_scalar_types,
        &const_artifacts.const_array_infos,
        Some(&const_scope),
        options,
    );
    top_level_env
        .scalar_types
        .extend(in_types.iter().map(|(name, ty)| (name.clone(), *ty)));
    top_level_env
        .scalar_types
        .extend(out_types.iter().map(|(name, ty)| (name.clone(), *ty)));
    top_level_env
        .scalar_types
        .extend(param_types.iter().map(|(name, ty)| (name.clone(), *ty)));
    top_level_env
        .array_types
        .extend(in_arrays.iter().map(|(name, info)| {
            (
                name.clone(),
                crate::def_semantics::CallArrayType::primitive(info.elem_ty, Some(info.len)),
            )
        }));
    top_level_env
        .array_types
        .extend(out_arrays.iter().map(|(name, info)| {
            (
                name.clone(),
                crate::def_semantics::CallArrayType::primitive(info.elem_ty, Some(info.len)),
            )
        }));
    top_level_env
        .array_types
        .extend(param_arrays.iter().map(|(name, info)| {
            (
                name.clone(),
                crate::def_semantics::CallArrayType::primitive(info.elem_ty, Some(info.len)),
            )
        }));
    if let Some(info) = port_index_ins {
        top_level_env.array_types.insert(
            "ins".to_owned(),
            crate::def_semantics::CallArrayType::primitive(info.elem_ty, None),
        );
    }
    if let Some(info) = port_index_params {
        let surface = if params_block_is_kins {
            "kins"
        } else {
            "params"
        };
        top_level_env.array_types.insert(
            surface.to_owned(),
            crate::def_semantics::CallArrayType::primitive(info.elem_ty, None),
        );
    }
    top_level_env.buffer_types.extend(
        typed_buffers
            .iter()
            .map(|b| (b.name.clone(), (b.elem_ty, b.channels.clone()))),
    );
    top_level_env.buffer_array_lens.extend(
        typed_buffers
            .iter()
            .filter(|buffer| buffer.is_array)
            .map(|buffer| (buffer.name.clone(), buffer.array_len)),
    );
    top_level_env.struct_instances.extend(
        state_method_env
            .struct_instances
            .iter()
            .filter(|(name, ty)| {
                // Method discovery sees every init alias ahead of call typing.
                // Processor aliases acquire their complete view at their actual
                // declaration, rather than starting as plain owned instances.
                !proc_api.contains_key(*ty) || processor_views.borrow().roots.contains_key(*name)
            })
            .map(|(name, ty)| (name.clone(), ty.clone())),
    );
    top_level_env
        .array_types
        .extend(state_method_env.array_types.iter().filter(|(name, ty)| {
            !matches!(&ty.elem, crate::call_types::CallArrayElemType::Nominal(proc_name) if proc_api.contains_key(proc_name))
                || processor_views.borrow().roots.contains_key(*name)
        }).map(|(name, ty)| (name.clone(), ty.clone())));
    top_level_env
        .array_types
        .extend(
            top_level_proc_rewrite
                .global_proc_array_slots
                .iter()
                .map(|(name, slots)| {
                    (
                        name.clone(),
                        crate::def_semantics::CallArrayType::nominal(
                            slots.proc_name.clone(),
                            Some(slots.len()),
                        ),
                    )
                }),
        );

    // Overloads identify declarations; contexts belong to concrete instances.
    let (mut overload_candidates, mut def_public_name_by_internal) =
        crate::def_semantics::prepare_function_overloads(&mut defs);
    for (internal, public) in &def_public_name_by_internal {
        if let Some(factor) = def_sample_oversample_factors.get(public).copied() {
            def_sample_oversample_factors.insert(internal.clone(), factor);
        }
    }
    let proc_type_names = proc_api.keys().cloned().collect::<HashSet<_>>();
    let mut method_self_struct_internal = defs
        .iter()
        .filter_map(|def| {
            let public_name = def_public_name_by_internal
                .get(&def.name)
                .cloned()
                .unwrap_or_else(|| def.name.clone());
            method_self_struct
                .get(&public_name)
                .cloned()
                .map(|owner| (def.name.clone(), owner))
        })
        .collect::<HashMap<_, _>>();
    let mut provisional_fn_signatures = defs
        .iter()
        .map(|def| (def.name.clone(), FnSignature::from_def(def)))
        .collect::<HashMap<_, _>>();

    let const_signatures = function_env_seed
        .const_symbols
        .const_scope
        .as_ref()
        .unwrap()
        .signatures()
        .map(|(name, signature)| (name.clone(), signature.clone()))
        .collect::<HashMap<_, _>>();
    provisional_fn_signatures.extend(const_signatures.clone());

    let mut pre_overload_return_types = HashMap::new();
    crate::def_semantics::refresh_monomorphized_return_types(
        &mut pre_overload_return_types,
        &defs,
        &[],
        &provisional_fn_signatures,
        &HashMap::new(),
        &function_env_seed,
        &struct_defs,
    );

    rewrite_executable_call_scopes(
        &mut init,
        &mut block_pre,
        &mut sample,
        &mut block_post,
        &mut events,
        &top_level_env,
        |_boundary, stmts, env| {
            crate::def_semantics::rewrite_overloaded_calls_in_stmt_list(
                stmts,
                env,
                crate::def_semantics::CallTypeContext {
                    return_types: &pre_overload_return_types,
                    struct_defs: &struct_defs,
                },
                crate::def_semantics::OverloadOwnerContext {
                    defer_dependent_calls: true,
                },
                &overload_candidates,
                &mut errors,
            );
        },
    );
    let mut fn_signatures = const_signatures;
    let mut seen_public_function_symbols = HashSet::<String>::new();
    for def in &defs {
        let public_name = def_public_name_by_internal
            .get(&def.name)
            .cloned()
            .unwrap_or_else(|| def.name.clone());
        let def_diag = DiagCtx::new(def.loc.clone());
        if is_builtin_constant_name(&public_name) {
            push_semantic(
                def_diag,
                &mut errors,
                format!(
                    "function name '{}' is reserved as a builtin constant",
                    public_name
                ),
            );
            continue;
        }
        if is_builtin_function_name(&public_name) || is_internal_buffer_2d_fn(&public_name) {
            push_semantic(
                def_diag,
                &mut errors,
                format!("cannot redefine builtin function '{}'", public_name),
            );
            continue;
        }
        if struct_defs.contains_key(&public_name) {
            push_semantic(
                def_diag,
                &mut errors,
                format!("function name '{}' conflicts with struct name", public_name),
            );
            continue;
        }
        if all_declared.contains(&public_name)
            && !seen_public_function_symbols.contains(&public_name)
        {
            push_semantic(
                def_diag,
                &mut errors,
                format!(
                    "function name '{}' conflicts with existing symbol",
                    public_name
                ),
            );
            continue;
        }
        if fn_signatures.contains_key(&def.name) {
            push_semantic(
                def_diag,
                &mut errors,
                format!("duplicate function '{}'", def.name),
            );
            continue;
        }
        let mut signature = FnSignature::from_def(def);
        signature.display_name = Some(public_name.clone());
        fn_signatures.insert(def.name.clone(), signature);
        if seen_public_function_symbols.insert(public_name.clone()) {
            all_declared.insert(public_name.clone());
        }

        crate::callable_validation::validate_function_param_names(def, &public_name, &mut errors);
        for p in &def.params {
            if let Some(default) = &p.default {
                let borrowed = match p.ty.as_ref() {
                    Some(FnParamType::Struct(name)) => !def.type_params.contains(name),
                    Some(FnParamType::SizedArray {
                        generic_name: Some(name),
                        ..
                    }) => !def.type_params.contains(name),
                    Some(
                        FnParamType::Buffer(_)
                        | FnParamType::BufferArray { .. }
                        | FnParamType::Array(_)
                        | FnParamType::ArrayGeneric(_)
                        | FnParamType::BareBuffer,
                    ) => true,
                    Some(
                        FnParamType::Primitive(_)
                        | FnParamType::SizedArray {
                            generic_name: None, ..
                        }
                        | FnParamType::Tuple(_),
                    )
                    | None => false,
                };
                if borrowed {
                    crate::callable_validation::reject_borrowed_param_default(
                        p,
                        &public_name,
                        &mut errors,
                    );
                } else {
                    validate_default_expr(
                        default,
                        &mut errors,
                        &format!("function parameter '{}.{}'", public_name, p.name),
                        &function_env_seed.const_symbols,
                    );
                }
            }
        }
    }

    // --- Pre-mono validation: check generic def call-site type args ---
    validate_generic_def_type_args_in_stmts(&init, &fn_signatures, &mut errors);
    validate_generic_def_type_args_in_stmts(&block_pre, &fn_signatures, &mut errors);
    validate_generic_def_type_args_in_stmts(&sample, &fn_signatures, &mut errors);
    validate_generic_def_type_args_in_stmts(&block_post, &fn_signatures, &mut errors);
    for event in &events {
        validate_generic_def_type_args_in_stmts(&event.body, &fn_signatures, &mut errors);
    }
    for def in &defs {
        for default in def.params.iter().filter_map(|param| param.default.as_ref()) {
            validate_generic_def_type_args_in_expr(default, &fn_signatures, &mut errors);
        }
        validate_generic_def_type_args_in_stmts(&def.body, &fn_signatures, &mut errors);
    }

    // Validate templates before monomorphization: unused generic defs may be
    // removed below, but their source-level result contract must still hold.
    validate_def_return_control_flow(&defs, &fn_signatures, &mut errors);

    let mut deferred_generic_structs = DeferredGenericStructs::new(
        generic_struct_templates,
        struct_defs.keys().cloned(),
        generic_struct_inference,
    );
    let mut deferred_struct_methods = Vec::new();

    if sample_oversample_factor > 1 {
        collect_proc_argument_contexts(
            &sample,
            sample_oversample_factor,
            &top_level_proc_rewrite,
            &proc_api,
            &mut proc_instance_oversample_factors,
            &mut errors,
        );
    }

    def_monomorphization::monomorphize_program_defs(def_monomorphization::DefMonoContext {
        init: &mut init,
        block_pre: &mut block_pre,
        block_post: &mut block_post,
        sample: &mut sample,
        events: &mut events,
        defs: &mut defs,
        struct_defs_raw: &mut struct_defs_raw,
        struct_defs: &mut struct_defs,
        proc_state_ranges: &proc_state_ranges,
        runtime_ranges: &runtime_ranges,
        typed_structs: &mut typed_structs,
        fn_signatures: &mut fn_signatures,
        def_public_name_by_internal: &mut def_public_name_by_internal,
        overload_candidates: &mut overload_candidates,
        method_self_struct_internal: &mut method_self_struct_internal,
        struct_method_symbols: &mut struct_method_symbols,
        callable_symbols_for_method_sugar: &mut callable_symbols_for_method_sugar,
        def_sample_oversample_factors: &mut def_sample_oversample_factors,
        deferred_generic_structs: &mut deferred_generic_structs,
        deferred_struct_methods: &mut deferred_struct_methods,
        const_artifacts: &mut const_artifacts,
        function_env_seed: &mut function_env_seed,
        top_level_env: &mut top_level_env,
        generic_struct_template_names: &generic_struct_template_names,
        proc_type_names: &proc_type_names,
        processor_views: &processor_views,
        runtime_def_names: &mut runtime_def_names,
        options,
        errors: &mut errors,
    });

    let mut final_overload_return_types = HashMap::new();
    crate::def_semantics::refresh_monomorphized_return_types(
        &mut final_overload_return_types,
        &defs,
        &[],
        &fn_signatures,
        &HashMap::new(),
        &function_env_seed,
        &struct_defs,
    );
    // Receiver and overload resolution expose information to each other. Both
    // rewrites only replace unresolved source syntax, so this reaches a finite
    // fixed point even for chains of overloaded aggregate-producing calls.
    loop {
        desugar_executable_owner_instance_method_calls(
            &mut init,
            [
                block_pre.as_mut_slice(),
                block_post.as_mut_slice(),
                sample.as_mut_slice(),
            ],
            &mut events,
            &mut defs,
            &top_level_env,
            &function_env_seed,
            &final_overload_return_types,
            &struct_defs,
            "",
            &struct_method_symbols,
            &callable_symbols_for_method_sugar,
        );
        let mut ignored_errors = Vec::new();
        let mut resolved = 0;
        let runtime_function_env = rewrite_executable_call_scopes(
            &mut init,
            &mut block_pre,
            &mut sample,
            &mut block_post,
            &mut events,
            &top_level_env,
            |_boundary, stmts, env| {
                resolved += crate::def_semantics::rewrite_overloaded_calls_in_stmt_list(
                    stmts,
                    env,
                    crate::def_semantics::CallTypeContext {
                        return_types: &final_overload_return_types,
                        struct_defs: &struct_defs,
                    },
                    crate::def_semantics::OverloadOwnerContext {
                        defer_dependent_calls: true,
                    },
                    &overload_candidates,
                    &mut ignored_errors,
                );
            },
        );
        for def in &mut defs {
            let env = def_call_type_env(
                def,
                &runtime_def_names,
                &function_env_seed,
                &runtime_function_env,
            );
            resolved += rewrite_function_overloads(
                def,
                env,
                crate::def_semantics::CallTypeContext {
                    return_types: &final_overload_return_types,
                    struct_defs: &struct_defs,
                },
                crate::def_semantics::OverloadOwnerContext {
                    defer_dependent_calls: true,
                },
                &overload_candidates,
                &mut ignored_errors,
            );
        }
        if resolved == 0 {
            break;
        }
    }

    // Any calls left at their public overload name are genuinely
    // underconstrained after the fixed point. Run one strict pass to produce
    // the normal ambiguity/no-match diagnostics.
    let runtime_function_env = rewrite_executable_call_scopes(
        &mut init,
        &mut block_pre,
        &mut sample,
        &mut block_post,
        &mut events,
        &top_level_env,
        |boundary, stmts, env| {
            let context = crate::def_semantics::CallTypeContext {
                return_types: &final_overload_return_types,
                struct_defs: &struct_defs,
            };
            let boundary_env = boundary.map(|boundary| (boundary, env.clone()));
            crate::def_semantics::rewrite_overloaded_calls_in_stmt_list(
                stmts,
                env,
                context,
                crate::def_semantics::OverloadOwnerContext::default(),
                &overload_candidates,
                &mut errors,
            );
            if let Some((boundary, mut boundary_env)) = boundary_env {
                let operations = crate::processor_views::record_boundary_operations(
                    stmts,
                    &mut boundary_env,
                    context,
                );
                let mut views = processor_views.borrow_mut();
                views.boundary_operations.insert(boundary, operations);
                if matches!(
                    boundary,
                    crate::processor_views::ProcessorBoundary::Init
                        | crate::processor_views::ProcessorBoundary::BlockPre
                ) {
                    views
                        .boundary_views
                        .insert(boundary, boundary_env.processor_bindings);
                }
            }
        },
    );
    for def in &mut defs {
        let is_unresolved_template = fn_signatures.get(&def.name).is_some_and(|signature| {
            crate::def_semantics::signature_has_dependent_call_types(
                signature,
                &generic_struct_template_names,
                &proc_type_names,
            )
        });
        let env = def_call_type_env(
            def,
            &runtime_def_names,
            &function_env_seed,
            &runtime_function_env,
        );
        rewrite_function_overloads(
            def,
            env,
            crate::def_semantics::CallTypeContext {
                return_types: &final_overload_return_types,
                struct_defs: &struct_defs,
            },
            crate::def_semantics::OverloadOwnerContext {
                defer_dependent_calls: is_unresolved_template,
            },
            &overload_candidates,
            &mut errors,
        );
        if !is_unresolved_template {
            let operations = crate::processor_views::record_function_operations(
                def,
                env,
                crate::def_semantics::CallTypeContext {
                    return_types: &final_overload_return_types,
                    struct_defs: &struct_defs,
                },
            );
            processor_views
                .borrow_mut()
                .function_operations
                .insert(def.name.clone(), operations);
        }
    }

    if typed_structs.len() != validated_struct_count {
        if let Err(error) = validate_aggregate_structure(&typed_structs) {
            errors.push(aggregate_layout_error_diagnostic(error, &struct_defs_raw));
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }

    let input_names: HashSet<String> = ins.iter().cloned().collect();
    let source_struct_defs = processor_views.borrow().source_struct_defs(&struct_defs);
    let output_names: HashSet<String> = outs.iter().cloned().collect();
    let control_output_names: HashSet<String> = control_outs.iter().cloned().collect();
    let all_output_names = output_names
        .union(&control_output_names)
        .cloned()
        .collect::<HashSet<_>>();
    let all_output_array_names = out_arrays
        .keys()
        .chain(control_out_arrays.keys())
        .cloned()
        .collect::<HashSet<_>>();
    let mut io_surface_array_names = in_arrays
        .keys()
        .chain(all_output_array_names.iter())
        .cloned()
        .collect::<HashSet<_>>();
    if ins_explicit && !ins.is_empty() {
        io_surface_array_names.insert("ins".to_owned());
    }
    if audio_outs_explicit && !outs.is_empty() {
        io_surface_array_names.insert("outs".to_owned());
    }
    if control_outs_explicit && !control_outs.is_empty() {
        io_surface_array_names.insert("kouts".to_owned());
    }
    let mut io_surface_names = input_names
        .union(&all_output_names)
        .cloned()
        .collect::<HashSet<_>>();
    io_surface_names.extend(io_surface_array_names.iter().cloned());
    let mut all_output_types = out_types.clone();
    all_output_types.extend(
        control_out_types
            .iter()
            .map(|(name, ty)| (name.clone(), *ty)),
    );
    let param_names: HashSet<String> = typed_params.iter().map(|p| p.name.clone()).collect();
    let def_return_types =
        infer_def_return_types(&defs, &fn_signatures, &function_env_seed, &struct_defs);
    FnSignature::resolve_returns(&mut fn_signatures, &def_return_types);
    validate_def_return_types(
        &defs,
        &fn_signatures,
        &function_env_seed,
        &def_return_types,
        &struct_defs,
        &mut errors,
    );
    if !errors.is_empty() {
        return Err(errors);
    }
    fn_signatures
        .entry(PROC_INDEX_CALL_SENTINEL.to_owned())
        .or_insert_with(|| internal_proc_index_call_signature(false));
    fn_signatures
        .entry(format!(
            "{PROC_FIELD_SENTINEL_PREFIX}{PROC_INDEX_CALL_SENTINEL}"
        ))
        .or_insert_with(|| internal_proc_index_call_signature(true));
    data_permissions::update_readonly_data_param_signatures(
        &defs,
        &events,
        &mut fn_signatures,
        &function_env_seed,
        &runtime_function_env,
        &runtime_def_names,
        &struct_defs,
        &const_artifacts,
        &mut errors,
    );

    let mut state_scalars = HashMap::<String, PrimitiveType>::new();
    let mut declared_symbols = DeclaredSymbolMap::new();
    declared_symbols.extend(function_env_seed.const_symbols.clone());
    declared_symbols.const_scope = function_env_seed.const_symbols.const_scope.clone();
    declared_symbols.options = options;
    set_declared_symbol_types(
        &mut state_scalars,
        &mut declared_symbols,
        &input_names,
        &in_types,
        DeclaredScalarSymbolKind::Input,
    );
    set_declared_symbol_types(
        &mut state_scalars,
        &mut declared_symbols,
        &all_output_names,
        &all_output_types,
        DeclaredScalarSymbolKind::Output,
    );
    set_declared_symbol_types(
        &mut state_scalars,
        &mut declared_symbols,
        &param_names,
        &param_types,
        DeclaredScalarSymbolKind::Param,
    );
    for (fn_name, ret_ty) in &def_return_types {
        if let ReturnType::Scalar(scalar_ty) = ret_ty {
            insert_declared_symbol(
                &mut state_scalars,
                &mut declared_symbols,
                fn_name.clone(),
                DeclaredSymbolInfo::FunctionReturn { ty: *scalar_ty },
            );
        }
    }
    for buffer in &typed_buffers {
        let channels = match buffer.channels {
            TypedBufferChannels::Mono => BufferChannelInfo::Mono,
            TypedBufferChannels::Static(ch) => BufferChannelInfo::Static(ch),
            TypedBufferChannels::Dynamic => BufferChannelInfo::Dynamic,
        };
        insert_declared_symbol(
            &mut state_scalars,
            &mut declared_symbols,
            buffer.name.clone(),
            DeclaredSymbolInfo::Buffer {
                elem_ty: buffer.elem_ty,
                channels,
                array_len: buffer.array_len,
                is_array: buffer.is_array,
            },
        );
    }
    let mut init_known_scalars = param_names.clone();
    init_known_scalars.extend(state_scalars.keys().cloned());
    init_known_scalars.insert(TOP_LEVEL_INIT_ALL_NAME.to_owned());
    let init_locals = HashSet::new();
    let mut init_local_aliases = LocalAliasTypes::new();
    init_local_aliases.insert(TOP_LEVEL_INIT_ALL_NAME.to_owned(), PrimitiveType::Bool);
    let mut init_local_data_aliases = HashMap::new();
    seed_top_level_array_aliases(&mut init_local_data_aliases, &param_arrays, false);
    seed_top_level_array_aliases(
        &mut init_local_data_aliases,
        &const_artifacts.const_array_infos,
        false,
    );

    let init_default_ty =
        resolve_init_default_ty(init_default_decl_ty.as_ref(), "top-level", &mut errors);
    let top_level_proc_symbols = program
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::Proc(proc_def) => Some(proc_def.name.clone()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    let no_proc_event_names = HashSet::<String>::new();
    let init_ctx = InitAnalysisCtx {
        storage_struct_defs: &struct_defs,
        context_label: "top-level",
        common: ScopeAnalysisCtx {
            policy: ScopePolicy::Init,
            input_names: &input_names,
            output_names: &all_output_names,
            output_array_names: &all_output_array_names,
            io_surface_names: &io_surface_names,
            io_surface_array_names: &io_surface_array_names,
            dynamic_param_array_names: &dynamic_param_array_names,
            param_names: &param_names,
            struct_defs: &source_struct_defs,
            fn_signatures: &fn_signatures,
            fn_return_types: &def_return_types,
            options,
            port_index_ins: None,
            port_index_outs: None,
            port_index_params: None,
            port_index_kins: None,
            proc_event_names: &no_proc_event_names,
        },
        init_default_ty,
        proc_resolution: None,
        top_level_proc_symbols: Some(&top_level_proc_symbols),
    };
    let mut init_st = InitAnalysisState::new(
        init_known_scalars,
        init_local_aliases,
        init_local_data_aliases,
        declared_symbols,
        state_scalars,
    );
    analyze_owner_init_stmts(&init, &init_ctx, &init_locals, &mut init_st, &mut errors);
    let init_bindings = persistent_init_bindings(&init, &init_st, &pinned_state_roots, &mut errors);
    let init_local_data_names = init_st
        .local_array_aliases
        .keys()
        .filter(|name| !init_bindings.local_array_aliases.contains_key(*name))
        .chain(
            init_st
                .local_struct_aliases
                .keys()
                .filter(|name| !init_bindings.local_struct_aliases.contains_key(*name)),
        )
        .cloned()
        .collect();
    guard_pinned_initializers(&mut init, TOP_LEVEL_INIT_ALL_NAME);
    let InitAnalysisState {
        known_scalars: _init_known_scalars,
        local_aliases: _init_local_aliases,
        local_array_aliases: _init_local_data_aliases,
        mut declared_symbols,
        mut state_scalars,
        mut state_arrays,
        state_array_struct_roots,
        struct_instances,
        nested_proc_arrays,
        mut state_tuples,
        ..
    } = init_st;
    for (root, struct_name) in &struct_instances {
        extend_struct_field_integer_ranges(&mut runtime_ranges, root, struct_name, &struct_defs);
    }
    rewrite_integer_binding_ranges_in_list(&mut init, &runtime_ranges, options, &mut errors);
    rewrite_integer_binding_ranges_in_list(&mut block_pre, &runtime_ranges, options, &mut errors);
    rewrite_integer_binding_ranges_in_list(
        &mut sample,
        &runtime_ranges,
        proc_runtime_analysis_options(options, sample_oversample_factor),
        &mut errors,
    );
    rewrite_integer_binding_ranges_in_list(&mut block_post, &runtime_ranges, options, &mut errors);
    for event in &mut events {
        let inherited = integer_binding_ranges_outside_params(
            &runtime_ranges,
            event.params.iter().map(|param| &param.name),
        );
        rewrite_integer_binding_ranges_in_list(&mut event.body, &inherited, options, &mut errors);
    }
    let mut struct_array_field_ranges = HashMap::new();
    for (root, info) in &state_array_struct_roots {
        extend_struct_field_integer_ranges(
            &mut struct_array_field_ranges,
            root,
            &info.struct_name,
            &struct_defs,
        );
    }
    rewrite_indexed_integer_ranges_in_list(&mut init, &struct_array_field_ranges);
    rewrite_indexed_integer_ranges_in_list(&mut block_pre, &struct_array_field_ranges);
    rewrite_indexed_integer_ranges_in_list(&mut sample, &struct_array_field_ranges);
    rewrite_indexed_integer_ranges_in_list(&mut block_post, &struct_array_field_ranges);
    for event in &mut events {
        rewrite_indexed_integer_ranges_in_list(&mut event.body, &struct_array_field_ranges);
    }
    for (param_name, alias) in &param_aliases {
        if process_clamp_usage.dynamic_param_aliases.contains(alias) {
            let ty = param_types
                .get(param_name)
                .copied()
                .expect("range-clamped parameter must have a declared scalar type");
            state_scalars.insert(alias.clone(), ty);
        }
    }
    let control_out_array_slots = control_out_arrays
        .iter()
        .flat_map(|(name, info)| (0..info.len).map(move |idx| format!("{name}[{idx}]")))
        .collect::<HashSet<_>>();
    for name in &control_outs {
        if control_out_array_slots.contains(name) {
            continue;
        }
        let ty = *control_out_types.get(name).unwrap_or(&PrimitiveType::F32);
        state_scalars.insert(name.clone(), ty);
    }
    for (name, info) in &control_out_arrays {
        state_arrays.insert(name.clone(), info.len);
        insert_declared_symbol(
            &mut state_scalars,
            &mut declared_symbols,
            name.clone(),
            DeclaredSymbolInfo::DataArray {
                elem_ty: info.elem_ty,
            },
        );
    }
    let init_writable_roots = collect_runtime_state_roots(&state_scalars, &state_arrays);
    let empty_nested_proc_instances = HashMap::<String, ProcNestedState>::new();

    // Rewrite struct-array inline field sentinels (for example `data[0].field` and
    // `data[0].field[i]`) to flattened Index exprs before runtime analysis.
    rewrite_owner_struct_array_inline_fields(
        ExecutableOwnerBodies {
            init: &mut init,
            block_pre: &mut block_pre,
            sample: &mut sample,
            block_post: &mut block_post,
            events: &mut events,
        },
        &state_array_struct_roots,
        &struct_defs,
        &declared_symbols,
        crate::processor_lowering::proc_runtime_analysis_options(options, sample_oversample_factor),
        &mut errors,
    );

    let sample_port_index_outs =
        uniform_port_index_info_from_names(audio_outs_explicit, &outs, &out_types);
    let block_port_index_outs = uniform_port_index_info_from_names(
        control_outs_explicit,
        &control_outs,
        &control_out_types,
    );
    let port_index_kins = if params_block_is_kins {
        port_index_params
    } else {
        None
    };

    let typed_delegates =
        coerce_typed_delegates(&top_level_delegates, &struct_defs, options, &mut errors);
    let typed_events = coerce_typed_events(
        &events,
        true,
        true,
        "top-level",
        &struct_defs,
        options,
        &mut errors,
    );
    let analysis_plan_seeds = build_top_level_owner_analysis_plan_seeds(
        &param_names,
        &input_names,
        &output_names,
        &control_output_names,
        &state_scalars,
        &in_arrays,
        &out_arrays,
        &control_out_arrays,
        &param_arrays,
        &const_artifacts.const_array_infos,
    );
    {
        let mut runtime_state = ExecutableOwnerRuntimeState {
            init_bindings: Some(&init_bindings),
            state_scalars: &mut state_scalars,
            declared_symbols: &declared_symbols,
            state_arrays: &state_arrays,
            state_array_struct_roots: &state_array_struct_roots,
            nested_proc_instances: &empty_nested_proc_instances,
            proc_array_roots: &nested_proc_arrays,
            struct_instances: &struct_instances,
            state_tuples: &mut state_tuples,
        };
        let mut runtime_plans = analysis_plan_seeds
            .runtime_scope_plans(
                RuntimeScopeBodies {
                    block_pre: &block_pre,
                    sample: &sample,
                    block_post: &block_post,
                },
                RuntimeScopePlanInputs {
                    sample_input_names: &input_names,
                    block_output_names: &control_output_names,
                    sample_output_names: &output_names,
                    output_array_names: &all_output_array_names,
                    io_surface_names: &io_surface_names,
                    io_surface_array_names: &io_surface_array_names,
                    dynamic_param_array_names: &dynamic_param_array_names,
                    param_names: &param_names,
                    struct_defs: &source_struct_defs,
                    fn_signatures: &fn_signatures,
                    fn_return_types: &def_return_types,
                    options,
                    port_index_ins,
                    block_port_index_outs,
                    sample_port_index_outs,
                    port_index_params,
                    port_index_kins,
                    registration_input_names: &input_names,
                    registration_output_names: &all_output_names,
                    registration_param_names: &param_names,
                    proc_event_names: &no_proc_event_names,
                },
            )
            .to_vec();
        runtime_plans[1].common.options = crate::processor_lowering::proc_runtime_analysis_options(
            options,
            sample_oversample_factor,
        );
        let helper_plan = runtime_plans[0].clone();
        runtime_plans.extend(
            defs.iter()
                .filter(|def| runtime_def_names.contains(&def.name))
                .map(|def| {
                    let mut plan = RuntimeScopePlan {
                        params: &def.params,
                        stmts: &def.body,
                        ..helper_plan.clone()
                    };
                    plan.common.options = crate::processor_lowering::proc_runtime_analysis_options(
                        options,
                        def_sample_oversample_factors
                            .get(&def.name)
                            .copied()
                            .unwrap_or(1),
                    );
                    for param in &def.params {
                        match param.ty.as_ref() {
                            Some(FnParamType::Primitive(ty)) => {
                                plan.runtime_known_scalars.insert(param.name.clone());
                                plan.runtime_local_aliases.insert(param.name.clone(), *ty);
                            }
                            Some(FnParamType::Array(Some(elem))) => {
                                plan.runtime_local_array_aliases.insert(
                                    param.name.clone(),
                                    LocalArrayAliasInfo {
                                        proven_len: None,
                                        len: 1,
                                        static_len: None,
                                        elem_ty: *elem,
                                        elem_struct: None,
                                        writable: false,
                                    },
                                );
                            }
                            Some(FnParamType::SizedArray {
                                elem: Some(elem),
                                size,
                                ..
                            }) => {
                                let len =
                                    crate::def_semantics::const_positive_usize_for_call_type(size)
                                        .unwrap_or(1);
                                plan.runtime_local_array_aliases.insert(
                                    param.name.clone(),
                                    LocalArrayAliasInfo {
                                        proven_len: None,
                                        len,
                                        static_len: Some(len),
                                        elem_ty: *elem,
                                        elem_struct: None,
                                        writable: false,
                                    },
                                );
                            }
                            _ => {
                                // Runtime-context defs are compiler generated. Any
                                // non-scalar payload shape is validated by its
                                // originating event/delegate declaration and by the
                                // ordinary function-call contract below.
                                plan.runtime_known_scalars.insert(param.name.clone());
                            }
                        }
                    }
                    plan
                }),
        );
        analyze_owner_runtime_scopes(&mut runtime_state, runtime_plans, &mut errors);

        let event_plan = analysis_plan_seeds.event_plan(
            runtime_state.state_scalars,
            EventPlanInputs {
                typed_events: &typed_events,
                init_writable_roots: &init_writable_roots,
                input_names: &input_names,
                output_names: &all_output_names,
                output_array_names: &all_output_array_names,
                io_surface_names: &io_surface_names,
                io_surface_array_names: &io_surface_array_names,
                dynamic_param_array_names: &dynamic_param_array_names,
                param_names: &param_names,
                validation_input_names: &input_names,
                validation_output_names: &all_output_names,
                struct_defs: &source_struct_defs,
                fn_signatures: &fn_signatures,
                fn_return_types: &def_return_types,
                options,
                port_index_ins: None,
                port_index_outs: None,
                port_index_params: None,
                port_index_kins: None,
                proc_event_names: &no_proc_event_names,
            },
        );
        analyze_owner_events(&runtime_state, event_plan, &mut errors);
    }

    let mut block_exec = block_pre.clone();
    block_exec.extend(block_post.clone());
    let mut sample_and_event_exec = sample.clone();
    for event in &typed_events {
        sample_and_event_exec.extend(event.body.clone());
    }

    let current_declared_symbols = &declared_symbols;
    let mut inferred_array_bindings = HashMap::<String, InferredArrayParam>::new();
    for (name, info) in &out_arrays {
        inferred_array_bindings.insert(
            name.clone(),
            InferredArrayParam {
                elem_ty: info.elem_ty,
                len: info.len,
            },
        );
    }
    for (name, info) in &control_out_arrays {
        inferred_array_bindings.insert(
            name.clone(),
            InferredArrayParam {
                elem_ty: info.elem_ty,
                len: info.len,
            },
        );
    }
    for (name, info) in &param_arrays {
        inferred_array_bindings.insert(
            name.clone(),
            InferredArrayParam {
                elem_ty: info.elem_ty,
                len: info.len,
            },
        );
    }
    let const_array_bindings = const_artifacts
        .const_array_infos
        .iter()
        .map(|(name, info)| {
            (
                name.clone(),
                InferredArrayParam {
                    elem_ty: info.elem_ty,
                    len: info.len,
                },
            )
        })
        .collect::<HashMap<_, _>>();
    inferred_array_bindings.extend(const_array_bindings.clone());
    for (name, len) in &state_arrays {
        let elem_ty = declared_symbol_scalar_type(current_declared_symbols, name)
            .unwrap_or(PrimitiveType::F32);
        inferred_array_bindings.insert(name.clone(), InferredArrayParam { elem_ty, len: *len });
    }
    let inferred_struct_array_roots = state_array_struct_roots
        .iter()
        .map(|(name, info)| (name.clone(), info.struct_name.clone()))
        .collect::<HashMap<_, _>>();
    let mut inferred_proc_array_roots = nested_proc_arrays
        .iter()
        .filter_map(|(name, info)| {
            let size_context = format!("top-level processor array '{}' size", name);
            let len = eval_data_size_expr(&info.size_expr, options, &size_context, &mut errors)?;
            Some((
                name.clone(),
                InferredProcArrayParam {
                    proc_name: info.proc_name.clone(),
                    len,
                },
            ))
        })
        .collect::<HashMap<_, _>>();
    for (name, info) in &state_array_struct_roots {
        if !proc_api.contains_key(&info.struct_name) {
            continue;
        }
        inferred_proc_array_roots
            .entry(name.clone())
            .or_insert_with(|| InferredProcArrayParam {
                proc_name: info.struct_name.clone(),
                len: info.len,
            });
    }

    let reachable_def_names =
        collect_reachable_def_names(&init, &block_exec, &sample_and_event_exec, &defs);

    let mut def_source_struct_defs = source_struct_defs;

    let defs_requiring_param_inference = defs
        .iter()
        .filter(|def| {
            reachable_def_names.contains(&def.name)
                || processor_views.borrow().operation(&def.name).is_some()
                || def_has_concrete_param_contract(def, &method_self_struct_internal, &struct_defs)
        })
        .cloned()
        .collect::<Vec<_>>();
    let (inferred_def_params, synthesized_struct_defs) = infer_def_param_kinds(
        &defs_requiring_param_inference,
        &init,
        &block_exec,
        &sample,
        &typed_events,
        &struct_instances,
        &inferred_struct_array_roots,
        &inferred_proc_array_roots,
        &inferred_array_bindings,
        &const_array_bindings,
        &typed_buffers
            .iter()
            .map(|b| {
                (
                    b.name.clone(),
                    InferredBufferBinding {
                        candidates: vec![InferredBufferParam {
                            elem_ty: b.elem_ty,
                            channels: b.channels.clone(),
                        }],
                        is_array: b.is_array,
                    },
                )
            })
            .collect::<HashMap<_, _>>(),
        &runtime_def_names,
        &fn_signatures,
        &method_self_struct_internal,
        &def_source_struct_defs,
        &proc_type_names,
        options,
        &mut errors,
    );
    let mut def_struct_defs = struct_defs.clone();
    let mut synth_names = synthesized_struct_defs.keys().cloned().collect::<Vec<_>>();
    synth_names.sort();
    for name in synth_names {
        let fields = &synthesized_struct_defs[&name];
        def_struct_defs.insert(name.clone(), fields.clone());
        def_source_struct_defs.insert(name.clone(), fields.clone());
        typed_structs.push(TypedStruct {
            name,
            fields: fields.clone(),
        });
    }
    let aggregate_layouts = match AggregateLayoutTable::build(&typed_structs, &enums) {
        Ok(layouts) => layouts,
        Err(layout_errors) => {
            errors.extend(
                layout_errors
                    .into_iter()
                    .map(|error| aggregate_layout_error_diagnostic(error, &struct_defs_raw)),
            );
            AggregateLayoutTable::default()
        }
    };

    def_body_typing::analyze_def_bodies(def_body_typing::DefBodyTypingContext {
        defs: &mut defs,
        runtime_def_names: &runtime_def_names,
        reachable_def_names: &reachable_def_names,
        method_self_struct_internal: &method_self_struct_internal,
        struct_defs: &struct_defs,
        def_struct_defs: &def_struct_defs,
        def_source_struct_defs: &def_source_struct_defs,
        declared_symbols: &declared_symbols,
        const_artifacts: &const_artifacts,
        io_surface_names: &io_surface_names,
        io_surface_array_names: &io_surface_array_names,
        all_output_array_names: &all_output_array_names,
        dynamic_param_array_names: &dynamic_param_array_names,
        def_return_types: &def_return_types,
        def_sample_oversample_factors: &def_sample_oversample_factors,
        fn_signatures: &fn_signatures,
        inferred_def_params: &inferred_def_params,
        lowering_shapes: &lowering_shapes,
        proc_api: &proc_api,
        processor_views: &processor_views,
        no_proc_event_names: &no_proc_event_names,
        options,
        errors: &mut errors,
    });
    program_assembly::assemble_typed_program(program_assembly::ProgramAssemblyInputs {
        latency_samples,
        resolved_latencies,
        enums,
        options,
        interface_names,
        ins_explicit,
        audio_outs_explicit,
        control_outs_explicit,
        outs_explicit,
        params_explicit,
        ins,
        outs,
        control_outs,
        in_types,
        out_types,
        control_out_types,
        param_types,
        in_defaults,
        in_ranges,
        input_aliases,
        param_aliases,
        param_ranges,
        process_clamp_usage,
        input_smoothing_aliases,
        in_arrays,
        out_arrays,
        control_out_arrays,
        param_arrays,
        typed_params,
        typed_buffers,
        typed_structs,
        struct_defs,
        def_struct_defs,
        aggregate_layouts,
        state_scalars,
        state_arrays,
        state_tuples,
        init_local_data_names,
        init_bindings,
        transient_init_views,
        proc_api,
        top_level_proc_rewrite,
        declared_symbols,
        pinned_state_roots,
        compiler_owned_state_roots,
        compiler_scratch_state_roots,
        state_array_struct_roots,
        struct_instances,
        lowering_shapes,
        proc_state_ranges,
        init_ranges,
        runtime_ranges,
        defs,
        fn_signatures,
        runtime_def_names,
        method_self_struct_internal,
        inferred_def_params,
        def_return_types,
        generated_inline_hints,
        def_sample_oversample_factors,
        proc_step_oversample_meta,
        proc_instance_oversample_factors,
        sample_oversample_factor,
        init,
        block_pre,
        sample,
        block_post,
        typed_events,
        typed_delegates,
        const_artifacts,
        processor_views,
        authored_instance_roots,
        errors,
    })
}
