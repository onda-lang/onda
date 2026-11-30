//! Pre-analysis preparation, call-scope rewriting, and struct/method normalization helpers.
use super::*;

pub(super) fn annotate_print_origins(program: &mut Program) {
    fn statements(body: &mut [Stmt], lexical_owner: &str, declaration: &str) {
        for statement in body {
            if let Stmt::Print { loc, origin, .. } = statement {
                *origin = Some(onda_frontend::PrintSourceOrigin {
                    source: loc.clone(),
                    lexical_owner: lexical_owner.to_owned(),
                    declaration: declaration.to_owned(),
                });
            }
            match statement {
                Stmt::If {
                    then_branch,
                    else_branch,
                    ..
                } => {
                    statements(then_branch, lexical_owner, declaration);
                    statements(else_branch, lexical_owner, declaration);
                }
                Stmt::For { body, .. } | Stmt::While { body, .. } => {
                    statements(body, lexical_owner, declaration);
                }
                _ => {}
            }
        }
    }

    fn when_declaration(when: &WhenDef) -> String {
        format!("when {}", when.target.delegate)
    }

    for block in &mut program.blocks {
        match block {
            Block::Init(init) => statements(&mut init.body, "program", "init"),
            Block::Block(exec) => {
                statements(&mut exec.pre, "program", "block");
                if let Some(sample) = &mut exec.sample {
                    statements(&mut sample.body, "program", "block");
                }
                statements(&mut exec.post, "program", "block");
            }
            Block::Sample(sample) => statements(&mut sample.body, "program", "sample"),
            Block::Def(def) => statements(&mut def.body, "program", &def.name),
            Block::Events(events) => {
                for event in &mut events.events {
                    statements(&mut event.body, "program", &event.name);
                }
            }
            Block::When(when) => {
                let declaration = when_declaration(when);
                statements(&mut when.body, "program", &declaration);
            }
            Block::Tasks(tasks) => {
                for task in &mut tasks.tasks {
                    statements(&mut task.body, "program", &task.name);
                }
            }
            Block::Struct(struct_def) => {
                let owner = struct_def.name.clone();
                for method in &mut struct_def.methods {
                    statements(&mut method.body, &owner, &method.name);
                }
            }
            Block::Proc(processor) => {
                let owner = processor.name.clone();
                statements(&mut processor.init.body, &owner, "init");
                statements(&mut processor.block_pre, &owner, "block");
                statements(&mut processor.sample, &owner, "sample");
                statements(&mut processor.block_post, &owner, "block");
                for event in &mut processor.events {
                    statements(&mut event.body, &owner, &event.name);
                }
                for when in &mut processor.whens {
                    let declaration = when_declaration(when);
                    statements(&mut when.body, &owner, &declaration);
                }
                for task in &mut processor.tasks {
                    statements(&mut task.body, &owner, &task.name);
                }
                for def in &mut processor.local_defs {
                    statements(&mut def.body, &owner, &def.name);
                }
            }
            _ => {}
        }
    }
}

pub(super) fn validate_analysis_options(options: AnalysisOptions) -> Result<(), Vec<Diagnostic>> {
    if !options.sample_rate.is_finite() || options.sample_rate <= 0.0 {
        return Err(vec![Diagnostic::internal(
            "analysis option 'sample_rate' must be finite and greater than zero",
        )]);
    }
    if options.block_size == 0 {
        return Err(vec![Diagnostic::internal(
            "analysis option 'block_size' must be greater than zero",
        )]);
    }
    Ok(())
}

pub(super) fn resolves_to_processor_constructor(
    name: &str,
    current_ns: &str,
    proc_symbols: &HashSet<String>,
    proc_template_bases: &HashSet<String>,
) -> bool {
    if resolve_proc_ctor_symbol_name(name, current_ns, proc_symbols).is_some() {
        return true;
    }
    if name.contains("::") {
        proc_template_bases.contains(name)
    } else {
        resolve_unqualified_symbol_name(name, current_ns, proc_template_bases).is_some()
    }
}

