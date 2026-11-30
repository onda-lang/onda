//! Nominal symbol qualification and eager generic struct specialization across program owners.
use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn qualify_namespaced_program_symbols(
    program: &Program,
    const_artifacts: &SemanticConstArtifacts,
    struct_defs_raw: &mut [StructDef],
    defs: &mut [FunctionDef],
    init: &mut [Stmt],
    block_pre: &mut [Stmt],
    block_post: &mut [Stmt],
    sample: &mut [Stmt],
    events: &mut [EventDef],
    errors: &mut Vec<Diagnostic>,
) {
    let struct_symbols = struct_defs_raw
        .iter()
        .map(|s| s.name.clone())
        .collect::<HashSet<_>>();
    let mut callable_symbols = defs.iter().map(|d| d.name.clone()).collect::<HashSet<_>>();
    callable_symbols.extend(const_artifacts.const_defs.keys().cloned());
    for p in program.blocks.iter().filter_map(|b| match b {
        Block::Proc(proc_def) => Some(proc_def),
        _ => None,
    }) {
        callable_symbols.insert(p.name.clone());
    }
    for s in struct_defs_raw.iter() {
        callable_symbols.insert(s.name.clone());
        for method in &s.methods {
            callable_symbols.insert(format!("{}.{}", s.name, method.name));
        }
    }
    let struct_namespaces = collect_declared_namespaces(&struct_symbols);
    let callable_namespaces = collect_declared_namespaces(&callable_symbols);
    let nominal_symbols = struct_symbols
        .union(&callable_symbols)
        .cloned()
        .collect::<HashSet<_>>();
    let nominal_namespaces = collect_declared_namespaces(&nominal_symbols);

    for s in struct_defs_raw.iter_mut() {
        let struct_ns = namespace_of_symbol(&s.name);
        for field in &mut s.fields {
            if let FieldType::Array(spec) = &mut field.ty {
                if let ArrayElemType::Struct(name) = &mut spec.elem {
                    qualify_struct_type_name(
                        name,
                        &struct_ns,
                        &struct_symbols,
                        &struct_namespaces,
                        &format!("struct '{}.{}' array element type", s.name, field.name),
                        DiagCtx::new(field.ty_loc.clone()),
                        errors,
                    );
                }
            }
            if let Some(default) = &mut field.default {
                qualify_expr_namespaced_symbols(
                    default,
                    &struct_ns,
                    &callable_symbols,
                    &callable_namespaces,
                    &nominal_symbols,
                    &nominal_namespaces,
                    errors,
                    &format!("struct '{}.{}' default", s.name, field.name),
                    None,
                );
            }
        }
        for method in &mut s.methods {
            for param in &mut method.params {
                if let Some(FnParamType::Struct(name)) = &mut param.ty {
                    qualify_struct_type_name(
                        name,
                        &struct_ns,
                        &struct_symbols,
                        &struct_namespaces,
                        &format!(
                            "method '{}.{}' parameter '{}'",
                            s.name, method.name, param.name
                        ),
                        DiagCtx::new(param.ty_loc.clone()),
                        errors,
                    );
                }
                if let Some(default) = &mut param.default {
                    qualify_expr_namespaced_symbols(
                        default,
                        &struct_ns,
                        &callable_symbols,
                        &callable_namespaces,
                        &nominal_symbols,
                        &nominal_namespaces,
                        errors,
                        &format!(
                            "method '{}.{}' parameter '{}' default",
                            s.name, method.name, param.name
                        ),
                        None,
                    );
                }
            }
            for stmt in &mut method.body {
                qualify_stmt_namespaced_symbols(
                    stmt,
                    &struct_ns,
                    &callable_symbols,
                    &callable_namespaces,
                    &nominal_symbols,
                    &nominal_namespaces,
                    errors,
                    &format!("method '{}.{}' body", s.name, method.name),
                );
            }
        }
    }

    for def in defs.iter_mut() {
        let def_ns = namespace_of_symbol(&def.name);
        for param in &mut def.params {
            if let Some(FnParamType::Struct(name)) = &mut param.ty {
                qualify_struct_type_name(
                    name,
                    &def_ns,
                    &struct_symbols,
                    &struct_namespaces,
                    &format!("function '{}' parameter '{}'", def.name, param.name),
                    DiagCtx::new(param.ty_loc.clone()),
                    errors,
                );
            }
            if let Some(default) = &mut param.default {
                qualify_expr_namespaced_symbols(
                    default,
                    &def_ns,
                    &callable_symbols,
                    &callable_namespaces,
                    &nominal_symbols,
                    &nominal_namespaces,
                    errors,
                    &format!("function '{}' parameter '{}' default", def.name, param.name),
                    None,
                );
            }
        }
        for stmt in &mut def.body {
            qualify_stmt_namespaced_symbols(
                stmt,
                &def_ns,
                &callable_symbols,
                &callable_namespaces,
                &nominal_symbols,
                &nominal_namespaces,
                errors,
                &format!("function '{}' body", def.name),
            );
        }
    }

    for stmt in init.iter_mut() {
        qualify_stmt_namespaced_symbols(
            stmt,
            "",
            &callable_symbols,
            &callable_namespaces,
            &nominal_symbols,
            &nominal_namespaces,
            errors,
            "init",
        );
    }
    for stmt in block_pre.iter_mut() {
        qualify_stmt_namespaced_symbols(
            stmt,
            "",
            &callable_symbols,
            &callable_namespaces,
            &nominal_symbols,
            &nominal_namespaces,
            errors,
            "block pre",
        );
    }
    for stmt in block_post.iter_mut() {
        qualify_stmt_namespaced_symbols(
            stmt,
            "",
            &callable_symbols,
            &callable_namespaces,
            &nominal_symbols,
            &nominal_namespaces,
            errors,
            "block post",
        );
    }
    for stmt in sample.iter_mut() {
        qualify_stmt_namespaced_symbols(
            stmt,
            "",
            &callable_symbols,
            &callable_namespaces,
            &nominal_symbols,
            &nominal_namespaces,
            errors,
            "sample",
        );
    }
    for event in events.iter_mut() {
        for stmt in &mut event.body {
            qualify_stmt_namespaced_symbols(
                stmt,
                "",
                &callable_symbols,
                &callable_namespaces,
                &nominal_symbols,
                &nominal_namespaces,
                errors,
                &format!("event '{}'", event.name),
            );
        }
    }
}

