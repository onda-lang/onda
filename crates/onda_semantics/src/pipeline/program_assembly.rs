//! Final `TypedProgram` assembly: state/pin layout, contextual materialization,
//! latency validation across materialized clocks, and host interface views.
use super::*;

pub(super) struct ProgramAssemblyInputs {
    pub(super) latency_samples: u32,
    pub(super) resolved_latencies: latency::ResolvedLatencies,
    pub(super) enums: Vec<EnumDef>,
    pub(super) options: AnalysisOptions,
    pub(super) interface_names: HashMap<String, String>,
    pub(super) ins_explicit: bool,
    pub(super) audio_outs_explicit: bool,
    pub(super) control_outs_explicit: bool,
    pub(super) outs_explicit: bool,
    pub(super) params_explicit: bool,
    pub(super) ins: Vec<String>,
    pub(super) outs: Vec<String>,
    pub(super) control_outs: Vec<String>,
    pub(super) in_types: HashMap<String, PrimitiveType>,
    pub(super) out_types: HashMap<String, PrimitiveType>,
    pub(super) control_out_types: HashMap<String, PrimitiveType>,
    pub(super) param_types: HashMap<String, PrimitiveType>,
    pub(super) in_defaults: HashMap<String, TypedConstValue>,
    pub(super) in_ranges: HashMap<String, TypedValueRange>,
    pub(super) input_aliases: HashMap<String, String>,
    pub(super) param_aliases: HashMap<String, String>,
    pub(super) param_ranges: HashMap<String, TypedValueRange>,
    pub(super) process_clamp_usage: TopLevelRangeClampUsage,
    pub(super) input_smoothing_aliases: HashMap<String, String>,
    pub(super) in_arrays: HashMap<String, TypedArrayInfo>,
    pub(super) out_arrays: HashMap<String, TypedArrayInfo>,
    pub(super) control_out_arrays: HashMap<String, TypedArrayInfo>,
    pub(super) param_arrays: HashMap<String, TypedArrayInfo>,
    pub(super) typed_params: Vec<TypedParam>,
    pub(super) typed_buffers: Vec<TypedBufferDecl>,
    pub(super) typed_structs: Vec<TypedStruct>,
    pub(super) struct_defs: HashMap<String, Vec<TypedStructField>>,
    pub(super) def_struct_defs: HashMap<String, Vec<TypedStructField>>,
    pub(super) aggregate_layouts: AggregateLayoutTable,
    pub(super) state_scalars: HashMap<String, PrimitiveType>,
    pub(super) state_arrays: HashMap<String, usize>,
    pub(super) state_tuples: HashMap<String, Vec<PrimitiveType>>,
    pub(super) init_local_data_names: HashSet<String>,
    pub(super) init_bindings: ScopeFlowState,
    pub(super) transient_init_views: HashSet<String>,
    pub(super) proc_api: std::rc::Rc<HashMap<String, ProcApi>>,
    pub(super) top_level_proc_rewrite: TopLevelProcRewriteMeta,
    pub(super) declared_symbols: DeclaredSymbolMap,
    pub(super) pinned_state_roots: HashSet<String>,
    pub(super) compiler_owned_state_roots: HashSet<String>,
    pub(super) compiler_scratch_state_roots: HashSet<String>,
    pub(super) state_array_struct_roots: HashMap<String, ArrayStructRootInfo>,
    pub(super) struct_instances: HashMap<String, String>,
    pub(super) lowering_shapes: HashMap<String, ProcLoweringShape>,
    pub(super) proc_state_ranges: HashMap<String, HashMap<String, IntegerBindingRange>>,
    pub(super) init_ranges: HashMap<String, IntegerBindingRange>,
    pub(super) runtime_ranges: HashMap<String, IntegerBindingRange>,
    pub(super) defs: Vec<FunctionDef>,
    pub(super) fn_signatures: HashMap<String, FnSignature>,
    pub(super) runtime_def_names: HashSet<String>,
    pub(super) method_self_struct_internal: HashMap<String, String>,
    pub(super) inferred_def_params: HashMap<String, Vec<TypedFnParam>>,
    pub(super) def_return_types: HashMap<String, ReturnType>,
    pub(super) generated_inline_hints: HashMap<String, onda_mir::InlineHint>,
    pub(super) def_sample_oversample_factors: HashMap<String, usize>,
    pub(super) proc_step_oversample_meta: HashMap<String, ProcStepOversampleMeta>,
    pub(super) proc_instance_oversample_factors: HashMap<String, usize>,
    pub(super) sample_oversample_factor: usize,
    pub(super) init: Vec<Stmt>,
    pub(super) block_pre: Vec<Stmt>,
    pub(super) sample: Vec<Stmt>,
    pub(super) block_post: Vec<Stmt>,
    pub(super) typed_events: Vec<TypedEvent>,
    pub(super) typed_delegates: Vec<TypedDelegate>,
    pub(super) const_artifacts: SemanticConstArtifacts,
    pub(super) processor_views: std::rc::Rc<RefCell<crate::processor_views::ProcessorViewCatalog>>,
    pub(super) authored_instance_roots: HashSet<String>,
    pub(super) errors: Vec<Diagnostic>,
}