pub(super) fn validate_pinned_bindings(program: &Program, errors: &mut Vec<Diagnostic>) {
    fn add_occupied_names<'a>(
        occupied: &mut HashMap<String, &'static str>,
        names: impl IntoIterator<Item = &'a str>,
        kind: &'static str,
    ) {
        occupied.extend(names.into_iter().map(|name| (name.to_owned(), kind)));
    }

    fn validate_init(
        init: &InitBlock,
        occupied_names: &HashMap<String, &'static str>,
        current_ns: &str,
        proc_symbols: &HashSet<String>,
        proc_template_bases: &HashSet<String>,
        errors: &mut Vec<Diagnostic>,
    ) {
        let mut pending = init.pinned_roots.iter().collect::<HashSet<_>>();
        for stmt in &init.body {
            let Stmt::Assign {
                target: AssignTarget::Var(name),
                expr,
                ..
            } = stmt
            else {
                continue;
            };
            if !pending.remove(name) {
                continue;
            }
            if let Some(kind) = occupied_names.get(name) {
                errors.push(Diagnostic::semantic_span(
                    format!(
                        "'pin' requires a fresh state binding; '{name}' is already declared as {kind}"
                    ),
                    stmt.loc(),
                ));
                continue;
            }
            let pinned_processor_kind = match expr {
                Expr::UserCall {
                    name: constructor, ..
                } if resolves_to_processor_constructor(
                    constructor,
                    current_ns,
                    proc_symbols,
                    proc_template_bases,
                ) =>
                {
                    Some("processor instance")
                }
                Expr::ArrayCtor { spec, .. }
                    if matches!(
                        &spec.elem,
                        ArrayElemType::Struct(constructor)
                            if resolves_to_processor_constructor(
                                constructor,
                                current_ns,
                                proc_symbols,
                                proc_template_bases,
                            )
                    ) =>
                {
                    Some("processor array")
                }
                _ => None,
            };
            if let Some(kind) = pinned_processor_kind {
                errors.push(Diagnostic::semantic_span(
                    format!(
                        "'pin' cannot be applied to {kind} '{name}'; pin the processor's own init state instead"
                    ),
                    stmt.loc(),
                ));
            }
        }
    }

    let proc_symbols = program
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Proc(proc_def) => Some(proc_def.name.clone()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    let proc_template_bases = specialized_proc_template_bases(&proc_symbols);
    let mut top_level_names = HashMap::new();
    for block in &program.blocks {
        match block {
            Block::Ins(decls) => {
                add_occupied_names(
                    &mut top_level_names,
                    decls.iter().map(|decl| decl.name.as_str()),
                    "an input",
                );
            }
            Block::Outs(decls) => {
                add_occupied_names(
                    &mut top_level_names,
                    decls.iter().map(|decl| decl.name.as_str()),
                    "an output",
                );
            }
            Block::KOuts(decls) => {
                add_occupied_names(
                    &mut top_level_names,
                    decls.iter().map(|decl| decl.name.as_str()),
                    "a control output",
                );
            }
            Block::Params(decls) => {
                add_occupied_names(
                    &mut top_level_names,
                    decls.iter().map(|decl| decl.name.as_str()),
                    "a param",
                );
            }
            Block::Buffers(decls) => {
                add_occupied_names(
                    &mut top_level_names,
                    decls.iter().map(|decl| decl.name.as_str()),
                    "a buffer",
                );
            }
            Block::Const(decl) => {
                top_level_names.insert(decl.name.clone(), "a constant");
            }
            _ => {}
        }
    }
    if let Some(Block::Init(init)) = program.block(BlockKind::Init) {
        validate_init(
            init,
            &top_level_names,
            "",
            &proc_symbols,
            &proc_template_bases,
            errors,
        );
    }
    for proc_def in program.blocks.iter().filter_map(|block| match block {
        Block::Proc(proc_def) => Some(proc_def),
        _ => None,
    }) {
        let mut occupied_names = HashMap::new();
        add_occupied_names(
            &mut occupied_names,
            proc_def.ins.iter().map(|decl| decl.name.as_str()),
            "an input",
        );
        add_occupied_names(
            &mut occupied_names,
            proc_def.outs.iter().map(|decl| decl.name.as_str()),
            "an output",
        );
        add_occupied_names(
            &mut occupied_names,
            proc_def.params.iter().map(|decl| decl.name.as_str()),
            "a param",
        );
        add_occupied_names(
            &mut occupied_names,
            proc_def.buffers.iter().map(|decl| decl.name.as_str()),
            "a buffer",
        );
        validate_init(
            &proc_def.init,
            &occupied_names,
            &namespace_of_symbol(&proc_def.name),
            &proc_symbols,
            &proc_template_bases,
            errors,
        );
    }
}

