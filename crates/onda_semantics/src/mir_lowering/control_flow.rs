use super::*;
use crate::def_semantics::call_types::StatementFlow;
use crate::loop_range::{static_for_plan, StaticForPlan};
use crate::{flatten_indexed_member_target, is_bare_return_expr};
use onda_frontend::DeclType;

impl<'a> FunctionLowerer<'a> {
    pub(super) fn lower_statements(
        &mut self,
        statements: &[Stmt],
        block: &mut MirBlock,
        continue_mode: ContinueMode,
    ) -> Result<StatementFlow, MirLoweringError> {
        for statement in statements {
            let flow = match statement {
                Stmt::Print {
                    label,
                    values,
                    loc,
                    origin,
                } => {
                    let mut arguments = Vec::with_capacity(values.len());
                    let mut argument_types = Vec::with_capacity(values.len());
                    let mut payload_size = 0_u32;
                    for expression in values {
                        // Unlike an ordinary call, `print` has no parameter type
                        // that can provide literal context. Give pure numeric
                        // literals the same f32/i32 defaults as an untyped
                        // assignment; explicit casts and typed expressions retain
                        // their concrete type.
                        let lowered = self.lower_untyped_expr(expression, block)?;
                        payload_size += match lowered.ty {
                            PrimitiveType::F32 | PrimitiveType::I32 | PrimitiveType::Enum(_) => 4,
                            PrimitiveType::F64 | PrimitiveType::I64 => 8,
                            PrimitiveType::Bool => 1,
                        };
                        argument_types.push(scalar_type(lowered.ty));
                        arguments.push(lowered.value);
                    }
                    let statement_loc: SourceLoc = loc.clone().into();
                    let site = onda_mir::LogSiteId::new(self.log_sites.len() as u32);
                    let origin = origin.as_ref().ok_or_else(|| {
                        self.error(
                            "print statement lost its lexical source origin during lowering",
                            statement_loc,
                        )
                    })?;
                    let source = self.source_span(origin.source.clone().into());
                    self.log_sites.push(onda_mir::LogSite {
                        label: label.clone(),
                        source,
                        lexical_owner: origin.lexical_owner.clone(),
                        declaration: Some(origin.declaration.clone()),
                        argument_types,
                        payload_size,
                    });
                    block.statements.push(Statement {
                        kind: StatementKind::PublishLog { site, arguments },
                        source,
                    });
                    StatementFlow::Continues
                }
                Stmt::Assign {
                    target,
                    decl_ty,
                    generic_decl_ty,
                    is_typed_decl,
                    expr,
                    loc,
                    ..
                } => {
                    let target = flatten_indexed_member_target(target);
                    let target = target.as_ref();
                    if let (AssignTarget::Var(name), Some(DeclType::Slice(element))) =
                        (target, decl_ty)
                    {
                        self.lower_typed_slice_binding(name, element, expr, block)?;
                        continue;
                    }
                    let declared_scalar_ty = decl_ty.as_ref().and_then(DeclType::scalar);
                    let owns_storage = crate::stmt_analysis::data_declaration_owns_storage(
                        decl_ty.as_ref(),
                        *is_typed_decl || generic_decl_ty.is_some(),
                    );
                    let declared_integer_range = integer_range_invariant(expr, declared_scalar_ty);
                    if let AssignTarget::Index { base, index } = target {
                        if let Some(data @ DataType::Struct(_)) = self.data_type_of(expr) {
                            // Resolve the destination once, before evaluating the RHS.
                            let selection = Expr::Index {
                                loc: loc.clone(),
                                base: base.clone(),
                                index: Box::new(index.clone()),
                            };
                            let destination = self.lower_data_expr(&selection, &data, block)?;
                            let source = self.lower_data_expr(expr, &data, block)?;
                            self.copy_data(
                                &destination,
                                &source,
                                &data,
                                block,
                                loc.clone().into(),
                            )?;
                            continue;
                        }
                    }
                    if let AssignTarget::Var(name) = target {
                        // Literal scalar initializers have no observable reads
                        // or effects to capture before replacing their storage.
                        if matches!(expr, Expr::ArrayCtor { spec, init, init_is_value: false, initialize: true, .. }
                            if matches!(spec.elem, ArrayElemType::Primitive(_))
                                && init.as_ref().is_none_or(|values| values.iter().all(|value|
                                    matches!(value, Expr::Number { .. } | Expr::Int { .. } | Expr::Bool { .. }))))
                            && self.lower_state_array_initializer(
                                name,
                                expr,
                                block,
                                loc.clone().into(),
                            )?
                        {
                            continue;
                        }
                        let data = self.data_type_of(expr).or_else(|| match decl_ty {
                            Some(DeclType::Array { elem, size }) => Some(DataType::Array {
                                element: ArrayElemType::Primitive(*elem),
                                len: crate::def_semantics::const_positive_usize_for_call_type(
                                    size,
                                )?,
                            }),
                            _ if matches!(expr, Expr::ArrayLiteral { .. }) => {
                                self.data_type_of(&Expr::var(name))
                            }
                            _ => None,
                        });
                        if let Some(data) = data {
                            let existing = self.data_type_of(&Expr::var(name));
                            let introduces_binding = self
                                .data_initialization_sites
                                .contains(&(name.clone(), statement.assign_target_loc()));
                            let structured = matches!(
                                data,
                                DataType::Struct(_)
                                    | DataType::Array {
                                        element: ArrayElemType::Struct(_),
                                        ..
                                    }
                            );
                            let selects_storage = crate::array_semantics::selects_storage(expr);

                            if introduces_binding && structured {
                                // An untyped selection introduces a view. A
                                // typed declaration owns independent storage.
                                if selects_storage && !owns_storage {
                                    let source = self.lower_data_expr(expr, &data, block)?;
                                    self.bind_data_alias(
                                        name,
                                        &source,
                                        &data,
                                        block,
                                        loc.clone().into(),
                                    )?;
                                    continue;
                                }

                                if existing.is_none() {
                                    self.allocate_data(name, &data, loc.clone().into())?;
                                }
                                if matches!(
                                    (&data, expr),
                                    (
                                        DataType::Array {
                                            element: ArrayElemType::Struct(_),
                                            ..
                                        },
                                        Expr::ArrayCtor {
                                            initialize: false,
                                            ..
                                        }
                                    )
                                ) {
                                    continue;
                                }
                                if !selects_storage {
                                    self.initialize_data_expr(name, expr, &data, block)?;
                                    continue;
                                }
                            }
                            let source = self.lower_data_expr(expr, &data, block)?;
                            if existing.is_some() {
                                self.copy_data(name, &source, &data, block, loc.clone().into())?;
                            } else if owns_storage && selects_storage {
                                self.allocate_data(name, &data, loc.clone().into())?;
                                self.copy_data(name, &source, &data, block, loc.clone().into())?;
                            } else {
                                self.bind_data_alias(
                                    name,
                                    &source,
                                    &data,
                                    block,
                                    loc.clone().into(),
                                )?;
                            }
                            // A declaration owns its complete environment even
                            // when runtime storage was planned before lowering.
                            // Content replacements keep the existing environment.
                            if structured && owns_storage && selects_storage {
                                self.bind_owned_processor_view(
                                    name,
                                    &source,
                                    block,
                                    loc.clone().into(),
                                )?;
                            }
                            continue;
                        }
                    }
                    if let AssignTarget::Var(name) = target {
                        if self.lower_struct_slice_alias(name, expr, block)? {
                            continue;
                        }
                        if self.lower_buffer_alias_assignment(
                            name,
                            expr,
                            block,
                            loc.clone().into(),
                        )? {
                            continue;
                        }
                        if self.is_slice_expression(expr) {
                            let slice = self.lower_slice_expression(expr, None, block)?;
                            self.assign_slice_alias(name, slice, block, loc.clone().into())?;
                            continue;
                        }
                    }
                    if let AssignTarget::Var(name) = target {
                        if self.lower_struct_array_element_alias(
                            name,
                            expr,
                            block,
                            loc.clone().into(),
                        )? {
                            continue;
                        }
                        if self.lower_state_array_initializer(
                            name,
                            expr,
                            block,
                            loc.clone().into(),
                        )? {
                            continue;
                        }
                        if self.lower_local_array_declaration(
                            name,
                            expr,
                            block,
                            loc.clone().into(),
                        )? {
                            continue;
                        }
                    }
                    if let AssignTarget::Slice {
                        base,
                        selector,
                        channel,
                        start,
                        end,
                    } = target
                    {
                        let selection = Expr::Slice {
                            loc: loc.clone(),
                            base: base.clone(),
                            selector: selector.clone(),
                            channel: channel.clone(),
                            start: start.clone(),
                            end: end.clone(),
                        };
                        if self.lower_struct_slice_assignment(&selection, expr, block)? {
                            continue;
                        }
                        self.lower_slice_assignment(
                            base,
                            SliceSelection {
                                selector: selector.as_deref(),
                                channel: channel.as_deref(),
                                start: start.as_deref(),
                                end: end.as_deref(),
                            },
                            expr,
                            block,
                            loc.clone().into(),
                        )?;
                        continue;
                    }
                    // Assignment places are evaluated before their value. Keep
                    // the selected index as an SSA value so compiler-generated
                    // normalization never turns it into persistent state.
                    let index_value = if let AssignTarget::Index { index, .. } = target {
                        let value = self.lower_expr(index, block)?;
                        Some(AssignmentIndex {
                            expr: index,
                            value: self
                                .coerce(value, PrimitiveType::I32, block, index.loc())?
                                .value,
                        })
                    } else {
                        None
                    };
                    let types = self.assignment_value_types(target, decl_ty.as_ref(), expr)?;
                    let values = self.lower_assignment_value_expr(expr, types.as_deref(), block)?;
                    match target {
                        AssignTarget::Var(name) => {
                            if !self.assign_runtime_global(
                                name,
                                &values,
                                block,
                                expr.loc(),
                                loc.clone().into(),
                            )? {
                                self.assign_variable_values(
                                    name,
                                    values,
                                    decl_ty.as_ref(),
                                    expr,
                                    block,
                                    loc.clone().into(),
                                )?;
                                if let Some(range) = declared_integer_range {
                                    if let Some(Binding::Local(local, _)) =
                                        self.bindings.get(name).cloned()
                                    {
                                        self.locals[local.index()].integer_range = Some(range);
                                    }
                                }
                            }
                        }
                        AssignTarget::Tuple(targets) => self.assign_destructured_values(
                            targets,
                            values,
                            block,
                            loc.clone().into(),
                        )?,
                        AssignTarget::Index { base, .. } => self.assign_index_target(
                            base,
                            index_value.expect("indexed assignment prepared its selector"),
                            &values,
                            block,
                            expr.loc(),
                            loc.clone().into(),
                        )?,
                        AssignTarget::IndexedMember { .. } => {
                            unreachable!("indexed member target was flattened")
                        }
                        AssignTarget::Slice { .. } => {
                            unreachable!("slice assignments are lowered before scalar/tuple values")
                        }
                    }
                    StatementFlow::Continues
                }
                Stmt::Expr { expr, .. } => {
                    if crate::task_lowering::is_task_abort_expr(expr) {
                        self.push_statement(block, StatementKind::Break, expr.loc());
                        return Ok(StatementFlow::Terminates);
                    }
                    if let Expr::UserCall {
                        loc,
                        name,
                        type_args,
                        args,
                    } = expr
                    {
                        if !self.lower_data_write_unsafe_call(
                            name,
                            args,
                            loc.clone().into(),
                            block,
                        )? && !self.lower_buffer_write_call(
                            name,
                            args,
                            loc.clone().into(),
                            block,
                        )? && self
                            .lower_buffer_read_call(name, args, loc.clone().into(), block)?
                            .is_none()
                            && self
                                .lower_buffer_metadata_call(name, args, loc.clone().into(), block)?
                                .is_none()
                        {
                            let _ = self.lower_user_call(
                                name,
                                type_args,
                                args,
                                loc.clone().into(),
                                block,
                            )?;
                        }
                    } else {
                        let _ = self.lower_expr(expr, block)?;
                    }
                    StatementFlow::Continues
                }
                Stmt::Return { expr, loc } => {
                    if is_bare_return_expr(expr) {
                        if self.function.returns_value {
                            return Err(self.error(
                                "bare return found in a value-returning function",
                                loc.clone().into(),
                            ));
                        }
                        self.finish_scoped_processors(0, block, loc.clone().into())?;
                        self.push_statement(
                            block,
                            StatementKind::Return { values: Vec::new() },
                            loc.clone().into(),
                        );
                        return Ok(StatementFlow::Terminates);
                    }
                    if !self.function.returns_value {
                        return Err(self.error(
                            "value return found in a function marked as no-result",
                            loc.clone().into(),
                        ));
                    }
                    let result_types = match &self.function.return_ty {
                        ReturnType::Scalar(result) => vec![*result],
                        ReturnType::Tuple(results) => results.clone(),
                        ReturnType::Data(data) => {
                            let data = data.clone();
                            let source = self.lower_data_expr(expr, &data, block)?;
                            self.copy_data(
                                "__onda_result",
                                &source,
                                &data,
                                block,
                                loc.clone().into(),
                            )?;
                            self.finish_scoped_processors(0, block, loc.clone().into())?;
                            self.push_statement(
                                block,
                                StatementKind::Return { values: Vec::new() },
                                loc.clone().into(),
                            );
                            return Ok(StatementFlow::Terminates);
                        }
                    };
                    let values = self.lower_value_expr_for_types(expr, &result_types, block)?;
                    if values.len() != result_types.len() {
                        return Err(self.error(
                            format!(
                                "return arity mismatch after semantic analysis: expected {}, got {}",
                                result_types.len(),
                                values.len()
                            ),
                            loc.clone().into(),
                        ));
                    }
                    let mut returned = Vec::with_capacity(values.len());
                    for (value, result_ty) in values.into_iter().zip(result_types) {
                        let value = self.coerce(value, result_ty, block, expr.loc())?;
                        returned.push(if self.scoped_processors.is_empty() {
                            value.value
                        } else {
                            self.snapshot(value, block, expr.loc()).value
                        });
                    }
                    self.finish_scoped_processors(0, block, loc.clone().into())?;
                    self.push_statement(
                        block,
                        StatementKind::Return { values: returned },
                        loc.clone().into(),
                    );
                    StatementFlow::Terminates
                }
                Stmt::If {
                    cond,
                    then_branch,
                    else_branch,
                    loc,
                } => {
                    let condition = self.lower_expr(cond, block)?;
                    let condition =
                        self.coerce(condition, PrimitiveType::Bool, block, cond.loc())?;
                    let outer_bindings = self.bindings.clone();
                    let mut then_block = MirBlock::default();
                    let then_flow =
                        self.lower_statements(then_branch, &mut then_block, continue_mode.clone())?;
                    let then_bindings = self.bindings.clone();
                    self.bindings = outer_bindings.clone();
                    let mut else_block = MirBlock::default();
                    let else_flow =
                        self.lower_statements(else_branch, &mut else_block, continue_mode.clone())?;
                    let else_bindings = self.bindings.clone();
                    match (then_flow, else_flow) {
                        (StatementFlow::Continues, StatementFlow::Terminates) => {
                            self.bindings = then_bindings;
                        }
                        (StatementFlow::Terminates, StatementFlow::Continues) => {
                            self.bindings = else_bindings;
                        }
                        (StatementFlow::Continues, StatementFlow::Continues) => {
                            self.merge_branch_scopes(
                                outer_bindings,
                                then_bindings,
                                else_bindings,
                                &mut then_block,
                                &mut else_block,
                                loc.clone().into(),
                            )?;
                        }
                        (StatementFlow::Terminates, StatementFlow::Terminates) => {
                            self.bindings = outer_bindings;
                        }
                    }
                    self.push_statement(
                        block,
                        StatementKind::If {
                            condition: condition.value,
                            then_block,
                            else_block,
                            settled_fallback: false,
                        },
                        loc.clone().into(),
                    );
                    if then_flow == StatementFlow::Terminates
                        && else_flow == StatementFlow::Terminates
                    {
                        StatementFlow::Terminates
                    } else {
                        StatementFlow::Continues
                    }
                }
                Stmt::While { cond, body, loc } => {
                    let outer_bindings = self.bindings.clone();
                    let mut loop_body = MirBlock::default();
                    let condition = self.lower_expr(cond, &mut loop_body)?;
                    let condition =
                        self.coerce(condition, PrimitiveType::Bool, &mut loop_body, cond.loc())?;
                    let mut then_block = MirBlock::default();
                    let first = self.scoped_processors.len();
                    self.processor_loop_scopes.push(first);
                    let flow = self.lower_statements(body, &mut then_block, ContinueMode::Plain)?;
                    self.processor_loop_scopes.pop();
                    if flow == StatementFlow::Continues {
                        self.finish_scoped_processors(first, &mut then_block, loc.clone().into())?;
                    }
                    self.bindings = outer_bindings;
                    let mut else_block = MirBlock::default();
                    self.push_statement(&mut else_block, StatementKind::Break, loc.clone().into());
                    if condition.value == Value::Constant(ScalarValue::Bool(true)) {
                        loop_body.statements.extend(then_block.statements);
                    } else {
                        self.push_statement(
                            &mut loop_body,
                            StatementKind::If {
                                condition: condition.value,
                                then_block,
                                else_block,
                                settled_fallback: false,
                            },
                            loc.clone().into(),
                        );
                    }
                    self.push_statement(
                        block,
                        StatementKind::Loop { body: loop_body },
                        loc.clone().into(),
                    );
                    StatementFlow::Continues
                }
                Stmt::For {
                    var,
                    var_ty,
                    step,
                    start,
                    end,
                    end_inclusive,
                    body,
                    loc,
                } => {
                    self.lower_for(
                        var,
                        *var_ty,
                        step.as_ref(),
                        start,
                        end,
                        *end_inclusive,
                        body,
                        loc.clone().into(),
                        block,
                    )?;
                    StatementFlow::Continues
                }
                Stmt::Break { loc } => {
                    if matches!(continue_mode, ContinueMode::None) {
                        return Err(
                            self.error("break reached MIR outside a loop", loc.clone().into())
                        );
                    }
                    if let Some(first) = self.processor_loop_scopes.last().copied() {
                        self.finish_scoped_processors(first, block, loc.clone().into())?;
                    }
                    self.push_statement(block, StatementKind::Break, loc.clone().into());
                    StatementFlow::Terminates
                }
                Stmt::Continue { loc } => {
                    if let Some(first) = self.processor_loop_scopes.last().copied() {
                        self.finish_scoped_processors(first, block, loc.clone().into())?;
                    }
                    match continue_mode.clone() {
                        ContinueMode::None => {
                            return Err(self
                                .error("continue reached MIR outside a loop", loc.clone().into()));
                        }
                        ContinueMode::Plain => {}
                        ContinueMode::For {
                            index,
                            step,
                            last,
                            source,
                        } => self.emit_for_latch(block, index, step, last, source),
                    }
                    self.push_statement(block, StatementKind::Continue, loc.clone().into());
                    StatementFlow::Terminates
                }
            };
            if flow == StatementFlow::Terminates {
                return Ok(flow);
            }
        }
        Ok(StatementFlow::Continues)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn lower_for(
        &mut self,
        variable: &str,
        induction_ty: PrimitiveType,
        step: Option<&Expr>,
        start: &Expr,
        end: &Expr,
        end_inclusive: bool,
        body: &[Stmt],
        location: SourceLoc,
        destination: &mut MirBlock,
    ) -> Result<(), MirLoweringError> {
        let start_value = self.lower_expr(start, destination)?;
        let start_value = self.coerce(start_value, induction_ty, destination, start.loc())?;

        let end_value = self.lower_expr(end, destination)?;
        let end_value = self.coerce(end_value, induction_ty, destination, end.loc())?;

        let unit_step = match induction_ty {
            PrimitiveType::I32 => ScalarValue::I32(1),
            PrimitiveType::I64 => ScalarValue::I64(1),
            _ => unreachable!("for induction types are restricted to integers"),
        };
        let step_value = if let Some(step) = step {
            let value = self.lower_expr(step, destination)?;
            self.coerce(value, induction_ty, destination, step.loc())?
        } else {
            LoweredValue {
                value: Value::Constant(unit_step),
                ty: induction_ty,
            }
        };
        let forward_unit_step = step_value.value == Value::Constant(unit_step);

        let static_plan = match (start_value.value, end_value.value, step_value.value) {
            (Value::Constant(start), Value::Constant(end), Value::Constant(step)) => {
                static_for_plan(start, end, step, end_inclusive)
            }
            _ => None,
        };
        if matches!(static_plan, Some(StaticForPlan::Empty)) {
            return Ok(());
        }
        let (start_value, end_value, step_value, last, body_range) = match static_plan {
            Some(StaticForPlan::NonEmpty { min, max, last }) => (
                start_value,
                end_value,
                step_value,
                Some(Value::Constant(last)),
                Some(onda_mir::IntegerRangeInvariant {
                    min,
                    max,
                    mode: onda_mir::IntegerRangeMode::Clamp,
                }),
            ),
            None => {
                let start_value = self.snapshot(start_value, destination, start.loc());
                let end_value = self.snapshot(end_value, destination, end.loc());
                let step_location = step.map_or(location.clone(), Expr::loc);
                let step_value = self.snapshot(step_value, destination, step_location);
                (start_value, end_value, step_value, None, None)
            }
            Some(StaticForPlan::Empty) => unreachable!("empty loops return above"),
        };

        let outer_bindings = self.bindings.clone();
        // The source-language loop variable and its induction counter retain
        // the selected integer width end to end. Constant loops stop at their
        // statically computed final iteration; dynamic loops retain ordinary
        // integer arithmetic without a hidden widening/narrowing path.
        let index = self.new_local(Some(format!("{variable}.$induction")), induction_ty);
        self.push_statement(
            destination,
            StatementKind::Assign {
                destination: Place::local(index),
                value: Rvalue::Use(start_value.value),
            },
            location.clone(),
        );

        let mut loop_body = MirBlock::default();
        if last.is_none() {
            self.emit_for_guard(
                &mut loop_body,
                index,
                end_value.value,
                step_value.value,
                end_inclusive,
                location.clone(),
            );
        }
        let body_index = self.new_local(
            Some(if forward_unit_step {
                format!("{variable}.$forward_body")
            } else {
                format!("{variable}.$body")
            }),
            induction_ty,
        );
        self.locals[body_index.index()].integer_range = body_range;
        self.push_statement(
            &mut loop_body,
            StatementKind::Assign {
                destination: Place::local(body_index),
                value: Rvalue::Use(Value::Local(index)),
            },
            location.clone(),
        );
        self.bindings.insert(
            variable.to_owned(),
            Binding::Local(body_index, induction_ty),
        );
        let first = self.scoped_processors.len();
        self.processor_loop_scopes.push(first);
        let body_flow = self.lower_statements(
            body,
            &mut loop_body,
            ContinueMode::For {
                index,
                step: step_value.value,
                last,
                source: location.clone(),
            },
        )?;
        self.processor_loop_scopes.pop();
        if body_flow == StatementFlow::Continues {
            self.finish_scoped_processors(first, &mut loop_body, location.clone())?;
            self.emit_for_latch(
                &mut loop_body,
                index,
                step_value.value,
                last,
                location.clone(),
            );
        }

        self.bindings = outer_bindings;
        self.push_statement(
            destination,
            StatementKind::Loop { body: loop_body },
            location,
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn merge_branch_scopes(
        &mut self,
        outer_bindings: HashMap<String, Binding>,
        mut then_bindings: HashMap<String, Binding>,
        mut else_bindings: HashMap<String, Binding>,
        then_block: &mut MirBlock,
        else_block: &mut MirBlock,
        location: SourceLoc,
    ) -> Result<(), MirLoweringError> {
        let mut merged_binding_names = then_bindings
            .keys()
            .filter(|name| !outer_bindings.contains_key(*name) && else_bindings.contains_key(*name))
            .cloned()
            .collect::<Vec<_>>();
        merged_binding_names.sort();

        let mut captures = self.preserve_processor_capture_roots(
            &mut then_bindings,
            &outer_bindings,
            &merged_binding_names,
        );
        captures.extend(self.preserve_processor_capture_roots(
            &mut else_bindings,
            &outer_bindings,
            &merged_binding_names,
        ));
        self.bindings = outer_bindings;
        self.bindings.extend(captures);
        let mut covered_binding_names = HashSet::new();
        for name in merged_binding_names {
            if covered_binding_names.contains(&name) {
                continue;
            }
            let Some(then_binding) = then_bindings.get(&name).cloned() else {
                continue;
            };
            let Some(else_binding) = else_bindings.get(&name).cloned() else {
                continue;
            };
            if let Some(binding) = self.reconcile_branch_binding(
                &name,
                then_binding,
                else_binding,
                then_block,
                else_block,
                location.clone(),
            )? {
                covered_binding_names.extend(self.bind_joined_struct_array_leaves(
                    &name,
                    &binding,
                    location.clone(),
                )?);
                self.bindings.insert(name, binding);
            }
        }

        Ok(())
    }

    pub(super) fn reconcile_branch_binding(
        &mut self,
        name: &str,
        then_binding: Binding,
        else_binding: Binding,
        then_block: &mut MirBlock,
        else_block: &mut MirBlock,
        location: SourceLoc,
    ) -> Result<Option<Binding>, MirLoweringError> {
        if let Some(binding) = self.join_scalar_references(
            &then_binding,
            &else_binding,
            then_block,
            else_block,
            location.clone(),
        )? {
            return Ok(Some(binding));
        }
        if let Some(binding) = self.join_array_references(
            &then_binding,
            &else_binding,
            then_block,
            else_block,
            location.clone(),
        )? {
            return Ok(Some(binding));
        }
        if let Some(binding) = self.join_struct_array_references(
            &then_binding,
            &else_binding,
            then_block,
            else_block,
            location.clone(),
        )? {
            return Ok(Some(binding));
        }
        match (then_binding, else_binding) {
            (Binding::Local(then_local, then_ty), Binding::Local(else_local, else_ty)) => self
                .reconcile_branch_scalar(
                    name, then_local, then_ty, else_local, else_ty, then_block, else_block,
                    location,
                )
                .map(|binding| binding.map(|(local, ty)| Binding::Local(local, ty))),
            (Binding::Tuple(then_values), Binding::Tuple(else_values))
                if then_values.len() == else_values.len()
                    && then_values.iter().zip(&else_values).all(
                        |((_, then_ty), (_, else_ty))| {
                            merge_inferred_return_types(*then_ty, *else_ty).is_some()
                        },
                    ) =>
            {
                let mut joined = Vec::with_capacity(then_values.len());
                for (index, ((then_local, then_ty), (else_local, else_ty))) in
                    then_values.into_iter().zip(else_values).enumerate()
                {
                    let component_name = format!("{name}.{index}");
                    let Some(component) = self.reconcile_branch_scalar(
                        &component_name,
                        then_local,
                        then_ty,
                        else_local,
                        else_ty,
                        then_block,
                        else_block,
                        location.clone(),
                    )?
                    else {
                        return Ok(None);
                    };
                    joined.push(component);
                }
                Ok(Some(Binding::Tuple(joined)))
            }
            (
                Binding::TupleSliceElementAlias(then_values),
                Binding::TupleSliceElementAlias(else_values),
            ) if then_values.len() == else_values.len()
                && then_values
                    .iter()
                    .zip(&else_values)
                    .all(|((_, then_ty, _), (_, else_ty, _))| then_ty == else_ty) =>
            {
                let mut joined = Vec::with_capacity(then_values.len());
                for ((then_slice, element, then_index), (else_slice, _, else_index)) in
                    then_values.into_iter().zip(else_values)
                {
                    let Some(Binding::SliceElementAlias {
                        slice,
                        element,
                        index,
                    }) = self.join_scalar_references(
                        &Binding::SliceElementAlias {
                            slice: then_slice,
                            element,
                            index: then_index,
                        },
                        &Binding::SliceElementAlias {
                            slice: else_slice,
                            element,
                            index: else_index,
                        },
                        then_block,
                        else_block,
                        location.clone(),
                    )?
                    else {
                        return Ok(None);
                    };
                    joined.push((slice, element, index));
                }
                Ok(Some(Binding::TupleSliceElementAlias(joined)))
            }
            (
                Binding::StructView {
                    struct_name: then_struct,
                    processor: then_processor,
                },
                Binding::StructView {
                    struct_name: else_struct,
                    processor: else_processor,
                },
            ) if then_struct == else_struct => {
                let processor = self.join_processor_views(
                    then_processor.as_ref(),
                    else_processor.as_ref(),
                    then_block,
                    else_block,
                    location.clone(),
                )?;
                Ok(Some(Binding::StructView {
                    struct_name: then_struct,
                    processor,
                }))
            }
            (
                Binding::StructArrayStorage { struct_name, len },
                Binding::StructArrayStorage {
                    struct_name: other_struct,
                    len: other_len,
                },
            ) if struct_name == other_struct && len == other_len => {
                Ok(Some(Binding::StructArrayStorage { struct_name, len }))
            }
            _ => Ok(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn reconcile_branch_scalar(
        &mut self,
        name: &str,
        then_local: LocalId,
        then_ty: PrimitiveType,
        else_local: LocalId,
        else_ty: PrimitiveType,
        then_block: &mut MirBlock,
        else_block: &mut MirBlock,
        location: SourceLoc,
    ) -> Result<Option<(LocalId, PrimitiveType)>, MirLoweringError> {
        if self.locals[then_local.index()].integer_range
            != self.locals[else_local.index()].integer_range
        {
            return Err(self.error(
                format!(
                    "binding '{name}' reached MIR lowering with incompatible branch integer range contracts"
                ),
                location,
            ));
        }
        if then_ty == else_ty && self.local_types_match(then_local, else_local) {
            self.copy_branch_local(else_block, then_local, else_local, location);
            return Ok(Some((then_local, then_ty)));
        }
        let Some(joined_ty) = merge_inferred_return_types(then_ty, else_ty) else {
            return Ok(None);
        };
        let joined_local = self.new_local(Some(name.to_owned()), joined_ty);
        let then_value = self.coerce(
            LoweredValue {
                value: Value::Local(then_local),
                ty: then_ty,
            },
            joined_ty,
            then_block,
            location.clone(),
        )?;
        self.assign_value(then_block, joined_local, then_value.value, location.clone());
        let else_value = self.coerce(
            LoweredValue {
                value: Value::Local(else_local),
                ty: else_ty,
            },
            joined_ty,
            else_block,
            location.clone(),
        )?;
        self.assign_value(else_block, joined_local, else_value.value, location);
        Ok(Some((joined_local, joined_ty)))
    }

    pub(super) fn local_types_match(&self, lhs: LocalId, rhs: LocalId) -> bool {
        self.locals.get(lhs.index()).map(|local| local.ty)
            == self.locals.get(rhs.index()).map(|local| local.ty)
    }

    pub(super) fn copy_branch_local(
        &mut self,
        block: &mut MirBlock,
        destination: LocalId,
        source: LocalId,
        location: SourceLoc,
    ) {
        if destination != source {
            self.assign_value(block, destination, Value::Local(source), location);
        }
    }

    pub(super) fn emit_for_guard(
        &mut self,
        block: &mut MirBlock,
        index: LocalId,
        end: Value,
        step: Value,
        inclusive: bool,
        location: SourceLoc,
    ) {
        let zero = Value::Constant(match self.types[self.locals[index.index()].ty.index()] {
            MirType::Scalar(ScalarType::I32) => ScalarValue::I32(0),
            MirType::Scalar(ScalarType::I64) => ScalarValue::I64(0),
            _ => unreachable!("for induction locals are restricted to integers"),
        });
        let step_positive =
            self.compare_value(block, CompareOp::Greater, step, zero, location.clone());

        let mut positive = MirBlock::default();
        let positive_bound = self.compare_value(
            &mut positive,
            if inclusive {
                CompareOp::LessEqual
            } else {
                CompareOp::Less
            },
            Value::Local(index),
            end,
            location.clone(),
        );
        self.push_guard_or_break(&mut positive, positive_bound, location.clone());

        let mut non_positive = MirBlock::default();
        let step_negative = self.compare_value(
            &mut non_positive,
            CompareOp::Less,
            step,
            zero,
            location.clone(),
        );
        let mut negative = MirBlock::default();
        let negative_bound = self.compare_value(
            &mut negative,
            if inclusive {
                CompareOp::GreaterEqual
            } else {
                CompareOp::Greater
            },
            Value::Local(index),
            end,
            location.clone(),
        );
        self.push_guard_or_break(&mut negative, negative_bound, location.clone());
        let mut zero_step = MirBlock::default();
        self.push_statement(&mut zero_step, StatementKind::Break, location.clone());
        self.push_statement(
            &mut non_positive,
            StatementKind::If {
                condition: step_negative,
                then_block: negative,
                else_block: zero_step,
                settled_fallback: false,
            },
            location.clone(),
        );

        self.push_statement(
            block,
            StatementKind::If {
                condition: step_positive,
                then_block: positive,
                else_block: non_positive,
                settled_fallback: false,
            },
            location,
        );
    }

    pub(super) fn push_guard_or_break(
        &mut self,
        block: &mut MirBlock,
        condition: Value,
        location: SourceLoc,
    ) {
        let mut failed = MirBlock::default();
        self.push_statement(&mut failed, StatementKind::Break, location.clone());
        self.push_statement(
            block,
            StatementKind::If {
                condition,
                then_block: MirBlock::default(),
                else_block: failed,
                settled_fallback: false,
            },
            location,
        );
    }

    pub(super) fn emit_for_latch(
        &mut self,
        block: &mut MirBlock,
        index: LocalId,
        step: Value,
        last: Option<Value>,
        location: SourceLoc,
    ) {
        let mut increment = MirBlock::default();
        self.push_statement(
            &mut increment,
            StatementKind::Assign {
                destination: Place::local(index),
                value: Rvalue::Binary {
                    op: MirBinaryOp::Add,
                    lhs: Value::Local(index),
                    rhs: step,
                },
            },
            location.clone(),
        );
        let Some(last) = last else {
            block.statements.extend(increment.statements);
            return;
        };
        let at_last = self.compare_value(
            block,
            CompareOp::Equal,
            Value::Local(index),
            last,
            location.clone(),
        );
        let mut finished = MirBlock::default();
        self.push_statement(&mut finished, StatementKind::Break, location.clone());
        self.push_statement(
            block,
            StatementKind::If {
                condition: at_last,
                then_block: finished,
                else_block: increment,
                settled_fallback: false,
            },
            location,
        );
    }
}
