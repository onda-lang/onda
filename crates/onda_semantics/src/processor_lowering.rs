use std::collections::{HashMap, HashSet};

use crate::proc_state_rewrite::{ProcArrayDeclaration, ProcArrayDeclarations};
use crate::*;
use onda_frontend::EventParamDecl;
use onda_mir::InlineHint;

#[cfg(test)]
mod declaration_tests;
mod declarations;
mod delegate_lowering;
mod entry_adapter;
mod generated_blocks;
mod generic_proc_rewrite;
mod generic_struct_source_rewrite;
mod global_proc_rewrite;
mod graph_lowering;
mod logical_types;
pub(crate) use logical_types::processor_source_types;
mod lifecycle_hooks;
mod local_resources;
mod nested_paths;
mod nested_proc_lowering;
mod proc_array_init;
mod proc_local_defs;
mod proc_storage;
mod projection_callbacks;
mod projection_resources;
mod resource_recipes;
mod retained_data;
mod shape_helpers;
mod storage_projections;
mod view_catalog;
use declarations::*;
use delegate_lowering::*;
use generated_blocks::*;
pub(crate) use generated_blocks::{
    guard_pinned_initializers, is_pinned_initializer_marker, mark_pinned_initializers,
};
pub(crate) use generic_proc_rewrite::{
    rewrite_and_materialize_generic_processors, validate_generic_proc_template_forwarded_type_args,
};
use generic_struct_source_rewrite::*;
pub(crate) use global_proc_rewrite::top_level_sample_oversample_factor;
use global_proc_rewrite::*;
pub(crate) use graph_lowering::*;
pub(crate) use nested_paths::*;
use nested_proc_lowering::*;
use proc_local_defs::*;
pub(crate) use proc_storage::nested_array_bind_hook_call;
pub(crate) use shape_helpers::proc_name_for_lowered_proc_call;
use shape_helpers::*;

pub(crate) fn delegate_publish_index(name: &str) -> Option<usize> {
    delegate_lowering::publish_delegate_index(name)
}

const BUILTIN_PROC_INIT_EVENT_NAME: &str = "init";
const INIT_FULL_PARAM_NAME: &str = "full";
pub(crate) const TOP_LEVEL_INIT_ALL_NAME: &str = "__onda_init_all";

pub(crate) fn is_builtin_proc_init_event_name(name: &str) -> bool {
    name == BUILTIN_PROC_INIT_EVENT_NAME
}

fn proc_needs_block_hooks(api: &ProcApi) -> bool {
    api.has_block && api.outputs.timing == OutputTiming::Sample
}

pub(crate) fn proc_local_bind_hidden_def_name(owner_proc: &str, local_name: &str) -> String {
    proc_local_defs::proc_local_hidden_def_name(owner_proc, local_name)
}

pub(crate) fn proc_local_nested_bind_hidden_def_name(
    owner_proc: &str,
    nested_path: &str,
    local_name: &str,
) -> String {
    proc_local_defs::nested_wrapper_local_def_name(owner_proc, nested_path, local_name)
}

fn inject_builtin_proc_init_events(program: &mut Program, errors: &mut Vec<Diagnostic>) {
    for block in &mut program.blocks {
        let Block::Proc(proc) = block else {
            continue;
        };
        for event in proc
            .events
            .iter()
            .filter(|event| is_builtin_proc_init_event_name(&event.name))
        {
            push_semantic(
                DiagCtx::new(event.loc.clone()),
                errors,
                format!(
                    "processor '{}' event name '{}' is reserved for the builtin initializer event",
                    proc.name, BUILTIN_PROC_INIT_EVENT_NAME
                ),
            );
        }
        for param in &proc.params {
            if param.name == INIT_FULL_PARAM_NAME {
                push_semantic(
                    DiagCtx::new(param.loc.clone()),
                    errors,
                    format!(
                        "processor '{}' parameter name '{}' is reserved for the builtin initializer event",
                        proc.name, INIT_FULL_PARAM_NAME
                    ),
                );
            }
        }
        proc.events
            .retain(|event| !is_builtin_proc_init_event_name(&event.name));
        proc.events.push(EventDef {
            loc: proc.loc.clone(),
            name: BUILTIN_PROC_INIT_EVENT_NAME.to_owned(),
            params: Vec::new(),
            body: Vec::new(),
        });
    }
}

pub(crate) fn prepare_processors_for_graph_inspection(
    program: &mut Program,
    errors: &mut Vec<Diagnostic>,
) {
    rewrite_and_materialize_generic_processors(program, errors);
    inject_builtin_proc_init_events(program, errors);
}

pub(crate) fn coerce_scalar_event_default(
    default_expr: &Expr,
    ty: PrimitiveType,
    context: &str,
    options: AnalysisOptions,
    errors: &mut Vec<Diagnostic>,
) -> Option<TypedConstValue> {
    validate_default_expr(default_expr, errors, context, &DeclaredSymbolMap::new());
    eval_typed_const_expr(
        default_expr,
        ty,
        options,
        context,
        is_float_type(ty),
        errors,
    )
}

fn coerce_fixed_array_event_default(
    default_expr: &Expr,
    elem_ty: PrimitiveType,
    len: usize,
    context: &str,
    options: AnalysisOptions,
    errors: &mut Vec<Diagnostic>,
) -> Option<Vec<TypedConstValue>> {
    let expr_diag = DiagCtx::new(default_expr.loc());
    let Expr::ArrayLiteral { values, .. } = default_expr else {
        push_semantic(
            expr_diag,
            errors,
            format!("{context} default must be a fixed-size array literal"),
        );
        return None;
    };
    if values.len() != len {
        push_semantic(
            expr_diag,
            errors,
            format!(
                "{context} default expects {len} elements, got {}",
                values.len()
            ),
        );
        return None;
    }
    let mut coerced = Vec::with_capacity(len);
    for (idx, value) in values.iter().enumerate() {
        let typed = coerce_scalar_event_default(
            value,
            elem_ty,
            &format!("{context} default element {idx}"),
            options,
            errors,
        )?;
        coerced.push(typed);
    }
    Some(coerced)
}

fn coerce_tuple_event_default(
    expr: &Expr,
    types: &[PrimitiveType],
    context: &str,
    options: AnalysisOptions,
    errors: &mut Vec<Diagnostic>,
) -> Option<Vec<TypedConstValue>> {
    let Expr::Tuple { values, .. } = expr else {
        push_semantic(
            DiagCtx::new(expr.loc()),
            errors,
            format!("{context} default must be a constant tuple"),
        );
        return None;
    };
    if values.len() != types.len() {
        push_semantic(
            DiagCtx::new(expr.loc()),
            errors,
            format!("{context} tuple default has the wrong number of components"),
        );
        return None;
    }
    values
        .iter()
        .zip(types)
        .map(|(value, ty)| coerce_scalar_event_default(value, *ty, context, options, errors))
        .collect()
}

fn coerce_typed_event_default(
    param: &EventParamDecl,
    typed_ty: &TypedEventParamType,
    context: &str,
    options: AnalysisOptions,
    errors: &mut Vec<Diagnostic>,
) -> Option<TypedEventParamDefault> {
    let default_expr = param.default.as_ref()?;
    match typed_ty {
        TypedEventParamType::Tuple(types) => {
            coerce_tuple_event_default(default_expr, types, context, options, errors)
                .map(TypedEventParamDefault::Array)
        }
        TypedEventParamType::Scalar(ty) => {
            coerce_scalar_event_default(default_expr, *ty, context, options, errors)
                .map(TypedEventParamDefault::Scalar)
        }
        TypedEventParamType::Array { elem, len } => {
            coerce_fixed_array_event_default(default_expr, *elem, *len, context, options, errors)
                .map(TypedEventParamDefault::Array)
        }
        TypedEventParamType::Data(_) => {
            push_semantic(
                DiagCtx::new(default_expr.loc()),
                errors,
                format!("{context} is a borrowed data parameter and cannot have a default"),
            );
            None
        }
        TypedEventParamType::StructSlice { .. } | TypedEventParamType::Slice { .. } => {
            push_semantic(
                DiagCtx::new(default_expr.loc()),
                errors,
                format!("{context} default is not supported for slice event params"),
            );
            None
        }
    }
}

fn validate_proc_event_default_expr(
    param: &EventParamDecl,
    context: &str,
    errors: &mut Vec<Diagnostic>,
) -> Option<Expr> {
    let default = param.default.as_ref()?;
    if matches!(
        param.ty,
        EventParamType::Slice { .. } | EventParamType::GenericSlice { .. }
    ) {
        errors.push(Diagnostic::semantic_span(
            format!("{context} default is not supported for slice event params"),
            default.loc(),
        ));
        None
    } else {
        Some(default.clone())
    }
}

