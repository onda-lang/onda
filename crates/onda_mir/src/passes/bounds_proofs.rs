use crate::{
    Block, BoundsMode, CallArgument, Function, FunctionId, FunctionRangeAnalysis, Place, PlaceBase,
    Projection, Rvalue, ScalarValue, StatementKind, Type, TypeId, Value,
};

use super::PassStats;

mod accesses;
mod float_casts;
mod relations;
mod views;

pub(super) fn eliminate_proven_bounds_checks(
    program: &mut crate::Program,
    stats: &mut PassStats,
) -> bool {
    let mut changed = false;
    let program_ranges = crate::analyze_program_integer_ranges(program);
    let memory = crate::analyze_memory(program);
    for function_index in 0..program.functions.len() {
        let function_id = FunctionId::new(function_index as u32);
        let ranges = program_ranges
            .function(function_id)
            .expect("program range analysis covers every MIR function");
        let mut slice_lengths = fixed_slice_lengths(&program.functions[function_index]);
        for (index, length) in slice_lengths.iter_mut().enumerate() {
            if let Some(known) = memory
                .slice(function_id, Value::Local(crate::LocalId::new(index as u32)))
                .and_then(views::contiguous_length)
            {
                *length = Some(known);
            }
        }
        let mut body = std::mem::take(&mut program.functions[function_index].body);
        let context = Context {
            program,
            function: &program.functions[function_index],
            ranges,
            slice_lengths,
            memory: &memory,
            function_id,
        };
        let simplifications_before = stats.algebraic_simplifications;
        let eliminated =
            prove_block(&context, &mut body, stats) + relations::eliminate(&context, &mut body);
        let cast_clamps = float_casts::canonicalize(&context, &mut body);
        program.functions[function_index].body = body;
        stats.eliminated_bounds_checks = stats.eliminated_bounds_checks.saturating_add(eliminated);
        stats.algebraic_simplifications =
            stats.algebraic_simplifications.saturating_add(cast_clamps);
        changed |= eliminated != 0
            || cast_clamps != 0
            || stats.algebraic_simplifications != simplifications_before;
    }
    changed
}

struct Context<'a> {
    program: &'a crate::Program,
    function: &'a Function,
    ranges: &'a FunctionRangeAnalysis,
    slice_lengths: Vec<Option<u32>>,
    memory: &'a crate::MemoryAnalysis,
    function_id: FunctionId,
}

/// A descriptor assigned once has a stable shape even when its elements are
/// mutable. Multiple definitions or address escapes discard the proof.
fn fixed_slice_lengths(function: &Function) -> Vec<Option<u32>> {
    fn scan(block: &Block, writes: &mut [u32], lengths: &mut [Option<u32>]) {
        for statement in &block.statements {
            match &statement.kind {
                StatementKind::Assign {
                    destination:
                        Place {
                            base: PlaceBase::Local(local),
                            projections,
                        },
                    value,
                } if projections.is_empty() => {
                    writes[local.index()] = writes[local.index()].saturating_add(1);
                    lengths[local.index()] = match value {
                        Rvalue::MakeSlice {
                            len: Value::Constant(ScalarValue::I32(len)),
                            bounds: BoundsMode::Checked | BoundsMode::Unchecked,
                            ..
                        } => u32::try_from(*len).ok(),
                        _ => None,
                    };
                }
                StatementKind::Call { results, args, .. } => {
                    for local in results {
                        writes[local.index()] = 2;
                    }
                    for argument in args {
                        if let CallArgument::Place(Place {
                            base: PlaceBase::Local(local),
                            ..
                        }) = argument
                        {
                            writes[local.index()] = 2;
                        }
                    }
                }
                StatementKind::If {
                    then_block,
                    else_block,
                    ..
                } => {
                    scan(then_block, writes, lengths);
                    scan(else_block, writes, lengths);
                }
                StatementKind::Loop { body } => scan(body, writes, lengths),
                _ => {}
            }
        }
    }
    let mut writes = vec![0; function.locals.len()];
    let mut lengths = vec![None; function.locals.len()];
    scan(&function.body, &mut writes, &mut lengths);
    for (count, length) in writes.into_iter().zip(&mut lengths) {
        if count != 1 {
            *length = None;
        }
    }
    lengths
}

fn slice_length(context: &Context<'_>, value: Value) -> Option<u32> {
    match value {
        Value::Local(local) => context.slice_lengths.get(local.index()).copied().flatten(),
        _ => None,
    }
}