pub(super) struct SpecializedGenericStructs {
    pub(super) template_names: HashSet<String>,
    pub(super) templates: HashMap<String, StructDef>,
    pub(super) inference: GenericInferenceLocals,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn specialize_program_generic_structs(
    struct_defs_raw: &mut Vec<StructDef>,
    defs: &mut [FunctionDef],
    init: &mut [Stmt],
    block_pre: &mut [Stmt],
    block_post: &mut [Stmt],
    sample: &mut [Stmt],
    events: &mut [EventDef],
    top_level_delegates: &mut [DelegateDef],
    runtime_def_names: &HashSet<String>,
    raw_ins: &[PortDecl],
    raw_outs: &[PortDecl],
    raw_kouts: &[PortDecl],
    raw_params: &[ParamDecl],
    const_scalar_types: &HashMap<String, PrimitiveType>,
    const_artifacts: &mut SemanticConstArtifacts,
    const_scope: &std::rc::Rc<ConstScope>,
    options: AnalysisOptions,
    errors: &mut Vec<Diagnostic>,
) -> SpecializedGenericStructs {
    let mut concrete_structs = Vec::<StructDef>::new();
    let mut generic_templates = HashMap::<String, StructDef>::new();
    for s in struct_defs_raw.drain(..) {
        if s.type_params.is_empty() {
            concrete_structs.push(s);
            continue;
        }
        if generic_templates.contains_key(&s.name) {
            errors.push(Diagnostic::semantic_span(
                format!("duplicate generic struct '{}'", s.name),
                s.loc,
            ));
            continue;
        }
        let mut seen = HashSet::new();
        for tp in &s.type_params {
            if !seen.insert(tp.clone()) {
                errors.push(Diagnostic::semantic_span(
                    format!(
                        "duplicate generic type parameter '{}' in struct '{}'",
                        tp, s.name
                    ),
                    s.loc.clone(),
                ));
            }
        }
        for method in &s.methods {
            for tp in &method.type_params {
                if s.type_params.contains(tp) {
                    errors.push(Diagnostic::semantic_span(
                        format!(
                            "type parameter '{}' on method '{}.{}' shadows '{}' from struct '{}'; use a different name",
                            tp, s.name, method.name, tp, s.name
                        ),
                        method.loc.clone(),
                    ));
                }
            }
        }
        generic_templates.insert(s.name.clone(), s);
    }
    let template_names = generic_templates.keys().cloned().collect();

    let generated_prefixes = generic_templates
        .keys()
        .map(|name| format!("{name}.__gen__"))
        .collect::<Vec<_>>();
    let mut generated_specializations = HashMap::<String, StructDef>::new();
    let mut authored_concrete_structs = Vec::with_capacity(concrete_structs.len());
    for strukt in concrete_structs.drain(..) {
        if generated_prefixes
            .iter()
            .any(|prefix| strukt.name.starts_with(prefix))
        {
            generated_specializations.insert(strukt.name.clone(), strukt);
        } else {
            authored_concrete_structs.push(strukt);
        }
    }
    concrete_structs = authored_concrete_structs;

    let inference_facts = generic_inference_facts(
        defs.iter()
            .chain(
                concrete_structs
                    .iter()
                    .flat_map(|strukt| strukt.methods.iter()),
            )
            .chain(
                generated_specializations
                    .values()
                    .flat_map(|strukt| strukt.methods.iter()),
            ),
        concrete_structs
            .iter()
            .chain(generated_specializations.values()),
    );
    let mut top_level_inference = generic_inference_seed_for_top_level_decls(
        raw_ins,
        raw_outs,
        raw_kouts,
        raw_params,
        inference_facts,
    );
    top_level_inference.bind_constants(
        const_scalar_types,
        &const_artifacts.const_array_infos,
        Some(const_scope),
        options,
    );
    for s in &mut concrete_structs {
        rewrite_generic_struct_field_types(
            s,
            &generic_templates,
            &mut generated_specializations,
            errors,
        );
        for field in &mut s.fields {
            if let Some(default) = &mut field.default {
                let mut locals = top_level_inference.clone();
                rewrite_generic_struct_ctor_expr(
                    default,
                    &generic_templates,
                    &mut generated_specializations,
                    errors,
                    &mut locals,
                );
            }
        }
        for method in &mut s.methods {
            rewrite_explicit_generic_struct_function_types(
                method,
                &generic_templates,
                &mut generated_specializations,
                errors,
            );
            let method_seed = generic_inference_seed_for_function(method, &top_level_inference);
            rewrite_generic_struct_ctor_stmt_list(
                &mut method.body,
                &generic_templates,
                &mut generated_specializations,
                errors,
                &method_seed,
            );
        }
    }
    for def in defs.iter_mut() {
        rewrite_explicit_generic_struct_function_types(
            def,
            &generic_templates,
            &mut generated_specializations,
            errors,
        );
    }
    let runtime_inference = rewrite_generic_struct_ctor_stmt_list(
        init,
        &generic_templates,
        &mut generated_specializations,
        errors,
        &top_level_inference,
    );
    let templates = generic_templates.clone();
    let inference = runtime_inference.clone();
    for def in defs.iter_mut() {
        if !def.type_params.is_empty() {
            validate_deferred_generic_structs(def, &generic_templates, errors);
            continue;
        }
        let visible = if runtime_def_names.contains(&def.name) {
            &runtime_inference
        } else {
            &top_level_inference
        };
        let def_seed = generic_inference_seed_for_function(def, visible);
        rewrite_generic_struct_ctor_stmt_list(
            &mut def.body,
            &generic_templates,
            &mut generated_specializations,
            errors,
            &def_seed,
        );
    }
    let block_inference = rewrite_generic_struct_ctor_stmt_list(
        block_pre,
        &generic_templates,
        &mut generated_specializations,
        errors,
        &runtime_inference,
    );
    rewrite_generic_struct_ctor_stmt_list(
        block_post,
        &generic_templates,
        &mut generated_specializations,
        errors,
        &block_inference,
    );
    rewrite_generic_struct_ctor_stmt_list(
        sample,
        &generic_templates,
        &mut generated_specializations,
        errors,
        &block_inference,
    );
    for event in events.iter_mut() {
        rewrite_explicit_generic_struct_event_types(
            &mut event.params,
            &generic_templates,
            &mut generated_specializations,
            errors,
        );
        let event_seed = generic_inference_seed_for_event(event, &runtime_inference);
        rewrite_generic_struct_ctor_stmt_list(
            &mut event.body,
            &generic_templates,
            &mut generated_specializations,
            errors,
            &event_seed,
        );
    }
    for delegate in top_level_delegates.iter_mut() {
        rewrite_explicit_generic_struct_event_types(
            &mut delegate.params,
            &generic_templates,
            &mut generated_specializations,
            errors,
        );
    }

    finalize_generated_generic_struct_specializations(
        &generic_templates,
        &mut generated_specializations,
        errors,
        &top_level_inference,
    );
    for strukt in generated_specializations.values_mut() {
        for method in &mut strukt.methods {
            normalize_function_signature(
                method,
                &HashSet::new(),
                const_artifacts,
                options,
                errors,
            );
        }
    }

    *struct_defs_raw = concrete_structs;
    let mut generated = generated_specializations.into_values().collect::<Vec<_>>();
    generated.sort_by(|a, b| a.name.cmp(&b.name));
    struct_defs_raw.extend(generated);
    SpecializedGenericStructs {
        template_names,
        templates,
        inference,
    }
}