#[derive(Debug, Clone)]
struct ProcBaseShape {
    ins: Vec<String>,
    outs: Vec<String>,
    in_ports: Vec<ProcPortSpec>,
    out_ports: Vec<ProcPortSpec>,
    param_specs: Vec<ProcParamSpec>,
    buffer_specs: Vec<TypedBufferDecl>,
    buffer_capturing_local_defs: HashSet<String>,
    in_types: HashMap<String, PrimitiveType>,
    out_types: HashMap<String, PrimitiveType>,
    in_array_slots: HashMap<String, Vec<String>>,
    field_array_slots: HashMap<String, Vec<String>>,
    nested_proc_array_slots: ProcArrayDeclarations,
    nested_proc_active_fields: HashMap<String, String>,
    state: ProcStateFields,
    fields: Vec<StructField>,
    field_names: HashSet<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ProcLoweringShape {
    pub(crate) ins: Vec<String>,
    pub(crate) outs: Vec<String>,
    pub(crate) in_ports: Vec<ProcPortSpec>,
    pub(crate) out_ports: Vec<ProcPortSpec>,
    pub(crate) param_specs: Vec<ProcParamSpec>,
    pub(crate) buffer_specs: Vec<TypedBufferDecl>,
    pub(crate) buffer_capturing_local_defs: HashSet<String>,
    pub(crate) in_types: HashMap<String, PrimitiveType>,
    pub(crate) out_types: HashMap<String, PrimitiveType>,
    pub(crate) in_array_slots: HashMap<String, Vec<String>>,
    pub(crate) field_array_slots: HashMap<String, Vec<String>>,
    pub(crate) nested_proc_array_slots: ProcArrayDeclarations,
    pub(crate) nested_proc_active_fields: HashMap<String, String>,
    pub(crate) state: ProcStateFields,
    pub(crate) fields: Vec<StructField>,
    pub(crate) field_names: HashSet<String>,
    pub(crate) nested_fields: HashMap<String, HashSet<String>>,
}

struct ProcLoweringEnv {
    struct_defs_by_name: HashMap<String, StructDef>,
    proc_defs_by_name: HashMap<String, ProcessorDef>,
    proc_api: HashMap<String, ProcApi>,
    proc_order: Vec<String>,
    lowering_shapes: HashMap<String, ProcLoweringShape>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct TopLevelProcRewriteMeta {
    pub(crate) global_proc_instances: HashMap<String, ProcCallInstance>,
    pub(crate) global_proc_array_slots: ProcArrayDeclarations,
    pub(crate) global_proc_instance_oversample_factors: HashMap<String, usize>,
}

pub(crate) struct ProcessorDesugarResult {
    pub(crate) program: Program,
    pub(crate) input_smoothing_aliases: HashMap<String, String>,
    pub(crate) runtime_def_names: HashSet<String>,
    /// Declaration policies consumed when building typed functions.
    pub(crate) generated_inline_hints: HashMap<String, InlineHint>,
    pub(crate) def_sample_oversample_factors: HashMap<String, usize>,
    pub(crate) proc_step_oversample_meta: HashMap<String, ProcStepOversampleMeta>,
    pub(crate) proc_instance_oversample_factors: HashMap<String, usize>,
    pub(crate) proc_api: HashMap<String, ProcApi>,
    pub(crate) lowering_shapes: HashMap<String, ProcLoweringShape>,
    pub(crate) top_level_proc_rewrite: TopLevelProcRewriteMeta,
    pub(crate) pinned_proc_fields: HashMap<String, HashSet<String>>,
    pub(crate) compiler_owned_proc_fields: HashMap<String, HashSet<String>>,
    pub(crate) compiler_scratch_proc_fields: HashMap<String, HashSet<String>>,
    pub(crate) top_level_delegates: Vec<DelegateDef>,
    pub(crate) authored_instance_roots: HashSet<String>,
    pub(crate) interface_names: HashMap<String, String>,
    pub(crate) processor_views: crate::processor_views::ProcessorViewCatalog,
}

fn collect_flattened_proc_field_metadata(
    proc_name: &str,
    prefix: &str,
    proc_defs: &HashMap<String, ProcessorDef>,
    shapes: &HashMap<String, ProcLoweringShape>,
    visiting: &mut HashSet<String>,
    pinned_fields: &mut HashSet<String>,
    compiler_owned_fields: &mut HashSet<String>,
    compiler_scratch_fields: &mut HashSet<String>,
) {
    if !visiting.insert(proc_name.to_owned()) {
        return;
    }
    if let Some(proc) = proc_defs.get(proc_name) {
        pinned_fields.extend(
            proc.init
                .pinned_roots
                .iter()
                .map(|root| format!("{prefix}{root}")),
        );
        compiler_scratch_fields.extend(
            proc.block_compiler_scratch_roots
                .iter()
                .map(|root| format!("{prefix}{root}")),
        );
    }
    if let Some(shape) = shapes.get(proc_name) {
        compiler_owned_fields.extend(
            shape
                .fields
                .iter()
                .filter(|field| crate::internal_names::is_reserved_internal_identifier(&field.name))
                .map(|field| format!("{prefix}{}", field.name)),
        );
        for (field, nested) in &shape.state.nested_procs {
            collect_flattened_proc_field_metadata(
                &nested.proc_name,
                &format!("{prefix}{field}__"),
                proc_defs,
                shapes,
                visiting,
                pinned_fields,
                compiler_owned_fields,
                compiler_scratch_fields,
            );
        }
        for (field, array) in &shape.state.nested_proc_arrays {
            collect_flattened_proc_field_metadata(
                &array.proc_name,
                &format!("{prefix}{field}."),
                proc_defs,
                shapes,
                visiting,
                pinned_fields,
                compiler_owned_fields,
                compiler_scratch_fields,
            );
        }
        for active in shape.nested_proc_active_fields.values() {
            compiler_owned_fields.insert(format!("{prefix}{active}"));
            compiler_scratch_fields.insert(format!("{prefix}{active}"));
        }
    }
    visiting.remove(proc_name);
}

const ALLOWED_SAMPLE_OVERSAMPLE_FACTORS: &[i64] = &[1, 2, 4, 8, 16, 32, 64, 128, 256, 512];

pub(crate) fn validated_sample_oversample_factor(
    factor_expr: Option<&Expr>,
    options: AnalysisOptions,
    context: &str,
    errors: &mut Vec<Diagnostic>,
) -> usize {
    let Some(expr) = factor_expr else {
        return 1;
    };
    let expr_diag = DiagCtx::new(expr.loc());

    if !can_eval_const_expr_exact_int(expr) {
        push_semantic(
            expr_diag,
            errors,
            format!(
                "{context} oversampling factor must be a compile-time integer constant expression in {{1,2,4,8,16,32,64,128,256,512}}"
            ),
        );
        return 1;
    }

    let Some(value) = eval_const_expr_i64_exact(
        expr,
        options,
        &format!("{context} oversampling factor"),
        errors,
    ) else {
        return 1;
    };

    if ALLOWED_SAMPLE_OVERSAMPLE_FACTORS.contains(&value) {
        value as usize
    } else {
        push_semantic(
            expr_diag,
            errors,
            format!(
                "{context} oversampling factor must resolve to one of {{1,2,4,8,16,32,64,128,256,512}}; got {value}"
            ),
        );
        1
    }
}

pub(crate) fn proc_runtime_analysis_options(
    host_options: AnalysisOptions,
    sample_oversample_factor: usize,
) -> AnalysisOptions {
    AnalysisOptions {
        sample_rate: host_options.sample_rate * sample_oversample_factor as f32,
        block_size: host_options.block_size,
    }
}

pub(crate) fn collect_runtime_state_roots(
    state_scalars: &HashMap<String, PrimitiveType>,
    state_arrays: &HashMap<String, usize>,
) -> HashSet<String> {
    state_scalars
        .keys()
        .chain(state_arrays.keys())
        .map(|name| runtime_symbol_root(name).to_owned())
        .collect::<HashSet<_>>()
}

pub(crate) fn internal_proc_index_call_signature(include_field_arg: bool) -> FnSignature {
    const PROC_INDEX_CALL_MAX_POSITIONAL_ARGS: usize = 16;

    let mut params = vec![
        PROC_INDEX_BASE_ARG.to_owned(),
        PROC_INDEX_EXPR_ARG.to_owned(),
    ];
    let mut defaults = vec![None, None];
    let mut param_types = vec![None, None];

    for idx in 0..PROC_INDEX_CALL_MAX_POSITIONAL_ARGS {
        params.push(format!("__onda_proc_index_arg{idx}"));
        defaults.push(Some(Expr::number(0.0)));
        param_types.push(None);
    }

    if include_field_arg {
        params.push(PROC_FIELD_SENTINEL_ARG.to_owned());
        defaults.push(None);
        param_types.push(None);
        params.push(PROC_CACHED_FIELD_ARG.to_owned());
        defaults.push(Some(Expr::bool(false)));
        param_types.push(None);
    }

    FnSignature {
        defaults_validated: false,
        display_name: None,
        requires_call_specialization: false,
        params,
        defaults: defaults.into(),
        param_types,
        type_params: Vec::new(),
        return_type: None,
        readonly_data_params: HashSet::new(),
    }
}

pub(crate) fn coerce_typed_events(
    events: &[EventDef],
    allow_slices: bool,
    materialize_defaults: bool,
    event_owner_desc: &str,
    structs: &HashMap<String, Vec<TypedStructField>>,
    options: AnalysisOptions,
    errors: &mut Vec<Diagnostic>,
) -> Vec<TypedEvent> {
    let mut out = Vec::<TypedEvent>::new();
    let mut seen_events = HashSet::<String>::new();
    for event in events {
        let event_diag = DiagCtx::new(event.loc.clone());
        if is_builtin_constant_name(&event.name) {
            push_semantic(
                event_diag,
                errors,
                format!(
                    "event name '{}' is reserved as a builtin constant",
                    event.name
                ),
            );
            continue;
        }
        if !seen_events.insert(event.name.clone()) {
            push_semantic(
                event_diag,
                errors,
                format!("duplicate event '{}'", event.name),
            );
            continue;
        }
        let mut seen_params = HashSet::<String>::new();
        let mut typed_params = Vec::<TypedEventParam>::new();
        for param in &event.params {
            let param_diag = DiagCtx::new(param.ty_loc.or(param.loc.clone()));
            if !seen_params.insert(param.name.clone()) {
                push_semantic(
                    param_diag,
                    errors,
                    format!(
                        "duplicate event parameter '{}' in '{}'",
                        param.name, event.name
                    ),
                );
                continue;
            }
            let typed = match &param.ty {
                EventParamType::Tuple(types) => {
                    let Some(types) = ScalarTypeRef::primitives(types) else {
                        push_semantic(
                            param_diag,
                            errors,
                            "event tuple element types must resolve to scalar types",
                        );
                        continue;
                    };
                    TypedEventParamType::Tuple(types)
                }
                EventParamType::Scalar(ty) => TypedEventParamType::Scalar(*ty),
                EventParamType::GenericScalar { name } if structs.contains_key(name) => {
                    TypedEventParamType::Data(DataType::Struct(name.clone()))
                }
                EventParamType::GenericScalar { name } => {
                    push_semantic(
                        param_diag,
                        errors,
                        format!(
                            "{event_owner_desc} event parameter '{}.{}' has unresolved generic scalar type '{}'; generic event params must be specialized before lowering",
                            event.name, param.name, name
                        ),
                    );
                    TypedEventParamType::Scalar(PrimitiveType::F32)
                }
                EventParamType::Array { elem, size } => {
                    let context = format!("event '{}.{}' array size", event.name, param.name);
                    let len = eval_data_size_expr(size, options, &context, errors).unwrap_or(1);
                    if len == 0 {
                        push_semantic(
                            param_diag,
                            errors,
                            format!(
                                "event parameter '{}.{}' array size must be greater than zero",
                                event.name, param.name
                            ),
                        );
                    }
                    TypedEventParamType::Array { elem: *elem, len }
                }
                EventParamType::GenericArray { elem, size } if structs.contains_key(elem) => {
                    let context = format!("event '{}.{}' array size", event.name, param.name);
                    let len = eval_data_size_expr(size, options, &context, errors).unwrap_or(1);
                    TypedEventParamType::Data(DataType::Array {
                        element: ArrayElemType::Struct(elem.clone()),
                        len,
                    })
                }
                EventParamType::GenericArray { elem, size } => {
                    push_semantic(
                        param_diag,
                        errors,
                        format!(
                            "{event_owner_desc} event parameter '{}.{}' has unresolved generic array element type '{}'; generic event params must be specialized before lowering",
                            event.name, param.name, elem
                        ),
                    );
                    let context = format!("event '{}.{}' array size", event.name, param.name);
                    let len = eval_data_size_expr(size, options, &context, errors).unwrap_or(1);
                    TypedEventParamType::Array {
                        elem: PrimitiveType::F32,
                        len,
                    }
                }
                EventParamType::Slice { elem } => {
                    if !allow_slices {
                        push_semantic(
                            param_diag,
                            errors,
                            format!(
                                "{event_owner_desc} event parameter '{}.{}' cannot use slice type '{:?}[]'; top-level host events must stay fixed-size",
                                event.name, param.name, elem
                            ),
                        );
                    }
                    TypedEventParamType::Slice { elem: *elem }
                }
                EventParamType::GenericSlice { elem } if structs.contains_key(elem) => {
                    TypedEventParamType::StructSlice { name: elem.clone() }
                }
                EventParamType::GenericSlice { elem } => {
                    push_semantic(
                        param_diag,
                        errors,
                        format!(
                            "{event_owner_desc} event parameter '{}.{}' has unresolved generic slice type '{}[]'; generic event slices must be specialized before lowering",
                            event.name, param.name, elem
                        ),
                    );
                    TypedEventParamType::Slice {
                        elem: PrimitiveType::F32,
                    }
                }
            };
            let default = if materialize_defaults
                || matches!(
                    typed,
                    TypedEventParamType::Data(_)
                        | TypedEventParamType::Slice { .. }
                        | TypedEventParamType::StructSlice { .. }
                ) {
                coerce_typed_event_default(
                    param,
                    &typed,
                    &format!("event '{}.{}'", event.name, param.name),
                    options,
                    errors,
                )
            } else {
                None
            };
            typed_params.push(TypedEventParam {
                name: param.name.clone(),
                ty: typed,
                default,
            });
        }
        out.push(TypedEvent {
            name: event.name.clone(),
            params: typed_params,
            body: event.body.clone(),
        });
    }
    out
}

pub(crate) fn coerce_typed_delegates(
    delegates: &[DelegateDef],
    structs: &HashMap<String, Vec<TypedStructField>>,
    options: AnalysisOptions,
    errors: &mut Vec<Diagnostic>,
) -> Vec<TypedDelegate> {
    let adapters = delegates
        .iter()
        .map(|delegate| EventDef {
            loc: delegate.loc.clone(),
            name: delegate.name.clone(),
            params: delegate.params.clone(),
            body: Vec::new(),
        })
        .collect::<Vec<_>>();
    coerce_typed_events(&adapters, true, true, "top-level", structs, options, errors)
        .into_iter()
        .map(|event| TypedDelegate {
            name: event.name,
            params: event.params,
        })
        .collect()
}

fn builtin_proc_init_event_spec(param_specs: &[ProcParamSpec]) -> ProcEventSpec {
    let mut params =
        param_specs
            .iter()
            .map(|param| {
                if param.is_scalar {
                    let slot = &param.slots[0];
                    ProcEventParamSpec {
                        name: param.name.clone(),
                        slots: vec![ProcEventParamSlotSpec {
                            name: param.name.clone(),
                            ty: slot.ty,
                        }],
                        ty: ProcEventParamTypeSpec::Scalar { ty: slot.ty },
                        default: slot.default.clone(),
                    }
                } else {
                    let default_values = param
                        .slots
                        .iter()
                        .map(|slot| slot.default.clone())
                        .collect::<Option<Vec<_>>>();
                    ProcEventParamSpec {
                        name: param.name.clone(),
                        slots: Vec::new(),
                        ty: ProcEventParamTypeSpec::FixedArray {
                            elem_ty: param.slots.first().map(|slot| slot.ty).expect(
                                "lowered processor array param must have at least one slot",
                            ),
                            len: param.slots.len(),
                        },
                        default: default_values.map(|values| Expr::ArrayLiteral {
                            loc: Default::default(),
                            values,
                        }),
                    }
                }
            })
            .collect::<Vec<_>>();
    params.push(ProcEventParamSpec {
        name: INIT_FULL_PARAM_NAME.to_owned(),
        slots: vec![ProcEventParamSlotSpec {
            name: INIT_FULL_PARAM_NAME.to_owned(),
            ty: PrimitiveType::Bool,
        }],
        ty: ProcEventParamTypeSpec::Scalar {
            ty: PrimitiveType::Bool,
        },
        default: Some(Expr::bool(false)),
    });
    ProcEventSpec { params }
}

fn expand_proc_event_specs(
    proc: &ProcessorDef,
    param_specs: &[ProcParamSpec],
    options: AnalysisOptions,
    errors: &mut Vec<Diagnostic>,
) -> HashMap<String, ProcEventSpec> {
    let mut out = HashMap::<String, ProcEventSpec>::new();
    for event in &proc.events {
        let event_diag = DiagCtx::new(event.loc.clone());
        if is_builtin_constant_name(&event.name) {
            push_semantic(
                event_diag,
                errors,
                format!(
                    "processor '{}' event name '{}' is reserved as a builtin constant",
                    proc.name, event.name
                ),
            );
            continue;
        }
        if out.contains_key(&event.name) {
            push_semantic(
                event_diag,
                errors,
                format!("duplicate processor event '{}.{}'", proc.name, event.name),
            );
            continue;
        }
        if is_builtin_proc_init_event_name(&event.name) {
            out.insert(
                event.name.clone(),
                builtin_proc_init_event_spec(param_specs),
            );
            continue;
        }
        let mut params = Vec::<ProcEventParamSpec>::new();
        for param in &event.params {
            let param_diag = DiagCtx::new(param.ty_loc.or(param.loc.clone()));
            match &param.ty {
                EventParamType::Tuple(types) => {
                    let Some(types) = ScalarTypeRef::primitives(types) else {
                        push_semantic(
                            param_diag,
                            errors,
                            "event tuple element types must resolve to scalar types",
                        );
                        continue;
                    };
                    params.push(ProcEventParamSpec {
                        name: param.name.clone(),
                        slots: Vec::new(),
                        ty: ProcEventParamTypeSpec::Tuple(types),
                        default: param.default.clone(),
                    });
                }
                EventParamType::Scalar(ty) => params.push(ProcEventParamSpec {
                    name: param.name.clone(),
                    slots: vec![ProcEventParamSlotSpec {
                        name: param.name.clone(),
                        ty: *ty,
                    }],
                    ty: ProcEventParamTypeSpec::Scalar { ty: *ty },
                    default: validate_proc_event_default_expr(
                        param,
                        &format!(
                            "processor '{}.{}' event parameter '{}'",
                            proc.name, event.name, param.name
                        ),
                        errors,
                    ),
                }),
                EventParamType::GenericScalar { name } => {
                    params.push(ProcEventParamSpec {
                        name: param.name.clone(),
                        slots: Vec::new(),
                        ty: ProcEventParamTypeSpec::Struct { name: name.clone() },
                        default: param.default.clone(),
                    });
                }
                EventParamType::Array { elem, size } => {
                    let context = format!(
                        "processor '{}.{}' event parameter '{}'",
                        proc.name, event.name, param.name
                    );
                    let len = eval_data_size_expr(size, options, &context, errors).unwrap_or(1);
                    if len == 0 {
                        push_semantic(
                            param_diag,
                            errors,
                            format!(
                                "processor '{}.{}' event parameter '{}' array size must be greater than zero",
                                proc.name, event.name, param.name
                            ),
                        );
                    }
                    params.push(ProcEventParamSpec {
                        name: param.name.clone(),
                        slots: Vec::new(),
                        ty: ProcEventParamTypeSpec::FixedArray {
                            elem_ty: *elem,
                            len,
                        },
                        default: validate_proc_event_default_expr(param, &context, errors),
                    });
                }
                EventParamType::GenericArray { elem, size } => {
                    let context = format!(
                        "processor '{}.{}' event parameter '{}'",
                        proc.name, event.name, param.name
                    );
                    let len = eval_data_size_expr(size, options, &context, errors).unwrap_or(1);
                    params.push(ProcEventParamSpec {
                        name: param.name.clone(),
                        slots: Vec::new(),
                        ty: ProcEventParamTypeSpec::StructArray {
                            name: elem.clone(),
                            len,
                        },
                        default: param.default.clone(),
                    });
                }
                EventParamType::Slice { elem } => {
                    params.push(ProcEventParamSpec {
                        name: param.name.clone(),
                        slots: Vec::new(),
                        ty: ProcEventParamTypeSpec::Slice { elem_ty: *elem },
                        default: validate_proc_event_default_expr(
                            param,
                            &format!(
                                "processor '{}.{}' event parameter '{}'",
                                proc.name, event.name, param.name
                            ),
                            errors,
                        ),
                    });
                }
                EventParamType::GenericSlice { elem } => {
                    params.push(ProcEventParamSpec {
                        name: param.name.clone(),
                        slots: Vec::new(),
                        ty: ProcEventParamTypeSpec::StructSlice { name: elem.clone() },
                        default: validate_proc_event_default_expr(
                            param,
                            &format!(
                                "processor '{}.{}' event parameter '{}'",
                                proc.name, event.name, param.name
                            ),
                            errors,
                        ),
                    });
                }
            }
        }
        out.insert(event.name.clone(), ProcEventSpec { params });
    }
    out
}

fn expand_proc_delegate_specs(
    proc: &ProcessorDef,
    options: AnalysisOptions,
    errors: &mut Vec<Diagnostic>,
) -> HashMap<String, ProcEventSpec> {
    let mut adapter = proc.clone();
    adapter.events = proc
        .delegates
        .iter()
        .map(|delegate| EventDef {
            loc: delegate.loc.clone(),
            name: delegate.name.clone(),
            params: delegate.params.clone(),
            body: Vec::new(),
        })
        .collect();
    expand_proc_event_specs(&adapter, &[], options, errors)
}

fn build_proc_lowering_env(
    program: &Program,
    options: AnalysisOptions,
    const_arrays: &HashMap<String, TypedArrayInfo>,
    const_scalars: &HashMap<String, PrimitiveType>,
    const_scope: Option<&std::rc::Rc<crate::pipeline::ConstScope>>,
    errors: &mut Vec<Diagnostic>,
) -> Option<ProcLoweringEnv> {
    let mut proc_defs = program
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::Proc(p) => Some(p.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    if proc_defs.is_empty() {
        return None;
    }

    let proc_symbols = proc_defs
        .iter()
        .map(|proc| proc.name.clone())
        .collect::<HashSet<_>>();
    let mut proc_sample_oversample_factors = HashMap::<String, usize>::new();
    for proc in &mut proc_defs {
        let factor = validated_sample_oversample_factor(
            proc.sample_oversample_factor.as_ref(),
            options,
            &format!("processor '{}' sample block", proc.name),
            errors,
        );
        proc_sample_oversample_factors.insert(proc.name.clone(), factor);
        rewrite_proc_local_defs(proc, &proc_symbols, errors);
    }

    let raw_struct_defs_by_name = program
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::Struct(s) => Some((s.name.clone(), s.clone())),
            _ => None,
        })
        .collect::<HashMap<_, _>>();
    let mut generic_struct_templates = HashMap::<String, StructDef>::new();
    for (name, def) in &raw_struct_defs_by_name {
        if !def.type_params.is_empty() {
            generic_struct_templates.insert(name.clone(), def.clone());
        }
    }
    let mut generated_struct_specializations = HashMap::<String, StructDef>::new();
    if !generic_struct_templates.is_empty() {
        let inference_facts = generic_inference_facts(
            program
                .blocks
                .iter()
                .filter_map(|block| match block {
                    Block::Def(def) => Some(def),
                    _ => None,
                })
                .chain(proc_defs.iter().flat_map(|proc| proc.local_defs.iter())),
            raw_struct_defs_by_name.values(),
        );
        let mut finalizer_seed = GenericInferenceLocals::with_facts(inference_facts.clone());
        finalizer_seed.bind_constants(const_scalars, const_arrays, const_scope, options);
        for proc in &mut proc_defs {
            let mut proc_seed = generic_inference_seed_for_processor(proc, inference_facts.clone());
            proc_seed.bind_constants(const_scalars, const_arrays, const_scope, options);
            let runtime_seed = rewrite_generic_struct_ctor_stmt_list(
                &mut proc.init,
                &generic_struct_templates,
                &mut generated_struct_specializations,
                errors,
                &proc_seed,
            );
            let block_seed = rewrite_generic_struct_ctor_stmt_list(
                &mut proc.block_pre,
                &generic_struct_templates,
                &mut generated_struct_specializations,
                errors,
                &runtime_seed,
            );
            rewrite_generic_struct_ctor_stmt_list(
                &mut proc.block_post,
                &generic_struct_templates,
                &mut generated_struct_specializations,
                errors,
                &block_seed,
            );
            rewrite_generic_struct_ctor_stmt_list(
                &mut proc.sample,
                &generic_struct_templates,
                &mut generated_struct_specializations,
                errors,
                &block_seed,
            );
            for event in &mut proc.events {
                let event_seed = generic_inference_seed_for_event(event, &runtime_seed);
                rewrite_generic_struct_ctor_stmt_list(
                    &mut event.body,
                    &generic_struct_templates,
                    &mut generated_struct_specializations,
                    errors,
                    &event_seed,
                );
            }
            for task in &mut proc.tasks {
                rewrite_generic_struct_ctor_stmt_list(
                    &mut task.body,
                    &generic_struct_templates,
                    &mut generated_struct_specializations,
                    errors,
                    &runtime_seed,
                );
            }
            for def in &mut proc.local_defs {
                let def_seed = generic_inference_seed_for_function(def, &runtime_seed);
                rewrite_generic_struct_ctor_stmt_list(
                    &mut def.body,
                    &generic_struct_templates,
                    &mut generated_struct_specializations,
                    errors,
                    &def_seed,
                );
            }
        }
        finalize_generated_generic_struct_specializations(
            &generic_struct_templates,
            &mut generated_struct_specializations,
            errors,
            &finalizer_seed,
        );
    }
    let mut struct_defs_by_name = raw_struct_defs_by_name;
    for (name, def) in generated_struct_specializations {
        struct_defs_by_name.entry(name).or_insert(def);
    }
    let struct_symbols = struct_defs_by_name.keys().cloned().collect::<HashSet<_>>();
    let proc_symbols = proc_defs
        .iter()
        .map(|p| p.name.clone())
        .collect::<HashSet<_>>();
    let ctor_symbols = struct_symbols
        .iter()
        .cloned()
        .chain(proc_symbols.iter().cloned())
        .collect::<HashSet<_>>();
    let typed_struct_defs = struct_defs_for_scalar_expr_inference(&struct_defs_by_name);
    let mut pre_desugar_defs = program
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::Def(d) => Some(d.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    for (struct_name, struct_def) in &struct_defs_by_name {
        for method in &struct_def.methods {
            let mut params = method.params.clone();
            if let Some(self_param) = params.first_mut().filter(|param| param.name == "self") {
                self_param.ty = Some(FnParamType::Struct(struct_name.clone()));
            }
            pre_desugar_defs.push(FunctionDef {
                loc: method.loc.clone(),
                is_const: false,
                type_params: Vec::new(),
                name: format!("{struct_name}.{}", method.name),
                params,
                return_ty: method.return_ty.clone(),
                return_ty_loc: method.return_ty_loc.clone(),
                body: method.body.clone(),
            });
        }
    }
    let callable_symbols_for_method_sugar = pre_desugar_defs
        .iter()
        .map(|def| def.name.clone())
        .collect::<HashSet<_>>();
    let struct_method_symbols = struct_defs_by_name
        .iter()
        .filter(|(name, _)| !proc_symbols.contains(*name))
        .flat_map(|(name, def)| {
            def.methods
                .iter()
                .map(move |method| format!("{name}.{}", method.name))
        })
        .collect::<HashSet<_>>();
    let mut const_type_env = crate::def_semantics::CallTypeEnv::default();
    const_type_env.bind_constants(const_scalars, const_arrays, const_scope, options);
    let method_resolution_return_types =
        infer_instance_method_return_types(&pre_desugar_defs, &const_type_env, &typed_struct_defs);
    for def in &mut pre_desugar_defs {
        desugar_function_instance_method_calls(
            def,
            &const_type_env,
            &method_resolution_return_types,
            &typed_struct_defs,
            &struct_method_symbols,
            &callable_symbols_for_method_sugar,
        );
    }
    for proc in &mut proc_defs {
        let mut proc_constants = const_type_env.clone();
        proc_constants.const_symbols.options = proc_runtime_analysis_options(
            options,
            proc_sample_oversample_factors
                .get(&proc.name)
                .copied()
                .unwrap_or(1),
        );
        desugar_processor_instance_method_calls(
            proc,
            &proc_constants,
            &method_resolution_return_types,
            &typed_struct_defs,
            &struct_method_symbols,
            &callable_symbols_for_method_sugar,
        );
    }
    let (pre_desugar_overloads, _) =
        crate::def_semantics::prepare_function_overloads(&mut pre_desugar_defs);
    let provisional_signatures = pre_desugar_defs
        .iter()
        .map(|def| (def.name.clone(), FnSignature::from_def(def)))
        .collect::<HashMap<_, _>>();
    let provisional_return_types = infer_def_return_types(
        &pre_desugar_defs,
        &provisional_signatures,
        &const_type_env,
        &HashMap::new(),
    );
    for def in &mut pre_desugar_defs {
        rewrite_source_overload_function(
            def,
            &const_type_env,
            &pre_desugar_overloads,
            &provisional_return_types,
            &typed_struct_defs,
        );
    }
    let top_return_types =
        source_overload_return_types(&pre_desugar_defs, &const_type_env, &typed_struct_defs);
    for proc in &mut proc_defs {
        resolve_processor_source_overloads(
            proc,
            options,
            const_arrays,
            const_scalars,
            const_scope,
            &pre_desugar_overloads,
            &top_return_types,
            &typed_struct_defs,
            &struct_method_symbols,
            &callable_symbols_for_method_sugar,
        );
    }
    for proc in &proc_defs {
        let local_defs = unique_proc_local_defs(proc);
        let buffer_capturing_local_defs = local_resources::captures(proc, &proc_symbols);
        let needs_buffer_capture = !buffer_capturing_local_defs.is_empty();
        let captured_buffers = if needs_buffer_capture {
            let factor = proc_sample_oversample_factors
                .get(&proc.name)
                .copied()
                .unwrap_or(1);
            // This provisional signature pass runs before full proc-shape
            // validation. The shape pass below reports the authoritative
            // diagnostics for the same declarations.
            let mut ignored_buffer_errors = Vec::new();
            crate::declaration_coercion::coerce_buffers(
                &proc.buffers,
                proc_runtime_analysis_options(options, factor),
                &mut ignored_buffer_errors,
            )
        } else {
            Vec::new()
        };
        for local_def in local_defs {
            let buffers = if buffer_capturing_local_defs.contains(&local_def.name) {
                local_resources::parameters(&local_def, &captured_buffers)
            } else {
                Vec::new()
            };
            pre_desugar_defs.push(pre_desugar_proc_local_hidden_def(
                &proc.name, &local_def, &buffers,
            ));
        }
    }
    let mut pre_desugar_fn_signatures = pre_desugar_defs
        .iter()
        .map(|def| (def.name.clone(), FnSignature::from_def(def)))
        .collect::<HashMap<_, _>>();
    if let Some(scope) = const_scope {
        pre_desugar_fn_signatures.extend(
            scope
                .signatures()
                .map(|(name, signature)| (name.clone(), signature.clone())),
        );
    }
    let pre_desugar_def_return_types = infer_def_return_types(
        &pre_desugar_defs,
        &pre_desugar_fn_signatures,
        &const_type_env,
        &typed_struct_defs,
    );
    FnSignature::resolve_returns(
        &mut pre_desugar_fn_signatures,
        &pre_desugar_def_return_types,
    );
    for proc in &mut proc_defs {
        let sample_inferred = infer_numbered_io_from_sample(&proc.sample);
        let mut owner_inferred = IoInference::default();
        for stmt in &proc.init.body {
            infer_io_from_stmt(stmt, &mut owner_inferred);
        }
        for stmt in &proc.block_pre {
            infer_io_from_stmt(stmt, &mut owner_inferred);
        }
        for stmt in &proc.sample {
            infer_io_from_stmt(stmt, &mut owner_inferred);
        }
        for stmt in &proc.block_post {
            infer_io_from_stmt(stmt, &mut owner_inferred);
        }
        for event in &proc.events {
            for stmt in &event.body {
                infer_io_from_stmt(stmt, &mut owner_inferred);
            }
        }
        for def in &proc.local_defs {
            for stmt in &def.body {
                infer_io_from_stmt(stmt, &mut owner_inferred);
            }
        }
        if owner_inferred.max_kout > 0 {
            if proc.outs_timing == OutputTiming::Sample && proc.outs.is_empty() {
                if sample_inferred.max_out == 0 {
                    proc.outs_timing = OutputTiming::Block;
                    proc.outs_timing_loc = proc.loc.clone();
                } else {
                    push_semantic(
                        DiagCtx::new(proc.loc.clone()),
                        errors,
                        format!(
                            "processor '{}' cannot mix inferred audio outN and control koutN outputs",
                            proc.name
                        ),
                    );
                }
            } else if proc.outs_timing == OutputTiming::Sample {
                push_semantic(
                    DiagCtx::new(proc.loc.clone()),
                    errors,
                    format!(
                        "processor '{}' cannot mix outs and inferred control koutN outputs",
                        proc.name
                    ),
                );
            }
        }
        if proc.outs_timing == OutputTiming::Block && sample_inferred.max_out > 0 {
            push_semantic(
                DiagCtx::new(proc.loc.clone()),
                errors,
                format!(
                    "processor '{}' with kouts cannot also infer audio outN outputs",
                    proc.name
                ),
            );
        }
    }
    let mut proc_defs_by_name = proc_defs
        .iter()
        .map(|p| (p.name.clone(), p.clone()))
        .collect::<HashMap<_, _>>();

    let mut base_shapes = HashMap::<String, ProcBaseShape>::new();
    let child_proc_surfaces = build_child_proc_surfaces(&proc_defs_by_name, options, const_arrays);
    let source_proc_types = logical_types::processor_source_types(
        &proc_defs_by_name,
        &struct_defs_by_name,
        &ctor_symbols,
        &pre_desugar_fn_signatures,
        &pre_desugar_def_return_types,
        options,
        const_arrays,
        const_scalars,
        const_scope,
    );
    let mut proc_api = HashMap::<String, ProcApi>::new();
    let mut proc_order = Vec::<String>::new();
    for proc in &mut proc_defs {
        let proc_diag = DiagCtx::new(proc.loc.clone());
        match proc.outs_timing {
            OutputTiming::Sample => {
                if proc.has_block_block && !proc.has_sample_block {
                    errors.push(
                        proc_diag
                            .semantic(format!("audio-rate processor '{}' block must contain a nested sample section", proc.name), 0, 0)
                            .compiler_only(),
                    );
                }
            }
            OutputTiming::Block => {
                check_control_output_reserved_audio_names(
                    &proc.outs,
                    &format!("processor '{}' control output", proc.name),
                    errors,
                );
                if !proc.has_block_block || proc.has_sample_block {
                    push_semantic(
                        proc_diag.clone(),
                        errors,
                        format!(
                            "processor '{}' with kouts must declare a block section without nested sample",
                            proc.name
                        ),
                    );
                }
                if !proc.ins.is_empty() || proc.ins_deferred_count.is_some() {
                    push_semantic(
                        proc_diag.clone(),
                        errors,
                        format!("processor '{}' with kouts cannot declare ins", proc.name),
                    );
                }
                if proc.has_graph_block {
                    push_semantic(
                        proc_diag.clone(),
                        errors,
                        format!("processor '{}' with kouts cannot declare graph", proc.name),
                    );
                }
            }
        }
        if base_shapes.contains_key(&proc.name) {
            push_semantic(
                proc_diag,
                errors,
                format!("duplicate processor '{}'", proc.name),
            );
            continue;
        }
        let mut shape = compute_proc_shape(
            proc,
            proc_sample_oversample_factors
                .get(&proc.name)
                .copied()
                .unwrap_or(1),
            options,
            &proc_symbols,
            &struct_defs_by_name,
            &ctor_symbols,
            &pre_desugar_def_return_types,
            &pre_desugar_fn_signatures,
            &pre_desugar_defs,
            &proc_defs_by_name,
            &child_proc_surfaces,
            &source_proc_types,
            const_arrays,
            const_scalars,
            const_scope,
            errors,
        );
        if !proc.delegates.is_empty() {
            for (name, default) in [
                (DELEGATE_ROUTE_FIELD, 0_i64),
                (DELEGATE_INDEX_FIELD, -1_i64),
            ] {
                shape
                    .state
                    .scalars
                    .insert(name.to_owned(), PrimitiveType::I32);
                shape.field_names.insert(name.to_owned());
                shape.fields.push(StructField {
                    loc: Default::default(),
                    name: name.to_owned(),
                    ty: FieldType::Scalar(PrimitiveType::I32),
                    ty_loc: Default::default(),
                    default: Some(Expr::int(default)),
                });
            }
        }
        let params = shape
            .param_specs
            .iter()
            .flat_map(|spec| spec.slots.iter().cloned())
            .map(|slot| (slot.name.clone(), slot))
            .collect::<HashMap<_, _>>();
        let has_bound_params = params.values().any(|slot| slot.bind.is_some());
        proc_api.insert(
            proc.name.clone(),
            ProcApi {
                ins: shape.in_ports.clone(),
                params,
                has_bound_params,
                outputs: ProcOutputs {
                    names: shape.outs.clone(),
                    timing: proc.outs_timing,
                },
                events: expand_proc_event_specs(proc, &shape.param_specs, options, errors),
                delegates: expand_proc_delegate_specs(proc, options, errors),
                buffers: shape.buffer_specs.clone(),
                steppable: proc.has_sample_block || proc.has_block_block,
                has_block: proc.has_block_block,
                sample_oversample_factor: proc_sample_oversample_factors
                    .get(&proc.name)
                    .copied()
                    .unwrap_or(1),
            },
        );
        base_shapes.insert(proc.name.clone(), shape);
        proc_order.push(proc.name.clone());
    }
    proc_defs_by_name = proc_defs
        .iter()
        .map(|p| (p.name.clone(), p.clone()))
        .collect::<HashMap<_, _>>();

    let effective_proc_blocks =
        compute_effective_proc_block_flags(&proc_order, &proc_defs_by_name, &base_shapes);
    for (proc_name, api) in &mut proc_api {
        api.has_block = *effective_proc_blocks
            .get(proc_name)
            .unwrap_or(&api.has_block);
    }
    // Scalar children use one lifecycle slot, shared by direct calls, borrowed
    // calls, and their parent's hooks. Shape flattening carries it with its owner.
    for shape in base_shapes.values_mut() {
        let mut children = shape.state.nested_procs.iter().collect::<Vec<_>>();
        children.sort_by_key(|(name, _)| *name);
        for (name, child) in children {
            if !proc_api
                .get(&child.proc_name)
                .is_some_and(proc_needs_block_hooks)
            {
                continue;
            }
            let active = runtime_proc_array_active_symbol(name);
            shape
                .nested_proc_active_fields
                .insert(name.clone(), active.clone());
            shape.field_names.insert(active.clone());
            shape.fields.push(StructField {
                loc: Default::default(),
                name: active,
                ty: FieldType::Array(onda_frontend::ArrayTypeSpec {
                    elem: ArrayElemType::Primitive(PrimitiveType::Bool),
                    size: Box::new(Expr::int(1)),
                }),
                ty_loc: Default::default(),
                default: None,
            });
        }
    }

    let mut lowering_shapes = HashMap::<String, ProcLoweringShape>::new();
    for proc_name in &proc_order {
        let mut visiting = Vec::<String>::new();
        let _ = build_proc_lowering_shape(
            proc_name,
            &base_shapes,
            &mut lowering_shapes,
            &mut visiting,
            errors,
        );
    }
    validate_proc_child_whens(&proc_defs_by_name, &lowering_shapes, options, errors);

    for proc_name in &proc_order {
        let Some(proc) = proc_defs_by_name.get(proc_name) else {
            continue;
        };
        let Some(shape) = base_shapes.get(proc_name) else {
            continue;
        };
        let nested_instances =
            declared_child_bindings(&shape.state, &shape.nested_proc_array_slots)
                .map(|(name, proc_name)| {
                    (
                        name.clone(),
                        ProcCallInstance {
                            proc_name: proc_name.to_owned(),
                            buffer_args: Vec::new(),
                            delegate_context_args: Vec::new(),
                            routes_owner_delegates: false,
                        },
                    )
                })
                .collect::<HashMap<_, _>>();
        reject_non_sample_proc_operator_calls_in_proc(
            proc,
            &nested_instances,
            &shape.nested_proc_array_slots,
            &proc_api,
            errors,
        );
    }

    Some(ProcLoweringEnv {
        struct_defs_by_name,
        proc_defs_by_name,
        proc_api,
        proc_order,
        lowering_shapes,
    })
}

pub(crate) fn materialize_generic_processors(program: &mut Program, errors: &mut Vec<Diagnostic>) {
    // Validate proc-local def type params before generic proc specialization,
    // which clears proc.type_params on specialized copies.
    for block in &program.blocks {
        if let Block::Proc(proc) = block {
            for local_def in &proc.local_defs {
                for tp in &local_def.type_params {
                    if proc.type_params.contains(tp) {
                        errors.push(Diagnostic::semantic_span(
                            format!(
                                "type parameter '{}' on def '{}' in proc '{}' shadows '{}' from proc '{}'; use a different name",
                                tp, local_def.name, proc.name, tp, proc.name
                            ),
                            local_def.loc.clone(),
                        ));
                    }
                }
                if !local_def.type_params.is_empty() {
                    let mut seen = HashSet::new();
                    for tp in &local_def.type_params {
                        if !seen.insert(tp.clone()) {
                            errors.push(Diagnostic::semantic_span(
                                format!(
                                    "duplicate type parameter '{}' in def '{}' of proc '{}'",
                                    tp, local_def.name, proc.name
                                ),
                                local_def.loc.clone(),
                            ));
                        }
                    }
                }
            }
        }
    }
    rewrite_and_materialize_generic_processors(program, errors);
}

fn desugar_processors_impl(
    mut program: Program,
    smoothing_templates: &[ProcessorDef],
    options: AnalysisOptions,
    const_arrays: &HashMap<String, TypedArrayInfo>,
    const_scalars: &HashMap<String, PrimitiveType>,
    materialize_generics: bool,
    const_scope: Option<&std::rc::Rc<crate::pipeline::ConstScope>>,
    errors: &mut Vec<Diagnostic>,
) -> ProcessorDesugarResult {
    if materialize_generics {
        materialize_generic_processors(&mut program, errors);
    }
    rewrite_source_task_and_when_generic_structs(
        &mut program,
        options,
        const_arrays,
        const_scalars,
        const_scope,
        errors,
    );
    lower_graph_blocks(
        &mut program,
        options,
        const_arrays,
        const_scalars,
        const_scope,
        errors,
    );
    let input_smoothing_aliases = crate::input_smoothing::prepare(
        &mut program,
        smoothing_templates,
        options,
        const_arrays,
        errors,
    );
    inject_builtin_proc_init_events(&mut program, errors);
    validate_delegate_source_model(
        &program,
        options,
        const_arrays,
        const_scalars,
        const_scope,
        errors,
    );
    // Tasks and delegate dispatch also lower to proc-local defs.
    let authored_proc_locals: HashMap<String, HashSet<String>> = program
        .blocks
        .iter()
        .filter_map(|block| {
            let Block::Proc(proc) = block else {
                return None;
            };
            (!proc.local_defs.is_empty()).then(|| {
                let names = proc.local_defs.iter().map(|def| def.name.clone()).collect();
                (proc.name.clone(), names)
            })
        })
        .collect();
    let lowered_tasks = crate::task_lowering::lower_tasks(
        &mut program,
        options,
        const_arrays,
        const_scalars,
        const_scope,
        errors,
    );
    let mut generated_inline_hints = lowered_tasks.runtime_defs;
    let mut runtime_def_names = generated_inline_hints
        .keys()
        .cloned()
        .collect::<HashSet<_>>();
    let mut entry =
        entry_adapter::EntryAdapter::prepare(&mut program, options, const_scope, errors);
    let mut prepared_delegates = prepare_delegate_source(&mut program, errors);
    runtime_def_names.extend(prepared_delegates.runtime_defs);
    if let Some(Block::Init(init)) = program
        .blocks
        .iter_mut()
        .find(|block| block.kind() == BlockKind::Init)
    {
        init.body = mark_pinned_initializers(init);
    }

    // Rewrite proc-local defs into hidden ordinary def calls before proc lowering.
    let proc_symbols = program
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Proc(proc) => Some(proc.name.clone()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    for block in &mut program.blocks {
        if let Block::Proc(proc) = block {
            rewrite_proc_local_defs(proc, &proc_symbols, errors);
        }
    }

    let Some(ProcLoweringEnv {
        struct_defs_by_name,
        mut proc_defs_by_name,
        proc_api,
        proc_order,
        lowering_shapes,
    }) = build_proc_lowering_env(
        &program,
        options,
        const_arrays,
        const_scalars,
        const_scope,
        errors,
    )
    else {
        return ProcessorDesugarResult {
            program,
            input_smoothing_aliases,
            runtime_def_names,
            generated_inline_hints,
            def_sample_oversample_factors: HashMap::new(),
            proc_step_oversample_meta: HashMap::new(),
            proc_instance_oversample_factors: HashMap::new(),
            proc_api: HashMap::new(),
            lowering_shapes: HashMap::new(),
            top_level_proc_rewrite: TopLevelProcRewriteMeta::default(),
            pinned_proc_fields: HashMap::new(),
            compiler_owned_proc_fields: HashMap::new(),
            compiler_scratch_proc_fields: HashMap::new(),
            top_level_delegates: prepared_delegates.top_level,
            authored_instance_roots: HashSet::new(),
            interface_names: HashMap::new(),
            processor_views: Default::default(),
        };
    };
    let existing_struct_names = program
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::Struct(s) => Some(s.name.clone()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    let mut proc_specialized_structs = struct_defs_by_name
        .values()
        .filter(|def| !existing_struct_names.contains(&def.name))
        .cloned()
        .collect::<Vec<_>>();
    proc_specialized_structs.sort_by(|a, b| a.name.cmp(&b.name));

    if let Some(entry) = &mut entry {
        if let (Some(shape), Some(api)) = (lowering_shapes.get("Main"), proc_api.get("Main")) {
            entry.connect(
                &mut program,
                shape,
                api,
                options,
                const_scope,
                &mut runtime_def_names,
                errors,
            );
        }
    }
    let mut call_types = CallTypeEnv::default();
    call_types.bind_constants(const_scalars, const_arrays, const_scope, options);
    let top_level_proc_rewrite = rewrite_top_level_proc_calls(
        &mut program,
        &runtime_def_names,
        options,
        &proc_defs_by_name,
        &lowering_shapes,
        &proc_api,
        &call_types.const_symbols,
        errors,
    );
    let entry_exports = entry
        .map(|entry| entry.finish(&mut program, &mut prepared_delegates.top_level))
        .unwrap_or_default();
    lower_top_level_child_whens(
        &mut program,
        &top_level_proc_rewrite,
        &mut proc_defs_by_name,
        &proc_api,
        options,
        &mut runtime_def_names,
        errors,
    );
    let proc_instance_oversample_factors = top_level_proc_rewrite
        .global_proc_instance_oversample_factors
        .clone();
    let (
        generated_structs,
        mut generated_defs,
        mut def_sample_oversample_factors,
        mut proc_step_oversample_meta,
    ) = generate_lowered_proc_blocks(
        &proc_order,
        &proc_defs_by_name,
        &lowering_shapes,
        &struct_defs_by_name,
        &proc_api,
        options,
        &call_types.const_symbols,
        errors,
    );
    projection_resources::complete_operation_calls(
        &mut generated_defs,
        &lowering_shapes,
        &proc_defs_by_name,
        options,
        errors,
    );
    let materialized_storage_views = proc_storage::materialize_processor_projections(
        &mut generated_defs,
        &lowering_shapes,
        &proc_defs_by_name,
        &struct_defs_by_name,
        &mut def_sample_oversample_factors,
        &mut proc_step_oversample_meta,
    );
    crate::task_lowering::materialize_task_abort_returns(&mut generated_defs);
    let mut processor_views = view_catalog::build_view_catalog(
        &lowering_shapes,
        &proc_defs_by_name,
        &top_level_proc_rewrite,
        &proc_api,
        options,
        &generated_defs,
    );
    // Projection materialization has selected the shared wrapper names.
    generated_inline_hints.extend(generated_defs.iter().filter_map(|block| match block {
        Block::Def(def) => Some((def.name.clone(), InlineHint::Always)),
        _ => None,
    }));
    for operation in processor_views.operations() {
        if matches!(&operation.kind, crate::processor_views::ProcessorOperation::Local(name)
            if authored_proc_locals.get(operation.projection.proc_name())
                .is_some_and(|defs| defs.contains(name)))
        {
            if let Some(hint) = generated_inline_hints.get_mut(&operation.name) {
                *hint = InlineHint::Prefer;
            }
        }
    }
    processor_views.materialized_storage_views = materialized_storage_views;
    resource_recipes::defer_root_resources(&mut processor_views, &program.blocks, options);
    processor_views
        .lexical_resources
        .extend(lowered_tasks.lexical_resources);
    program.blocks.retain(|b| !matches!(b, Block::Proc(_)));
    program
        .blocks
        .extend(proc_specialized_structs.into_iter().map(Block::Struct));
    program.blocks.extend(generated_structs);
    program.blocks.extend(generated_defs);

    let mut pinned_proc_fields = HashMap::new();
    let mut compiler_owned_proc_fields = HashMap::new();
    let mut compiler_scratch_proc_fields = HashMap::new();
    for proc_name in &proc_order {
        let mut pinned_fields = HashSet::new();
        let mut compiler_owned_fields = HashSet::new();
        let mut compiler_scratch_fields = HashSet::new();
        collect_flattened_proc_field_metadata(
            proc_name,
            "",
            &proc_defs_by_name,
            &lowering_shapes,
            &mut HashSet::new(),
            &mut pinned_fields,
            &mut compiler_owned_fields,
            &mut compiler_scratch_fields,
        );
        pinned_proc_fields.insert(proc_name.clone(), pinned_fields);
        compiler_owned_proc_fields.insert(proc_name.clone(), compiler_owned_fields);
        compiler_scratch_proc_fields.insert(proc_name.clone(), compiler_scratch_fields);
    }
    ProcessorDesugarResult {
        program,
        input_smoothing_aliases,
        runtime_def_names,
        generated_inline_hints,
        def_sample_oversample_factors,
        proc_step_oversample_meta,
        proc_instance_oversample_factors,
        proc_api,
        lowering_shapes,
        top_level_proc_rewrite,
        pinned_proc_fields,
        compiler_owned_proc_fields,
        compiler_scratch_proc_fields,
        top_level_delegates: prepared_delegates.top_level,
        authored_instance_roots: entry_exports.authored_instance_roots,
        interface_names: entry_exports.interface_names,
        processor_views,
    }
}

#[cfg(test)]
pub(crate) fn desugar_processors(
    program: Program,
    options: AnalysisOptions,
    const_arrays: &HashMap<String, TypedArrayInfo>,
    const_scalars: &HashMap<String, PrimitiveType>,
    const_scope: &std::rc::Rc<crate::pipeline::ConstScope>,
    errors: &mut Vec<Diagnostic>,
) -> ProcessorDesugarResult {
    let smoothing_templates = crate::input_smoothing::templates(&program);
    desugar_processors_impl(
        program,
        &smoothing_templates,
        options,
        const_arrays,
        const_scalars,
        true,
        Some(const_scope),
        errors,
    )
}

pub(crate) fn desugar_materialized_processors(
    program: Program,
    smoothing_templates: &[ProcessorDef],
    options: AnalysisOptions,
    const_arrays: &HashMap<String, TypedArrayInfo>,
    const_scalars: &HashMap<String, PrimitiveType>,
    const_scope: Option<&std::rc::Rc<crate::pipeline::ConstScope>>,
    errors: &mut Vec<Diagnostic>,
) -> ProcessorDesugarResult {
    desugar_processors_impl(
        program,
        smoothing_templates,
        options,
        const_arrays,
        const_scalars,
        false,
        const_scope,
        errors,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze;
    use onda_frontend::{parse_program, AssignTarget, BinaryOp, Expr, Stmt};

    const WRAPPER_CONST_ZERO_LATENCY_REPRO: &str = r#"
import std/convolution
const MAX_IR = 100000
const FFT_SIZE = 1024

namespace convolution_wav_impulse<N = MAX_IR>:
  proc Engine:
    init:
      conv = std::convolution<FFT_SIZE, N>::ZeroLatencyConvolver<f32>()
    sample:
      out1 = 0.0

init:
  engine = convolution_wav_impulse<MAX_IR>::Engine()

sample:
  out1 = 0.0
"#;

    #[test]
    fn generic_proc_rewrite_specializes_nested_std_convolution_children_through_wrapper_namespace()
    {
        let program =
            parse_program(WRAPPER_CONST_ZERO_LATENCY_REPRO).expect("parse should succeed");
        let inputs = crate::pipeline::preprocess_const_semantics_for_lowering(
            program,
            AnalysisOptions::default(),
        )
        .expect("const preprocessing should succeed");
        let mut program = inputs.program;
        let mut errors = Vec::new();
        rewrite_and_materialize_generic_processors(&mut program, &mut errors);
        assert!(
            errors.is_empty(),
            "generic proc rewrite should not emit errors: {errors:?}"
        );

        let zero_latency = program
            .blocks
            .iter()
            .find_map(|block| match block {
                Block::Proc(proc) if proc.name.contains("::ZeroLatencyConvolver.__gen__f32") => {
                    Some(proc)
                }
                _ => None,
            })
            .expect("specialized ZeroLatencyConvolver proc");

        let init_calls = zero_latency
            .init
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::Assign {
                    target: AssignTarget::Var(name),
                    expr:
                        Expr::UserCall {
                            name: call_name, ..
                        },
                    ..
                } => Some((name.clone(), call_name.clone())),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert!(
            init_calls.iter().any(|(name, call_name)| {
                name == "td" && call_name.contains("::TimeDomainConvolver.__gen__f32")
            }),
            "expected td ctor to be specialized, got {init_calls:?}"
        );
        assert!(
            init_calls.iter().any(|(name, call_name)| {
                name == "final" && call_name.contains("::BlockConvolver.__gen__f32")
            }),
            "expected final-stage ctor to be specialized, got {init_calls:?}"
        );
    }

    #[test]
    fn build_proc_lowering_env_tracks_zero_latency_child_procs_through_wrapper_namespace() {
        let program =
            parse_program(WRAPPER_CONST_ZERO_LATENCY_REPRO).expect("parse should succeed");
        let inputs = crate::pipeline::preprocess_const_semantics_for_lowering(
            program,
            AnalysisOptions::default(),
        )
        .expect("const preprocessing should succeed");
        let mut program = inputs.program;
        let mut errors = Vec::new();
        rewrite_and_materialize_generic_processors(&mut program, &mut errors);
        assert!(
            errors.is_empty(),
            "generic proc rewrite should not emit errors: {errors:?}"
        );
        let env = build_proc_lowering_env(
            &program,
            AnalysisOptions::default(),
            &inputs.arrays,
            &inputs.scalars,
            Some(&inputs.scope),
            &mut errors,
        )
        .expect("proc lowering env should exist");
        assert!(
            errors.is_empty(),
            "proc lowering env should not emit errors: {errors:?}"
        );

        let zero_latency_name = env
            .proc_defs_by_name
            .keys()
            .find(|name| name.contains("::ZeroLatencyConvolver.__gen__f32"))
            .cloned()
            .expect("specialized ZeroLatencyConvolver proc");
        let shape = env
            .lowering_shapes
            .get(&zero_latency_name)
            .expect("lowering shape for specialized ZeroLatencyConvolver");

        assert!(
            shape.state.nested_procs.contains_key("td"),
            "expected td nested proc, got {:?}",
            shape.state.nested_procs.keys().collect::<Vec<_>>()
        );
        assert!(
            shape.state.nested_procs.contains_key("final"),
            "expected final-stage nested proc, got {:?}",
            shape.state.nested_procs.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn desugar_processors_accepts_wrapper_namespace_zero_latency_repro() {
        let program =
            parse_program(WRAPPER_CONST_ZERO_LATENCY_REPRO).expect("parse should succeed");
        let inputs = crate::pipeline::preprocess_const_semantics_for_lowering(
            program,
            AnalysisOptions::default(),
        )
        .expect("const preprocessing should succeed");
        let program = inputs.program;
        let mut errors = Vec::new();
        let _desugared = desugar_processors(
            program,
            AnalysisOptions::default(),
            &inputs.arrays,
            &inputs.scalars,
            &inputs.scope,
            &mut errors,
        );
        assert!(
            errors.is_empty(),
            "processor desugaring should not emit errors: {errors:?}"
        );
    }

    #[test]
    fn desugared_wrapper_namespace_program_has_no_raw_nested_proc_event_calls_left() {
        let program =
            parse_program(WRAPPER_CONST_ZERO_LATENCY_REPRO).expect("parse should succeed");
        let inputs = crate::pipeline::preprocess_const_semantics_for_lowering(
            program,
            AnalysisOptions::default(),
        )
        .expect("const preprocessing should succeed");
        let program = inputs.program;
        let mut errors = Vec::new();
        let desugared = desugar_processors(
            program,
            AnalysisOptions::default(),
            &inputs.arrays,
            &inputs.scalars,
            &inputs.scope,
            &mut errors,
        );
        assert!(
            errors.is_empty(),
            "processor desugaring should not emit errors: {errors:?}"
        );

        let mut offending = Vec::<String>::new();
        for block in desugared.program.blocks {
            match block {
                Block::Def(def) => {
                    for stmt in def.body {
                        collect_offending_proc_event_calls_in_stmt(
                            &stmt,
                            &def.name,
                            &mut offending,
                        );
                    }
                }
                Block::Events(events) => {
                    for event in events.events {
                        for stmt in event.body {
                            collect_offending_proc_event_calls_in_stmt(
                                &stmt,
                                &format!("event:{}", event.name),
                                &mut offending,
                            );
                        }
                    }
                }
                _ => {}
            }
        }

        assert!(
            offending.is_empty(),
            "expected no raw nested proc event calls after desugaring, got {offending:?}"
        );
    }

    #[test]
    fn desugared_nested_proc_array_event_forwarding_has_no_raw_proc_event_calls_left() {
        let src = r#"
proc Voice:
  params:
    amp = 0.0
  outs:
    out1
  events:
    note_on(value: f32):
      amp = value
  sample:
    out1 = amp

proc Bank:
  outs:
    out1
  init:
    voices: Voice[2] = [Voice(), Voice()]
  events:
    note_on(value: f32):
      idx: i32 = 1
      voices[idx].note_on(value)
  sample:
    out1 = voices[1]()

outs:
  out1
events:
  note_on(value: f32):
    bank.note_on(value)
init:
  bank = Bank()
sample:
  out1 = bank()
"#;
        let program = parse_program(src).expect("parse should succeed");
        let inputs = crate::pipeline::preprocess_const_semantics_for_lowering(
            program,
            AnalysisOptions::default(),
        )
        .expect("const preprocessing should succeed");
        let program = inputs.program;
        let mut errors = Vec::new();
        let desugared = desugar_processors(
            program,
            AnalysisOptions::default(),
            &inputs.arrays,
            &inputs.scalars,
            &inputs.scope,
            &mut errors,
        );
        assert!(
            errors.is_empty(),
            "processor desugaring should not emit errors: {errors:?}"
        );

        let mut offending = Vec::<String>::new();
        for block in desugared.program.blocks {
            match block {
                Block::Def(def) => {
                    for stmt in def.body {
                        collect_offending_proc_event_calls_in_stmt(
                            &stmt,
                            &def.name,
                            &mut offending,
                        );
                    }
                }
                Block::Events(events) => {
                    for event in events.events {
                        for stmt in event.body {
                            collect_offending_proc_event_calls_in_stmt(
                                &stmt,
                                &format!("event:{}", event.name),
                                &mut offending,
                            );
                        }
                    }
                }
                _ => {}
            }
        }

        assert!(
            offending.is_empty(),
            "expected no raw nested proc-array event calls after desugaring, got {offending:?}"
        );
    }

    #[test]
    fn desugar_processors_synthesizes_builtin_proc_init_event() {
        let src = r#"
proc Voice:
  params:
    gain: i32 = 1
    mix: f32[2] = [0.25, 0.5]
  outs:
    out1
  sample:
    out1 = f32(gain) + mix[0] + mix[1]

outs:
  out1
init:
  voice = Voice()
  voice.init(3, [1.0, 2.0])
sample:
  out1 = voice()
"#;
        let program = parse_program(src).expect("parse should succeed");
        let inputs = crate::pipeline::preprocess_const_semantics_for_lowering(
            program,
            AnalysisOptions::default(),
        )
        .expect("const preprocessing should succeed");
        let program = inputs.program;
        let mut errors = Vec::new();
        let desugared = desugar_processors(
            program,
            AnalysisOptions::default(),
            &inputs.arrays,
            &inputs.scalars,
            &inputs.scope,
            &mut errors,
        );
        assert!(
            errors.is_empty(),
            "processor desugaring should not emit errors: {errors:?}"
        );

        let init_call_name = desugared
            .program
            .blocks
            .iter()
            .find_map(|block| match block {
                Block::Init(init) => init.body.iter().find_map(|stmt| match stmt {
                    Stmt::Expr {
                        expr: Expr::UserCall { name, .. },
                        ..
                    } if name.ends_with(".__onda_proc_event_init") => Some(name.clone()),
                    _ => None,
                }),
                _ => None,
            })
            .expect("expected lowered top-level builtin init event call");
        assert_eq!(init_call_name, "Voice.__onda_proc_event_init");

        let init_def = desugared
            .program
            .blocks
            .iter()
            .find_map(|block| match block {
                Block::Def(def) if def.name == "Voice.__onda_proc_event_init" => Some(def),
                _ => None,
            })
            .expect("expected generated builtin init event def");

        assert_eq!(init_def.params.len(), 4);
        assert!(matches!(
            init_def.params[1].ty,
            Some(FnParamType::Primitive(PrimitiveType::I32))
        ));
        assert!(matches!(
            &init_def.params[2].ty,
            Some(FnParamType::SizedArray {
                elem: Some(PrimitiveType::F32),
                generic_name: None,
                size,
            }) if matches!(size, Expr::Int { value: 2, .. })
        ));
        assert_eq!(init_def.params[3].name, INIT_FULL_PARAM_NAME);
        assert!(matches!(
            init_def.params[3].ty,
            Some(FnParamType::Primitive(PrimitiveType::Bool))
        ));
        assert!(matches!(
            init_def.params[3].default,
            Some(Expr::Bool { value: false, .. })
        ));
        assert!(init_def.body.iter().any(|stmt| matches!(
            stmt,
            Stmt::Assign {
                target: AssignTarget::Var(name),
                expr: Expr::Var { name: value_name, .. },
                ..
            } if name == "self.gain" && value_name == "gain"
        )));
        assert!(init_def.body.iter().any(|stmt| matches!(
            stmt,
            Stmt::Assign {
                target: AssignTarget::Var(name),
                expr: Expr::Index { base, index, .. },
                ..
            } if name == "self.mix[0]"
                && base == "mix"
                && matches!(index.as_ref(), Expr::Int { value: 0, .. })
        )));
        assert!(init_def.body.iter().any(|stmt| matches!(
            stmt,
            Stmt::Assign {
                target: AssignTarget::Var(name),
                expr: Expr::Index { base, index, .. },
                ..
            } if name == "self.mix[1]"
                && base == "mix"
                && matches!(index.as_ref(), Expr::Int { value: 1, .. })
        )));
        assert!(init_def.body.iter().any(|stmt| matches!(
            stmt,
            Stmt::Expr {
                expr: Expr::UserCall { name, args, .. },
                ..
            } if name == "Voice.__onda_proc_init" && args.len() == 2
        )));
    }

    #[test]
    fn analyze_rejects_builtin_proc_init_array_param_wrong_len() {
        let src = r#"
proc Voice:
  params:
    gains: f32[2] = [1.0, 2.0]
  outs:
    out1
  init:
    stored = gains[0] + gains[1]
  sample:
    out1 = stored

outs:
  out1
events:
  bad():
    voice.init(gains = [9.0])
init:
  voice = Voice()
sample:
  out1 = voice()
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("short proc.init array argument should fail");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("parameter 'gains' expects array length 2, got 1")),
            "expected proc.init array length diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn analyze_rejects_builtin_proc_init_len_one_array_scalar_arg() {
        let src = r#"
proc Voice:
  params:
    gains: f32[1] = [1.0]
  outs:
    out1
  sample:
    out1 = gains[0]

outs:
  out1
events:
  bad():
    voice.init(gains = 9.0)
init:
  voice = Voice()
sample:
  out1 = voice()
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors =
            analyze(program).expect_err("scalar proc.init argument for array param should fail");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("parameter 'gains' expects an array value")),
            "expected proc.init array argument diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn desugar_processors_specializes_builtin_proc_init_event_for_generic_params() {
        let src = r#"
proc Voice<T>:
  params:
    value: T = 0
  outs:
    out1
  sample:
    out1 = f32(value)

outs:
  out1
init:
  voice = Voice<i64>()
  voice.init(42)
sample:
  out1 = voice()
"#;
        let program = parse_program(src).expect("parse should succeed");
        let inputs = crate::pipeline::preprocess_const_semantics_for_lowering(
            program,
            AnalysisOptions::default(),
        )
        .expect("const preprocessing should succeed");
        let program = inputs.program;
        let mut errors = Vec::new();
        let desugared = desugar_processors(
            program,
            AnalysisOptions::default(),
            &inputs.arrays,
            &inputs.scalars,
            &inputs.scope,
            &mut errors,
        );
        assert!(
            errors.is_empty(),
            "processor desugaring should not emit errors: {errors:?}"
        );

        let init_def = desugared
            .program
            .blocks
            .iter()
            .find_map(|block| match block {
                Block::Def(def)
                    if def.name.contains("Voice")
                        && def.name.ends_with(".__onda_proc_event_init") =>
                {
                    Some(def)
                }
                _ => None,
            })
            .expect("expected generated builtin init event def for specialized proc");

        assert!(matches!(
            init_def.params[1].ty,
            Some(FnParamType::Primitive(PrimitiveType::I64))
        ));
    }

    #[test]
    fn analyze_rejects_user_defined_proc_init_event() {
        let src = r#"
proc Voice:
  params:
    gain = 0.0
  outs:
    out1
  events:
    init(value: f32):
      gain = value
  sample:
    out1 = gain

outs:
  out1
init:
  voice = Voice()
sample:
  out1 = voice()
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("builtin init redefinition should fail");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("event name 'init' is reserved for the builtin initializer event")),
            "expected builtin init reservation diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn analyze_reserves_full_for_builtin_proc_init() {
        let src = r#"
proc Voice:
  params:
    full = false
  sample:
    out1 = 0.0
init:
  voice = Voice()
sample:
  out1 = voice()
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("the builtin full option must be reserved");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("parameter name 'full' is reserved for the builtin initializer event")),
            "expected builtin full reservation diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn analyze_allows_all_as_an_ordinary_proc_param() {
        let src = r#"
proc Voice:
  params:
    all = false
  outs:
    out1
  sample:
    out1 = 0.0

outs:
  out1
init:
  voice = Voice(all = true)
  voice.init(all = false, full = true)
sample:
  out1 = voice()
"#;
        let program = parse_program(src).expect("parse should succeed");
        analyze(program).expect("all should be available as an ordinary proc parameter");
    }

    #[test]
    fn graph_block_rejects_top_level_sample_coexistence() {
        let src = "outs { out1 }\nsample { out1 = 0.0 }\ngraph { 0.0 >> out1 }\n";
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("graph + sample should fail");
        let diag = errors
            .iter()
            .find(|diag| {
                diag.message
                    .contains("graph block cannot be declared with sample block")
            })
            .expect("expected graph/sample exclusivity diagnostic");
        assert_eq!((diag.line, diag.column), (3, 1));
    }

    #[test]
    fn graph_block_requires_all_declared_outputs_to_be_driven() {
        let src = r#"
outs 2
graph {
  0.0 >> out1
}
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("missing graph output driver should fail");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("graph must drive declared output 'out2'")),
            "expected missing output diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn analyze_accepts_simple_graph_program() {
        let src = r#"
proc Source:
  outs:
    out1
  sample:
    out1 = 0.25

proc Gain:
  ins:
    in1
  outs:
    out1
  sample:
    out1 = in1

outs:
  out1

init:
  src = Source()
  gain = Gain()

graph:
  src.out1 >> gain.in1
  gain.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("simple graph should analyze");
        assert!(
            typed
                .sample
                .iter()
                .any(|stmt| matches!(stmt, Stmt::Expr { .. })),
            "expected generated processor calls in sample body"
        );
        assert!(
            typed.sample.iter().any(|stmt| matches!(
                stmt,
                Stmt::Assign {
                    target: AssignTarget::Var(name),
                    ..
                } if name == "out1"
            )),
            "expected generated out assignment in sample body"
        );
    }

    #[test]
    fn analyze_lowers_graph_fanout_to_shared_temp() {
        let src = r#"
proc Source:
  outs:
    out1
  sample:
    out1 = 0.25

proc Sum:
  ins:
    a
    b
  outs:
    out1
  sample:
    out1 = a + b

outs:
  out1

init:
  src = Source()
  sum = Sum()

graph:
  src.out1 * 2.0 >> { sum.a, sum.b }
  sum.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("graph fanout should analyze");
        assert!(
            typed.sample.iter().any(|stmt| matches!(
                stmt,
                Stmt::Assign {
                    target: AssignTarget::Var(name),
                    expr: Expr::Binary { op: BinaryOp::Mul, .. },
                    ..
                } if name == "__graph_fanout_0"
            )),
            "expected shared graph fanout temp assignment in lowered sample: {:?}",
            typed.sample
        );
        assert!(
            typed.sample.iter().any(|stmt| matches!(
                stmt,
                Stmt::Expr {
                    expr: Expr::UserCall { name, args, .. },
                    ..
                } if name == "Sum.__onda_proc_step"
                    && args.iter().filter(|arg| matches!(
                        arg.expr,
                        Expr::Var { name: ref tmp, .. } if tmp == "__graph_fanout_0"
                    )).count() == 2
            )),
            "expected lowered proc call to reuse shared graph fanout temp twice: {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_lowers_graph_proc_bundle_source_to_ordered_outputs() {
        let src = r#"
proc Pair:
  outs 2
  sample:
    out1 = 0.25
    out2 = 0.75

outs 2

init:
  pair = Pair()

graph:
  pair >> { out1, out2 }
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("graph proc bundle should analyze");
        assert!(
            typed.sample.iter().any(|stmt| matches!(
                stmt,
                Stmt::Assign {
                    target: AssignTarget::Var(name),
                    expr: Expr::Var { name: src, .. },
                    ..
                } if name == "out1" && src == "pair.out1"
            )),
            "expected out1 to read pair.out1, got {:?}",
            typed.sample
        );
        assert!(
            typed.sample.iter().any(|stmt| matches!(
                stmt,
                Stmt::Assign {
                    target: AssignTarget::Var(name),
                    expr: Expr::Var { name: src, .. },
                    ..
                } if name == "out2" && src == "pair.out2"
            )),
            "expected out2 to read pair.out2, got {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_broadcasts_single_graph_proc_bundle_source() {
        let src = r#"
proc Mono:
  outs:
    out1
  sample:
    out1 = 0.5

outs 2

init:
  mono = Mono()

graph:
  mono >> { out1, out2 }
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("single-output proc bundle should analyze");
        let matching = typed
            .sample
            .iter()
            .filter(|stmt| {
                matches!(
                    stmt,
                    Stmt::Assign {
                        expr: Expr::Var { name: src, .. },
                        ..
                    } if src == "mono.out1"
                )
            })
            .count();
        assert_eq!(
            matching, 2,
            "expected mono.out1 to drive both outputs, got {:?}",
            typed.sample
        );
        assert!(
            typed.sample.iter().all(|stmt| !matches!(
                stmt,
                Stmt::Assign {
                    target: AssignTarget::Var(name),
                    ..
                } if name.starts_with("__graph_fanout_")
            )),
            "single-output proc bundle should not allocate a graph fanout temp: {:?}",
            typed.sample
        );
    }

    #[test]
    fn graph_proc_bundle_rejects_output_arity_mismatch() {
        let src = r#"
proc Pair:
  outs 2
  sample:
    out1 = 0.25
    out2 = 0.75

outs 3

init:
  pair = Pair()

graph:
  pair >> { out1, out2, out3 }
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("bundle arity mismatch should fail");
        assert!(
            errors.iter().any(|diag| diag.message.contains(
                "graph source 'pair' exposes 2 output slot(s), but destination set has 3 endpoint(s)"
            )),
            "expected proc bundle arity diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn graph_block_rejects_cycle_without_delay() {
        let src = r#"
proc Pass:
  ins:
    in1
  outs:
    out1
  sample:
    out1 = in1

outs:
  out1

init:
  a = Pass()
  b = Pass()

graph:
  a.out1 >> b.in1
  b.out1 >> a.in1
  a.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("cycle should fail");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("graph contains a cycle without sample delay")),
            "expected cycle diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn analyze_accepts_graph_proc_array_param_destinations() {
        let src = r#"
proc Voice:
  params:
    gain = 0.0
  outs:
    out1
  sample:
    out1 = gain

outs 2

init:
  voices: Voice[2] = Voice()

graph:
  0.25 >> voices[0].gain
  0.75 >> voices[1].gain
  voices[0].out1 >> out1
  voices[1].out1 >> out2
"#;
        let program = parse_program(src).expect("parse should succeed");
        let lowered = crate::lower_graphs_for_inspection_with_options(
            program.clone(),
            AnalysisOptions::default(),
        )
        .expect("proc-array param graph should lower for inspection");
        let block_pre = lowered
            .blocks
            .iter()
            .find_map(|block| match block {
                Block::Block(exec) => Some(&exec.pre),
                _ => None,
            })
            .expect("lowered top-level block exec");
        assert!(
            block_pre.iter().any(|stmt| matches!(
                stmt,
                Stmt::Assign {
                    target: AssignTarget::IndexedMember { base, field, .. },
                    ..
                } if base == "voices" && field == "gain"
            )),
            "expected graph lowering to preserve indexed processor endpoints in block_pre: {:?}",
            block_pre
        );

        let typed = analyze(program).expect("proc-array param graph should analyze");
        assert!(
            typed.block_pre.iter().any(|stmt| matches!(
                stmt,
                Stmt::Assign {
                    target: AssignTarget::Index { base, index },
                    ..
                } if base == "voices.gain"
                    && matches!(
                        index,
                        Expr::Int { value: 0, .. } | Expr::Int { value: 1, .. }
                    )
            )),
            "expected proc-array param assignments to normalize back to flattened storage in block_pre: {:?}",
            typed.block_pre
        );
        let out_assigns = typed
            .sample
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::Assign {
                    target: AssignTarget::Var(name),
                    ..
                } => Some(name.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(out_assigns.contains(&"out1") && out_assigns.contains(&"out2"));
    }

    #[test]
    fn analyze_accepts_graph_indexed_param_sources() {
        let src = r#"
proc Take:
  ins:
    in1
  outs:
    out1
  sample:
    out1 = in1

params:
  gains: f32[2] = [0.25, 0.75]
outs:
  out1

init:
  take = Take()

graph:
  gains[1] >> take.in1
  take.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("indexed param graph should analyze");
        assert!(
            typed.sample.iter().any(|stmt| matches!(
                stmt,
                Stmt::Expr {
                    expr: Expr::UserCall { name, args, .. },
                    ..
                } if name == "Take.__onda_proc_step"
                    && args.iter().any(|arg| matches!(
                        arg.expr,
                        Expr::Index { ref base, ref index, .. }
                            if base == "gains"
                                && matches!(**index, Expr::Int { value: 1, .. })
                    ))
            )),
            "expected lowered sample call to read gains[1]: {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_accepts_graph_indexed_proc_output_array_sources() {
        let src = r#"
proc Source:
  outs:
    pair: f32[2]
  sample:
    pair[0] = 0.25
    pair[1] = 0.75

proc Take:
  ins:
    in1
  outs:
    out1
  sample:
    out1 = in1

outs:
  out1

init:
  src = Source()
  take = Take()

graph:
  src.pair[1] >> take.in1
  take.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("indexed proc output array graph should analyze");
        assert!(
            typed.sample.iter().any(|stmt| matches!(
                stmt,
                Stmt::Expr {
                    expr: Expr::UserCall { name, args, .. },
                    ..
                } if name == "Take.__onda_proc_step"
                    && args.iter().any(|arg| matches!(
                        arg.expr,
                        Expr::Var { ref name, .. } if name == "src.pair[1]"
                    ))
            )),
            "expected lowered sample call to read flattened proc output slot src.pair[1]: {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_accepts_graph_whole_proc_output_array_sources() {
        let src = r#"
proc Source:
  outs:
    pair: f32[2]
  sample:
    pair[0] = 0.25
    pair[1] = 0.75

outs:
  out_st: f32[2]

init:
  src = Source()

graph:
  src.pair >> out_st
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("whole proc output array graph should analyze");
        assert!(
            typed
                .sample
                .iter()
                .filter(|stmt| matches!(
                    stmt,
                    Stmt::Assign {
                        target: AssignTarget::Index { base, index },
                        expr: Expr::Var { name: src, .. },
                        ..
                    } if base == "out_st"
                        && matches!(
                            index,
                            Expr::Int { value: 0, .. } | Expr::Int { value: 1, .. }
                        )
                        && (src == "src.pair[0]" || src == "src.pair[1]")
                ))
                .count()
                == 2,
            "expected whole proc output array edge to lower to per-slot writes: {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_accepts_graph_indexed_proc_array_output_array_sources() {
        let src = r#"
proc Voice:
  outs:
    pair: f32[2]
  sample:
    pair[0] = 0.25
    pair[1] = 0.75

proc Take:
  ins:
    in1
  outs:
    out1
  sample:
    out1 = in1

outs:
  out1

init:
  voices: Voice[2] = Voice()
  take = Take()

graph:
  voices[0].pair[1] >> take.in1
  take.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("indexed proc-array output array graph should analyze");
        assert!(
            typed.sample.iter().any(|stmt| matches!(
                stmt,
                Stmt::Expr {
                    expr: Expr::UserCall { name, args, .. },
                    ..
                } if name == "Take.__onda_proc_step"
                    && args.iter().any(|arg| matches!(
                        arg.expr,
                        Expr::Index { ref base, ref index, .. }
                            if base == "voices.pair[1]"
                                && matches!(**index, Expr::Int { value: 0, .. })
                    ))
            )),
            "expected lowered sample call to read cached proc-array output slot voices[0].pair[1]: {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_accepts_graph_whole_proc_array_output_array_sources() {
        let src = r#"
proc Voice:
  outs:
    pair: f32[2]
  sample:
    pair[0] = 0.25
    pair[1] = 0.75

outs:
  out_st: f32[2]

init:
  voices: Voice[2] = Voice()

graph:
  voices[0].pair >> out_st
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("whole proc-array output array graph should analyze");
        assert!(
            typed
                .sample
                .iter()
                .filter(|stmt| matches!(
                    stmt,
                    Stmt::Assign {
                        target: AssignTarget::Index { base, index },
                        expr: Expr::Index {
                            base: source_base,
                            index: source_index,
                            ..
                        },
                        ..
                    } if base == "out_st"
                        && matches!(
                            index,
                            Expr::Int { value: 0, .. } | Expr::Int { value: 1, .. }
                        )
                        && (source_base == "voices.pair[0]" || source_base == "voices.pair[1]")
                        && matches!(**source_index, Expr::Int { value: 0, .. })
                ))
                .count()
                == 2,
            "expected whole proc-array output array edge to lower to per-slot writes: {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_accepts_graph_array_param_destinations() {
        let src = r#"
proc Voice:
  params:
    pair: f32[2] = [0.0, 0.0]
  outs:
    out1
  sample:
    out1 = pair[0] + pair[1]

params:
  gains: f32[2] = [0.25, 0.75]
outs:
  out1

init:
  voice = Voice()

graph:
  gains >> voice.pair
  voice.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("array param destination graph should analyze");
        assert!(
            typed
                .block_pre
                .iter()
                .filter(|stmt| matches!(
                    stmt,
                    Stmt::Assign {
                        target: AssignTarget::Var(name),
                        expr: Expr::Index { base, index, .. },
                        ..
                    } if (name == "voice.pair[0]" || name == "voice.pair[1]")
                        && base == "gains"
                        && matches!(
                            &**index,
                            Expr::Int { value: 0, .. } | Expr::Int { value: 1, .. }
                        )
                ))
                .count()
                == 2,
            "expected array param graph edge to lower to per-slot param writes: {:?}",
            typed.block_pre
        );
    }

    #[test]
    fn analyze_accepts_graph_array_input_to_array_output_edges() {
        let src = r#"
ins:
  in_st: f32[2]
outs:
  out_st: f32[2]

graph:
  in_st >> out_st
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("array input/output graph should analyze");
        assert!(
            typed
                .sample
                .iter()
                .filter(|stmt| matches!(
                    stmt,
                    Stmt::Assign {
                        target: AssignTarget::Index { base, index },
                        expr: Expr::Index { base: src, .. },
                        ..
                    } if base == "out_st"
                        && src == "in_st"
                        && matches!(
                            index,
                            Expr::Int { value: 0, .. } | Expr::Int { value: 1, .. }
                        )
                ))
                .count()
                == 2,
            "expected lowered per-slot sample assignments from in_st to out_st: {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_accepts_graph_array_binary_expressions() {
        let src = r#"
ins:
  a: f32[2]
  b: f32[2]
outs:
  out_st: f32[2]

graph:
  a * 0.5 + b * 0.25 >> out_st
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("array binary graph should analyze");
        assert!(
            typed
                .sample
                .iter()
                .filter(|stmt| matches!(
                    stmt,
                    Stmt::Assign {
                        target: AssignTarget::Index { base, index },
                        expr: Expr::Binary { op: BinaryOp::Add, .. },
                        ..
                    } if base == "out_st"
                        && matches!(
                            index,
                            Expr::Int { value: 0, .. } | Expr::Int { value: 1, .. }
                        )
                ))
                .count()
                == 2,
            "expected lowered per-slot binary assignments for out_st: {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_accepts_graph_slice_sources() {
        let src = r#"
ins:
  in_bus: f32[4]
outs:
  out_st: f32[2]

graph:
  in_bus[1:3] >> out_st
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("graph slice source should analyze");
        assert!(
            typed
                .sample
                .iter()
                .filter(|stmt| matches!(
                    stmt,
                    Stmt::Assign {
                        target: AssignTarget::Index { base, index },
                        expr: Expr::Index {
                            base: src_base,
                            index: src_index,
                            ..
                        },
                        ..
                    } if base == "out_st"
                        && src_base == "in_bus"
                        && matches!(
                            (&index, &**src_index),
                            (
                                Expr::Int { value: 0, .. },
                                Expr::Int { value: 1, .. }
                            ) | (
                                Expr::Int { value: 1, .. },
                                Expr::Int { value: 2, .. }
                            )
                        )
                ))
                .count()
                == 2,
            "expected graph slice source to lower to shifted per-slot writes: {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_accepts_graph_array_literal_sources() {
        let src = r#"
ins:
  in1
  in2
outs:
  out_st: f32[2]

graph:
  [in1, in2] >> out_st
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("graph array literal source should analyze");
        assert!(
            typed
                .sample
                .iter()
                .filter(|stmt| matches!(
                    stmt,
                    Stmt::Assign {
                        target: AssignTarget::Index { base, index },
                        expr: Expr::Var { name: src, .. },
                        ..
                    } if base == "out_st"
                        && ((matches!(index, Expr::Int { value: 0, .. }) && src == "in1")
                            || (matches!(index, Expr::Int { value: 1, .. }) && src == "in2"))
                ))
                .count()
                == 2,
            "expected graph array literal source to lower to per-slot writes: {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_accepts_graph_array_delayed_edges() {
        let src = r#"
ins:
  in_st: f32[2]
outs:
  out_st: f32[2]

graph:
  in_st >>[1] out_st
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("array delayed graph edge should analyze");
        assert!(
            typed.init.iter().any(|stmt| matches!(
                stmt,
                Stmt::Assign {
                    target: AssignTarget::Var(name),
                    expr: Expr::ArrayCtor { spec, .. },
                    ..
                } if name == "__graph_delay_0_buf"
                    && matches!(
                        (&spec.elem, spec.size.as_ref()),
                        (
                            ArrayElemType::Primitive(PrimitiveType::F32),
                            Expr::Int { value: 2, .. }
                        )
                    )
            )),
            "expected flattened array delay buffer init: {:?}",
            typed.init
        );
        assert!(
            typed
                .sample
                .iter()
                .filter(|stmt| matches!(
                    stmt,
                    Stmt::Assign {
                        target: AssignTarget::Index { base, index },
                        expr: Expr::Index { base: src_base, .. },
                        ..
                    } if base == "out_st"
                        && src_base == "__graph_delay_0_buf"
                        && matches!(
                            index,
                            Expr::Int { value: 0, .. } | Expr::Int { value: 1, .. }
                        )
                ))
                .count()
                == 2,
            "expected per-slot delayed output reads: {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_accepts_graph_delay_expressions_with_consts_and_namespace_generics() {
        let src = r#"
const TAP = 2

namespace DelayCfg<Base = 1>:
  const LEN = Base + TAP

outs:
  out1

graph:
  0.5 >>[DelayCfg<1>::LEN + 1] out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("graph delay expression should analyze");
        assert!(
            typed.init.iter().any(|stmt| matches!(
                stmt,
                Stmt::Assign {
                    target: AssignTarget::Var(name),
                    expr: Expr::ArrayCtor { spec, .. },
                    ..
                } if name == "__graph_delay_0_buf"
                    && matches!(
                        (&spec.elem, spec.size.as_ref()),
                        (
                            ArrayElemType::Primitive(PrimitiveType::F32),
                            Expr::Int { value: 4, .. }
                        )
                    )
            )),
            "expected delay buffer sized from const/namespace expression: {:?}",
            typed.init
        );
    }

    #[test]
    fn graph_block_rejects_nonconstant_slice_bounds() {
        let src = r#"
params:
  start = 1.0
ins:
  in_bus: f32[4]
outs:
  out_st: f32[2]

graph:
  in_bus[start:3] >> out_st
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("dynamic graph slice bounds should fail");
        assert!(
            errors
                .iter()
                .any(|diag| diag.message.contains("graph slice 'in_bus' slice start")),
            "expected static graph slice bound diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn analyze_accepts_graph_receiver_syntax() {
        let src = r#"
proc Gain:
  ins:
    in1
  outs:
    out1
  sample:
    out1 = in1

outs:
  out1

init:
  g = Gain()

graph:
  g.in1 << 0.25
  out1 << g.out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("receiver graph should analyze");
        assert!(
            typed.sample.iter().any(|stmt| matches!(
                stmt,
                Stmt::Expr {
                    expr: Expr::UserCall { name, args, .. },
                    ..
                } if name == "Gain.__onda_proc_step"
                    && args.len() == 2
                    && matches!(args[0].expr, Expr::Var { name: ref node, .. } if node == "g")
                    && args.iter().any(|arg| matches!(
                        arg.expr,
                        Expr::Number { value: v, .. } if (v - 0.25).abs() <= f64::EPSILON
                    ))
            )),
            "expected lowered proc step driven by receiver edge: {:?}",
            typed.sample
        );
        assert!(
            typed.sample.iter().any(|stmt| matches!(
                stmt,
                Stmt::Assign {
                    target: AssignTarget::Var(name),
                    expr: Expr::Var { name: src, .. },
                    ..
                } if name == "out1" && src == "g.out1"
            )),
            "expected lowered output assignment driven by receiver edge: {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_accepts_graph_positive_delay_cycles() {
        let src = r#"
proc Pass:
  ins:
    in1
  outs:
    out1
  sample:
    out1 = in1

outs:
  out1

init:
  a = Pass()
  b = Pass()

graph:
  a.out1 >> b.in1
  b.out1 >>[1] a.in1
  a.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("positive-delay cycle graph should analyze");
        assert!(
            typed.init.iter().any(|stmt| matches!(
                stmt,
                Stmt::Assign {
                    target: AssignTarget::Var(name),
                    ..
                } if name == "__graph_delay_0_buf"
            )),
            "expected delay state init for positive-delay cycle: {:?}",
            typed.init
        );
        assert!(
            typed
                .sample
                .iter()
                .filter(|stmt| matches!(
                    stmt,
                    Stmt::Expr {
                        expr: Expr::UserCall { name, .. },
                        ..
                    } if name == "Pass.__onda_proc_step"
                ))
                .count()
                == 2,
            "expected both proc nodes to be stepped: {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_accepts_proc_local_graph_programs() {
        let src = r#"
proc Swap:
  ins:
    in1
    in2
  outs:
    out1
    out2
  graph:
    in2 >> out1
    in1 >> out2

ins:
  in1
  in2
outs:
  out1
  out2

init:
  swap = Swap()

graph:
  in1 >> swap.in1
  in2 >> swap.in2
  swap.out1 >> out1
  swap.out2 >> out2
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("proc-local graph program should analyze");
        assert!(
            typed.sample.iter().any(|stmt| matches!(
                stmt,
                Stmt::Expr {
                    expr: Expr::UserCall { name, .. },
                    ..
                } if name == "Swap.__onda_proc_step"
            )),
            "expected proc-local graph proc to lower to a proc step call: {:?}",
            typed.sample
        );
        assert!(
            typed
                .sample
                .iter()
                .filter(|stmt| matches!(
                    stmt,
                    Stmt::Assign {
                        target: AssignTarget::Var(base),
                        expr: Expr::Var { name: src, .. },
                        ..
                    } if (base == "out1" && src == "swap.out1")
                        || (base == "out2" && src == "swap.out2")
                ))
                .count()
                == 2,
            "expected proc-local graph outputs to lower to scalar output writes: {:?}",
            typed.sample
        );
    }

    #[test]
    fn lower_graphs_accepts_proc_local_delay_expressions_from_namespace_generics() {
        let src = r#"
namespace DelayCfg<Tap = 2>:
  proc DelayProc:
    ins:
      in1
    outs:
      out1
    graph:
      in1 >>[Tap + 1] out1

outs:
  out1

init:
  p = DelayCfg<2>::DelayProc()

sample:
  out1 = p(0.5)
"#;
        let program = parse_program(src).expect("parse should succeed");
        let lowered =
            crate::lower_graphs_for_inspection_with_options(program, AnalysisOptions::default())
                .expect("proc-local namespaced graph delay should lower");
        let proc = lowered
            .blocks
            .iter()
            .find_map(|block| match block {
                Block::Proc(proc)
                    if proc.name.starts_with("DelayCfg__nsinst")
                        && proc.name.ends_with("::DelayProc") =>
                {
                    Some(proc)
                }
                _ => None,
            })
            .expect("instantiated proc block");

        assert!(
            proc.graph.is_none(),
            "proc graph should be lowered away: {proc:?}"
        );
        assert!(
            proc.init.body.iter().any(|stmt| matches!(
                stmt,
                Stmt::Assign {
                    target: AssignTarget::Var(name),
                    expr: Expr::ArrayCtor { spec, .. },
                    ..
                } if name == "__graph_delay_0_buf"
                    && matches!(
                        (&spec.elem, spec.size.as_ref()),
                        (
                            ArrayElemType::Primitive(PrimitiveType::F32),
                            Expr::Int { value: 3, .. }
                        )
                    )
            )),
            "expected proc-local delay buffer sized from namespace generic expression: {:?}",
            proc.init.body
        );
    }

    #[test]
    fn lower_graphs_for_inspection_materializes_generic_std_processors() {
        let src = r#"
import std/osc

outs 1

init:
  osc = std::osc::Sine()

graph:
  440.0 >> osc.freq
  osc.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let lowered =
            crate::lower_graphs_for_inspection_with_options(program, AnalysisOptions::default())
                .expect("std generic processor graph should lower for inspection");

        assert!(
            lowered
                .blocks
                .iter()
                .all(|block| !matches!(block, Block::Graph(_))),
            "expected graph lowering to remove the top-level graph block"
        );
    }

    #[test]
    fn analyze_accepts_graph_scalar_broadcast_to_array_outputs() {
        let src = r#"
outs:
  out_st: f32[2]

graph:
  0.5 >> out_st
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("scalar to array graph edge should analyze");
        assert!(
            typed
                .sample
                .iter()
                .filter(|stmt| matches!(
                    stmt,
                    Stmt::Assign {
                        target: AssignTarget::Index { base, index },
                        expr: Expr::Number { value: v, .. },
                        ..
                    } if base == "out_st"
                        && matches!(
                            index,
                            Expr::Int { value: 0, .. } | Expr::Int { value: 1, .. }
                        )
                        && (*v - 0.5).abs() <= f64::EPSILON
                ))
                .count()
                == 2,
            "expected scalar broadcast to lower to per-slot writes: {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_accepts_graph_scalar_broadcast_to_proc_array_inputs() {
        let src = r#"
proc Sum2:
  ins:
    in_st: f32[2]
  outs:
    out1
  sample:
    out1 = in_st[0] + in_st[1]

outs:
  out1

init:
  sum = Sum2()

graph:
  0.5 >> sum.in_st
  sum.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("scalar broadcast to proc input array should analyze");
        assert!(
            typed.sample.iter().any(|stmt| matches!(
                stmt,
                Stmt::Expr {
                    expr: Expr::UserCall { name, args, .. },
                    ..
                } if name == "Sum2.__onda_proc_step"
                    && args
                        .iter()
                        .filter(|arg| matches!(
                            arg.expr,
                            Expr::Number { value: v, .. } if (v - 0.5).abs() <= f64::EPSILON
                        ))
                        .count()
                        == 2
            )),
            "expected scalar broadcast to expand into per-slot proc input args: {:?}",
            typed.sample
        );
    }

    #[test]
    fn analyze_accepts_graph_scalar_broadcast_to_proc_array_params() {
        let src = r#"
proc Sum2:
  params:
    gains: f32[2] = [0.0, 0.0]
  outs:
    out1
  sample:
    out1 = gains[0] + gains[1]

outs:
  out1

init:
  sum = Sum2()

graph:
  0.5 >> sum.gains
  sum.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("scalar broadcast to proc param array should analyze");
        assert!(
            typed
                .block_pre
                .iter()
                .filter(|stmt| matches!(
                    stmt,
                    Stmt::Assign {
                        target: AssignTarget::Var(name),
                        expr: Expr::Number { value: v, .. },
                        ..
                    } if (name == "sum.gains[0]" || name == "sum.gains[1]")
                        && (*v - 0.5).abs() <= f64::EPSILON
                ))
                .count()
                == 2,
            "expected scalar broadcast to lower to per-slot param writes: {:?}",
            typed.block_pre
        );
    }

    #[test]
    fn analyze_accepts_graph_negative_slice_sources() {
        let src = r#"
ins:
  in_bus: f32[4]
outs:
  out_st: f32[2]

graph:
  in_bus[:-2] >> out_st
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("negative slice graph should analyze");
        assert!(
            typed
                .sample
                .iter()
                .filter(|stmt| matches!(
                    stmt,
                    Stmt::Assign {
                        target: AssignTarget::Index { base, index },
                        expr: Expr::Index {
                            base: src_base,
                            index: src_index,
                            ..
                        },
                        ..
                    } if base == "out_st"
                        && matches!(
                            (&index, &**src_index),
                            (
                                Expr::Int { value: 0, .. },
                                Expr::Int { value: 0, .. }
                            ) | (
                                Expr::Int { value: 1, .. },
                                Expr::Int { value: 1, .. }
                            )
                        )
                        && src_base == "in_bus"
                ))
                .count()
                == 2,
            "expected negative graph slice source to lower to shifted per-slot writes: {:?}",
            typed.sample
        );
    }

    #[test]
    fn graph_block_rejects_array_length_mismatch_edges() {
        let src = r#"
params:
  a: f32[2] = [0.25, 0.75]
outs:
  out_st: f32[3]

graph:
  a >> out_st
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("array length mismatch graph edge should fail");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("shape mismatch: cannot assign F32[2] to F32[3]")),
            "expected array length mismatch diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn graph_block_rejects_block_rate_indexed_input_sources() {
        let src = r#"
proc Gain:
  params:
    gain = 0.0
  outs:
    out1
  sample:
    out1 = gain

ins:
  in_st: f32[2]
outs:
  out1

init:
  g = Gain()

graph:
  @block in_st[0] >> g.gain
  g.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("indexed @block input source should fail");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("graph @block edge cannot read sample-rate input 'in_st'")),
            "expected indexed input block-rate diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn graph_block_rejects_duplicate_drivers() {
        let src = r#"
outs:
  out1

graph:
  0.0 >> out1
  1.0 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("duplicate graph driver should fail");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("graph destination 'out1' has more than one driver")),
            "expected duplicate-driver diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn graph_block_rejects_fanout_with_mixed_implicit_rates() {
        let src = r#"
proc Gain:
  params:
    gain = 0.0
  outs:
    out1
  sample:
    out1 = gain

outs:
  out1

init:
  g = Gain()

graph:
  0.5 >> { g.gain, out1 }
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("mixed implicit-rate fanout should fail");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("graph fanout edge destinations require an explicit rate when their default rates differ")),
            "expected mixed implicit-rate fanout diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn graph_block_rejects_proc_output_destinations() {
        let src = r#"
proc Gain:
  outs:
    out1
  sample:
    out1 = 0.0

outs:
  out1

init:
  g = Gain()

graph:
  0.0 >> g.out1
  g.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("proc output destination should fail");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("graph destination 'g.out1' cannot target processor outputs")),
            "expected proc-output destination diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn graph_block_rejects_top_level_output_sources() {
        let src = r#"
outs:
  out1

graph:
  out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("top-level output source should fail");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("graph source cannot read output 'out1'")),
            "expected top-level output source diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn graph_block_rejects_unknown_source_nodes() {
        let src = r#"
proc Gain:
  ins:
    in1
  outs:
    out1
  sample:
    out1 = in1

outs:
  out1

init:
  g = Gain()

graph:
  ghost.out1 >> g.in1
  g.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("unknown graph node should fail");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("graph source references unknown node 'ghost'")),
            "expected unknown-node diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn graph_block_rejects_unknown_destination_endpoints() {
        let src = r#"
proc Gain:
  outs:
    out1
  sample:
    out1 = 0.0

outs:
  out1

init:
  g = Gain()

graph:
  0.0 >> g.not_real
  g.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("unknown graph endpoint should fail");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("graph destination 'g.not_real' references an unknown endpoint")),
            "expected unknown-endpoint diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn graph_block_rejects_inferred_block_param_edges_from_sample_sources() {
        let src = r#"
proc Mod:
  outs:
    out1
  sample:
    out1 = 0.5

proc Gain:
  params:
    gain = 0.0
  outs:
    out1
  sample:
    out1 = gain

outs:
  out1

init:
  mod = Mod()
  g = Gain()

graph:
  mod.out1 >> g.gain
  g.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("inferred @block param edge should fail");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("graph @block edge cannot read sample-rate processor output 'mod.out1'")),
            "expected inferred-@block sample-source diagnostic, got {errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|diag| diag.message.contains("add @sample to this param edge")),
            "expected inferred-@block @sample hint, got {errors:?}"
        );
    }

    #[test]
    fn analyze_accepts_graph_sample_override_for_param_destinations() {
        let src = r#"
proc Gain:
  params:
    gain = 0.0
  outs:
    out1
  sample:
    out1 = gain

ins:
  in1
outs:
  out1

init:
  g = Gain()

graph:
  @sample in1 >> g.gain
  g.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let typed = analyze(program).expect("@sample param override graph should analyze");
        assert!(
            typed.sample.iter().any(|stmt| matches!(
                stmt,
                Stmt::Assign {
                    target: AssignTarget::Var(name),
                    expr: Expr::Var { name: src, .. },
                    ..
                } if name == "g.gain" && src == "in1"
            )),
            "expected lowered sample assignment to drive g.gain from in1: {:?}",
            typed.sample
        );
        assert!(
            typed.sample.iter().any(|stmt| matches!(
                stmt,
                Stmt::Expr {
                    expr: Expr::UserCall { name, .. },
                    ..
                } if name == "Gain.__onda_proc_step"
            )),
            "expected lowered sample proc step for g: {:?}",
            typed.sample
        );
    }

    #[test]
    fn graph_block_rejects_explicit_zero_delay_cycles() {
        let src = r#"
proc Pass:
  ins:
    in1
  outs:
    out1
  sample:
    out1 = in1

outs:
  out1

init:
  a = Pass()
  b = Pass()

graph:
  a.out1 >>[0] b.in1
  b.out1 >> a.in1
  a.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("zero-delay cycle should fail");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("graph contains a cycle without sample delay")),
            "expected zero-delay cycle diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn proc_graph_block_rejects_sample_coexistence() {
        let src = r#"
proc Test:
  outs:
    out1
  sample:
    out1 = 0.0
  graph:
    0.0 >> out1
"#;
        let errors = parse_program(src).expect_err("proc graph + sample should fail at parse");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("proc graph block cannot be declared with sample or block")),
            "expected proc graph/sample exclusivity diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn proc_graph_block_rejects_block_coexistence() {
        let src = r#"
proc Test:
  outs:
    out1
  block:
    sample:
      out1 = 0.0
  graph:
    0.0 >> out1
"#;
        let errors = parse_program(src).expect_err("proc graph + block should fail at parse");
        assert!(
            errors.iter().any(|diag| diag
                .message
                .contains("proc graph block cannot be declared with sample or block")),
            "expected proc graph/block exclusivity diagnostic, got {errors:?}"
        );
    }

    #[test]
    fn graph_cycle_diagnostic_reports_cycle_path() {
        let src = r#"
proc Pass:
  ins:
    in1
  outs:
    out1
  sample:
    out1 = in1

outs:
  out1

init:
  a = Pass()
  b = Pass()
  c = Pass()

graph:
  a.out1 >> b.in1
  b.out1 >> c.in1
  c.out1 >> a.in1
  a.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("cycle should fail");
        assert!(
            errors
                .iter()
                .any(|diag| diag.message.contains("a -> b -> c -> a")),
            "expected explicit cycle path, got {errors:?}"
        );
    }

    #[test]
    fn graph_type_mismatch_reports_graph_edge_location() {
        let src = r#"
proc Pass:
  ins:
    in1
  outs:
    out1
  sample:
    out1 = in1

params:
  wide: f64 = 0.5

outs:
  out1

init:
  p = Pass()

graph:
  wide >> p.in1
  p.out1 >> out1
"#;
        let program = parse_program(src).expect("parse should succeed");
        let errors = analyze(program).expect_err("graph type mismatch should fail");
        let diag = errors
            .iter()
            .find(|diag| {
                diag.message
                    .contains("graph edge source for destination 'p.in1' type mismatch")
            })
            .expect("expected graph type mismatch diagnostic");
        assert_eq!(diag.line, 20, "expected graph-edge line, got {diag:?}");
        assert_eq!(diag.column, 3, "expected graph-edge column, got {diag:?}");
    }

    fn collect_offending_proc_event_calls_in_stmt(
        stmt: &Stmt,
        owner: &str,
        offending: &mut Vec<String>,
    ) {
        match stmt {
            Stmt::Expr {
                expr: Expr::UserCall { name, .. },
                ..
            } if name == "td.set_impulse_window"
                || name == "tail.set_impulse_window"
                || name == "td.reset"
                || name == "tail.reset" =>
            {
                offending.push(format!("{owner}:{name}"));
            }
            Stmt::Assign { expr, .. } | Stmt::Return { expr, .. } => {
                collect_offending_proc_event_calls_in_expr(expr, owner, offending);
            }
            Stmt::Expr { expr, .. } => {
                collect_offending_proc_event_calls_in_expr(expr, owner, offending)
            }
            Stmt::Print { values, .. } => {
                for expr in values {
                    collect_offending_proc_event_calls_in_expr(expr, owner, offending);
                }
            }
            Stmt::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                collect_offending_proc_event_calls_in_expr(cond, owner, offending);
                for stmt in then_branch {
                    collect_offending_proc_event_calls_in_stmt(stmt, owner, offending);
                }
                for stmt in else_branch {
                    collect_offending_proc_event_calls_in_stmt(stmt, owner, offending);
                }
            }
            Stmt::For {
                start,
                end,
                step,
                body,
                ..
            } => {
                collect_offending_proc_event_calls_in_expr(start, owner, offending);
                collect_offending_proc_event_calls_in_expr(end, owner, offending);
                if let Some(step) = step {
                    collect_offending_proc_event_calls_in_expr(step, owner, offending);
                }
                for stmt in body {
                    collect_offending_proc_event_calls_in_stmt(stmt, owner, offending);
                }
            }
            Stmt::While { cond, body, .. } => {
                collect_offending_proc_event_calls_in_expr(cond, owner, offending);
                for stmt in body {
                    collect_offending_proc_event_calls_in_stmt(stmt, owner, offending);
                }
            }
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
        }
    }

    fn collect_offending_proc_event_calls_in_expr(
        expr: &Expr,
        owner: &str,
        offending: &mut Vec<String>,
    ) {
        match expr {
            Expr::UserCall { name, args, .. } => {
                if name == "td.set_impulse_window"
                    || name == "tail.set_impulse_window"
                    || name == "td.reset"
                    || name == "tail.reset"
                {
                    offending.push(format!("{owner}:{name}"));
                }
                for arg in args {
                    collect_offending_proc_event_calls_in_expr(&arg.expr, owner, offending);
                }
            }
            Expr::Index { index, .. } => {
                collect_offending_proc_event_calls_in_expr(index, owner, offending);
            }
            Expr::ArrayCtor { spec, init, .. } => {
                collect_offending_proc_event_calls_in_expr(&spec.size, owner, offending);
                if let Some(init) = init {
                    for expr in init {
                        collect_offending_proc_event_calls_in_expr(expr, owner, offending);
                    }
                }
            }
            Expr::Compare { lhs, rhs, .. }
            | Expr::Logical { lhs, rhs, .. }
            | Expr::Binary { lhs, rhs, .. } => {
                collect_offending_proc_event_calls_in_expr(lhs, owner, offending);
                collect_offending_proc_event_calls_in_expr(rhs, owner, offending);
            }
            Expr::Call { args, .. } | Expr::ArrayLiteral { values: args, .. } => {
                for expr in args {
                    collect_offending_proc_event_calls_in_expr(expr, owner, offending);
                }
            }
            Expr::Cast { expr, .. }
            | Expr::UnaryNot { expr, .. }
            | Expr::UnaryBitNot { expr, .. } => {
                collect_offending_proc_event_calls_in_expr(expr, owner, offending);
            }
            Expr::Slice {
                selector,
                channel,
                start,
                end,
                ..
            } => {
                for coordinate in [selector, channel, start, end].into_iter().flatten() {
                    collect_offending_proc_event_calls_in_expr(coordinate, owner, offending);
                }
            }
            Expr::Tuple { values, .. } => {
                for v in values {
                    collect_offending_proc_event_calls_in_expr(v, owner, offending);
                }
            }
            Expr::Number { .. } | Expr::Int { .. } | Expr::Bool { .. } | Expr::Var { .. } => {}
        }
    }
}