pub(super) fn assemble_typed_program(
    inputs: ProgramAssemblyInputs,
) -> Result<TypedProgram, Vec<Diagnostic>> {
    let ProgramAssemblyInputs {
        latency_samples,
        mut resolved_latencies,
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
        mut aggregate_layouts,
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
        mut compiler_owned_state_roots,
        compiler_scratch_state_roots,
        state_array_struct_roots,
        struct_instances,
        lowering_shapes,
        proc_state_ranges,
        init_ranges,
        runtime_ranges,
        mut defs,
        fn_signatures,
        runtime_def_names,
        method_self_struct_internal,
        inferred_def_params,
        def_return_types,
        generated_inline_hints,
        mut def_sample_oversample_factors,
        mut proc_step_oversample_meta,
        proc_instance_oversample_factors,
        sample_oversample_factor,
        mut init,
        mut block_pre,
        mut sample,
        mut block_post,
        mut typed_events,
        typed_delegates,
        const_artifacts,
        processor_views,
        authored_instance_roots,
        mut errors,
    } = inputs;
    if !errors.is_empty() {
        return Err(errors);
    }
    let mut sorted_state = state_scalars.keys().cloned().collect::<Vec<_>>();
    sorted_state.sort();
    let state_types = sorted_state
        .iter()
        .map(|name| {
            state_scalars
                .get(name)
                .copied()
                .unwrap_or(PrimitiveType::F32)
        })
        .collect::<Vec<_>>();

    let mut typed_data = state_arrays
        .into_iter()
        .map(|(name, len)| {
            let elem_ty = declared_symbol_scalar_type(&declared_symbols, &name)
                .unwrap_or(PrimitiveType::F32);
            TypedArrayVar { name, len, elem_ty }
        })
        .collect::<Vec<_>>();
    typed_data.sort_by(|a, b| a.name.cmp(&b.name));
    let pinned_state_roots = sorted_state
        .iter()
        .chain(typed_data.iter().map(|array| &array.name))
        .filter(|name| path_or_ancestor_is_declared(name, &pinned_state_roots))
        .cloned()
        .collect::<HashSet<_>>();
    compiler_owned_state_roots.extend(
        sorted_state
            .iter()
            .chain(typed_data.iter().map(|array| &array.name))
            .filter(|name| {
                let root = runtime_symbol_root(name);
                crate::internal_names::is_reserved_internal_identifier(root)
                    && !authored_instance_roots.contains(root)
            })
            .cloned(),
    );
    let compiler_owned_state_roots = sorted_state
        .iter()
        .chain(typed_data.iter().map(|array| &array.name))
        .filter(|name| path_or_ancestor_is_declared(name, &compiler_owned_state_roots))
        .cloned()
        .collect::<HashSet<_>>();
    let compiler_scratch_state_roots = sorted_state
        .iter()
        .chain(typed_data.iter().map(|array| &array.name))
        .filter(|name| path_or_ancestor_is_declared(name, &compiler_scratch_state_roots))
        .cloned()
        .collect::<HashSet<_>>();
    let mut typed_data_roots = state_array_struct_roots
        .into_iter()
        .map(|(name, info)| TypedArrayStructRoot {
            name,
            struct_name: info.struct_name,
            len: info.len,
        })
        .collect::<Vec<_>>();
    typed_data_roots.sort_by(|a, b| a.name.cmp(&b.name));

    let mut typed_nested_proc_arrays = Vec::new();
    let mut proc_names = lowering_shapes.keys().cloned().collect::<Vec<_>>();
    proc_names.sort();
    for owner_struct in proc_names {
        collect_typed_nested_proc_arrays(
            &owner_struct,
            &owner_struct,
            "",
            &lowering_shapes,
            &mut HashSet::new(),
            &mut typed_nested_proc_arrays,
        );
    }
    typed_nested_proc_arrays.sort_by(|lhs, rhs| {
        (&lhs.owner_struct, &lhs.field_name).cmp(&(&rhs.owner_struct, &rhs.field_name))
    });

    aggregate_layouts.populate_message_defaults(
        typed_events
            .iter()
            .flat_map(|event| &event.params)
            .chain(typed_delegates.iter().flat_map(|delegate| &delegate.params)),
        &def_struct_defs,
        options,
        &mut |expr, errors| {
            const_interpreter::materialize_expression(expr, &const_artifacts, options, errors)
        },
        &mut errors,
    );

    // Specialization and nested-state flattening can create additional
    // generated defs after the first range rewrite. Reapply the storage
    // contract to every final body before it crosses the TypedProgram
    // boundary; declarations make this pass idempotent by carrying
    // canonical inclusive bounds after their first rewrite.
    for def in &mut defs {
        let inherited = function_integer_binding_ranges(
            def,
            &proc_state_ranges,
            &runtime_ranges,
            &processor_views.borrow(),
        );
        let mut inherited = inherited;
        if let Some(param_kinds) = inferred_def_params.get(&def.name) {
            inherited.extend(struct_param_integer_ranges(
                def,
                param_kinds,
                &def_struct_defs,
            ));
            let indexed_ranges =
                struct_array_param_integer_ranges(def, param_kinds, &def_struct_defs);
            rewrite_indexed_integer_ranges_in_list(&mut def.body, &indexed_ranges);
        }
        rewrite_integer_binding_ranges_in_list(&mut def.body, &inherited, options, &mut errors);
    }

    reject_non_sample_proc_operator_calls(
        &init,
        &block_pre,
        &sample,
        &block_post,
        &typed_events,
        &defs,
        &proc_api,
        &processor_views.borrow(),
        &mut errors,
    );
    if !errors.is_empty() {
        return Err(errors);
    }

    let def_integer_range_params = defs
        .iter()
        .filter_map(|def| {
            let mut ranges = HashMap::new();
            if let Some(operation) = processor_views.borrow().operation(&def.name) {
                if let Some(proc_ranges) = proc_state_ranges.get(&operation.projection.owner) {
                    ranges.extend(proc_ranges.iter().filter_map(|(name, range)| {
                        typed_integer_range(range).map(|range| (name.clone(), range))
                    }));
                }
            }
            if let Some(param_kinds) = inferred_def_params.get(&def.name) {
                ranges.extend(
                    struct_param_integer_ranges(def, param_kinds, &def_struct_defs)
                        .into_iter()
                        .filter_map(|(name, range)| {
                            typed_integer_range(&range).map(|range| (name, range))
                        }),
                );
            }
            (!ranges.is_empty()).then(|| (def.name.clone(), ranges))
        })
        .collect::<HashMap<_, _>>();

    let mut all_typed_defs = defs
        .into_iter()
        .map(|d| {
            let param_kinds = inferred_def_params
                .get(&d.name)
                .cloned()
                .unwrap_or_else(|| vec![TypedFnParam::Scalar { ty: None }; d.params.len()]);
            let processor_types = param_kinds
                .iter()
                .filter_map(|kind| match kind {
                    TypedFnParam::Struct { struct_name }
                        if proc_api.contains_key(struct_name) =>
                    {
                        Some(struct_name.clone())
                    }
                    TypedFnParam::ProcArray { proc_name, .. } => Some(proc_name.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if !processor_types.is_empty() {
                processor_views
                    .borrow_mut()
                    .function_processors
                    .insert(d.name.clone(), processor_types);
            }
            let readonly_data_params = fn_signatures
                .get(&d.name)
                .map(|signature| signature.readonly_data_params.clone())
                .unwrap_or_default();
            let runtime_context = runtime_def_names.contains(&d.name);
            let origin = crate::compile_context::lowered_function_origin(&d.name);
            TypedFunction {
                compile_context: None,
                runtime_context,
                generated_inline_hint: generated_inline_hints
                    .get(origin)
                    .copied()
                    .or(runtime_context.then_some(onda_mir::InlineHint::Always)),
                publishes_print: statements_publish_print(&d.body),
                method_of: method_self_struct_internal.get(&d.name).cloned(),
                type_params: d.type_params.clone(),
                param_defaults: d.params.iter().map(|p| p.default.clone()).collect(),
                param_kinds,
                readonly_data_params,
                integer_range_params: def_integer_range_params
                    .get(&d.name)
                    .cloned()
                    .unwrap_or_default(),
                return_ty: def_return_types
                    .get(&d.name)
                    .cloned()
                    .unwrap_or(ReturnType::Scalar(PrimitiveType::F32)),
                returns_value: statements_return_value(&d.body),
                name: d.name,
                params: d.params.into_iter().map(|p| p.name).collect(),
                body: d.body,
            }
        })
        .collect::<Vec<_>>();
    let defs_in_postorder = runtime_def_postorder(&all_typed_defs, &mut errors);
    if !errors.is_empty() {
        return Err(errors);
    }
    inject_sample_def_owner_proc_block_hooks(
        &init,
        &sample,
        &mut block_pre,
        &mut block_post,
        &defs_in_postorder,
        &proc_api,
        &top_level_proc_rewrite.global_proc_instances,
        &top_level_proc_rewrite.global_proc_array_slots,
        &processor_views.borrow(),
        &mut errors,
    );
    runtime_defaults::share_runtime_defaults(&mut all_typed_defs);
    let defaults = runtime_defaults::RuntimeDefaults::new(&all_typed_defs, &def_struct_defs);
    let sample_options = crate::processor_lowering::proc_runtime_analysis_options(
        options,
        sample_oversample_factor,
    );
    use crate::processor_views::ProcessorBoundary;
    let mut roots = vec![
        (&mut init, options, ProcessorBoundary::Init),
        (&mut block_pre, options, ProcessorBoundary::BlockPre),
        (&mut sample, sample_options, ProcessorBoundary::Sample),
        (&mut block_post, options, ProcessorBoundary::BlockPost),
    ];
    roots.extend(
        typed_events
            .iter_mut()
            .enumerate()
            .map(|(index, event)| (&mut event.body, options, ProcessorBoundary::Event(index))),
    );
    let specialized = materialize_reachable_typed_defs(
        roots,
        all_typed_defs,
        &const_artifacts,
        crate::compile_context::CallContexts {
            host: options,
            functions: &def_sample_oversample_factors,
            instances: &proc_instance_oversample_factors,
        },
        &mut errors,
        &defaults,
        &mut processor_views.borrow_mut(),
    );
    if !errors.is_empty() {
        return Err(errors);
    }
    // Generated schedules remain keyed by their concrete helper names.
    for (source, name) in specialized.aliases {
        if let Some(factor) = def_sample_oversample_factors.get(&source).copied() {
            def_sample_oversample_factors.insert(name.clone(), factor);
        }
        if let Some(meta) = proc_step_oversample_meta.get(&source).cloned() {
            proc_step_oversample_meta.insert(name, meta);
        }
    }
    let typed_defs = specialized.defs;
    resolved_latencies.validate_materialized(
        &typed_defs,
        &processor_views.borrow(),
        &const_artifacts,
        options,
        &mut errors,
    );
    if !errors.is_empty() {
        return Err(errors);
    }

    let interface_views = match resolve_interface_views(
        ins_explicit,
        &ins,
        &in_types,
        &in_arrays,
        audio_outs_explicit,
        &outs,
        &out_types,
        &out_arrays,
        control_outs_explicit,
        &control_outs,
        &control_out_types,
        &control_out_arrays,
        params_explicit,
        &typed_params
            .iter()
            .map(|param| param.name.clone())
            .collect::<Vec<_>>(),
        &param_types,
        &param_arrays,
    ) {
        Ok(views) => views,
        Err(message) => {
            push_semantic(DiagCtx::default(), &mut errors, message);
            return Err(errors);
        }
    };
    let param_range_state_aliases = param_aliases.clone();
    let dynamic_input_range_aliases: HashMap<String, String> = input_aliases
        .into_iter()
        .filter(|(_, alias)| process_clamp_usage.dynamic_input_aliases.contains(alias))
        .collect();
    let dynamic_param_range_aliases: HashMap<String, String> = param_aliases
        .into_iter()
        .filter(|(_, alias)| process_clamp_usage.dynamic_param_aliases.contains(alias))
        .collect();
    let mut state_integer_ranges = sorted_state
        .iter()
        .filter_map(|name| {
            runtime_ranges
                .get(name)
                .or_else(|| init_ranges.get(name))
                .and_then(typed_integer_range)
                .map(|range| (name.clone(), range))
        })
        .collect::<HashMap<_, _>>();
    for (root, struct_name) in &struct_instances {
        visit_struct_field_paths(struct_name, &struct_defs, |path, field| {
            let flat_name = format!("{root}.{path}");
            if !state_scalars.contains_key(&flat_name) {
                return;
            }
            if let Some(range) = &field.integer_range {
                state_integer_ranges.insert(flat_name, *range);
            }
        });
    }
    for (source, alias) in &param_range_state_aliases {
        let Some(ty @ (PrimitiveType::I32 | PrimitiveType::I64)) =
            param_types.get(source).copied()
        else {
            continue;
        };
        let Some(range) = param_ranges.get(source) else {
            continue;
        };
        let exact_integer = |value| match value {
            TypedConstValue::I32(value) => Some(i64::from(value)),
            TypedConstValue::I64(value) => Some(value),
            _ => None,
        };
        let Some((min, max)) = exact_integer(range.min).zip(exact_integer(range.max)) else {
            continue;
        };
        if ty == PrimitiveType::I32
            && (i32::try_from(min).is_err() || i32::try_from(max).is_err())
        {
            continue;
        }
        state_integer_ranges.insert(
            alias.clone(),
            TypedIntegerRange {
                ty,
                min,
                max,
                wrap: false,
            },
        );
    }

    let processor_views = processor_views.borrow().clone();
    Ok(TypedProgram {
        latency_samples,
        enums,
        analysis_options: options,
        interface_names,
        ins,
        outs,
        control_outs,
        in_types,
        out_types,
        control_out_types,
        param_types,
        state_integer_ranges,
        pinned_state_roots,
        compiler_owned_state_roots,
        compiler_scratch_state_roots,
        in_defaults,
        in_ranges,
        dynamic_input_range_aliases,
        input_smoothing_aliases,
        dynamic_param_range_aliases,
        in_arrays,
        out_arrays,
        control_out_arrays,
        param_arrays,
        interface_views,
        const_arrays: specialized.const_arrays,
        params: typed_params,
        buffers: typed_buffers,
        structs: typed_structs,
        aggregate_layouts,
        defs: typed_defs,
        events: typed_events,
        delegates: typed_delegates,
        def_sample_oversample_factors,
        proc_step_oversample_meta,
        proc_instance_oversample_factors,
        proc_array_hook_types: proc_api
            .iter()
            .filter(|(_, api)| api.has_block && api.outputs.timing == OutputTiming::Sample)
            .map(|(name, _)| name.clone())
            .collect(),
        init,
        block_pre,
        sample_oversample_factor,
        sample,
        block_post,
        state_vars: sorted_state,
        state_types,
        state_tuples,
        array_vars: typed_data,
        array_struct_roots: typed_data_roots,
        init_local_data_names,
        init_view_names: init_bindings
            .local_array_aliases
            .keys()
            .chain(init_bindings.local_struct_aliases.keys())
            .filter(|name| !path_or_ancestor_is_declared(name, &transient_init_views))
            .cloned()
            .collect(),
        struct_roots: struct_instances,
        nested_proc_arrays: typed_nested_proc_arrays,
        processor_views,
        ins_explicit,
        audio_outs_explicit,
        control_outs_explicit,
        outs_explicit,
        params_explicit,
    })
}