fn prove_block(context: &Context<'_>, block: &mut Block, stats: &mut PassStats) -> u64 {
    let mut eliminated = 0;
    for statement in &mut block.statements {
        accesses::visit(context, &mut statement.kind, &mut |index, limit, bounds| {
            let len = match limit {
                accesses::Limit::Fixed(len) => Some(len),
                accesses::Limit::Slice(slice) => slice_length(context, slice),
                accesses::Limit::Value(length) => {
                    value_range(context, length).and_then(|range| u32::try_from(range.min()).ok())
                }
            };
            if let Some(len) = len {
                eliminated += prove_index(context, index, len, bounds);
            }
        });
        match &mut statement.kind {
            StatementKind::Assign { value, .. } => {
                eliminated += views::simplify(context, value, stats);
                if let Some(original) = redundant_normalization_operand(context, value) {
                    *value = Rvalue::Use(original);
                    eliminated += 1;
                } else if let Some(original) = redundant_integer_extremum_operand(context, value) {
                    *value = Rvalue::Use(original);
                    stats.algebraic_simplifications =
                        stats.algebraic_simplifications.saturating_add(1);
                } else if let Rvalue::Cast {
                    value: src,
                    to,
                    exact_int,
                } = value
                {
                    if !*exact_int && matches!(to, crate::ScalarType::I32 | crate::ScalarType::I64)
                    {
                        let from = match *src {
                            Value::Constant(ScalarValue::F32(_)) => Some(crate::ScalarType::F32),
                            Value::Constant(ScalarValue::F64(_)) => Some(crate::ScalarType::F64),
                            Value::Local(local) => {
                                match context.program.types
                                    [context.function.locals[local.index()].ty.index()]
                                {
                                    Type::Scalar(
                                        s @ (crate::ScalarType::F32 | crate::ScalarType::F64),
                                    ) => Some(s),
                                    _ => None,
                                }
                            }
                            _ => None,
                        };
                        if let Some(from) = from {
                            let bounds = match *src {
                                Value::Constant(c) => crate::FloatBounds::from_scalar(c),
                                Value::Local(local) => context.ranges.float_local(local),
                            };
                            if crate::cast_fits_exact_int(bounds, from, *to) {
                                *exact_int = true;
                                eliminated += 1;
                            }
                        }
                    }
                }
            }
            StatementKind::If {
                then_block,
                else_block,
                ..
            } => {
                eliminated += prove_block(context, then_block, stats);
                eliminated += prove_block(context, else_block, stats);
            }
            StatementKind::Loop { body } => eliminated += prove_block(context, body, stats),
            _ => {}
        }
    }
    eliminated
}

fn redundant_normalization_operand(context: &Context<'_>, value: &Rvalue) -> Option<Value> {
    let Rvalue::Intrinsic { intrinsic, args } = value else {
        return None;
    };
    if !matches!(
        intrinsic,
        crate::Intrinsic::RangeClamp | crate::Intrinsic::RangeWrap
    ) || args.len() != 3
    {
        return None;
    }

    let operand = value_range(context, args[0])?;
    let lower = value_range(context, args[1])?;
    let upper = value_range(context, args[2])?;
    (operand.scalar() == lower.scalar()
        && lower.scalar() == upper.scalar()
        && lower.min() == lower.max()
        && upper.min() == upper.max()
        && operand.min() >= lower.min()
        && operand.max() <= upper.max())
    .then_some(args[0])
}

fn redundant_integer_extremum_operand(context: &Context<'_>, value: &Rvalue) -> Option<Value> {
    let Rvalue::Intrinsic { intrinsic, args } = value else {
        return None;
    };
    if !matches!(intrinsic, crate::Intrinsic::Min | crate::Intrinsic::Max) || args.len() != 2 {
        return None;
    }
    let lhs = value_range(context, args[0])?;
    let rhs = value_range(context, args[1])?;
    if lhs.scalar() != rhs.scalar() {
        return None;
    }
    match intrinsic {
        crate::Intrinsic::Min => {
            if lhs.max() <= rhs.min() {
                Some(args[0])
            } else if rhs.max() <= lhs.min() {
                Some(args[1])
            } else {
                None
            }
        }
        crate::Intrinsic::Max => {
            if lhs.min() >= rhs.max() {
                Some(args[0])
            } else if rhs.min() >= lhs.max() {
                Some(args[1])
            } else {
                None
            }
        }
        _ => None,
    }
}

fn prove_index(context: &Context<'_>, index: Value, len: u32, bounds: &mut BoundsMode) -> u64 {
    if *bounds == BoundsMode::Unchecked || len == 0 {
        return 0;
    }
    let in_bounds = value_range(context, index).is_some_and(|range| {
        range.is_nonnegative() && u64::try_from(range.max()).is_ok_and(|max| max < u64::from(len))
    });
    if in_bounds {
        *bounds = BoundsMode::Unchecked;
        1
    } else {
        0
    }
}