pub(super) fn statements_return_value(statements: &[Stmt]) -> bool {
    statements.iter().any(|statement| match statement {
        Stmt::Return { expr, .. } => !is_bare_return_expr(expr),
        Stmt::If {
            then_branch,
            else_branch,
            ..
        } => statements_return_value(then_branch) || statements_return_value(else_branch),
        Stmt::For { body, .. } | Stmt::While { body, .. } => statements_return_value(body),
        Stmt::Assign { .. }
        | Stmt::Expr { .. }
        | Stmt::Print { .. }
        | Stmt::Break { .. }
        | Stmt::Continue { .. } => false,
    })
}

pub(super) fn statements_publish_print(statements: &[Stmt]) -> bool {
    statements.iter().any(|statement| match statement {
        Stmt::Print { .. } => true,
        Stmt::If {
            then_branch,
            else_branch,
            ..
        } => statements_publish_print(then_branch) || statements_publish_print(else_branch),
        Stmt::For { body, .. } | Stmt::While { body, .. } => statements_publish_print(body),
        Stmt::Assign { .. }
        | Stmt::Expr { .. }
        | Stmt::Return { .. }
        | Stmt::Break { .. }
        | Stmt::Continue { .. } => false,
    })
}

pub(super) fn collect_typed_nested_proc_arrays(
    owner_struct: &str,
    proc_name: &str,
    physical_prefix: &str,
    lowering_shapes: &HashMap<String, ProcLoweringShape>,
    stack: &mut HashSet<String>,
    output: &mut Vec<TypedNestedProcArray>,
) {
    if !stack.insert(proc_name.to_owned()) {
        return;
    }
    let Some(shape) = lowering_shapes.get(proc_name) else {
        stack.remove(proc_name);
        return;
    };
    let mut arrays = shape
        .nested_proc_array_slots
        .iter()
        .filter_map(|(field_name, slots)| {
            shape
                .state
                .nested_proc_arrays
                .get(field_name)
                .map(|nested| (field_name, slots, nested.proc_name.as_str()))
        })
        .collect::<Vec<_>>();
    arrays.sort_by(|lhs, rhs| lhs.0.cmp(rhs.0));
    for (field_name, slots, child_proc) in arrays {
        output.push(TypedNestedProcArray {
            owner_struct: owner_struct.to_owned(),
            field_name: format!("{physical_prefix}{field_name}"),
            proc_name: child_proc.to_owned(),
            len: slots.len(),
            active_field: format!(
                "{physical_prefix}{}",
                shape.nested_proc_active_fields[field_name]
            ),
        });
    }
    let mut nested_instances = shape.state.nested_procs.iter().collect::<Vec<_>>();
    nested_instances.sort_by(|lhs, rhs| lhs.0.cmp(rhs.0));
    for (field_name, nested) in nested_instances {
        if field_name.contains('[') {
            continue;
        }
        collect_typed_nested_proc_arrays(
            owner_struct,
            &nested.proc_name,
            &format!("{physical_prefix}{field_name}__"),
            lowering_shapes,
            stack,
            output,
        );
    }
    stack.remove(proc_name);
}

pub(super) fn preprocess_program_for_analysis_with_inputs(
    mut program: Program,
    options: AnalysisOptions,
    inputs: &CompileInputs,
) -> Result<(Program, SemanticConstArtifacts), Vec<Diagnostic>> {
    validate_analysis_options(options)?;
    apply_compile_inputs(&mut program, inputs)?;
    inject_auto_std_math(&mut program)?;
    // Freeze host aliases before declarations capture their ASTs. Effective SR
    // remains available for evaluation in each concrete caller context.
    fold_host_sr_builtin(&mut program, options);
    let artifacts = flatten_namespaces_for_semantics(&mut program, options)?;
    Ok((program, artifacts))
}

