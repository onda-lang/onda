//! Per-function body validation, parameter ABI binding, and tuple-assignment scalarization.
use super::*;

pub(super) struct DefBodyTypingContext<'a> {
    pub(super) defs: &'a mut [FunctionDef],
    pub(super) runtime_def_names: &'a HashSet<String>,
    pub(super) reachable_def_names: &'a HashSet<String>,
    pub(super) method_self_struct_internal: &'a HashMap<String, String>,
    pub(super) struct_defs: &'a HashMap<String, Vec<TypedStructField>>,
    pub(super) def_struct_defs: &'a HashMap<String, Vec<TypedStructField>>,
    pub(super) def_source_struct_defs: &'a HashMap<String, Vec<TypedStructField>>,
    pub(super) declared_symbols: &'a DeclaredSymbolMap,
    pub(super) const_artifacts: &'a SemanticConstArtifacts,
    pub(super) io_surface_names: &'a HashSet<String>,
    pub(super) io_surface_array_names: &'a HashSet<String>,
    pub(super) all_output_array_names: &'a HashSet<String>,
    pub(super) dynamic_param_array_names: &'a HashSet<String>,
    pub(super) def_return_types: &'a HashMap<String, ReturnType>,
    pub(super) def_sample_oversample_factors: &'a HashMap<String, usize>,
    pub(super) fn_signatures: &'a HashMap<String, FnSignature>,
    pub(super) inferred_def_params: &'a HashMap<String, Vec<TypedFnParam>>,
    pub(super) lowering_shapes: &'a HashMap<String, ProcLoweringShape>,
    pub(super) proc_api: &'a std::rc::Rc<HashMap<String, ProcApi>>,
    pub(super) processor_views:
        &'a std::rc::Rc<RefCell<crate::processor_views::ProcessorViewCatalog>>,
    pub(super) no_proc_event_names: &'a HashSet<String>,
    pub(super) options: AnalysisOptions,
    pub(super) errors: &'a mut Vec<Diagnostic>,
}