fn value_range(context: &Context<'_>, value: Value) -> Option<crate::IntegerRange> {
    match value {
        Value::Constant(ScalarValue::I32(value)) => {
            crate::IntegerRange::new(crate::ScalarType::I32, i64::from(value), i64::from(value))
        }
        Value::Constant(ScalarValue::I64(value)) => {
            crate::IntegerRange::new(crate::ScalarType::I64, value, value)
        }
        Value::Constant(_) => None,
        Value::Local(local) => context.ranges.local(local),
    }
}

fn base_type(context: &Context<'_>, base: PlaceBase) -> Option<TypeId> {
    match base {
        PlaceBase::Local(local) => context
            .function
            .locals
            .get(local.index())
            .map(|local| local.ty),
        PlaceBase::Parameter(parameter) => context
            .function
            .params
            .get(parameter.index())
            .map(|parameter| parameter.ty),
        PlaceBase::State(state) => context
            .program
            .state
            .get(state.index())
            .map(|state| state.ty),
        PlaceBase::Param(param) => context
            .program
            .interface
            .params
            .get(param.index())
            .map(|param| param.ty),
        PlaceBase::EventParam(parameter) => {
            let crate::FunctionKind::Event(event) = context.function.kind else {
                return None;
            };
            context
                .program
                .interface
                .events
                .get(event.index())?
                .params
                .get(parameter.index())
                .map(|parameter| parameter.ty)
        }
    }
}

fn place_type(context: &Context<'_>, place: &Place) -> Option<TypeId> {
    context.program.place_type(context.function, place)
}

