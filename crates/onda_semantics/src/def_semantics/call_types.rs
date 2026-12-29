mod resource_recipes;
mod scopes;
pub(crate) use resource_recipes::rewrite_root_resource_recipes;
pub(crate) use scopes::{observe_call_type_bindings, CallTypeRewriter};

use std::collections::{HashMap, HashSet};

use crate::proc_call_support::named_call_var_arg;
use crate::*;

#[derive(Debug, Clone, Default)]
pub(crate) struct CallTypeEnv {
    owner_type_params: HashSet<String>,
    pub(crate) local_processor_lifetimes: bool,
    pub(crate) sample_options: Option<AnalysisOptions>,
    pub(crate) processor_apis: std::rc::Rc<HashMap<String, crate::proc_state_rewrite::ProcApi>>,
    /// Processor layout is declaration metadata, shared by every lexical scope.
    pub(crate) nominal_arrays: std::rc::Rc<HashMap<String, HashMap<String, CallArrayType>>>,
    pub(crate) processor_views:
        std::rc::Rc<std::cell::RefCell<crate::processor_views::ProcessorViewCatalog>>,
    pub(crate) processor_bindings: HashMap<String, crate::processor_views::ProcessorViewShape>,
    /// Lexically introduced processor values use complete-view call lowering.
    /// Global constructors and function parameters have their ordinary ABI plan.
    lexical_processor_bindings: HashSet<String>,
    materialized_storage_views: Option<std::sync::Arc<HashSet<String>>>,
    shadowed_processor_roots: HashSet<String>,
    /// Lexical bindings whose concrete semantic type still depends on a call
    /// site or an unresolved expression. Keeping existence separate from type
    /// prevents a later reassignment from being mistaken for a declaration.
    pub(crate) unresolved_bindings: HashSet<String>,
    pub(crate) scalar_types: HashMap<String, PrimitiveType>,
    pub(crate) const_symbols: crate::decl_symbols::DeclaredSymbolMap,
    pub(crate) struct_instances: HashMap<String, String>,
    pub(crate) array_types: HashMap<String, CallArrayType>,
    pub(crate) buffer_types: HashMap<String, (PrimitiveType, TypedBufferChannels)>,
    pub(crate) buffer_array_lens: HashMap<String, usize>,
    pub(crate) tuple_elem_types: HashMap<String, Vec<PrimitiveType>>,
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub(crate) enum CallArrayElemType {
    Primitive(PrimitiveType),
    /// A source struct or processor type. The later structural-parameter pass
    /// distinguishes the two using its complete set of declarations.
    Nominal(String),
}

impl CallArrayElemType {
    fn merge(self, other: Self) -> Option<Self> {
        match (self, other) {
            (Self::Primitive(lhs), Self::Primitive(rhs)) => {
                merge_inferred_return_types(lhs, rhs).map(Self::Primitive)
            }
            (Self::Nominal(lhs), Self::Nominal(rhs)) if lhs == rhs => Some(Self::Nominal(lhs)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub(crate) struct CallArrayType {
    pub(crate) elem: CallArrayElemType,
    /// `None` is an unsized array view (`T[]` or a slice), not an unknown
    /// fixed length. Fixed array expressions always retain their length.
    pub(crate) len: Option<usize>,
}

/// Whether execution can reach the next statement in the current statement
/// list. `return`, `break`, and `continue` all terminate that local path; loop
/// callers deliberately discard the body's flow because a loop itself may
/// still fall through.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StatementFlow {
    Continues,
    Terminates,
}

impl StatementFlow {
    pub(crate) fn branches(then_flow: Self, else_flow: Self) -> Self {
        if then_flow == Self::Terminates && else_flow == Self::Terminates {
            Self::Terminates
        } else {
            Self::Continues
        }
    }
}

pub(crate) fn statement_list_flow(stmts: &[Stmt]) -> StatementFlow {
    for stmt in stmts {
        let flow = statement_flow(stmt);
        if flow == StatementFlow::Terminates {
            return flow;
        }
    }
    StatementFlow::Continues
}

pub(crate) fn statement_flow(stmt: &Stmt) -> StatementFlow {
    match stmt {
        Stmt::Return { .. } | Stmt::Break { .. } | Stmt::Continue { .. } => {
            StatementFlow::Terminates
        }
        Stmt::If {
            then_branch,
            else_branch,
            ..
        } => StatementFlow::branches(
            statement_list_flow(then_branch),
            statement_list_flow(else_branch),
        ),
        Stmt::Assign { .. }
        | Stmt::Expr { .. }
        | Stmt::Print { .. }
        | Stmt::For { .. }
        | Stmt::While { .. } => StatementFlow::Continues,
    }
}

/// Joins the type environments of an `if` at its continuation point. A
/// terminating branch contributes no constraints there because execution can
/// only arrive through the other branch.
pub(crate) fn join_branch_envs(
    then_env: CallTypeEnv,
    then_flow: StatementFlow,
    else_env: CallTypeEnv,
    else_flow: StatementFlow,
) -> (CallTypeEnv, StatementFlow) {
    join_reachable_scopes(
        then_env,
        then_flow,
        else_env,
        else_flow,
        |then_env, else_env| {
            then_env.intersect_with(&else_env);
        },
    )
}

/// Only paths reaching the continuation contribute bindings to its scope.
pub(crate) fn join_reachable_scopes<T>(
    mut then_env: T,
    then_flow: StatementFlow,
    else_env: T,
    else_flow: StatementFlow,
    merge: impl FnOnce(&mut T, T),
) -> (T, StatementFlow) {
    match (then_flow, else_flow) {
        (StatementFlow::Continues, StatementFlow::Continues) => {
            merge(&mut then_env, else_env);
            (then_env, StatementFlow::Continues)
        }
        (StatementFlow::Continues, StatementFlow::Terminates) => {
            (then_env, StatementFlow::Continues)
        }
        (StatementFlow::Terminates, StatementFlow::Continues) => {
            (else_env, StatementFlow::Continues)
        }
        (StatementFlow::Terminates, StatementFlow::Terminates) => {
            (then_env, StatementFlow::Terminates)
        }
    }
}

impl CallArrayType {
    pub(crate) fn primitive(elem: PrimitiveType, len: Option<usize>) -> Self {
        Self {
            elem: CallArrayElemType::Primitive(elem),
            len,
        }
    }

    pub(crate) fn nominal(name: impl Into<String>, len: Option<usize>) -> Self {
        Self {
            elem: CallArrayElemType::Nominal(name.into()),
            len,
        }
    }

    pub(crate) fn primitive_elem(&self) -> Option<PrimitiveType> {
        match self.elem {
            CallArrayElemType::Primitive(elem) => Some(elem),
            CallArrayElemType::Nominal(_) => None,
        }
    }
}

impl CallTypeEnv {
    pub(crate) fn is_lexical_processor_binding(&self, name: &str) -> bool {
        self.lexical_processor_bindings.contains(name)
    }

    pub(crate) fn is_materialized_storage_view(&self, name: &str) -> bool {
        let root = name.split('.').next().unwrap_or(name);
        self.materialized_storage_views
            .as_ref()
            .is_some_and(|views| views.contains(root))
    }

    pub(crate) fn processor_view_shape(
        &self,
        expression: &Expr,
    ) -> Option<crate::processor_views::ProcessorViewShape> {
        let elements = match expression {
            Expr::ArrayLiteral { values, .. } => Some(values.as_slice()),
            Expr::ArrayCtor {
                init,
                init_is_value: false,
                ..
            } => init.as_deref(),
            _ => None,
        };
        if let Some(elements) = elements {
            let sources = elements
                .iter()
                .map(|value| self.processor_view_shape(value))
                .collect::<Option<Vec<_>>>()?;
            return crate::processor_views::ProcessorViewShape::owned_elements(&sources)
                .map(|shape| shape.with_local_lifecycle(self.local_processor_lifetimes));
        }
        if let Expr::ArrayCtor {
            spec,
            init,
            init_is_value,
            ..
        } = expression
        {
            if let crate::array_semantics::ArrayInitializer::Value(source) =
                crate::array_semantics::ArrayInitializer::new(init.as_deref(), *init_is_value)
            {
                let shape = self.processor_view_shape(source)?;
                return Some(
                    shape
                        .owned_array(const_positive_usize_for_call_type(&spec.size)?)
                        .with_local_lifecycle(self.local_processor_lifetimes),
                );
            }
            return None;
        }
        if let Expr::Slice {
            base,
            selector: None,
            channel: None,
            ..
        } = expression
        {
            return self
                .processor_view_shape(&Expr::var(base))
                .map(|shape| shape.sliced());
        }
        if let Some(indexed) = crate::indexed_read_source(expression) {
            return self
                .processor_view_shape(&Expr::var(indexed.base))
                .map(|shape| shape.selected());
        }
        let Expr::Var { name, .. } = expression else {
            return None;
        };
        if let Some(shape) = self.processor_bindings.get(name) {
            return Some(shape.clone());
        }
        // Concrete lexical values and resources shadow implicit owner fields.
        // Nominal aggregate roots can still carry declared child projections.
        let root = name.split('.').next().unwrap_or(name);
        if !self.struct_instances.contains_key(root)
            && (self.scalar_types.contains_key(root)
                || self.buffer_types.contains_key(root)
                || self.tuple_elem_types.contains_key(root)
                || self
                    .array_types
                    .get(root)
                    .is_some_and(|array| array.primitive_elem().is_some()))
        {
            return None;
        }
        let catalog = self.processor_views.borrow();
        let global_visible = !self.shadowed_processor_roots.contains(name)
            && !name
                .match_indices('.')
                .any(|(index, _)| self.shadowed_processor_roots.contains(&name[..index]));
        if let Some(source) = catalog.roots.get(name).filter(|_| global_visible) {
            return Some(source.shape.clone());
        }
        let (owner, field) = name.rsplit_once('.').unwrap_or(("self", name));
        let owner_shape = (owner != name)
            .then(|| self.processor_view_shape(&Expr::var(owner)))
            .flatten();
        let owner_struct = self.struct_instances.get(owner).cloned().or_else(|| {
            owner_shape
                .as_ref()
                .filter(|shape| !shape.is_array())
                .map(|shape| shape.proc_name.clone())
        });
        if let Some(owner_struct) =
            owner_struct.filter(|owner_type| catalog.declaration(owner_type, field).is_some())
        {
            let outer = owner_shape.map(|shape| {
                let captures = shape
                    .environments
                    .iter()
                    .map(|_| crate::processor_views::ProcessorEnvironmentCapture {
                        state_root: Some(Expr::var(owner)),
                        owner: None,
                        coordinates: Vec::new(),
                        resources: Vec::new(),
                        outer: None,
                    })
                    .collect();
                crate::processor_views::ProcessorViewSource { shape, captures }
            });
            if let Some(source) =
                catalog.member_source(&owner_struct, field, &Expr::var(owner), outer.as_ref())
            {
                return Some(source.shape);
            }
        }
        if let Some(proc_name) = self.struct_instances.get(name) {
            if self.processor_apis.contains_key(proc_name) {
                return Some(crate::processor_views::ProcessorViewShape::plain(
                    proc_name.clone(),
                    None,
                ));
            }
        }
        if let Some(CallArrayType {
            elem: CallArrayElemType::Nominal(proc_name),
            len: Some(len),
        }) = self.array_types.get(name)
        {
            if self.processor_apis.contains_key(proc_name) {
                use crate::processor_views::*;
                return Some(ProcessorViewShape {
                    proc_name: proc_name.clone(),
                    extent: ProcessorViewExtent::Array(*len),
                    environments: vec![ProcessorEnvironmentShape {
                        resource_sources: Vec::new(),
                        state: Some(ProcessorStateShape {
                            local_lifecycle: false,
                            storage: ProcessorStorageShape {
                                proc_name: proc_name.clone(),
                                len: Some(*len),
                            },
                            projection: ProcessorProjection {
                                owner: proc_name.clone(),
                                edges: Vec::new(),
                            },
                        }),
                        owner_storage: None,
                        owner: None,
                        resources: Vec::new(),
                        outer: None,
                    }],
                });
            }
        }
        None
    }

    pub(crate) fn bind_processor_function_params(&mut self, function: &str) {
        let catalog = self.processor_views.borrow();
        self.materialized_storage_views = catalog
            .materialized_storage_views
            .get(crate::compile_context::lowered_function_origin(function))
            .cloned();
        let origin = crate::compile_context::source_function_name(function);
        if let Some(params) = catalog.function_params.get(origin) {
            self.processor_bindings.extend(params.clone());
        }
        if !self.processor_bindings.contains_key("self") {
            if let Some(proc_name) = self.struct_instances.get("self").cloned() {
                if let (Some(api), Some(parameters)) = (
                    self.processor_apis.get(&proc_name),
                    catalog.lexical_owner_resources(function, &proc_name),
                ) {
                    if parameters
                        .iter()
                        .all(|parameter| self.buffer_types.contains_key(*parameter))
                    {
                        use crate::processor_views::*;
                        self.processor_bindings.insert(
                            "self".to_owned(),
                            ProcessorViewShape {
                                proc_name: proc_name.clone(),
                                extent: ProcessorViewExtent::Scalar,
                                environments: vec![ProcessorEnvironmentShape {
                                    resource_sources: Vec::new(),
                                    state: Some(ProcessorStateShape {
                                        local_lifecycle: false,
                                        storage: ProcessorStorageShape {
                                            proc_name: proc_name.clone(),
                                            len: None,
                                        },
                                        projection: ProcessorProjection {
                                            owner: proc_name,
                                            edges: Vec::new(),
                                        },
                                    }),
                                    owner_storage: None,
                                    owner: None,
                                    resources: api
                                        .buffers
                                        .iter()
                                        .map(|buffer| ProcessorResourceShape {
                                            elem_ty: buffer.elem_ty,
                                            channels: buffer.channels.clone(),
                                            len: buffer.is_array.then_some(buffer.array_len),
                                            mapped: false,
                                            mapped_len: None,
                                            alternatives: None,
                                            binding: None,
                                        })
                                        .collect(),
                                    outer: None,
                                }],
                            },
                        );
                    }
                }
            }
        }
    }

    pub(crate) fn join_processor_bindings_from(&mut self, other: &Self) {
        for (name, shape) in &mut self.processor_bindings {
            if let Some(joined) = other
                .processor_bindings
                .get(name)
                .and_then(|other| shape.join(other))
            {
                *shape = joined;
            }
        }
        self.lexical_processor_bindings.extend(
            other
                .lexical_processor_bindings
                .iter()
                .filter(|name| self.processor_bindings.contains_key(*name))
                .cloned(),
        );
    }

    pub(crate) fn fixed_array_length_call(&self, expr: &Expr) -> Option<i32> {
        let Expr::UserCall {
            name,
            type_args,
            args,
            ..
        } = expr
        else {
            return None;
        };
        if !args.is_empty() || !type_args.is_empty() {
            return None;
        }
        let base = name.strip_suffix(".len")?;
        let len = self.array_types.get(base)?.len?;
        i32::try_from(len).ok()
    }

    pub(crate) fn bind_constants(
        &mut self,
        scalars: &HashMap<String, PrimitiveType>,
        arrays: &HashMap<String, TypedArrayInfo>,
        scope: Option<&std::rc::Rc<crate::pipeline::ConstScope>>,
        options: AnalysisOptions,
    ) {
        self.scalar_types
            .extend(scalars.iter().map(|(name, ty)| (name.clone(), *ty)));
        crate::decl_symbols::bind_const_symbols(&mut self.const_symbols, scalars, arrays);
        self.const_symbols.const_scope = scope.cloned();
        self.const_symbols.options = options;
        self.array_types.extend(arrays.iter().map(|(name, info)| {
            (
                name.clone(),
                CallArrayType::primitive(info.elem_ty, Some(info.len)),
            )
        }));
    }

    fn set_owner_type_params(&mut self, type_params: &[String]) {
        self.owner_type_params.clear();
        self.owner_type_params.extend(type_params.iter().cloned());
    }

    pub(crate) fn enter_function(&mut self, type_params: &[String]) {
        self.set_owner_type_params(type_params);
        self.local_processor_lifetimes = true;
        self.materialized_storage_views = None;
    }

    /// Binds a concrete function parameter in the shared call-typing
    /// environment. Generic and structural parameters stay unknown until
    /// monomorphization supplies a concrete signature.
    pub(crate) fn bind_function_param(
        &mut self,
        param: &onda_frontend::FnParamDecl,
        owner_type_params: &[String],
    ) {
        self.bind_function_param_type(&param.name, param.ty.as_ref(), owner_type_params);
    }

    pub(crate) fn bind_function_param_type(
        &mut self,
        name: &str,
        param_ty: Option<&FnParamType>,
        owner_type_params: &[String],
    ) {
        self.shadow_binding(name);
        match param_ty {
            Some(FnParamType::Primitive(prim)) => {
                self.scalar_types.insert(name.to_owned(), *prim);
            }
            Some(FnParamType::Struct(struct_name)) if !owner_type_params.contains(struct_name) => {
                self.struct_instances
                    .insert(name.to_owned(), struct_name.clone());
            }
            Some(FnParamType::Array(Some(prim))) => {
                self.array_types
                    .insert(name.to_owned(), CallArrayType::primitive(*prim, None));
            }
            Some(FnParamType::SizedArray {
                elem: Some(prim),
                size,
                ..
            }) => {
                self.array_types.insert(
                    name.to_owned(),
                    CallArrayType::primitive(*prim, const_positive_usize_for_call_type(size)),
                );
            }
            Some(FnParamType::ArrayGeneric(nominal)) if !owner_type_params.contains(nominal) => {
                self.array_types.insert(
                    name.to_owned(),
                    CallArrayType::nominal(nominal.clone(), None),
                );
            }
            Some(FnParamType::SizedArray {
                generic_name: Some(nominal),
                size,
                ..
            }) if !owner_type_params.contains(nominal) => {
                self.array_types.insert(
                    name.to_owned(),
                    CallArrayType::nominal(
                        nominal.clone(),
                        const_positive_usize_for_call_type(size),
                    ),
                );
            }
            Some(FnParamType::Buffer(buffer_ty)) => {
                if let BufferElemType::Primitive(elem_ty) = buffer_ty.elem {
                    self.buffer_types.insert(
                        name.to_owned(),
                        (elem_ty, resolved_buffer_channels(buffer_ty)),
                    );
                } else {
                    self.unresolved_bindings.insert(name.to_owned());
                }
            }
            Some(FnParamType::BufferArray { buffer, len }) => {
                if let BufferElemType::Primitive(elem_ty) = buffer.elem {
                    self.buffer_types
                        .insert(name.to_owned(), (elem_ty, resolved_buffer_channels(buffer)));
                    self.buffer_array_lens.insert(name.to_owned(), *len);
                } else {
                    self.unresolved_bindings.insert(name.to_owned());
                }
            }
            Some(FnParamType::Tuple(elem_types)) => {
                if let Some(types) = ScalarTypeRef::primitives(elem_types) {
                    self.tuple_elem_types.insert(name.to_owned(), types);
                } else {
                    self.unresolved_bindings.insert(name.to_owned());
                }
            }
            Some(FnParamType::Struct(_))
            | Some(FnParamType::ArrayGeneric(_))
            | Some(FnParamType::SizedArray { .. })
            | Some(FnParamType::Array(None))
            | Some(FnParamType::BareBuffer)
            | None => {
                self.unresolved_bindings.insert(name.to_owned());
            }
        }
    }

    pub(crate) fn has_binding(&self, name: &str) -> bool {
        self.unresolved_bindings.contains(name)
            || self.scalar_types.contains_key(name)
            || self.struct_instances.contains_key(name)
            || self.array_types.contains_key(name)
            || self.buffer_types.contains_key(name)
            || self.buffer_array_lens.contains_key(name)
            || self.tuple_elem_types.contains_key(name)
    }

    pub(crate) fn shadow_binding(&mut self, name: &str) {
        self.shadowed_processor_roots.insert(name.to_owned());
        crate::shadow_rooted_entries(&mut self.processor_bindings, name);
        self.lexical_processor_bindings
            .retain(|binding| !crate::path_is_within_root(binding, name));
        self.unresolved_bindings
            .retain(|binding| !crate::path_is_within_root(binding, name));
        crate::shadow_rooted_entries(&mut self.scalar_types, name);
        // Constant names are lexical roots (qualified namespaces use `::`).
        // Avoid copying the shared catalog when this binding shadows no const.
        if self.const_symbols.contains_key(name) {
            self.const_symbols.remove(name);
        }
        crate::shadow_rooted_entries(&mut self.struct_instances, name);
        crate::shadow_rooted_entries(&mut self.array_types, name);
        crate::shadow_rooted_entries(&mut self.buffer_types, name);
        crate::shadow_rooted_entries(&mut self.buffer_array_lens, name);
        crate::shadow_rooted_entries(&mut self.tuple_elem_types, name);
    }

    /// Retains facts with a representable common type and shape on every path
    /// through a branch. Numeric scalars and tuple elements use the same join
    /// rule as return inference and MIR branch lowering.
    pub(crate) fn intersect_with(&mut self, other: &Self) {
        self.shadowed_processor_roots
            .retain(|name| other.shadowed_processor_roots.contains(name));
        self.processor_bindings.retain(|name, shape| {
            let Some(joined) = other
                .processor_bindings
                .get(name)
                .and_then(|other| shape.join(other))
            else {
                return false;
            };
            *shape = joined;
            true
        });
        self.lexical_processor_bindings
            .extend(other.lexical_processor_bindings.iter().cloned());
        self.lexical_processor_bindings
            .retain(|name| self.processor_bindings.contains_key(name));
        let mut common_bindings = std::mem::take(&mut self.unresolved_bindings);
        common_bindings.retain(|name| other.has_binding(name));
        let mut retain_or_mark_unresolved = |name: &str, resolved: bool| {
            if !resolved && other.has_binding(name) {
                common_bindings.insert(name.to_owned());
            }
            resolved
        };

        self.scalar_types.retain(|name, lhs| {
            let merged = other
                .scalar_types
                .get(name)
                .and_then(|rhs| merge_inferred_return_types(*lhs, *rhs));
            if let Some(merged) = merged {
                *lhs = merged;
            }
            retain_or_mark_unresolved(name, merged.is_some())
        });
        self.struct_instances.retain(|name, ty| {
            retain_or_mark_unresolved(name, other.struct_instances.get(name) == Some(ty))
        });
        self.array_types.retain(|name, ty| {
            retain_or_mark_unresolved(name, other.array_types.get(name) == Some(ty))
        });
        self.buffer_types.retain(|name, ty| {
            let resolved = other.buffer_types.get(name) == Some(ty)
                && self.buffer_array_lens.get(name) == other.buffer_array_lens.get(name);
            retain_or_mark_unresolved(name, resolved)
        });
        self.buffer_array_lens.retain(|name, _| {
            retain_or_mark_unresolved(name, self.buffer_types.contains_key(name))
        });
        self.tuple_elem_types.retain(|name, lhs| {
            let Some(rhs) = other.tuple_elem_types.get(name) else {
                return retain_or_mark_unresolved(name, false);
            };
            if lhs.len() != rhs.len() {
                return retain_or_mark_unresolved(name, false);
            }
            for (lhs, rhs) in lhs.iter_mut().zip(rhs) {
                let Some(merged) = merge_inferred_return_types(*lhs, *rhs) else {
                    return retain_or_mark_unresolved(name, false);
                };
                *lhs = merged;
            }
            true
        });

        common_bindings.retain(|name| !self.has_concrete_binding(name));
        self.unresolved_bindings = common_bindings;
    }

    fn has_concrete_binding(&self, name: &str) -> bool {
        self.scalar_types.contains_key(name)
            || self.struct_instances.contains_key(name)
            || self.array_types.contains_key(name)
            || self.buffer_types.contains_key(name)
            || self.buffer_array_lens.contains_key(name)
            || self.tuple_elem_types.contains_key(name)
    }
}

pub(crate) fn resolved_buffer_channels(buffer_ty: &BufferType) -> TypedBufferChannels {
    match &buffer_ty.channels {
        BufferChannels::Mono => TypedBufferChannels::Mono,
        BufferChannels::Dynamic => TypedBufferChannels::Dynamic,
        BufferChannels::Static(expr) => const_positive_usize_for_call_type(expr)
            .map(TypedBufferChannels::Static)
            .unwrap_or(TypedBufferChannels::Dynamic),
    }
}

/// Checks the declared channel contract independently of the buffer element
/// type. Generic buffers use exactly the same shape rules as concrete ones.
pub(crate) fn score_buffer_channels(
    expected: &BufferChannels,
    actual: &TypedBufferChannels,
) -> Option<i32> {
    match expected {
        BufferChannels::Mono => match actual {
            TypedBufferChannels::Mono => Some(0),
            TypedBufferChannels::Static(ch) if *ch == 1 => Some(0),
            _ => None,
        },
        BufferChannels::Dynamic => match actual {
            TypedBufferChannels::Mono | TypedBufferChannels::Static(_) => Some(1),
            TypedBufferChannels::Dynamic => Some(0),
        },
        BufferChannels::Static(expr) => match const_positive_usize_for_call_type(expr) {
            Some(ch) if ch <= 1 => match actual {
                TypedBufferChannels::Mono => Some(0),
                TypedBufferChannels::Static(actual) if *actual == 1 => Some(0),
                _ => None,
            },
            Some(ch) => match actual {
                TypedBufferChannels::Static(actual) if *actual == ch => Some(0),
                _ => None,
            },
            None => match actual {
                TypedBufferChannels::Mono => None,
                TypedBufferChannels::Static(ch) if *ch > 1 => Some(1),
                _ => None,
            },
        },
    }
}

pub(crate) fn const_positive_usize_for_call_type(expr: &Expr) -> Option<usize> {
    match expr {
        Expr::Int { value, .. } if *value > 0 => usize::try_from(*value).ok(),
        Expr::Number { value, .. } if *value > 0.0 && value.fract() == 0.0 => {
            usize::try_from(*value as i64).ok()
        }
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub(crate) struct CallTypeContext<'a> {
    pub(crate) return_types: &'a HashMap<String, ReturnType>,
    pub(crate) struct_defs: &'a HashMap<String, Vec<TypedStructField>>,
}

/// Resolves the concrete portion of an authored return annotation for early
/// call-type inference. Nominal names are retained here; callers that require
/// a fully declared data layout must validate them against their struct table.
pub(crate) fn declared_call_return_type(def: &FunctionDef) -> Option<ReturnType> {
    match def.return_ty.as_ref()? {
        FnReturnType::Scalar(FnReturnScalarType::Primitive(ty)) => Some(ReturnType::Scalar(*ty)),
        FnReturnType::Scalar(FnReturnScalarType::Named(name))
            if !def.type_params.contains(name) =>
        {
            Some(ReturnType::Data(DataType::Struct(name.clone())))
        }
        FnReturnType::Array { elem, size } => Some(ReturnType::Data(DataType::Array {
            element: match elem {
                FnReturnScalarType::Primitive(ty) => ArrayElemType::Primitive(*ty),
                FnReturnScalarType::Named(name) if !def.type_params.contains(name) => {
                    ArrayElemType::Struct(name.clone())
                }
                FnReturnScalarType::Named(_) => return None,
            },
            len: const_positive_usize_for_call_type(size)?,
        })),
        FnReturnType::Tuple(elements) => ScalarTypeRef::primitives(elements).map(ReturnType::Tuple),
        FnReturnType::Scalar(FnReturnScalarType::Named(_)) => None,
    }
}

/// Whether a source signature still contains a call-site-dependent type or
/// shape and therefore cannot publish a concrete return type yet.
pub(crate) fn signature_has_dependent_call_types(
    signature: &FnSignature,
    generic_templates: &HashSet<String>,
    proc_types: &HashSet<String>,
) -> bool {
    signature.param_types.iter().any(Option::is_none)
        || signature_requires_monomorphization(signature, generic_templates, proc_types)
}

/// Whether a source signature has an ABI that cannot be fixed without a call
/// site. Data-struct array views are already concrete, whereas processor-array
/// parameters need a concrete capacity even when their nominal element type is
/// written explicitly.
pub(crate) fn signature_requires_monomorphization(
    signature: &FnSignature,
    generic_templates: &HashSet<String>,
    proc_types: &HashSet<String>,
) -> bool {
    !signature.type_params.is_empty()
        || signature.param_types.iter().any(|param_ty| match param_ty {
            Some(FnParamType::Struct(name)) => generic_templates.contains(name),
            Some(FnParamType::Array(None) | FnParamType::BareBuffer) => true,
            Some(FnParamType::ArrayGeneric(name)) => proc_types.contains(name),
            None
            | Some(
                FnParamType::Primitive(_)
                | FnParamType::Buffer(_)
                | FnParamType::BufferArray { .. }
                | FnParamType::Array(Some(_))
                | FnParamType::SizedArray { .. }
                | FnParamType::Tuple(_),
            ) => false,
        })
}

fn lookup_struct_field<'a>(
    name: &str,
    env: &CallTypeEnv,
    context: CallTypeContext<'a>,
) -> Option<&'a TypedStructField> {
    let mut path = name.split('.');
    let root = path.next()?;
    let mut fields = path.peekable();
    let mut struct_name = env.struct_instances.get(root)?.as_str();

    while let Some(field_name) = fields.next() {
        let field = resolve_struct_field_decl(struct_name, field_name, context.struct_defs)?;
        if fields.peek().is_none() {
            return Some(field);
        }
        struct_name = field.struct_name.as_deref()?;
    }
    None
}

pub(crate) fn infer_struct_symbol_type(
    name: &str,
    env: &CallTypeEnv,
    context: CallTypeContext<'_>,
) -> Option<String> {
    env.struct_instances
        .get(name)
        .cloned()
        .or_else(|| {
            env.processor_view_shape(&Expr::var(name))
                .filter(|shape| !shape.is_array())
                .map(|shape| shape.proc_name)
        })
        .or_else(|| {
            let field = lookup_struct_field(name, env, context)?;
            if !matches!(field.ty, TypedFieldType::Struct) {
                return None;
            }
            field.struct_name.clone()
        })
}

pub(crate) fn infer_struct_expr_type(
    expr: &Expr,
    env: &CallTypeEnv,
    context: CallTypeContext<'_>,
) -> Option<String> {
    match expr {
        Expr::Var { name, .. } => infer_struct_symbol_type(name, env, context),
        Expr::Index { base, .. } => {
            let array_ty = infer_array_symbol_type(base, env, context)?;
            match array_ty.elem {
                CallArrayElemType::Nominal(name) => Some(name),
                CallArrayElemType::Primitive(_) => None,
            }
        }
        Expr::UserCall { name, .. } if context.struct_defs.contains_key(name) => Some(name.clone()),
        Expr::UserCall { name, .. } => match context.return_types.get(name) {
            Some(ReturnType::Data(crate::DataType::Struct(name))) => Some(name.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn has_semantic_binding(name: &str, env: &CallTypeEnv, context: CallTypeContext<'_>) -> bool {
    env.has_binding(name)
        || name
            .split('.')
            .next()
            .is_some_and(|root| env.unresolved_bindings.contains(root))
        || lookup_struct_field(name, env, context).is_some()
}

/// Call matching uses ordinary contextual defaults, independently of retained
/// evaluation precision. Concrete expressions keep their promoted type.
pub(crate) fn infer_scalar_expr_type(
    expr: &Expr,
    env: &CallTypeEnv,
    context: CallTypeContext<'_>,
) -> Option<PrimitiveType> {
    expr.try_fold(
        |node, children| match node {
            Expr::Binary { .. } | Expr::UnaryBitNot { .. } | Expr::Call { .. } => {
                node.children(children)
            }
            _ => {}
        },
        |expr, children: &mut std::vec::Drain<'_, PrimitiveType>| {
            (|| match expr {
                Expr::Number { .. } => Some(PrimitiveType::F32),
                Expr::Int { .. } => untyped_literal_type(expr),
                Expr::Bool { .. } => Some(PrimitiveType::Bool),
                Expr::Cast { to, .. } => Some(*to),
                Expr::Var { name, .. } => {
                    if let Some(ty) = builtin_constant_type(name) {
                        return Some(ty);
                    }
                    if let Some(ty) = env.scalar_types.get(name).copied() {
                        return effective_untyped_assignment_type(
                            expr,
                            Some(ty),
                            &env.const_symbols,
                        );
                    }
                    match lookup_struct_field(name, env, context)?.ty {
                        TypedFieldType::Scalar(ty) => Some(ty),
                        TypedFieldType::Struct
                        | TypedFieldType::Array(_)
                        | TypedFieldType::Tuple(_) => None,
                    }
                }
                Expr::Index { base, index, .. } => {
                    if let Some(elem_ty) = infer_array_symbol_elem_type(base, env, context) {
                        return effective_untyped_assignment_type(
                            expr,
                            Some(elem_ty),
                            &env.const_symbols,
                        );
                    }
                    if let Some((elem_ty, _)) = env.buffer_types.get(base) {
                        return (!env.buffer_array_lens.contains_key(base)).then_some(*elem_ty);
                    }
                    let tuple_elems = infer_tuple_symbol_elem_types(base, env, context)?;
                    let value = env.const_symbols.constant_integer(index, &mut Vec::new())?;
                    usize::try_from(value)
                        .ok()
                        .and_then(|index| tuple_elems.get(index).copied())
                }
                Expr::UserCall { name, args, .. } => {
                    if let Some(result) = name
                        .strip_prefix(crate::internal_names::PROC_INDEX_CALL_SENTINEL)
                        .and_then(|suffix| suffix.strip_prefix('.'))
                        .and_then(builtin_instance_method_return_type)
                    {
                        return Some(result);
                    }
                    if let Some(base) = parse_array_len_instance_base(name) {
                        if infer_array_symbol_type(base, env, context).is_some()
                            || env.buffer_types.contains_key(base)
                        {
                            return Some(PrimitiveType::I32);
                        }
                    }
                    if let Some(base) = parse_buffer_samples_instance_base(name) {
                        if env.buffer_types.contains_key(base) {
                            return Some(PrimitiveType::I32);
                        }
                    }
                    if let Some(base) = parse_buffer_chans_instance_base(name) {
                        if env.buffer_types.contains_key(base) {
                            return Some(PrimitiveType::I32);
                        }
                    }
                    if let Some(base) = parse_buffer_bound_instance_base(name) {
                        if env.buffer_types.contains_key(base) {
                            return Some(PrimitiveType::Bool);
                        }
                    }
                    if let Some(base) = parse_buffer_samplerate_instance_base(name) {
                        if env.buffer_types.contains_key(base) {
                            return Some(PrimitiveType::F32);
                        }
                    }
                    if is_internal_buffer_2d_fn(name) {
                        if is_builtin_buffer_write_function_name(name) {
                            return None;
                        }
                        if let Some(first) = args.first() {
                            let base = match &first.expr {
                                Expr::Var { name: base, .. } | Expr::Index { base, .. } => base,
                                _ => return None,
                            };
                            if let Some((elem_ty, _)) = env.buffer_types.get(base) {
                                return Some(*elem_ty);
                            }
                            if let Some(elem_ty) = infer_array_symbol_elem_type(base, env, context)
                            {
                                return Some(elem_ty);
                            }
                        }
                    }
                    if name == STRUCT_ARRAY_FIELD_INDEX_SENTINEL {
                        let (base, _, field, field_index) =
                            crate::array_structs::extract_safi_args(args)?;
                        let array_ty = infer_array_symbol_type(&base, env, context)?;
                        let CallArrayElemType::Nominal(struct_name) = array_ty.elem else {
                            return None;
                        };
                        return resolve_indexed_struct_field_scalar_type(
                            &struct_name,
                            &field,
                            &field_index,
                            context.struct_defs,
                        );
                    }
                    if name == &format!("{PROC_FIELD_SENTINEL_PREFIX}{PROC_INDEX_CALL_SENTINEL}") {
                        let base = named_call_var_arg(args, PROC_INDEX_BASE_ARG)?;
                        let field_name = named_call_var_arg(args, PROC_FIELD_SENTINEL_ARG)?;
                        let array_ty = infer_array_symbol_type(base, env, context)?;
                        let CallArrayElemType::Nominal(struct_name) = array_ty.elem else {
                            return None;
                        };
                        let field = resolve_struct_field_decl(
                            &struct_name,
                            field_name,
                            context.struct_defs,
                        )?;
                        return match field.ty {
                            TypedFieldType::Scalar(ty) => Some(ty),
                            TypedFieldType::Struct
                            | TypedFieldType::Array(_)
                            | TypedFieldType::Tuple(_) => None,
                        };
                    }
                    context.return_types.get(name).and_then(ReturnType::scalar)
                }
                Expr::Binary { op, lhs, rhs, .. } => {
                    let lhs_ty = children.next()?;
                    let rhs_ty = children.next()?;
                    let (lhs_ty, rhs_ty) =
                        adapt_binary_operand_types(lhs, rhs, lhs_ty, rhs_ty, &env.const_symbols);
                    match op {
                        BinaryOp::BitAnd
                        | BinaryOp::BitOr
                        | BinaryOp::BitXor
                        | BinaryOp::ShiftLeft
                        | BinaryOp::ShiftRight => match (lhs_ty, rhs_ty) {
                            (PrimitiveType::I64, PrimitiveType::I32)
                            | (PrimitiveType::I32, PrimitiveType::I64)
                            | (PrimitiveType::I64, PrimitiveType::I64) => Some(PrimitiveType::I64),
                            (PrimitiveType::I32, PrimitiveType::I32) => Some(PrimitiveType::I32),
                            _ => None,
                        },
                        _ => merge_numeric_types_without_diagnostics(lhs_ty, rhs_ty),
                    }
                }
                Expr::Compare { .. } | Expr::Logical { .. } | Expr::UnaryNot { .. } => {
                    Some(PrimitiveType::Bool)
                }
                Expr::UnaryBitNot { .. } => {
                    let ty = children.next()?;
                    matches!(ty, PrimitiveType::I32 | PrimitiveType::I64).then_some(ty)
                }
                Expr::Call { func, args, .. } => {
                    let arg_types = children.collect::<Vec<_>>();
                    let arg_types =
                        adapt_numeric_argument_types(args, &arg_types, &env.const_symbols);
                    intrinsic_result_type(*func, &arg_types)
                }
                Expr::ArrayLiteral { .. }
                | Expr::Tuple { .. }
                | Expr::Slice { .. }
                | Expr::ArrayCtor { .. } => None,
            })()
            .ok_or(())
        },
    )
    .ok()
    .and_then(|ty| effective_untyped_assignment_type(expr, Some(ty), &env.const_symbols))
}

fn infer_array_symbol_elem_type(
    name: &str,
    env: &CallTypeEnv,
    context: CallTypeContext<'_>,
) -> Option<PrimitiveType> {
    infer_array_symbol_type(name, env, context)
        .and_then(|array| array.primitive_elem())
        .or_else(|| {
            let (root, field) = name.split_once('.')?;
            crate::resolve_flattened_struct_array_leaf_type(
                env.struct_instances.get(root)?,
                field,
                context.struct_defs,
            )
        })
}

fn infer_array_symbol_type(
    name: &str,
    env: &CallTypeEnv,
    context: CallTypeContext<'_>,
) -> Option<CallArrayType> {
    if let Some(array_ty) = env.array_types.get(name) {
        return Some(array_ty.clone());
    }
    if let Some((root, field)) = name.split_once('.') {
        if let Some(owner) = env.struct_instances.get(root) {
            if let Some(ty) = env
                .nominal_arrays
                .get(owner)
                .and_then(|fields| fields.get(field))
            {
                return Some(ty.clone());
            }
        }
    }
    let field = lookup_struct_field(name, env, context)?;
    let TypedFieldType::Array(len) = field.ty else {
        return None;
    };
    if let Some(elem) = field.array_elem_ty {
        return Some(CallArrayType::primitive(elem, Some(len)));
    }
    field
        .array_elem_struct
        .as_ref()
        .map(|elem| CallArrayType::nominal(elem.clone(), Some(len)))
}

fn infer_tuple_symbol_elem_types(
    name: &str,
    env: &CallTypeEnv,
    context: CallTypeContext<'_>,
) -> Option<Vec<PrimitiveType>> {
    if let Some(elem_types) = env.tuple_elem_types.get(name) {
        return Some(elem_types.clone());
    }
    match &lookup_struct_field(name, env, context)?.ty {
        TypedFieldType::Tuple(elem_types) => Some(elem_types.clone()),
        TypedFieldType::Scalar(_) | TypedFieldType::Struct | TypedFieldType::Array(_) => None,
    }
}

/// Tuple selectors determine a concrete element type. Keep the checked selector
/// in the AST so later value materialization cannot change that type.
pub(super) fn normalize_tuple_index(
    base: &str,
    index: &mut Expr,
    env: &CallTypeEnv,
    context: CallTypeContext<'_>,
) {
    if matches!(index, Expr::Int { .. })
        || infer_tuple_symbol_elem_types(base, env, context).is_none()
    {
        return;
    }
    if let Some(value) = env.const_symbols.constant_integer(index, &mut Vec::new()) {
        *index = Expr::int(value).with_loc(index.loc());
    }
}

fn infer_array_literal_elem_type(
    values: &[Expr],
    env: &CallTypeEnv,
    context: CallTypeContext<'_>,
) -> Option<CallArrayElemType> {
    let mut elems = values.iter().map(|value| {
        let inferred = infer_scalar_expr_type(value, env, context);
        effective_untyped_assignment_type(value, inferred, &env.const_symbols)
            .or(inferred)
            .map(CallArrayElemType::Primitive)
            .or_else(|| infer_struct_expr_type(value, env, context).map(CallArrayElemType::Nominal))
    });
    let first = elems.next()??;
    elems.try_fold(first, |merged, elem| merged.merge(elem?))
}

/// Infers the type established by an untyped array assignment. Array literals
/// acquire their element type from the first element, just like the semantic
/// analyzer and MIR lowerer; direct call literals remain free to merge all
/// elements contextually through `infer_array_arg_type`.
fn infer_assigned_array_type(
    expr: &Expr,
    env: &CallTypeEnv,
    context: CallTypeContext<'_>,
) -> Option<CallArrayType> {
    let Expr::ArrayLiteral { values, .. } = expr else {
        return infer_array_arg_type(expr, env, context);
    };
    let first = values.first()?;
    let inferred = infer_scalar_expr_type(first, env, context);
    let elem = effective_untyped_assignment_type(first, inferred, &env.const_symbols)
        .or(inferred)
        .map(CallArrayElemType::Primitive)
        .or_else(|| infer_struct_expr_type(first, env, context).map(CallArrayElemType::Nominal))?;
    Some(CallArrayType {
        elem,
        len: Some(values.len()),
    })
}

pub(crate) fn infer_array_arg_type(
    expr: &Expr,
    env: &CallTypeEnv,
    context: CallTypeContext<'_>,
) -> Option<CallArrayType> {
    match expr {
        Expr::UserCall { name, .. } => match context.return_types.get(name) {
            Some(ReturnType::Data(crate::DataType::Array { element, len })) => {
                Some(CallArrayType {
                    elem: match element {
                        ArrayElemType::Primitive(ty) => CallArrayElemType::Primitive(*ty),
                        ArrayElemType::Struct(name) => CallArrayElemType::Nominal(name.clone()),
                    },
                    len: Some(*len),
                })
            }
            _ => None,
        },
        Expr::Var { name, .. } => infer_array_symbol_type(name, env, context),
        Expr::Slice { base, .. } => infer_array_symbol_type(base, env, context)
            .map(|mut ty| {
                ty.len = None;
                ty
            })
            .or_else(|| {
                env.buffer_types
                    .get(base)
                    .map(|(elem_ty, _)| CallArrayType::primitive(*elem_ty, None))
            }),
        Expr::ArrayLiteral { values, .. } => {
            let elem = infer_array_literal_elem_type(values, env, context)?;
            Some(CallArrayType {
                elem,
                len: Some(values.len()),
            })
        }
        Expr::ArrayCtor { spec, .. } => match &spec.elem {
            ArrayElemType::Primitive(elem_ty) => Some(CallArrayType::primitive(
                *elem_ty,
                const_positive_usize_for_call_type(&spec.size),
            )),
            ArrayElemType::Struct(name) => Some(CallArrayType::nominal(
                name.clone(),
                const_positive_usize_for_call_type(&spec.size),
            )),
        },
        _ => None,
    }
}

pub(crate) fn infer_buffer_arg_info(
    expr: &Expr,
    env: &CallTypeEnv,
) -> Option<(PrimitiveType, TypedBufferChannels)> {
    let name = match expr {
        Expr::Var { name, .. } => name,
        Expr::Index { base, .. } if env.buffer_array_lens.contains_key(base) => base,
        _ => return None,
    };
    env.buffer_types
        .get(name)
        .map(|(elem_ty, channels)| (*elem_ty, channels.clone()))
}

pub(crate) fn infer_tuple_arg_types(
    expr: &Expr,
    env: &CallTypeEnv,
    context: CallTypeContext<'_>,
) -> Option<Vec<PrimitiveType>> {
    match expr {
        Expr::Tuple { values, .. } => values
            .iter()
            .map(|value| {
                let inferred = infer_scalar_expr_type(value, env, context);
                effective_untyped_assignment_type(value, inferred, &env.const_symbols).or(inferred)
            })
            .collect(),
        Expr::Var { name, .. } => infer_tuple_symbol_elem_types(name, env, context),
        Expr::UserCall { name, .. } => match context.return_types.get(name) {
            Some(ReturnType::Tuple(elem_types)) => Some(elem_types.clone()),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn update_call_type_env_after_assign(
    target: &AssignTarget,
    decl_ty: Option<&DeclType>,
    generic_decl_ty: Option<&str>,
    expr: &Expr,
    env: &mut CallTypeEnv,
    context: CallTypeContext<'_>,
) {
    let owns_storage = crate::stmt_analysis::data_declaration_owns_storage(
        decl_ty,
        decl_ty.is_some() || generic_decl_ty.is_some(),
    );
    let processor_view = match target {
        AssignTarget::Var(name) if has_semantic_binding(name, env, context) => {
            env.processor_view_shape(&Expr::var(name))
        }
        _ => env.processor_view_shape(expr).map(|shape| {
            if owns_storage {
                shape
                    .owned()
                    .with_local_lifecycle(env.local_processor_lifetimes)
            } else {
                shape
            }
        }),
    };
    update_call_type_env_after_assign_impl(target, decl_ty, generic_decl_ty, expr, env, context);
    if let (AssignTarget::Var(name), Some(shape)) = (target, processor_view) {
        if !env.processor_views.borrow().roots.contains_key(name) {
            env.lexical_processor_bindings.insert(name.clone());
        }
        if shape.is_array() {
            env.array_types.insert(
                name.clone(),
                CallArrayType::nominal(shape.proc_name.clone(), shape.array_len()),
            );
        } else {
            env.struct_instances
                .insert(name.clone(), shape.proc_name.clone());
        }
        env.processor_bindings.insert(name.clone(), shape);
    }
}

fn update_call_type_env_after_assign_impl(
    target: &AssignTarget,
    decl_ty: Option<&DeclType>,
    generic_decl_ty: Option<&str>,
    expr: &Expr,
    env: &mut CallTypeEnv,
    context: CallTypeContext<'_>,
) {
    if let AssignTarget::Tuple(names) = target {
        let elem_types = infer_tuple_arg_types(expr, env, context);
        for (index, target) in names.iter().enumerate() {
            let Some(name) = target.binding() else {
                continue;
            };
            if env.has_binding(name) {
                continue;
            }
            env.shadow_binding(name);
            if let Some(elem_ty) = elem_types
                .as_ref()
                .and_then(|elem_types| elem_types.get(index))
                .copied()
            {
                env.scalar_types.insert(name.to_owned(), elem_ty);
            } else {
                env.unresolved_bindings.insert(name.to_owned());
            }
        }
        return;
    }

    let AssignTarget::Var(name) = target else {
        return;
    };

    if let Some(declared) = decl_ty {
        match declared {
            DeclType::Slice(element) => {
                let element = match element {
                    ArrayElemType::Primitive(ty) => CallArrayElemType::Primitive(*ty),
                    ArrayElemType::Struct(name) => CallArrayElemType::Nominal(name.clone()),
                };
                env.shadow_binding(name);
                env.array_types.insert(
                    name.clone(),
                    CallArrayType {
                        elem: element,
                        len: None,
                    },
                );
                return;
            }
            DeclType::Scalar(ty) => {
                env.shadow_binding(name);
                env.scalar_types.insert(name.clone(), *ty);
                return;
            }
            DeclType::Tuple(types) => {
                env.shadow_binding(name);
                if let Some(types) = ScalarTypeRef::primitives(types) {
                    env.tuple_elem_types.insert(name.clone(), types);
                } else {
                    env.unresolved_bindings.insert(name.clone());
                }
                return;
            }
            DeclType::Generic(_) | DeclType::ArrayGeneric { .. } | DeclType::Array { .. } => {}
        }
    }
    if generic_decl_ty.is_some_and(|type_name| env.owner_type_params.contains(type_name)) {
        env.shadow_binding(name);
        env.unresolved_bindings.insert(name.clone());
        return;
    }

    // Reassignment changes a value, not the binding's semantic type. The RHS
    // may be contextually converted by the assignment after call inference.
    if has_semantic_binding(name, env, context) {
        return;
    }

    if let Some(buffer_info) = infer_buffer_arg_info(expr, env) {
        let buffer_array_len = match expr {
            Expr::Var { name: source, .. } => env.buffer_array_lens.get(source).copied(),
            _ => None,
        };
        env.shadow_binding(name);
        env.buffer_types.insert(name.clone(), buffer_info);
        if let Some(len) = buffer_array_len {
            env.buffer_array_lens.insert(name.clone(), len);
        }
        return;
    }
    if let Some(array_ty) = infer_assigned_array_type(expr, env, context) {
        env.shadow_binding(name);
        env.array_types.insert(name.clone(), array_ty);
        return;
    }
    if let Some(elem_types) = infer_tuple_arg_types(expr, env, context) {
        env.shadow_binding(name);
        env.tuple_elem_types.insert(name.clone(), elem_types);
        return;
    }
    if let Some(struct_name) = infer_struct_expr_type(expr, env, context) {
        env.shadow_binding(name);
        env.struct_instances.insert(name.clone(), struct_name);
        return;
    }
    let inferred = infer_scalar_expr_type(expr, env, context);
    if let Some(ty) =
        effective_untyped_assignment_type(expr, inferred, &env.const_symbols).or(inferred)
    {
        env.shadow_binding(name);
        env.scalar_types.insert(name.clone(), ty);
        return;
    }

    env.shadow_binding(name);
    env.unresolved_bindings.insert(name.clone());
}