pub(super) fn collect_struct_field_dependencies(def: &StructDef) -> Vec<String> {
    let mut deps = Vec::<String>::new();
    for field in &def.fields {
        match &field.ty {
            FieldType::Generic(name) => deps.push(name.clone()),
            FieldType::Array(spec) => {
                if let ArrayElemType::Struct(name) = &spec.elem {
                    deps.push(name.clone());
                }
            }
            FieldType::Scalar(_) | FieldType::Tuple(_) => {}
        }
    }
    deps
}

pub(super) fn order_struct_defs_for_field_dependencies(structs: &mut Vec<StructDef>) {
    if structs.is_empty() {
        return;
    }

    let (dependents, mut incoming) = {
        let index_by_name = structs
            .iter()
            .enumerate()
            .map(|(index, definition)| (definition.name.as_str(), index))
            .collect::<HashMap<_, _>>();
        let mut dependents = vec![Vec::new(); structs.len()];
        let mut incoming = vec![0usize; structs.len()];
        for (dependent, definition) in structs.iter().enumerate() {
            let mut seen = HashSet::new();
            for dependency in collect_struct_field_dependencies(definition) {
                let Some(&dependency) = index_by_name.get(dependency.as_str()) else {
                    continue;
                };
                if dependency == dependent || !seen.insert(dependency) {
                    continue;
                }
                dependents[dependency].push(dependent);
                incoming[dependent] += 1;
            }
        }
        (dependents, incoming)
    };

    let mut ready = std::collections::BinaryHeap::new();
    for (index, count) in incoming.iter().enumerate() {
        if *count == 0 {
            ready.push(std::cmp::Reverse(index));
        }
    }
    let mut order = Vec::with_capacity(structs.len());
    while let Some(std::cmp::Reverse(index)) = ready.pop() {
        order.push(index);
        for &dependent in &dependents[index] {
            incoming[dependent] -= 1;
            if incoming[dependent] == 0 {
                ready.push(std::cmp::Reverse(dependent));
            }
        }
    }
    if order.len() != structs.len() {
        order.extend(
            incoming
                .iter()
                .enumerate()
                .filter_map(|(index, count)| (*count != 0).then_some(index)),
        );
    }

    let mut original = std::mem::take(structs)
        .into_iter()
        .map(Some)
        .collect::<Vec<_>>();
    structs.extend(
        order
            .into_iter()
            .map(|index| original[index].take().expect("struct ordered once")),
    );
}

pub(super) fn rewrite_function_overloads(
    def: &mut FunctionDef,
    seed: &crate::def_semantics::CallTypeEnv,
    context: crate::def_semantics::CallTypeContext<'_>,
    owner: crate::def_semantics::OverloadOwnerContext,
    overloads: &HashMap<String, Vec<crate::def_semantics::OverloadCandidate>>,
    errors: &mut Vec<Diagnostic>,
) -> usize {
    crate::def_semantics::rewrite_overloaded_calls_in_function(
        def, seed, context, owner, overloads, errors,
    )
}

pub(super) fn register_generated_method_owners(
    method_owners: &mut HashMap<String, String>,
    mono_cache: &crate::def_semantics::MonoCache,
) {
    let generated = mono_cache
        .iter()
        .filter_map(|(original_name, generated_name)| {
            (!method_owners.contains_key(generated_name))
                .then(|| method_owners.get(original_name).cloned())
                .flatten()
                .map(|owner| (generated_name.clone(), owner))
        })
        .collect::<Vec<_>>();
    method_owners.extend(generated);
}

pub(super) fn bind_event_param_call_types(
    env: &mut crate::def_semantics::CallTypeEnv,
    event: &EventDef,
) {
    for param in &event.params {
        let parameter = event_param_as_fn_param(param);
        env.bind_function_param_type(&param.name, parameter.ty.as_ref(), &[]);
    }
}

