//! Polymorphic function monomorphization and deferred generic struct specialization.
use super::*;

pub(super) struct DefMonoContext<'a> {
    pub(super) init: &'a mut Vec<Stmt>,
    pub(super) block_pre: &'a mut Vec<Stmt>,
    pub(super) block_post: &'a mut Vec<Stmt>,
    pub(super) sample: &'a mut Vec<Stmt>,
    pub(super) events: &'a mut Vec<EventDef>,
    pub(super) defs: &'a mut Vec<FunctionDef>,
    pub(super) struct_defs_raw: &'a mut Vec<StructDef>,
    pub(super) struct_defs: &'a mut HashMap<String, Vec<TypedStructField>>,
    pub(super) proc_state_ranges: &'a HashMap<String, HashMap<String, IntegerBindingRange>>,
    pub(super) runtime_ranges: &'a HashMap<String, IntegerBindingRange>,
    pub(super) typed_structs: &'a mut Vec<TypedStruct>,
    pub(super) fn_signatures: &'a mut HashMap<String, FnSignature>,
    pub(super) def_public_name_by_internal: &'a mut HashMap<String, String>,
    pub(super) overload_candidates: &'a mut HashMap<String, Vec<crate::def_semantics::OverloadCandidate>>,
    pub(super) method_self_struct_internal: &'a mut HashMap<String, String>,
    pub(super) struct_method_symbols: &'a mut HashSet<String>,
    pub(super) callable_symbols_for_method_sugar: &'a mut HashSet<String>,
    pub(super) def_sample_oversample_factors: &'a mut HashMap<String, usize>,
    pub(super) deferred_generic_structs: &'a mut DeferredGenericStructs,
    pub(super) deferred_struct_methods: &'a mut Vec<(String, FunctionDef)>,
    pub(super) const_artifacts: &'a mut SemanticConstArtifacts,
    pub(super) function_env_seed: &'a mut crate::def_semantics::CallTypeEnv,
    pub(super) top_level_env: &'a mut crate::def_semantics::CallTypeEnv,
    pub(super) generic_struct_template_names: &'a HashSet<String>,
    pub(super) proc_type_names: &'a HashSet<String>,
    pub(super) processor_views: &'a std::rc::Rc<RefCell<crate::processor_views::ProcessorViewCatalog>>,
    pub(super) runtime_def_names: &'a mut HashSet<String>,
    pub(super) options: AnalysisOptions,
    pub(super) errors: &'a mut Vec<Diagnostic>,
}