pub(super) fn analyze_def_bodies(ctx: DefBodyTypingContext<'_>) {
    let DefBodyTypingContext {
        defs,
        runtime_def_names,
        reachable_def_names,
        method_self_struct_internal,
        struct_defs,
        def_struct_defs,
        def_source_struct_defs,
        declared_symbols,
        const_artifacts,
        io_surface_names,
        io_surface_array_names,
        all_output_array_names,
        dynamic_param_array_names,
        def_return_types,
        def_sample_oversample_factors,
        fn_signatures,
        inferred_def_params,
        lowering_shapes,
        proc_api,
        processor_views,
        no_proc_event_names,
        options,
        errors,
    } = ctx;
    let def_global_inputs = HashSet::<String>::new();
    let def_global_outputs = HashSet::<String>::new();
    let def_global_params = HashSet::<String>::new();
    let mut def_visible_symbols = declared_symbols
        .iter()
        .filter_map(|(name, info)| match info {
            DeclaredSymbolInfo::Constant { .. }
            | DeclaredSymbolInfo::ConstArray { .. }
            | DeclaredSymbolInfo::FunctionReturn { .. } => Some((name.clone(), info.clone())),
            _ => None,
        })
        .collect::<DeclaredSymbolMap>();
    def_visible_symbols.const_scope = declared_symbols.const_scope.clone();
    def_visible_symbols.options = options;
    for def in defs.iter_mut().filter(|def| {
        !runtime_def_names.contains(&def.name)
            && (reachable_def_names.contains(&def.name)
                || def_has_concrete_param_contract(def, method_self_struct_internal, struct_defs))
    }) {
        let def_error_start = errors.len();
        let fn_known = def
            .params
            .iter()
            .map(|p| p.name.clone())
            .collect::<HashSet<_>>();
        let mut def_io_surface_names = io_surface_names.clone();
        let mut def_io_surface_array_names = io_surface_array_names.clone();
        for param in &fn_known {
            def_io_surface_names.remove(param);
            def_io_surface_array_names.remove(param);
        }
        // Deferred constants still participate in body typing; reachable
        // references are materialized and folded after overload selection.
        let mut def_state_scalars = HashMap::new();
        let mut def_declared_symbols = def_visible_symbols.clone();
        let def_options = crate::processor_lowering::proc_runtime_analysis_options(
            options,
            def_sample_oversample_factors
                .get(&def.name)
                .copied()
                .unwrap_or(1),
        );
        def_declared_symbols.options = def_options;
        let fn_sig = fn_signatures.get(&def.name);
        // Def parameters are function-local and should be visible for local
        // type inference even though top-level runtime symbols are not.
        for (idx, param) in def.params.iter().enumerate() {
            let explicit_prim = fn_sig
                .and_then(|sig| sig.param_types.get(idx))
                .and_then(|ty| ty.as_ref())
                .and_then(|ty| match ty {
                    FnParamType::Primitive(prim) => Some(*prim),
                    FnParamType::Struct(_)
                    | FnParamType::Buffer(_)
                    | FnParamType::BufferArray { .. }
                    | FnParamType::Array(_)
                    | FnParamType::ArrayGeneric(_)
                    | FnParamType::SizedArray { .. }
                    | FnParamType::BareBuffer
                    | FnParamType::Tuple(_) => None,
                });
            if let Some(param_ty) = explicit_prim {
                def_state_scalars.insert(param.name.clone(), param_ty);
            } else {
                def_state_scalars.remove(&param.name);
            }
        }
        let fn_locals = HashSet::new();
        let fn_local_aliases = LocalAliasTypes::new();
        let mut fn_local_data_aliases = HashMap::new();
        seed_top_level_array_aliases(
            &mut fn_local_data_aliases,
            &const_artifacts.const_array_infos,
            false,
        );
        let fn_local_proc_aliases = HashMap::new();
        let param_names_vec = def
            .params
            .iter()
            .map(|p| p.name.clone())
            .collect::<Vec<_>>();
        let param_structs = inferred_def_params
            .get(&def.name)
            .map(|k| param_struct_map_from_kinds(&param_names_vec, k))
            .unwrap_or_default();
        let mut param_struct_arrays = def
            .params
            .iter()
            .filter_map(|param| match param.ty.as_ref() {
                Some(FnParamType::ArrayGeneric(struct_name))
                    if def_struct_defs.contains_key(struct_name)
                        && !def.type_params.contains(struct_name) =>
                {
                    Some((param.name.clone(), struct_name.clone()))
                }
                Some(FnParamType::SizedArray {
                    generic_name: Some(struct_name),
                    ..
                }) if def_struct_defs.contains_key(struct_name)
                    && !def.type_params.contains(struct_name) =>
                {
                    Some((param.name.clone(), struct_name.clone()))
                }
                _ => None,
            })
            .collect::<HashMap<_, _>>();
        for (name, struct_name) in inferred_def_params
            .get(&def.name)
            .map(|k| param_struct_array_map_from_kinds(&param_names_vec, k))
            .unwrap_or_default()
        {
            param_struct_arrays.entry(name).or_insert(struct_name);
        }
        let param_buffers = inferred_def_params
            .get(&def.name)
            .map(|k| param_buffer_map_from_kinds(&param_names_vec, k))
            .unwrap_or_default();
        let param_proc_arrays = inferred_def_params
            .get(&def.name)
            .map(|k| param_proc_array_map_from_kinds(&param_names_vec, k))
            .unwrap_or_default();
        // Processor state structs also appear in `def_struct_defs`; the final
        // inferred parameter kind is authoritative when a nominal array type
        // names a processor. Never register the same parameter as both ABIs.
        param_struct_arrays.retain(|name, _| !param_proc_arrays.contains_key(name));
        let param_arrays = inferred_def_params
            .get(&def.name)
            .map(|k| param_array_map_from_kinds(&param_names_vec, k))
            .unwrap_or_default();
        let param_array_static_lens = def
            .params
            .iter()
            .filter_map(|param| match param.ty.as_ref() {
                Some(FnParamType::SizedArray { size, .. }) => {
                    crate::def_semantics::const_positive_usize_for_call_type(size)
                        .map(|len| (param.name.as_str(), len))
                }
                _ => None,
            })
            .collect::<HashMap<_, _>>();
        for (param_name, elem_ty) in &param_arrays {
            fn_local_data_aliases.insert(
                param_name.clone(),
                LocalArrayAliasInfo {
                    proven_len: None,
                    len: 1,
                    static_len: param_array_static_lens.get(param_name.as_str()).copied(),
                    elem_ty: *elem_ty,
                    elem_struct: None,
                    writable: true,
                },
            );
        }
        for (param_name, proc_info) in &param_proc_arrays {
            let len = match &proc_info.size_expr {
                Expr::Int { value, .. } if *value >= 0 => *value as usize,
                _ => 1,
            };
            fn_local_data_aliases.insert(
                param_name.clone(),
                LocalArrayAliasInfo {
                    proven_len: None,
                    len,
                    static_len: Some(len),
                    elem_ty: PrimitiveType::F32,
                    elem_struct: Some(proc_info.proc_name.clone()),
                    writable: true,
                },
            );
            if let Some(api) = proc_api.get(&proc_info.proc_name) {
                for param in api.params.values().filter(|param| !param.private) {
                    fn_local_data_aliases.insert(
                        format!("{param_name}.{}", param.name),
                        LocalArrayAliasInfo {
                            proven_len: None,
                            len,
                            static_len: Some(len),
                            elem_ty: param.ty,
                            elem_struct: None,
                            writable: true,
                        },
                    );
                }
                if let Some(fields) = def_struct_defs.get(&proc_info.proc_name) {
                    for output in &api.outputs.names {
                        let Some(field) = fields.iter().find(|field| field.name == *output) else {
                            continue;
                        };
                        let TypedFieldType::Scalar(elem_ty) = field.ty else {
                            continue;
                        };
                        fn_local_data_aliases.insert(
                            format!("{param_name}.{output}"),
                            LocalArrayAliasInfo {
                                proven_len: None,
                                len,
                                static_len: Some(len),
                                elem_ty,
                                elem_struct: None,
                                writable: false,
                            },
                        );
                    }
                }
            }
            let has_block = proc_api
                .get(&proc_info.proc_name)
                .map(|api| api.has_block)
                .unwrap_or(false);
            if !has_block {
                continue;
            }
            let active_symbol = runtime_proc_array_active_symbol(param_name);
            fn_local_data_aliases.insert(
                active_symbol.clone(),
                LocalArrayAliasInfo {
                    proven_len: None,
                    len,
                    static_len: Some(len),
                    elem_ty: PrimitiveType::Bool,
                    elem_struct: None,
                    writable: true,
                },
            );
            insert_declared_symbol(
                &mut def_state_scalars,
                &mut def_declared_symbols,
                active_symbol,
                DeclaredSymbolInfo::DataArray {
                    elem_ty: PrimitiveType::Bool,
                },
            );
        }
        let mut def_param_array_struct_roots = HashMap::<String, ArrayStructRootInfo>::new();
        for (param_name, struct_name) in &param_struct_arrays {
            let declared_len = def
                .params
                .iter()
                .find(|param| param.name == *param_name)
                .and_then(|param| match param.ty.as_ref() {
                    Some(FnParamType::SizedArray { size, .. }) => {
                        crate::def_semantics::const_positive_usize_for_call_type(size)
                    }
                    _ => None,
                });
            register_struct_array_param_bindings(
                param_name,
                struct_name,
                declared_len,
                def_struct_defs,
                &mut def_declared_symbols,
                &mut fn_local_data_aliases,
                &mut def_param_array_struct_roots,
                errors,
            );
        }
        for (param_name, (elem_ty, channels, array_len, is_array)) in &param_buffers {
            let channel_info = match channels {
                TypedBufferChannels::Mono => BufferChannelInfo::Mono,
                TypedBufferChannels::Static(ch) => BufferChannelInfo::Static(*ch),
                TypedBufferChannels::Dynamic => BufferChannelInfo::Dynamic,
            };
            insert_declared_symbol(
                &mut def_state_scalars,
                &mut def_declared_symbols,
                param_name.clone(),
                DeclaredSymbolInfo::Buffer {
                    elem_ty: *elem_ty,
                    channels: channel_info,
                    array_len: *array_len,
                    is_array: *is_array,
                },
            );
        }
        let mut def_proc_vars = HashMap::<String, ProcCallInstance>::new();
        let mut def_proc_array_slots = ProcArrayDeclarations::new();
        let mut def_proc_block_active_symbols = HashMap::<String, String>::new();
        if let Some(kinds) = inferred_def_params.get(&def.name) {
            for (param_name, kind) in def.params.iter().map(|p| &p.name).zip(kinds.iter()) {
                match kind {
                    TypedFnParam::Struct { struct_name } => {
                        if let Some(shape) = lowering_shapes.get(struct_name) {
                            for (base, slots) in &shape.nested_proc_array_slots {
                                def_proc_array_slots
                                    .entry(base.clone())
                                    .or_insert_with(|| slots.clone());
                                let prefixed_base = format!("{param_name}.{base}");
                                let prefixed_slots = slots.qualified(param_name);
                                def_proc_array_slots
                                    .entry(prefixed_base.clone())
                                    .or_insert(prefixed_slots);
                                if let Some(active_field) =
                                    shape.nested_proc_active_fields.get(base)
                                {
                                    def_proc_block_active_symbols
                                        .entry(prefixed_base)
                                        .or_insert_with(|| format!("{param_name}.{active_field}"));
                                }
                                for slot in slots.binding_names() {
                                    def_proc_vars
                                        .entry(slot.clone())
                                        .or_insert(ProcCallInstance {
                                            proc_name: slots.proc_name.clone(),
                                            buffer_args: Vec::new(),
                                            delegate_context_args: Vec::new(),
                                            routes_owner_delegates: false,
                                        });
                                    let prefixed_slot = format!("{param_name}.{slot}");
                                    def_proc_vars.entry(prefixed_slot).or_insert(
                                        ProcCallInstance {
                                            proc_name: slots.proc_name.clone(),
                                            buffer_args: Vec::new(),
                                            delegate_context_args: Vec::new(),
                                            routes_owner_delegates: false,
                                        },
                                    );
                                }
                            }
                            for (instance_name, nested) in &shape.state.nested_procs {
                                def_proc_vars.entry(instance_name.clone()).or_insert(
                                    ProcCallInstance {
                                        proc_name: nested.proc_name.clone(),
                                        buffer_args: Vec::new(),
                                        delegate_context_args: Vec::new(),
                                        routes_owner_delegates: false,
                                    },
                                );
                                let prefixed_instance = format!("{param_name}.{instance_name}");
                                def_proc_vars.entry(prefixed_instance).or_insert(
                                    ProcCallInstance {
                                        proc_name: nested.proc_name.clone(),
                                        buffer_args: Vec::new(),
                                        delegate_context_args: Vec::new(),
                                        routes_owner_delegates: false,
                                    },
                                );
                            }
                        }
                        if proc_api.contains_key(struct_name) {
                            def_proc_vars.insert(
                                param_name.clone(),
                                ProcCallInstance {
                                    proc_name: struct_name.clone(),
                                    buffer_args: Vec::new(),
                                    delegate_context_args: Vec::new(),
                                    routes_owner_delegates: false,
                                },
                            );
                        }
                    }
                    TypedFnParam::ProcArray { proc_name, len } => {
                        let slot_names = ProcArrayDeclaration::new(
                            param_name.clone(),
                            proc_name.clone(),
                            *len,
                            true,
                        );
                        for slot_name in slot_names.binding_names() {
                            def_proc_vars.insert(
                                slot_name.clone(),
                                ProcCallInstance {
                                    proc_name: proc_name.clone(),
                                    buffer_args: Vec::new(),
                                    delegate_context_args: Vec::new(),
                                    routes_owner_delegates: false,
                                },
                            );
                        }
                        def_proc_array_slots.insert(param_name.clone(), slot_names);
                        def_proc_block_active_symbols.insert(
                            param_name.clone(),
                            runtime_proc_array_active_symbol(param_name),
                        );
                    }
                    _ => {}
                }
            }
        }
        let mut def_proc_array_roots = param_proc_arrays.clone();
        // Processor parameters expose typed resource members to source call
        // checking. The complete view supplies their actual captures during
        // MIR operation legalization, using current binding tables.
        for (receiver, instance) in &mut def_proc_vars {
            let Some(api) = proc_api.get(&instance.proc_name) else {
                continue;
            };
            instance.buffer_args = api
                .buffers
                .iter()
                .enumerate()
                .map(|(index, buffer)| {
                    let name = crate::processor_views::bound_resource_member(receiver, index);
                    let channels = match buffer.channels {
                        TypedBufferChannels::Mono => BufferChannelInfo::Mono,
                        TypedBufferChannels::Static(count) => BufferChannelInfo::Static(count),
                        TypedBufferChannels::Dynamic => BufferChannelInfo::Dynamic,
                    };
                    insert_declared_symbol(
                        &mut def_state_scalars,
                        &mut def_declared_symbols,
                        name.clone(),
                        DeclaredSymbolInfo::Buffer {
                            elem_ty: buffer.elem_ty,
                            channels,
                            array_len: buffer.array_len,
                            is_array: buffer.is_array,
                        },
                    );
                    Expr::var(name)
                })
                .collect();
        }
        for (base, slots) in &def_proc_array_slots {
            def_proc_array_roots
                .entry(base.clone())
                .or_insert_with(|| ProcNestedArrayState {
                    proc_name: slots.proc_name.clone(),
                    size_expr: Expr::int(slots.len() as i64),
                });
        }
        if (!def_proc_vars.is_empty() || !def_proc_array_slots.is_empty())
            && !def.name.contains(".__onda_proc_")
        {
            rewrite_proc_array_param_field_reads(&mut def.body, &param_proc_arrays, proc_api);
            rewrite_proc_calls_in_stmts(
                &mut def.body,
                &def_proc_vars,
                &def_proc_array_slots,
                proc_api,
                &def_declared_symbols,
                errors,
            );
            let mut rewritten_def_body = Vec::<Stmt>::new();
            for stmt in std::mem::take(&mut def.body) {
                rewritten_def_body.extend(rewrite_stmt_for_def_proc_block_guards(
                    stmt,
                    proc_api,
                    &def_proc_block_active_symbols,
                ));
            }
            def.body = rewritten_def_body;
        }
        let resolved_assignment_types = RefCell::new(AssignmentTypes::new());
        let def_ctx = DefStmtAnalysisCtx {
            common: ScopeAnalysisCtx {
                policy: ScopePolicy::Def,
                input_names: &def_global_inputs,
                output_names: &def_global_outputs,
                output_array_names: all_output_array_names,
                io_surface_names: &def_io_surface_names,
                io_surface_array_names: &def_io_surface_array_names,
                dynamic_param_array_names,
                param_names: &def_global_params,
                struct_defs: def_source_struct_defs,
                fn_signatures,
                fn_return_types: def_return_types,
                options: def_options,
                port_index_ins: None,
                port_index_outs: None,
                port_index_params: None,
                port_index_kins: None,
                proc_event_names: no_proc_event_names,
            },
            locals: &fn_locals,
            declared_symbols: &def_declared_symbols,
            param_structs: &param_structs,
            struct_array_roots: &def_param_array_struct_roots,
            proc_array_roots: &def_proc_array_roots,
            state_scalars: &def_state_scalars,
            resolved_assignment_types: &resolved_assignment_types,
        };
        let mut def_state = DefStmtAnalysisState::from_parts(
            fn_known,
            fn_local_aliases,
            fn_local_data_aliases,
            fn_local_proc_aliases,
        );
        rewrite_struct_array_inline_field_stmts(
            &mut def.body,
            &def_param_array_struct_roots,
            def_struct_defs,
            &def_declared_symbols,
            errors,
        );
        // Tuple parameters are mutable local copies. Seed both their arity and
        // component types so reassignment preserves the declared target types.
        if let Some(kinds) = inferred_def_params.get(&def.name) {
            for (param, kind) in def.params.iter().zip(kinds.iter()) {
                if let TypedFnParam::Tuple { elem_tys } = kind {
                    set_tracked_tuple_types(
                        &mut def_state.tuple_vars,
                        &mut def_state.local_aliases,
                        &param.name,
                        elem_tys,
                    );
                }
            }
        }
        analyze_def_stmt_list(&def.body, def_ctx, &mut def_state, 0, errors);
        if let Some((internal_source_name, _)) = def.name.split_once(".__onda_mono") {
            let source_name = fn_signatures
                .get(&def.name)
                .and_then(|signature| signature.display_name.as_deref())
                .unwrap_or(internal_source_name);
            for diagnostic in &mut errors[def_error_start..] {
                diagnostic.message = format!(
                    "while checking specialization of '{source_name}': {}",
                    diagnostic.message
                );
            }
        }
        retain_assignment_types(&mut def.body, resolved_assignment_types.into_inner());
        let proc_owner = processor_views
            .borrow()
            .operation(&def.name)
            .map(|operation| operation.projection.owner.clone());
        tuple_assignments::scalarize_tuple_assignments(&mut def.body, &mut |stores| {
            inject_bound_proc_param_hooks_in_stmts(
                proc_owner.as_deref(),
                stores,
                &def_proc_vars,
                &def_proc_array_slots,
                proc_api,
                errors,
            );
        });
    }
}