/// Applies a call-typing pass to every executable region using the language's
/// visibility graph. The same transformation and inference rules run in every
/// region; only bindings that are semantically visible are propagated.
pub(super) fn rewrite_executable_call_scopes(
    init: &mut Vec<Stmt>,
    block_pre: &mut Vec<Stmt>,
    sample: &mut Vec<Stmt>,
    block_post: &mut Vec<Stmt>,
    events: &mut [EventDef],
    seed: &crate::def_semantics::CallTypeEnv,
    mut rewrite: impl FnMut(
        Option<crate::processor_views::ProcessorBoundary>,
        &mut Vec<Stmt>,
        &mut crate::def_semantics::CallTypeEnv,
    ),
) -> crate::def_semantics::CallTypeEnv {
    use crate::processor_views::ProcessorBoundary;
    let mut init_env = seed.clone();
    rewrite(Some(ProcessorBoundary::Init), init, &mut init_env);
    crate::def_semantics::call_types::rewrite_root_resource_recipes(&init_env, |body, env| {
        rewrite(None, body, env)
    });

    let mut block_carried_env = init_env.clone();
    rewrite(
        Some(ProcessorBoundary::BlockPre),
        block_pre,
        &mut block_carried_env,
    );

    let mut sample_env = block_carried_env.clone();
    sample_env.local_processor_lifetimes = true;
    if let Some(options) = seed.sample_options {
        sample_env.const_symbols.options = options;
    }
    rewrite(Some(ProcessorBoundary::Sample), sample, &mut sample_env);

    let mut block_post_env = block_carried_env;
    block_post_env.local_processor_lifetimes = true;
    rewrite(
        Some(ProcessorBoundary::BlockPost),
        block_post,
        &mut block_post_env,
    );

    for (index, event) in events.iter_mut().enumerate() {
        let mut event_env = init_env.clone();
        event_env.local_processor_lifetimes = true;
        bind_event_param_call_types(&mut event_env, event);
        rewrite(
            Some(ProcessorBoundary::Event(index)),
            &mut event.body,
            &mut event_env,
        );
    }

    // Callable executable regions may run outside the current block, so they
    // inherit initialized owner state but never block- or sample-local bindings.
    init_env
}

pub(super) fn def_call_type_env<'a>(
    def: &FunctionDef,
    runtime_def_names: &HashSet<String>,
    lexical_env: &'a crate::def_semantics::CallTypeEnv,
    owner_env: &'a crate::def_semantics::CallTypeEnv,
) -> &'a crate::def_semantics::CallTypeEnv {
    // Tasks and delegate handlers are represented as functions only after
    // source-block lowering. Preserve their executable-owner visibility;
    // authored defs remain lexical-local.
    if runtime_def_names.contains(&def.name) {
        owner_env
    } else {
        lexical_env
    }
}

pub(super) fn function_integer_binding_ranges(
    def: &FunctionDef,
    proc_ranges: &HashMap<String, HashMap<String, IntegerBindingRange>>,
    runtime_ranges: &HashMap<String, IntegerBindingRange>,
    processor_views: &crate::processor_views::ProcessorViewCatalog,
) -> HashMap<String, IntegerBindingRange> {
    let inherited = processor_views
        .operation(&def.name)
        .filter(|operation| {
            !operation.projection.edges.is_empty()
                || operation.kind != crate::processor_views::ProcessorOperation::Init
        })
        .and_then(|operation| proc_ranges.get(&operation.projection.owner))
        .map(proc_integer_binding_range_aliases)
        .unwrap_or_else(|| runtime_ranges.clone());
    integer_binding_ranges_outside_params(&inherited, def.params.iter().map(|param| &param.name))
}