pub(super) fn monomorphize_program_defs(ctx: DefMonoContext<'_>) {
    let DefMonoContext {
        init,
        block_pre,
        block_post,
        sample,
        events,
        defs,
        struct_defs_raw,
        struct_defs,
        proc_state_ranges,
        runtime_ranges,
        typed_structs,
        fn_signatures,
        def_public_name_by_internal,
        overload_candidates,
        method_self_struct_internal,
        struct_method_symbols,
        callable_symbols_for_method_sugar,
        def_sample_oversample_factors,
        deferred_generic_structs,
        deferred_struct_methods,
        const_artifacts,
        function_env_seed,
        top_level_env,
        generic_struct_template_names,
        proc_type_names,
        processor_views,
        runtime_def_names,
        options,
        errors,
    } = ctx;
    let mut mandatory_mono: HashSet<String> = fn_signatures
        .iter()
        .filter_map(|(name, sig)| {
            // Const calls are checked from metadata and evaluated by the
            // const interpreter; they never need a runtime specialization.
            if const_artifacts.const_defs.contains_key(name) {
                return None;
            }
            crate::def_semantics::signature_requires_monomorphization(
                sig,
                generic_struct_template_names,
                proc_type_names,
            )
            .then_some(name.clone())
        })
        .collect();
    for name in &mandatory_mono {
        if let Some(signature) = fn_signatures.get_mut(name) {
            signature.requires_call_specialization = true;
        }
    }

    // Untyped scalar parameters are polymorphic in the source language.
    // Specialize them here from concrete call-site types so MIR and every
    // backend consume resolved signatures instead of independently
    // defaulting or inferring a type during code generation. Untyped
    // structural/proc-array parameters remain on the existing inference
    // path when their call argument is not a primitive or tuple.
    let scalar_candidates = fn_signatures
        .iter()
        .filter_map(|(name, sig)| {
            sig.param_types
                .iter()
                .any(Option::is_none)
                .then_some(name.clone())
        })
        .collect::<HashSet<_>>();
    let mut mono_eligible = mandatory_mono
        .union(&scalar_candidates)
        .cloned()
        .collect::<HashSet<_>>();
    // A processor's nominal state type does not describe its borrowed
    // callback and resource environment. Concrete processor parameters
    // therefore remain eligible for environment-shape specialization.
    mono_eligible.extend(
        fn_signatures
            .iter()
            .filter(|(_, signature)| {
                signature.param_types.iter().any(|ty| match ty {
                    Some(FnParamType::Struct(name) | FnParamType::ArrayGeneric(name)) => {
                        proc_type_names.contains(name)
                    }
                    Some(FnParamType::SizedArray {
                        generic_name: Some(name),
                        ..
                    }) => proc_type_names.contains(name),
                    _ => false,
                })
            })
            .map(|(name, _)| name.clone()),
    );
    // Also run mono pass when any def has untyped params that could be
    // inferred as tuple from call-site tuple literal args.
    let has_untyped_params = fn_signatures
        .values()
        .any(|sig| sig.param_types.iter().any(|pt| pt.is_none()));

    // Ordinary bodies need checked dimensions before overload selection.
    // Dependent bodies receive the same normalization after specialization.
    for def in defs.iter_mut() {
        if mandatory_mono.contains(&def.name) {
            continue;
        }
        let inherited = function_integer_binding_ranges(
            def,
            proc_state_ranges,
            runtime_ranges,
            &processor_views.borrow(),
        );
        normalize_function_metadata(
            def,
            const_artifacts,
            crate::processor_lowering::proc_runtime_analysis_options(
                options,
                def_sample_oversample_factors
                    .get(&def.name)
                    .copied()
                    .unwrap_or(1),
            ),
            errors,
            &inherited,
        );
    }

    if !mono_eligible.is_empty() || has_untyped_params {
        let mut mono_return_types = HashMap::new();
        crate::def_semantics::refresh_monomorphized_return_types(
            &mut mono_return_types,
            defs,
            &[],
            fn_signatures,
            &HashMap::new(),
            function_env_seed,
            struct_defs,
        );
        let mut generated_defs = Vec::<FunctionDef>::new();
        let mut generated_sigs = HashMap::<String, FnSignature>::new();
        let mut mono_cache = crate::def_semantics::MonoCache::new(defs);
        let mut normalized_generated_defs = 0;

        // Overload selection, specialization, and return inference form one
        // semantic fixed point. Rewriting a generated body can make its
        // return type concrete even when no overload name changed, and that
        // return type can decide an enclosing call on the next iteration.
        loop {
            let specialization_count_before = mono_cache.revision();
            // Apply one specialization rule to every executable region. The
            // scope driver propagates only bindings that are visible at each
            // program point (init state, block-carried values, and event
            // parameters).
            let runtime_function_env = rewrite_executable_call_scopes(
                init,
                block_pre,
                sample,
                block_post,
                events,
                top_level_env,
                |_boundary, stmts, env| {
                    *env = crate::def_semantics::monomorphize_calls_in_stmts(
                        stmts,
                        env,
                        &mono_eligible,
                        fn_signatures,
                        generic_struct_template_names,
                        struct_defs,
                        &mut generated_defs,
                        &mut generated_sigs,
                        &mut mono_cache,
                        &mut mono_return_types,
                        errors,
                        crate::def_semantics::MonoOwnerContext {
                            type_params: &[],
                            proc_types: proc_type_names,
                            return_type_env: function_env_seed,
                        },
                    );
                },
            );
            for def in defs.iter_mut() {
                let env = def_call_type_env(
                    def,
                    runtime_def_names,
                    function_env_seed,
                    &runtime_function_env,
                );
                // Select the declaration before specializing its calls,
                // for ordinary bodies just as for generated bodies below.
                rewrite_function_overloads(
                    def,
                    env,
                    crate::def_semantics::CallTypeContext {
                        return_types: &mono_return_types,
                        struct_defs,
                    },
                    crate::def_semantics::OverloadOwnerContext {
                        defer_dependent_calls: true,
                    },
                    overload_candidates,
                    errors,
                );
                crate::def_semantics::monomorphize_calls_in_function(
                    def,
                    env,
                    &mono_eligible,
                    fn_signatures,
                    generic_struct_template_names,
                    proc_type_names,
                    struct_defs,
                    &mut generated_defs,
                    &mut generated_sigs,
                    &mut mono_cache,
                    &mut mono_return_types,
                    errors,
                );
                if let Some(signature) = fn_signatures.get_mut(&def.name) {
                    signature.sync_defaults_from_def(def);
                }
            }
            materialize_deferred_generic_structs(
                deferred_generic_structs,
                &mut generated_defs,
                options,
                struct_defs_raw,
                typed_structs,
                struct_defs,
                deferred_struct_methods,
                errors,
            );
            if !deferred_struct_methods.is_empty() {
                let mut owner_by_public_name = HashMap::new();
                let mut methods = deferred_struct_methods
                    .drain(..)
                    .map(|(owner, method)| {
                        owner_by_public_name.insert(method.name.clone(), owner);
                        method
                    })
                    .collect::<Vec<_>>();
                let (method_overloads, method_public_names) =
                    crate::def_semantics::prepare_function_overloads(&mut methods);
                for (name, candidates) in method_overloads {
                    overload_candidates
                        .entry(name)
                        .or_default()
                        .extend(candidates);
                }
                def_public_name_by_internal.extend(method_public_names);

                for mut method in methods {
                    let public_name = def_public_name_by_internal
                        .get(&method.name)
                        .cloned()
                        .unwrap_or_else(|| method.name.clone());
                    let owner = owner_by_public_name[&public_name].clone();
                    struct_method_symbols.insert(public_name.clone());
                    callable_symbols_for_method_sugar.insert(public_name);
                    method_self_struct_internal.insert(method.name.clone(), owner);
                    normalize_struct_constructor_ranges_in_list(&mut method.body, struct_defs);
                    normalize_function_signature(
                        &mut method,
                        &HashSet::new(),
                        const_artifacts,
                        options,
                        errors,
                    );

                    let mut signature = FnSignature::from_def(&method);
                    signature.display_name =
                        def_public_name_by_internal.get(&method.name).cloned();
                    let requires_mono =
                        crate::def_semantics::signature_requires_monomorphization(
                            &signature,
                            generic_struct_template_names,
                            proc_type_names,
                        );
                    if requires_mono {
                        signature.requires_call_specialization = true;
                        mandatory_mono.insert(method.name.clone());
                    } else {
                        let inherited = function_integer_binding_ranges(
                            &method,
                            proc_state_ranges,
                            runtime_ranges,
                            &processor_views.borrow(),
                        );
                        normalize_function_metadata(
                            &mut method,
                            const_artifacts,
                            options,
                            errors,
                            &inherited,
                        );
                    }
                    mono_eligible.insert(method.name.clone());
                    mono_cache.register(&method);
                    fn_signatures.insert(method.name.clone(), signature);
                    defs.push(method);
                }
            }

            register_generated_method_owners(method_self_struct_internal, &mono_cache);
            for (source, name) in mono_cache.iter() {
                if runtime_def_names.contains(source) {
                    runtime_def_names.insert(name.clone());
                }
                if let Some(factor) = def_sample_oversample_factors.get(source).copied() {
                    def_sample_oversample_factors.insert(name.clone(), factor);
                }
            }
            for def in generated_defs.iter_mut().skip(normalized_generated_defs) {
                let inherited = function_integer_binding_ranges(
                    def,
                    proc_state_ranges,
                    runtime_ranges,
                    &processor_views.borrow(),
                );
                normalize_function_metadata(
                    def,
                    const_artifacts,
                    crate::processor_lowering::proc_runtime_analysis_options(
                        options,
                        def_sample_oversample_factors
                            .get(&def.name)
                            .copied()
                            .unwrap_or(1),
                    ),
                    errors,
                    &inherited,
                );
            }

            normalized_generated_defs = generated_defs.len();

            refresh_const_type_environments(
                const_artifacts,
                options,
                [&mut *function_env_seed, &mut *top_level_env],
            );

            // Mono-rewrite generated defs' bodies (def-to-def mono calls).
            // E.g. quad.__onda_mono__g_f32 may call double(...) which also needs mono.
            // Loop until no new defs are generated.
            let mut processed_generated_defs = 0;
            loop {
                if processed_generated_defs == generated_defs.len() {
                    break;
                }
                let first_unprocessed = processed_generated_defs;
                processed_generated_defs = generated_defs.len();
                let mut extra_defs = Vec::new();
                let mut extra_sigs = HashMap::new();
                register_generated_method_owners(method_self_struct_internal, &mono_cache);
                let mut combined_sigs = fn_signatures.clone();
                for (name, signature) in &generated_sigs {
                    combined_sigs.insert(name.clone(), signature.clone());
                }
                for def in generated_defs.iter_mut().skip(first_unprocessed) {
                    rewrite_function_overloads(
                        def,
                        def_call_type_env(
                            def,
                            runtime_def_names,
                            function_env_seed,
                            &runtime_function_env,
                        ),
                        crate::def_semantics::CallTypeContext {
                            return_types: &mono_return_types,
                            struct_defs,
                        },
                        crate::def_semantics::OverloadOwnerContext {
                            defer_dependent_calls: true,
                        },
                        overload_candidates,
                        errors,
                    );
                    crate::def_semantics::monomorphize_calls_in_function(
                        def,
                        def_call_type_env(
                            def,
                            runtime_def_names,
                            function_env_seed,
                            &runtime_function_env,
                        ),
                        &mono_eligible,
                        &combined_sigs,
                        generic_struct_template_names,
                        proc_type_names,
                        struct_defs,
                        &mut extra_defs,
                        &mut extra_sigs,
                        &mut mono_cache,
                        &mut mono_return_types,
                        errors,
                    );
                    if let Some(signature) = generated_sigs.get_mut(&def.name) {
                        signature.sync_defaults_from_def(def);
                    }
                }
                materialize_deferred_generic_structs(
                    deferred_generic_structs,
                    &mut extra_defs,
                    options,
                    struct_defs_raw,
                    typed_structs,
                    struct_defs,
                    deferred_struct_methods,
                    errors,
                );
                for def in &mut extra_defs {
                    let inherited = function_integer_binding_ranges(
                        def,
                        proc_state_ranges,
                        runtime_ranges,
                        &processor_views.borrow(),
                    );
                    normalize_function_metadata(
                        def,
                        const_artifacts,
                        crate::processor_lowering::proc_runtime_analysis_options(
                            options,
                            def_sample_oversample_factors
                                .get(&def.name)
                                .copied()
                                .unwrap_or(1),
                        ),
                        errors,
                        &inherited,
                    );
                }
                refresh_const_type_environments(
                    const_artifacts,
                    options,
                    [&mut *function_env_seed, &mut *top_level_env],
                );
                normalized_generated_defs += extra_defs.len();
                generated_defs.extend(extra_defs);
                generated_sigs.extend(extra_sigs);
            }

            desugar_executable_owner_instance_method_calls(
                init,
                [
                    block_pre.as_mut_slice(),
                    block_post.as_mut_slice(),
                    sample.as_mut_slice(),
                ],
                events,
                defs,
                top_level_env,
                function_env_seed,
                &mono_return_types,
                struct_defs,
                "",
                struct_method_symbols,
                callable_symbols_for_method_sugar,
            );
            for def in &mut generated_defs {
                desugar_function_instance_method_calls(
                    def,
                    function_env_seed,
                    &mono_return_types,
                    struct_defs,
                    struct_method_symbols,
                    callable_symbols_for_method_sugar,
                );
            }

            let overload_context = crate::def_semantics::CallTypeContext {
                return_types: &mono_return_types,
                struct_defs,
            };
            let mut resolved_overloads = 0;
            rewrite_executable_call_scopes(
                init,
                block_pre,
                sample,
                block_post,
                events,
                top_level_env,
                |_boundary, stmts, env| {
                    resolved_overloads +=
                        crate::def_semantics::rewrite_overloaded_calls_in_stmt_list(
                            stmts,
                            env,
                            overload_context,
                            crate::def_semantics::OverloadOwnerContext {
                                defer_dependent_calls: true,
                            },
                            overload_candidates,
                            errors,
                        );
                },
            );
            for def in &mut generated_defs {
                resolved_overloads += rewrite_function_overloads(
                    def,
                    function_env_seed,
                    overload_context,
                    crate::def_semantics::OverloadOwnerContext {
                        defer_dependent_calls: true,
                    },
                    overload_candidates,
                    errors,
                );
            }
            let return_types_changed = crate::def_semantics::refresh_monomorphized_return_types(
                &mut mono_return_types,
                defs,
                &generated_defs,
                fn_signatures,
                &generated_sigs,
                function_env_seed,
                struct_defs,
            );
            let specializations_changed = mono_cache.revision() != specialization_count_before;
            if resolved_overloads == 0 && !return_types_changed && !specializations_changed {
                break;
            }
        }
        FnSignature::resolve_returns(fn_signatures, &mono_return_types);
        FnSignature::resolve_returns(&mut generated_sigs, &mono_return_types);
        // Register generated defs and signatures
        for sig in generated_sigs {
            fn_signatures.insert(sig.0, sig.1);
        }
        // Monomorphized method definitions retain the semantic owner of
        // their source method.  Keep that relationship explicit instead
        // of making later parameter inference reconstruct it from the
        // generated symbol spelling.
        register_generated_method_owners(method_self_struct_internal, &mono_cache);
        defs.extend(generated_defs);

        if processor_views.borrow().function_params.is_empty() {
            defs.retain(|def| !mandatory_mono.contains(&def.name));
        } else {
            let view_templates = mono_cache
                .iter()
                .filter(|(_, concrete)| {
                    processor_views
                        .borrow()
                        .function_params
                        .contains_key(*concrete)
                })
                .map(|(source, _)| source.to_owned())
                .collect::<HashSet<_>>();
            let mut roots = vec![
                init.as_slice(),
                block_pre.as_slice(),
                sample.as_slice(),
                block_post.as_slice(),
            ];
            roots.extend(events.iter().map(|event| event.body.as_slice()));
            let reachable = collect_reachable_def_names_from_roots(&roots, defs);

            // Shapes that intrinsically require monomorphization cannot be
            // lowered in their template form. Keep their source signatures,
            // however: a call that could not produce a specialization still
            // needs ordinary call-contract validation so diagnostics describe
            // the missing or incompatible argument instead of pretending the
            // declared function does not exist. Only concrete generated defs
            // survive into typed lowering.
            defs.retain(|def| {
                !mandatory_mono.contains(&def.name)
                    && (!view_templates.contains(&def.name) || reachable.contains(&def.name))
            });
            // A discarded nominal template may itself have requested helper
            // specializations. Keep only selected implementations. Generated
            // operation bodies are roots here because complete views can make
            // their owner callbacks reachable during MIR legalization.
            let mut implementation_roots = roots;
            implementation_roots.extend(
                defs.iter()
                    .filter(|def| processor_views.borrow().operation(&def.name).is_some())
                    .map(|def| def.body.as_slice()),
            );
            let implementations =
                collect_reachable_def_names_from_roots(&implementation_roots, defs);
            let specializations = mono_cache
                .iter()
                .map(|(_, name)| name.clone())
                .collect::<HashSet<_>>();
            defs.retain(|def| {
                !specializations.contains(&def.name) || implementations.contains(&def.name)
            });
            processor_views
                .borrow_mut()
                .function_params
                .retain(|name, _| implementations.contains(name));
        }
    }
}