fn array_len(program: &crate::Program, ty: TypeId) -> Option<u32> {
    match program.types.get(ty.index())? {
        Type::Array { len, .. } => Some(*len),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        AccessMode, BufferChannels, BufferId, BufferParamRef, BufferRef, CompileConfig, Function,
        FunctionAttributes, FunctionId, FunctionKind, FunctionParam, IntegerRangeInvariant,
        IntegerRangeMode, Intrinsic, Local, LocalId, ParameterId, PassingMode, Program, ScalarType,
        SourceSpan, Statement, Type,
    };

    use super::*;

    #[test]
    fn fixed_slice_proofs_exclude_clamped_and_empty_descriptors() {
        for creation in [
            BoundsMode::Clamp,
            BoundsMode::Checked,
            BoundsMode::Unchecked,
        ] {
            for len in [0, 2] {
                for reassigned in [false, true] {
                    let mut program = Program::new(
                        CompileConfig {
                            sample_rate: 48_000.0,
                            block_size: 1,
                        },
                        FunctionId::new(0),
                        FunctionId::new(0),
                    );
                    program.types = vec![
                        Type::Scalar(ScalarType::I32),
                        Type::Slice {
                            element: ScalarType::I32,
                            access: AccessMode::ReadWrite,
                        },
                    ];
                    let descriptor = Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(0)),
                            value: Rvalue::MakeSlice {
                                source: crate::SliceSource::Place(Place {
                                    base: PlaceBase::Parameter(ParameterId::new(0)),
                                    projections: vec![],
                                }),
                                start: Value::Constant(ScalarValue::I32(0)),
                                len: Value::Constant(ScalarValue::I32(len)),
                                bounds: creation,
                                access: AccessMode::ReadWrite,
                            },
                        },
                    };
                    let mut statements = vec![
                        descriptor.clone(),
                        Statement {
                            source: SourceSpan::UNKNOWN,
                            kind: StatementKind::Assign {
                                destination: Place::local(LocalId::new(1)),
                                value: Rvalue::SliceLoad {
                                    slice: Value::Local(LocalId::new(0)),
                                    index: Value::Constant(ScalarValue::I32(1)),
                                    bounds: BoundsMode::Clamp,
                                },
                            },
                        },
                        Statement {
                            source: SourceSpan::UNKNOWN,
                            kind: StatementKind::SliceStore {
                                slice: Value::Local(LocalId::new(0)),
                                index: Value::Constant(ScalarValue::I32(1)),
                                value: Value::Constant(ScalarValue::I32(3)),
                                bounds: BoundsMode::Checked,
                            },
                        },
                    ];
                    if reassigned {
                        statements.push(descriptor);
                    }
                    program.functions.push(Function {
                        name: "slice_proof".into(),
                        kind: FunctionKind::User,
                        attributes: FunctionAttributes::default(),
                        params: vec![FunctionParam {
                            name: "source".into(),
                            ty: TypeId::new(1),
                            mode: PassingMode::Value,
                            integer_range: None,
                        }],
                        results: vec![],
                        locals: vec![
                            Local {
                                name: None,
                                ty: TypeId::new(1),
                                integer_range: None,
                            },
                            Local {
                                name: None,
                                ty: TypeId::new(0),
                                integer_range: None,
                            },
                        ],
                        body: Block { statements },
                        source: SourceSpan::UNKNOWN,
                    });
                    let mut stats = PassStats::default();
                    // A later reassignment cannot invalidate a proof for an
                    // earlier access; the relational pass tracks value versions.
                    let proven = creation != BoundsMode::Clamp && len == 2;
                    assert_eq!(
                        eliminate_proven_bounds_checks(&mut program, &mut stats),
                        proven
                    );
                    assert_eq!(stats.eliminated_bounds_checks, if proven { 2 } else { 0 });
                }
            }
        }
    }

    #[test]
    fn eliminates_redundant_normalization_and_fixed_buffer_selectors() {
        let i32_ty = TypeId::new(0);
        let buffer_span_ty = TypeId::new(1);
        let selector_range = IntegerRangeInvariant {
            min: ScalarValue::I32(0),
            max: ScalarValue::I32(3),
            mode: IntegerRangeMode::Wrap,
        };
        let mut function = Function {
            name: "proofs".to_owned(),
            kind: FunctionKind::User,
            attributes: FunctionAttributes::default(),
            params: vec![FunctionParam {
                integer_range: None,
                name: "buffers".to_owned(),
                ty: buffer_span_ty,
                mode: PassingMode::Value,
            }],
            results: Vec::new(),
            locals: vec![
                Local {
                    integer_range: Some(selector_range),
                    name: Some("selector".to_owned()),
                    ty: i32_ty,
                },
                Local {
                    integer_range: None,
                    name: None,
                    ty: i32_ty,
                },
                Local {
                    integer_range: None,
                    name: None,
                    ty: i32_ty,
                },
                Local {
                    integer_range: None,
                    name: None,
                    ty: i32_ty,
                },
                Local {
                    integer_range: None,
                    name: None,
                    ty: i32_ty,
                },
            ],
            body: Block {
                statements: vec![
                    assign_intrinsic(LocalId::new(1), Intrinsic::RangeClamp),
                    assign_intrinsic(LocalId::new(2), Intrinsic::RangeWrap),
                    Statement {
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(3)),
                            value: Rvalue::BufferSamples(BufferRef::ArrayElement {
                                first: BufferId::new(0),
                                len: 4,
                                selector: Value::Local(LocalId::new(0)),
                                bounds: BoundsMode::Clamp,
                            }),
                        },
                        source: SourceSpan::UNKNOWN,
                    },
                    Statement {
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(4)),
                            value: Rvalue::BufferParamSamples(BufferParamRef::ArrayElement {
                                span: ParameterId::new(0),
                                selector: Value::Local(LocalId::new(0)),
                                bounds: BoundsMode::Checked,
                            }),
                        },
                        source: SourceSpan::UNKNOWN,
                    },
                ],
            },
            source: SourceSpan::UNKNOWN,
        };
        let mut program = Program::new(
            CompileConfig {
                sample_rate: 48_000.0,
                block_size: 64,
            },
            FunctionId::new(0),
            FunctionId::new(0),
        );
        program.types = vec![
            Type::Scalar(ScalarType::I32),
            Type::BufferSpan {
                element: ScalarType::F32,
                channels: BufferChannels::Static(1),
                access: AccessMode::ReadOnly,
                len: 4,
            },
        ];
        program.functions.push(function.clone());

        let mut stats = super::super::PassStats::default();
        assert!(eliminate_proven_bounds_checks(&mut program, &mut stats));
        assert_eq!(stats.eliminated_bounds_checks, 4);
        function = program
            .functions
            .pop()
            .expect("proof function should remain");

        for statement in &function.body.statements[..2] {
            let StatementKind::Assign {
                value: Rvalue::Use(Value::Local(local)),
                ..
            } = statement.kind
            else {
                panic!("redundant integer normalization should become a direct use")
            };
            assert_eq!(local, LocalId::new(0));
        }
        let StatementKind::Assign {
            value:
                Rvalue::BufferSamples(BufferRef::ArrayElement {
                    bounds: buffer_bounds,
                    ..
                }),
            ..
        } = function.body.statements[2].kind
        else {
            panic!("expected fixed interface-buffer selector")
        };
        let StatementKind::Assign {
            value:
                Rvalue::BufferParamSamples(BufferParamRef::ArrayElement {
                    bounds: parameter_bounds,
                    ..
                }),
            ..
        } = function.body.statements[3].kind
        else {
            panic!("expected fixed buffer-parameter selector")
        };
        assert_eq!(buffer_bounds, BoundsMode::Unchecked);
        assert_eq!(parameter_bounds, BoundsMode::Unchecked);
    }

    fn assign_intrinsic(destination: LocalId, intrinsic: Intrinsic) -> Statement {
        Statement {
            kind: StatementKind::Assign {
                destination: Place::local(destination),
                value: Rvalue::Intrinsic {
                    intrinsic,
                    args: vec![
                        Value::Local(LocalId::new(0)),
                        Value::Constant(ScalarValue::I32(0)),
                        Value::Constant(ScalarValue::I32(3)),
                    ],
                },
            },
            source: SourceSpan::UNKNOWN,
        }
    }

    #[test]
    fn float_bounds_proves_cast_array_index_and_canonicalizes_zero_floor_clamp() {
        let f32_ty = TypeId::new(0);
        let i32_ty = TypeId::new(1);
        let arr_ty = TypeId::new(2);
        let mut program = Program::new(
            CompileConfig {
                sample_rate: 48_000.0,
                block_size: 64,
            },
            FunctionId::new(0),
            FunctionId::new(1),
        );
        program.types = vec![
            Type::Scalar(ScalarType::F32),
            Type::Scalar(ScalarType::I32),
            Type::Array {
                element: f32_ty,
                len: 16,
            },
        ];
        program.state.push(crate::StateSlot {
            integer_range: None,
            name: "buf".into(),
            ty: arr_ty,
            persistence: crate::StatePersistence::Snapshot,
            authored: true,
            pinned: false,
        });
        let init = Function {
            name: "init".into(),
            kind: FunctionKind::Init,
            attributes: FunctionAttributes::default(),
            params: vec![],
            results: vec![],
            locals: vec![],
            body: Block::default(),
            source: SourceSpan::UNKNOWN,
        };
        let process = Function {
            name: "process".into(),
            kind: FunctionKind::Process,
            attributes: FunctionAttributes::default(),
            params: crate::process_function_params(i32_ty),
            results: vec![],
            locals: vec![],
            body: Block::default(),
            source: SourceSpan::UNKNOWN,
        };
        let helper = Function {
            name: "lookup".into(),
            kind: FunctionKind::User,
            attributes: FunctionAttributes::default(),
            params: vec![FunctionParam {
                integer_range: None,
                name: "x".into(),
                ty: f32_ty,
                mode: PassingMode::Value,
            }],
            results: vec![f32_ty],
            locals: vec![
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                },
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                },
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                },
                Local {
                    name: None,
                    ty: i32_ty,
                    integer_range: None,
                },
                Local {
                    name: None,
                    ty: i32_ty,
                    integer_range: None,
                },
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                },
            ],
            body: Block {
                statements: vec![
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(0)),
                            value: Rvalue::Load(Place {
                                base: PlaceBase::Parameter(ParameterId::new(0)),
                                projections: vec![],
                            }),
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(1)),
                            value: Rvalue::Intrinsic {
                                intrinsic: Intrinsic::Max,
                                args: vec![
                                    Value::Local(LocalId::new(0)),
                                    Value::Constant(ScalarValue::F32(0.0)),
                                ],
                            },
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(2)),
                            value: Rvalue::Intrinsic {
                                intrinsic: Intrinsic::Min,
                                args: vec![
                                    Value::Local(LocalId::new(1)),
                                    Value::Constant(ScalarValue::F32(15.0)),
                                ],
                            },
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(3)),
                            value: Rvalue::Cast {
                                value: Value::Local(LocalId::new(2)),
                                to: ScalarType::I32,
                                exact_int: false,
                            },
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(4)),
                            value: Rvalue::Intrinsic {
                                intrinsic: Intrinsic::Min,
                                args: vec![
                                    Value::Local(LocalId::new(3)),
                                    Value::Constant(ScalarValue::I32(15)),
                                ],
                            },
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(5)),
                            value: Rvalue::Load(Place {
                                base: PlaceBase::State(crate::StateId::new(0)),
                                projections: vec![Projection::Index {
                                    index: Value::Local(LocalId::new(4)),
                                    bounds: BoundsMode::Clamp,
                                }],
                            }),
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Return {
                            values: vec![Value::Local(LocalId::new(5))],
                        },
                    },
                ],
            },
            source: SourceSpan::UNKNOWN,
        };
        program.functions = vec![init, process, helper];
        // Make `lookup` reachable from `process` so `optimize` retains it.
        program.functions[1].locals.push(Local {
            name: None,
            ty: f32_ty,
            integer_range: None,
        });
        program.functions[1].body.statements.push(Statement {
            source: SourceSpan::UNKNOWN,
            kind: StatementKind::Call {
                results: vec![LocalId::new(0)],
                function: FunctionId::new(2),
                args: vec![CallArgument::Value(Value::Constant(ScalarValue::F32(3.5)))],
            },
        });
        // Prevent constant specialization of `x` by adding a second distinct call.
        program.functions[1].body.statements.push(Statement {
            source: SourceSpan::UNKNOWN,
            kind: StatementKind::Call {
                results: vec![LocalId::new(0)],
                function: FunctionId::new(2),
                args: vec![CallArgument::Value(Value::Constant(ScalarValue::F32(7.5)))],
            },
        });

        let validated = crate::validate_owned(program).expect("valid test MIR");
        let (optimized, _) = crate::optimize(validated).expect("optimize succeeds");
        let helper_fn = &optimized.as_program().functions[2];
        let helper_ranges = optimized
            .ranges()
            .function(FunctionId::new(2))
            .expect("ranges exist");

        let mut saw_range_clamp = false;
        let mut saw_unchecked_load = false;
        let mut saw_int_min = false;
        for stmt in &helper_fn.body.statements {
            if let StatementKind::Assign { destination, value } = &stmt.kind {
                if let Rvalue::Intrinsic {
                    intrinsic: Intrinsic::RangeClamp,
                    ..
                } = value
                {
                    saw_range_clamp = true;
                    if let PlaceBase::Local(local) = destination.base {
                        assert!(crate::cast_fits_exact_int(
                            helper_ranges.float_local(local),
                            ScalarType::F32,
                            ScalarType::I32
                        ));
                    }
                }
                if let Rvalue::Intrinsic {
                    intrinsic: Intrinsic::Min,
                    ..
                } = value
                {
                    saw_int_min = true;
                }
                if let Rvalue::Load(place) = value {
                    if let Some(Projection::Index { bounds, .. }) = place.projections.first() {
                        assert_eq!(*bounds, BoundsMode::Unchecked);
                        saw_unchecked_load = true;
                    }
                }
            }
        }
        assert!(
            saw_range_clamp,
            "expected min(max(x, 0.0), 15.0) -> range_clamp"
        );
        assert!(
            !saw_int_min,
            "redundant integer min(idx, 15) should be simplified away"
        );
        assert!(
            saw_unchecked_load,
            "float-cast array index should be proven BoundsMode::Unchecked"
        );
    }

    #[test]
    fn nonzero_floor_float_clamp_preserves_nan_zero_semantics() {
        let f32_ty = TypeId::new(0);
        let i32_ty = TypeId::new(1);
        let mut program = Program::new(
            CompileConfig {
                sample_rate: 48_000.0,
                block_size: 64,
            },
            FunctionId::new(0),
            FunctionId::new(0),
        );
        program.types = vec![Type::Scalar(ScalarType::F32), Type::Scalar(ScalarType::I32)];
        program.functions.push(Function {
            name: "neg_clamp".into(),
            kind: FunctionKind::User,
            attributes: FunctionAttributes::default(),
            params: vec![FunctionParam {
                integer_range: None,
                name: "x".into(),
                ty: f32_ty,
                mode: PassingMode::Value,
            }],
            results: vec![i32_ty],
            locals: vec![
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                },
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                },
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                },
                Local {
                    name: None,
                    ty: i32_ty,
                    integer_range: None,
                },
            ],
            body: Block {
                statements: vec![
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(0)),
                            value: Rvalue::Load(Place {
                                base: PlaceBase::Parameter(ParameterId::new(0)),
                                projections: vec![],
                            }),
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(1)),
                            value: Rvalue::Intrinsic {
                                intrinsic: Intrinsic::Max,
                                args: vec![
                                    Value::Local(LocalId::new(0)),
                                    Value::Constant(ScalarValue::F32(-1.0)),
                                ],
                            },
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(2)),
                            value: Rvalue::Intrinsic {
                                intrinsic: Intrinsic::Min,
                                args: vec![
                                    Value::Local(LocalId::new(1)),
                                    Value::Constant(ScalarValue::F32(15.0)),
                                ],
                            },
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(3)),
                            value: Rvalue::Cast {
                                value: Value::Local(LocalId::new(2)),
                                to: ScalarType::I32,
                                exact_int: false,
                            },
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Return {
                            values: vec![Value::Local(LocalId::new(3))],
                        },
                    },
                ],
            },
            source: SourceSpan::UNKNOWN,
        });
        let mut stats = PassStats::default();
        eliminate_proven_bounds_checks(&mut program, &mut stats);
        let ranges = crate::analyze_program_integer_ranges(&program);
        let fn_ranges = ranges.function(FunctionId::new(0)).expect("ranges exist");
        let cast_range = fn_ranges
            .local(LocalId::new(3))
            .expect("bounded cast produces integer range");
        assert_eq!(cast_range.min(), -1);
        assert_eq!(cast_range.max(), 15);
        assert!(
            !program.functions[0]
                .body
                .statements
                .iter()
                .any(|s| matches!(
                    s.kind,
                    StatementKind::Assign {
                        value: Rvalue::Intrinsic {
                            intrinsic: Intrinsic::RangeClamp,
                            ..
                        },
                        ..
                    }
                )),
            "lo = -1.0 must not become range_clamp because NaN must cast to 0, not -1"
        );
    }

    #[test]
    fn init_reachable_helper_does_not_observe_post_init_state_floats() {
        use crate::{BinaryOp, StateId, StatePersistence, StateSlot};
        let f32_ty = TypeId::new(0);
        let i32_ty = TypeId::new(1);
        let arr_ty = TypeId::new(2);
        let mut program = Program::new(
            CompileConfig {
                sample_rate: 48_000.0,
                block_size: 16,
            },
            FunctionId::new(0),
            FunctionId::new(1),
        );
        program.types = vec![
            Type::Scalar(ScalarType::F32),
            Type::Scalar(ScalarType::I32),
            Type::Array {
                element: f32_ty,
                len: 8,
            },
        ];
        program.state.push(StateSlot {
            name: "s".into(),
            ty: f32_ty,
            integer_range: None,
            persistence: StatePersistence::InstanceScratch,
            authored: true,
            pinned: false,
        });
        program.state.push(StateSlot {
            name: "arr".into(),
            ty: arr_ty,
            integer_range: None,
            persistence: StatePersistence::Snapshot,
            authored: true,
            pinned: false,
        });
        // `init` calls `helper()` BEFORE unconditionally writing `@state0 = 10.0`.
        let init = Function {
            name: "onda_init".into(),
            kind: FunctionKind::Init,
            attributes: FunctionAttributes::default(),
            params: vec![],
            results: vec![],
            locals: vec![Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }],
            body: Block {
                statements: vec![
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Call {
                            function: FunctionId::new(2),
                            args: vec![],
                            results: vec![LocalId::new(0)],
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place {
                                base: PlaceBase::State(StateId::new(0)),
                                projections: vec![],
                            },
                            value: Rvalue::Use(Value::Constant(ScalarValue::F32(10.0))),
                        },
                    },
                ],
            },
            source: SourceSpan::UNKNOWN,
        };
        let process = Function {
            name: "onda_process".into(),
            kind: FunctionKind::Process,
            attributes: FunctionAttributes::default(),
            params: vec![],
            results: vec![],
            locals: vec![],
            body: Block::default(),
            source: SourceSpan::UNKNOWN,
        };
        // `helper()` reads `@state0` (which is 0.0 during `init`, NOT 10.0), casts
        // to `i32`, subtracts 5, and indexes `arr` with `BoundsMode::Clamp`.
        let helper = Function {
            name: "helper".into(),
            kind: FunctionKind::User,
            attributes: FunctionAttributes::default(),
            params: vec![],
            results: vec![f32_ty],
            locals: vec![
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                },
                Local {
                    name: None,
                    ty: i32_ty,
                    integer_range: None,
                },
                Local {
                    name: None,
                    ty: i32_ty,
                    integer_range: None,
                },
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                },
            ],
            body: Block {
                statements: vec![
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(0)),
                            value: Rvalue::Load(Place {
                                base: PlaceBase::State(StateId::new(0)),
                                projections: vec![],
                            }),
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(1)),
                            value: Rvalue::Cast {
                                value: Value::Local(LocalId::new(0)),
                                to: ScalarType::I32,
                                exact_int: false,
                            },
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(2)),
                            value: Rvalue::Binary {
                                op: BinaryOp::Subtract,
                                lhs: Value::Local(LocalId::new(1)),
                                rhs: Value::Constant(ScalarValue::I32(5)),
                            },
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(3)),
                            value: Rvalue::Load(Place {
                                base: PlaceBase::State(StateId::new(1)),
                                projections: vec![Projection::Index {
                                    index: Value::Local(LocalId::new(2)),
                                    bounds: BoundsMode::Clamp,
                                }],
                            }),
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Return {
                            values: vec![Value::Local(LocalId::new(3))],
                        },
                    },
                ],
            },
            source: SourceSpan::UNKNOWN,
        };
        program.functions = vec![init, process, helper];
        let mut stats = PassStats::default();
        eliminate_proven_bounds_checks(&mut program, &mut stats);
        assert_eq!(
            stats.eliminated_bounds_checks, 0,
            "init-reachable helper must not assume post-init float state bounds"
        );
        let StatementKind::Assign {
            value: Rvalue::Load(place),
            ..
        } = &program.functions[2].body.statements[3].kind
        else {
            panic!("expected indexed load in helper");
        };
        assert!(matches!(
            place.projections.as_slice(),
            [Projection::Index {
                bounds: BoundsMode::Clamp,
                ..
            }]
        ));
    }

    #[test]
    fn bounds_proofs_marks_exact_int_only_for_bounded_non_nan_float_casts() {
        let f32_ty = TypeId::new(0);
        let i32_ty = TypeId::new(1);
        let mut program = Program::new(
            CompileConfig {
                sample_rate: 48_000.0,
                block_size: 16,
            },
            FunctionId::new(0),
            FunctionId::new(1),
        );
        program.types = vec![Type::Scalar(ScalarType::F32), Type::Scalar(ScalarType::I32)];
        let init = Function {
            name: "onda_init".into(),
            kind: FunctionKind::Init,
            attributes: FunctionAttributes::default(),
            params: vec![],
            results: vec![],
            locals: vec![],
            body: Block::default(),
            source: SourceSpan::UNKNOWN,
        };
        let process = Function {
            name: "onda_process".into(),
            kind: FunctionKind::Process,
            attributes: FunctionAttributes::default(),
            params: vec![],
            results: vec![],
            locals: vec![],
            body: Block::default(),
            source: SourceSpan::UNKNOWN,
        };
        let helper = Function {
            name: "test".to_owned(),
            kind: FunctionKind::User,
            attributes: FunctionAttributes::default(),
            params: vec![FunctionParam {
                name: "x".to_owned(),
                ty: f32_ty,
                mode: crate::PassingMode::Value,
                integer_range: None,
            }],
            results: vec![i32_ty],
            locals: vec![
                Local {
                    name: Some("x".to_owned()),
                    ty: f32_ty,
                    integer_range: None,
                },
                Local {
                    name: Some("clamped".to_owned()),
                    ty: f32_ty,
                    integer_range: None,
                },
                Local {
                    name: Some("exact_cast".to_owned()),
                    ty: i32_ty,
                    integer_range: None,
                },
                Local {
                    name: Some("unsafe_cast".to_owned()),
                    ty: i32_ty,
                    integer_range: None,
                },
                Local {
                    name: Some("sum".to_owned()),
                    ty: i32_ty,
                    integer_range: None,
                },
            ],
            body: Block {
                statements: vec![
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(1)),
                            value: Rvalue::Intrinsic {
                                intrinsic: Intrinsic::RangeClamp,
                                args: vec![
                                    Value::Local(LocalId::new(0)),
                                    Value::Constant(ScalarValue::F32(0.0)),
                                    Value::Constant(ScalarValue::F32(10.0)),
                                ],
                            },
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(2)),
                            value: Rvalue::Cast {
                                value: Value::Local(LocalId::new(1)),
                                to: ScalarType::I32,
                                exact_int: false,
                            },
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(3)),
                            value: Rvalue::Cast {
                                value: Value::Local(LocalId::new(0)),
                                to: ScalarType::I32,
                                exact_int: false,
                            },
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Assign {
                            destination: Place::local(LocalId::new(4)),
                            value: Rvalue::Binary {
                                op: crate::BinaryOp::Add,
                                lhs: Value::Local(LocalId::new(2)),
                                rhs: Value::Local(LocalId::new(3)),
                            },
                        },
                    },
                    Statement {
                        source: SourceSpan::UNKNOWN,
                        kind: StatementKind::Return {
                            values: vec![Value::Local(LocalId::new(4))],
                        },
                    },
                ],
            },
            source: SourceSpan::UNKNOWN,
        };
        program.functions = vec![init, process, helper];

        let mut stats = PassStats::default();
        eliminate_proven_bounds_checks(&mut program, &mut stats);

        let stmts = &program.functions[2].body.statements;
        assert!(matches!(
            stmts[1].kind,
            StatementKind::Assign {
                value: Rvalue::Cast {
                    exact_int: true,
                    ..
                },
                ..
            }
        ));
        assert!(matches!(
            stmts[2].kind,
            StatementKind::Assign {
                value: Rvalue::Cast {
                    exact_int: false,
                    ..
                },
                ..
            }
        ));
    }
}