pub(super) fn aggregate_layout_error_diagnostic(
    error: AggregateLayoutError,
    source_structs: &[StructDef],
) -> Diagnostic {
    let (struct_name, field_path): (Option<&str>, Option<&str>) = match &error {
        AggregateLayoutError::DuplicateStruct { struct_name }
        | AggregateLayoutError::LayoutsTooLarge { struct_name, .. }
        | AggregateLayoutError::NestingTooDeep { struct_name, .. } => (Some(struct_name), None),
        AggregateLayoutError::DuplicateField {
            struct_name,
            field_name,
        }
        | AggregateLayoutError::MalformedField {
            struct_name,
            field_name,
            ..
        } => (Some(struct_name), Some(field_name)),
        AggregateLayoutError::UnknownStruct {
            struct_name,
            field_path,
            ..
        }
        | AggregateLayoutError::SizeOverflow {
            struct_name,
            field_path,
            ..
        } => (Some(struct_name), Some(field_path)),
        AggregateLayoutError::RecursiveAggregate { cycle } => {
            (cycle.first().map(String::as_str), None)
        }
        AggregateLayoutError::TooManyLayouts { .. } => (
            source_structs
                .last()
                .map(|definition| definition.name.as_str()),
            None,
        ),
    };

    let span = struct_name
        .and_then(|name| {
            source_structs
                .iter()
                .find(|definition| definition.name == name)
        })
        .map(|definition| {
            field_path
                .and_then(|path| path.split('.').next())
                .and_then(|field_name| {
                    definition
                        .fields
                        .iter()
                        .rev()
                        .find(|field| field.name == field_name)
                        .map(|field| field.ty_loc.clone())
                })
                .unwrap_or(definition.loc.clone())
        })
        .unwrap_or(Span::ZERO);

    Diagnostic::semantic_span(error.to_string(), span)
}

pub(super) fn materialize_deferred_generic_structs(
    specializer: &mut DeferredGenericStructs,
    functions: &mut [FunctionDef],
    options: AnalysisOptions,
    raw_structs: &mut Vec<StructDef>,
    typed_structs: &mut Vec<TypedStruct>,
    struct_defs: &mut HashMap<String, Vec<TypedStructField>>,
    methods: &mut Vec<(String, FunctionDef)>,
    errors: &mut Vec<Diagnostic>,
) {
    for (raw, typed) in specializer.materialize(functions, options, errors) {
        methods.extend(
            lift_struct_methods(&raw, errors)
                .into_iter()
                .map(|method| (raw.name.clone(), method)),
        );
        struct_defs.insert(typed.name.clone(), typed.fields.clone());
        raw_structs.push(raw);
        typed_structs.push(typed);
    }
    for function in functions {
        normalize_struct_constructor_ranges_in_list(&mut function.body, struct_defs);
    }
}

pub(super) fn lift_struct_methods(
    strukt: &StructDef,
    errors: &mut Vec<Diagnostic>,
) -> Vec<FunctionDef> {
    let mut defs = Vec::with_capacity(strukt.methods.len());
    for method in &strukt.methods {
        if is_unsafe_index_method_name(&method.name) {
            errors.push(Diagnostic::semantic_span(
                format!(
                    "cannot redefine builtin method '{}.{}'",
                    strukt.name, method.name
                ),
                method.loc.clone(),
            ));
            continue;
        }
        for type_param in &method.type_params {
            if strukt.type_params.contains(type_param) {
                errors.push(Diagnostic::semantic_span(
                    format!(
                        "type parameter '{}' on method '{}.{}' shadows '{}' from struct '{}'; use a different name",
                        type_param, strukt.name, method.name, type_param, strukt.name
                    ),
                    method.loc.clone(),
                ));
            }
        }
        let mut seen_type_params = HashSet::new();
        for type_param in &method.type_params {
            if !seen_type_params.insert(type_param) {
                errors.push(Diagnostic::semantic_span(
                    format!(
                        "duplicate type parameter '{}' in method '{}.{}'",
                        type_param, strukt.name, method.name
                    ),
                    method.loc.clone(),
                ));
            }
        }
        if method.params.first().map(|param| param.name.as_str()) != Some("self") {
            errors.push(Diagnostic::semantic_span(
                format!(
                    "method '{}.{}' must declare 'self' as first parameter",
                    strukt.name, method.name
                ),
                method.loc.clone(),
            ));
        }
        let mut method = method.clone();
        method.name = format!("{}.{}", strukt.name, method.name);
        if let Some(self_param) = method
            .params
            .first_mut()
            .filter(|param| param.name == "self")
        {
            self_param.ty = Some(FnParamType::Struct(strukt.name.clone()));
        }
        defs.push(method);
    }
    defs
}

pub(super) fn normalize_materialized_processor_metadata(
    program: &mut Program,
    artifacts: &mut SemanticConstArtifacts,
    options: AnalysisOptions,
    errors: &mut Vec<Diagnostic>,
) {
    for block in &mut program.blocks {
        if matches!(block, Block::Proc(_)) {
            normalize_declaration_metadata(block, artifacts, options, errors);
        }
    }
}
