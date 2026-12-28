use super::*;
use crate::{
    process_function_params, AccessMode, CompileConfig, Function, FunctionAttributes, FunctionKind,
    InlineHint, Local, ScalarType, SourceSpan, StatePersistence, StateSlot, Statement, Type,
    TypeId,
};

fn statement(kind: StatementKind) -> Statement {
    Statement {
        kind,
        source: SourceSpan::UNKNOWN,
    }
}

fn function(name: &str, params: Vec<crate::FunctionParam>, body: Block) -> Function {
    Function {
        name: name.to_owned(),
        kind: FunctionKind::User,
        attributes: FunctionAttributes {
            origin: crate::FunctionOrigin::CompilerGenerated,
            inline: InlineHint::Auto,
            runtime_context: false,
        },
        params,
        results: Vec::new(),
        locals: Vec::new(),
        body,
        source: SourceSpan::UNKNOWN,
    }
}

fn range_test_program(types: Vec<Type>, users: Vec<Function>) -> Program {
    let mut init = function("init", Vec::new(), Block::default());
    init.kind = FunctionKind::Init;
    let mut process = function(
        "process",
        process_function_params(TypeId::new(0)),
        Block::default(),
    );
    process.kind = FunctionKind::Process;
    let mut program = Program::new(
        CompileConfig::new(48_000.0, 64).expect("valid test config"),
        FunctionId::new(0),
        FunctionId::new(1),
    );
    program.types = types;
    program.functions = vec![init, process];
    program.functions.extend(users);
    program
}

fn test_local(ty: TypeId) -> Local {
    Local {
        integer_range: None,
        name: None,
        ty,
    }
}

fn test_parameter(name: &str, ty: TypeId, mode: crate::PassingMode) -> crate::FunctionParam {
    crate::FunctionParam {
        integer_range: None,
        name: name.to_owned(),
        ty,
        mode,
    }
}

#[test]
fn effects_follow_reference_arguments_through_calls() {
    let scalar = TypeId::new(0);
    let reference = crate::FunctionParam {
        integer_range: None,
        name: "value".to_owned(),
        ty: scalar,
        mode: crate::PassingMode::ReadWriteReference,
    };
    let aggregate_reference = crate::FunctionParam {
        integer_range: None,
        name: "values".to_owned(),
        ty: TypeId::new(1),
        mode: crate::PassingMode::ReadWriteReference,
    };
    let callee = function(
        "callee",
        vec![reference, aggregate_reference],
        Block {
            statements: vec![statement(StatementKind::Assign {
                destination: Place {
                    base: PlaceBase::Parameter(ParameterId::new(0)),
                    projections: Vec::new(),
                },
                value: Rvalue::Use(Value::Constant(crate::ScalarValue::F32(1.0))),
            })],
        },
    );
    let caller = function(
        "caller",
        Vec::new(),
        Block {
            statements: vec![statement(StatementKind::Call {
                results: Vec::new(),
                function: FunctionId::new(2),
                args: vec![CallArgument::Place(Place {
                    base: PlaceBase::State(crate::StateId::new(0)),
                    projections: Vec::new(),
                })],
            })],
        },
    );
    let init = Function {
        name: "init".to_owned(),
        kind: FunctionKind::Init,
        attributes: FunctionAttributes::default(),
        params: Vec::new(),
        results: Vec::new(),
        locals: Vec::new(),
        body: Block::default(),
        source: SourceSpan::UNKNOWN,
    };
    let process = Function {
        name: "process".to_owned(),
        kind: FunctionKind::Process,
        attributes: FunctionAttributes::default(),
        params: process_function_params(scalar),
        results: Vec::new(),
        locals: vec![Local {
            integer_range: None,
            name: None,
            ty: scalar,
        }],
        body: Block::default(),
        source: SourceSpan::UNKNOWN,
    };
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
        Type::Array {
            element: scalar,
            len: 4,
        },
    ];
    program.state.push(StateSlot {
        integer_range: None,
        name: "value".to_owned(),
        ty: scalar,
        persistence: StatePersistence::Snapshot,
        authored: true,
        pinned: false,
    });
    program.functions = vec![init, process, callee, caller];

    let analysis = analyze_effects(&program);
    let callee = analysis.function(FunctionId::new(2));
    assert!(callee.parameters[0].writes);
    assert!(callee.parameters[1].reads);
    assert!(callee.parameters[1].writes);
    assert!(callee.writes.contains(MemoryRegionSet::ARGUMENTS));
    let caller = analysis.function(FunctionId::new(3));
    assert!(caller.writes.contains(MemoryRegionSet::STATE));
    assert!(!caller.writes.contains(MemoryRegionSet::ARGUMENTS));
}

#[test]
fn buffer_writes_follow_entry_points_calls_and_slice_aliases() {
    let i32_ty = TypeId::new(1);
    let buffer_ty = TypeId::new(2);
    let slice_ty = TypeId::new(3);

    let mut init = function("init", Vec::new(), Block::default());
    init.kind = FunctionKind::Init;

    let mut process = function(
        "process",
        process_function_params(i32_ty),
        Block {
            statements: vec![
                statement(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::MakeSlice {
                        source: SliceSource::Buffer {
                            buffer: crate::BufferRef::Direct(BufferId::new(1)),
                            channel: None,
                        },
                        start: Value::Constant(ScalarValue::I32(0)),
                        len: Value::Constant(ScalarValue::I32(1)),
                        bounds: BoundsMode::Clamp,
                        access: AccessMode::ReadWrite,
                    },
                }),
                statement(StatementKind::Call {
                    results: Vec::new(),
                    function: FunctionId::new(2),
                    args: vec![CallArgument::Buffer(crate::BufferRef::Direct(
                        BufferId::new(0),
                    ))],
                }),
                statement(StatementKind::Call {
                    results: Vec::new(),
                    function: FunctionId::new(3),
                    args: vec![CallArgument::Value(Value::Local(LocalId::new(0)))],
                }),
            ],
        },
    );
    process.kind = FunctionKind::Process;
    process.locals.push(Local {
        integer_range: None,
        name: Some("buffer_slice".to_owned()),
        ty: slice_ty,
    });

    let write_buffer = function(
        "write_buffer",
        vec![crate::FunctionParam {
            integer_range: None,
            name: "buffer".to_owned(),
            ty: buffer_ty,
            mode: crate::PassingMode::ReadWriteReference,
        }],
        Block {
            statements: vec![statement(StatementKind::BufferParamStore {
                parameter: crate::BufferParamRef::Direct(ParameterId::new(0)),
                channel: None,
                index: Value::Constant(ScalarValue::I32(0)),
                value: Value::Constant(ScalarValue::F32(1.0)),
                bounds: BoundsMode::Clamp,
            })],
        },
    );

    let mut write_slice = function(
        "write_slice",
        vec![crate::FunctionParam {
            integer_range: None,
            name: "slice".to_owned(),
            ty: slice_ty,
            mode: crate::PassingMode::Value,
        }],
        Block {
            statements: vec![
                statement(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Load(Place {
                        base: PlaceBase::Parameter(ParameterId::new(0)),
                        projections: Vec::new(),
                    }),
                }),
                statement(StatementKind::SliceStore {
                    slice: Value::Local(LocalId::new(0)),
                    index: Value::Constant(ScalarValue::I32(0)),
                    value: Value::Constant(ScalarValue::F32(0.5)),
                    bounds: BoundsMode::Clamp,
                }),
            ],
        },
    );
    write_slice.locals.push(Local {
        integer_range: None,
        name: Some("slice_alias".to_owned()),
        ty: slice_ty,
    });

    let unreachable_write = function(
        "unreachable_write",
        Vec::new(),
        Block {
            statements: vec![statement(StatementKind::BufferStore {
                buffer: crate::BufferRef::Direct(BufferId::new(2)),
                channel: None,
                index: Value::Constant(ScalarValue::I32(0)),
                value: Value::Constant(ScalarValue::F32(1.0)),
                bounds: BoundsMode::Clamp,
            })],
        },
    );

    let mut event = function(
        "event",
        Vec::new(),
        Block {
            statements: vec![statement(StatementKind::BufferStore {
                buffer: crate::BufferRef::Direct(BufferId::new(3)),
                channel: None,
                index: Value::Constant(ScalarValue::I32(0)),
                value: Value::Constant(ScalarValue::F32(1.0)),
                bounds: BoundsMode::Clamp,
            })],
        },
    );
    event.kind = FunctionKind::Event(crate::EventId::new(0));

    let mut program = Program::new(
        CompileConfig::new(48_000.0, 64).expect("valid test config"),
        FunctionId::new(0),
        FunctionId::new(1),
    );
    program.types = vec![
        Type::Scalar(ScalarType::F32),
        Type::Scalar(ScalarType::I32),
        Type::Buffer {
            element: ScalarType::F32,
            channels: crate::BufferChannels::Mono,
            access: AccessMode::ReadWrite,
        },
        Type::Slice {
            element: ScalarType::F32,
            access: AccessMode::ReadWrite,
        },
    ];
    program.interface.buffers = (0..5)
        .map(|index| crate::Buffer {
            name: format!("buffer_{index}"),
            element: ScalarType::F32,
            channels: crate::BufferChannels::Mono,
            access: AccessMode::ReadWrite,
        })
        .collect();
    program.interface.events.push(crate::Event {
        schema: Default::default(),
        name: "event".to_owned(),
        params: Vec::new(),
        handler: FunctionId::new(5),
    });
    program.functions = vec![
        init,
        process,
        write_buffer,
        write_slice,
        unreachable_write,
        event,
    ];

    let effects = analyze_buffer_writes(&program).expect("buffer-write analysis should succeed");
    assert!(effects.may_write(BufferId::new(0)));
    assert!(effects.may_write(BufferId::new(1)));
    assert!(!effects.may_write(BufferId::new(2)));
    assert!(effects.may_write(BufferId::new(3)));
    assert!(!effects.may_write(BufferId::new(4)));
}

#[test]
fn buffer_writes_narrow_constant_collection_slots_and_widen_unknown_selectors() {
    let i32_ty = TypeId::new(1);
    let mut init = function("init", Vec::new(), Block::default());
    init.kind = FunctionKind::Init;
    let mut process = function(
        "process",
        process_function_params(i32_ty),
        Block {
            statements: vec![statement(StatementKind::BufferStore {
                buffer: crate::BufferRef::ArrayElement {
                    first: BufferId::new(0),
                    len: 4,
                    selector: Value::Constant(ScalarValue::I32(2)),
                    bounds: BoundsMode::Clamp,
                },
                channel: None,
                index: Value::Constant(ScalarValue::I32(0)),
                value: Value::Constant(ScalarValue::F32(1.0)),
                bounds: BoundsMode::Clamp,
            })],
        },
    );
    process.kind = FunctionKind::Process;

    let mut program = Program::new(
        CompileConfig::new(48_000.0, 64).expect("valid test config"),
        FunctionId::new(0),
        FunctionId::new(1),
    );
    program.types = vec![Type::Scalar(ScalarType::F32), Type::Scalar(ScalarType::I32)];
    program.interface.buffers = (0..4)
        .map(|index| crate::Buffer {
            name: format!("bank[{index}]"),
            element: ScalarType::F32,
            channels: crate::BufferChannels::Mono,
            access: AccessMode::ReadWrite,
        })
        .collect();
    program.functions = vec![init, process];

    let exact = analyze_buffer_writes(&program).expect("analysis should succeed");
    assert_eq!(exact.buffers(), &[false, false, true, false]);

    let process = &mut program.functions[1];
    process.locals.push(Local {
        integer_range: None,
        name: Some("selector".to_owned()),
        ty: i32_ty,
    });
    process.body.statements.insert(
        0,
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(0)),
            value: Rvalue::Load(Place {
                base: PlaceBase::Parameter(ParameterId::new(0)),
                projections: Vec::new(),
            }),
        }),
    );
    let StatementKind::BufferStore { buffer, .. } = &mut process.body.statements[1].kind else {
        panic!("expected buffer store")
    };
    let crate::BufferRef::ArrayElement { selector, .. } = buffer else {
        panic!("expected buffer collection selection")
    };
    *selector = Value::Local(LocalId::new(0));

    let unknown = analyze_buffer_writes(&program).expect("analysis should succeed");
    assert_eq!(unknown.buffers(), &[true, true, true, true]);
}

#[test]
fn buffer_writes_translate_slots_through_nested_collection_subspans() {
    let i32_ty = TypeId::new(1);
    let parent_span_ty = TypeId::new(2);
    let child_span_ty = TypeId::new(3);
    let mut init = function("init", Vec::new(), Block::default());
    init.kind = FunctionKind::Init;
    let mut process = function(
        "process",
        process_function_params(i32_ty),
        Block {
            statements: vec![statement(StatementKind::Call {
                results: Vec::new(),
                function: FunctionId::new(2),
                args: vec![CallArgument::BufferSpan(crate::BufferSpanRef::Interface {
                    first: BufferId::new(0),
                    len: 4,
                })],
            })],
        },
    );
    process.kind = FunctionKind::Process;
    let parent = function(
        "parent",
        vec![crate::FunctionParam {
            integer_range: None,
            name: "bank".to_owned(),
            ty: parent_span_ty,
            mode: crate::PassingMode::Value,
        }],
        Block {
            statements: vec![statement(StatementKind::Call {
                results: Vec::new(),
                function: FunctionId::new(3),
                args: vec![CallArgument::BufferSpan(crate::BufferSpanRef::Parameter {
                    span: ParameterId::new(0),
                    start: 1,
                    len: 2,
                })],
            })],
        },
    );
    let child = function(
        "child",
        vec![crate::FunctionParam {
            integer_range: None,
            name: "clips".to_owned(),
            ty: child_span_ty,
            mode: crate::PassingMode::Value,
        }],
        Block {
            statements: vec![statement(StatementKind::BufferParamStore {
                parameter: crate::BufferParamRef::ArrayElement {
                    span: ParameterId::new(0),
                    selector: Value::Constant(ScalarValue::I32(1)),
                    bounds: BoundsMode::Clamp,
                },
                channel: None,
                index: Value::Constant(ScalarValue::I32(0)),
                value: Value::Constant(ScalarValue::F32(1.0)),
                bounds: BoundsMode::Clamp,
            })],
        },
    );

    let mut program = Program::new(
        CompileConfig::new(48_000.0, 64).expect("valid test config"),
        FunctionId::new(0),
        FunctionId::new(1),
    );
    program.types = vec![
        Type::Scalar(ScalarType::F32),
        Type::Scalar(ScalarType::I32),
        Type::BufferSpan {
            element: ScalarType::F32,
            channels: crate::BufferChannels::Mono,
            access: AccessMode::ReadWrite,
            len: 4,
        },
        Type::BufferSpan {
            element: ScalarType::F32,
            channels: crate::BufferChannels::Mono,
            access: AccessMode::ReadWrite,
            len: 2,
        },
    ];
    program.interface.buffers = (0..4)
        .map(|index| crate::Buffer {
            name: format!("bank[{index}]"),
            element: ScalarType::F32,
            channels: crate::BufferChannels::Mono,
            access: AccessMode::ReadWrite,
        })
        .collect();
    program.functions = vec![init, process, parent, child];

    let effects = analyze_buffer_writes(&program).expect("analysis should succeed");
    assert_eq!(effects.buffers(), &[false, false, true, false]);
}

#[test]
fn effects_distinguish_pure_and_read_only_functions() {
    let mut pure = function(
        "pure",
        Vec::new(),
        Block {
            statements: vec![statement(StatementKind::Return { values: Vec::new() })],
        },
    );
    pure.params.push(crate::FunctionParam {
        integer_range: None,
        name: "value".to_owned(),
        ty: TypeId::new(0),
        mode: crate::PassingMode::Value,
    });
    pure.locals.push(Local {
        integer_range: None,
        name: None,
        ty: TypeId::new(0),
    });
    pure.body.statements.insert(
        0,
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(0)),
            value: Rvalue::Load(Place {
                base: PlaceBase::Parameter(ParameterId::new(0)),
                projections: Vec::new(),
            }),
        }),
    );
    let reader = function(
        "reader",
        Vec::new(),
        Block {
            statements: vec![statement(StatementKind::Assign {
                destination: Place::local(crate::LocalId::new(0)),
                value: Rvalue::Load(Place {
                    base: PlaceBase::State(crate::StateId::new(0)),
                    projections: Vec::new(),
                }),
            })],
        },
    );
    let mut program = Program::new(
        CompileConfig {
            sample_rate: 48_000.0,
            block_size: 64,
        },
        FunctionId::new(0),
        FunctionId::new(0),
    );
    program.types.push(Type::Scalar(ScalarType::F32));
    program.functions = vec![pure, reader];

    let analysis = analyze_effects(&program);
    assert!(analysis.function(FunctionId::new(0)).is_memory_free());
    assert!(analysis.function(FunctionId::new(1)).is_read_only());
    assert!(analysis
        .function(FunctionId::new(1))
        .reads
        .contains(MemoryRegionSet::STATE));
}

#[test]
fn failure_effects_match_lowered_runtime_checks() {
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let array_ty = TypeId::new(2);
    let slice_ty = TypeId::new(3);
    let expression_function = |name: &str, ty: TypeId, value: Rvalue| {
        let mut function = function(name, Vec::new(), Block::default());
        function.locals.push(Local {
            integer_range: None,
            name: None,
            ty,
        });
        function
            .body
            .statements
            .push(statement(StatementKind::Assign {
                destination: Place::local(LocalId::new(0)),
                value,
            }));
        function
    };
    let float_divide = expression_function(
        "float_divide",
        f32_ty,
        Rvalue::Binary {
            op: BinaryOp::Divide,
            lhs: Value::Constant(ScalarValue::F32(1.0)),
            rhs: Value::Constant(ScalarValue::F32(2.0)),
        },
    );
    let integer_divide = expression_function(
        "integer_divide",
        i32_ty,
        Rvalue::Binary {
            op: BinaryOp::Divide,
            lhs: Value::Constant(ScalarValue::I32(1)),
            rhs: Value::Constant(ScalarValue::I32(0)),
        },
    );
    let indexed_array = |name: &str, bounds| {
        let mut function = function(name, Vec::new(), Block::default());
        function.locals.extend([
            Local {
                integer_range: None,
                name: None,
                ty: f32_ty,
            },
            Local {
                integer_range: None,
                name: None,
                ty: array_ty,
            },
        ]);
        function
            .body
            .statements
            .push(statement(StatementKind::Assign {
                destination: Place::local(LocalId::new(0)),
                value: Rvalue::Load(Place {
                    base: PlaceBase::Local(LocalId::new(1)),
                    projections: vec![Projection::Index {
                        index: Value::Constant(ScalarValue::I32(0)),
                        bounds,
                    }],
                }),
            }));
        function
    };
    let clamped_array = indexed_array("clamped_array", BoundsMode::Clamp);
    let checked_array = indexed_array("checked_array", BoundsMode::Checked);
    let mut clamped_slice = function("clamped_slice", Vec::new(), Block::default());
    clamped_slice.locals.extend([
        Local {
            integer_range: None,
            name: None,
            ty: f32_ty,
        },
        Local {
            integer_range: None,
            name: None,
            ty: slice_ty,
        },
    ]);
    clamped_slice
        .body
        .statements
        .push(statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(0)),
            value: Rvalue::SliceLoad {
                slice: Value::Local(LocalId::new(1)),
                index: Value::Constant(ScalarValue::I32(0)),
                bounds: BoundsMode::Clamp,
            },
        }));
    let call = |name: &str, callee: u32| {
        function(
            name,
            Vec::new(),
            Block {
                statements: vec![statement(StatementKind::Call {
                    results: Vec::new(),
                    function: FunctionId::new(callee),
                    args: Vec::new(),
                })],
            },
        )
    };
    let slice_copy = |name: &str, preflight| {
        let mut function = function(name, Vec::new(), Block::default());
        function.locals.extend([
            Local {
                integer_range: None,
                name: None,
                ty: slice_ty,
            },
            Local {
                integer_range: None,
                name: None,
                ty: slice_ty,
            },
        ]);
        function
            .body
            .statements
            .push(statement(StatementKind::SliceCopy {
                copies: vec![crate::SliceCopy {
                    destination: Value::Local(LocalId::new(0)),
                    source: Value::Local(LocalId::new(1)),
                }],
                preflight,
            }));
        function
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
        Type::Scalar(ScalarType::F32),
        Type::Scalar(ScalarType::I32),
        Type::Array {
            element: f32_ty,
            len: 4,
        },
        Type::Slice {
            element: ScalarType::F32,
            access: AccessMode::ReadOnly,
        },
    ];
    program.functions = vec![
        float_divide,
        integer_divide,
        clamped_array,
        checked_array,
        clamped_slice,
        call("calls_float_divide", 0),
        call("calls_integer_divide", 1),
        slice_copy("checked_slice_copy", crate::SliceCopyPreflight::Required),
        slice_copy(
            "proven_slice_copy",
            crate::SliceCopyPreflight::ProvenUnnecessary,
        ),
    ];

    let analysis = analyze_effects(&program);
    assert!(!analysis.function(FunctionId::new(0)).may_fail);
    assert!(analysis.function(FunctionId::new(1)).may_fail);
    assert!(!analysis.function(FunctionId::new(2)).may_fail);
    assert!(analysis.function(FunctionId::new(3)).may_fail);
    assert!(analysis.function(FunctionId::new(4)).may_fail);
    assert!(!analysis.function(FunctionId::new(5)).may_fail);
    assert!(analysis.function(FunctionId::new(6)).may_fail);
    assert!(analysis.function(FunctionId::new(7)).may_fail);
    assert!(!analysis.function(FunctionId::new(8)).may_fail);
}

#[test]
fn integer_division_by_a_known_nonzero_value_cannot_fail() {
    for op in [BinaryOp::Divide, BinaryOp::Remainder] {
        for divisor in [-1, 0, 1, 2] {
            for (lhs, rhs) in [
                (ScalarValue::I32(i32::MIN), ScalarValue::I32(divisor)),
                (
                    ScalarValue::I64(i64::MIN),
                    ScalarValue::I64(i64::from(divisor)),
                ),
            ] {
                let value = Rvalue::Binary {
                    op,
                    lhs: Value::Constant(lhs),
                    rhs: Value::Constant(rhs),
                };
                assert_eq!(rvalue_may_fail(&[], &[], &value), divisor == 0);
            }
        }
    }
}

#[test]
fn fixed_buffer_collection_failure_effects_match_bounds_mode() {
    let argument = |bounds| {
        CallArgument::Buffer(crate::BufferRef::ArrayElement {
            first: BufferId::new(0),
            len: 4,
            selector: Value::Constant(ScalarValue::I32(-1)),
            bounds,
        })
    };

    assert!(!call_argument_may_fail(&argument(BoundsMode::Clamp)));
    assert!(call_argument_may_fail(&argument(BoundsMode::Checked)));
    assert!(!call_argument_may_fail(&argument(BoundsMode::Unchecked)));
}

#[test]
fn access_mode_type_remains_a_logical_fact() {
    assert_ne!(AccessMode::ReadOnly, AccessMode::ReadWrite);
}

#[test]
fn integer_ranges_cover_wrapping_arithmetic_edges() {
    use BinaryOp::*;
    for scalar in [ScalarType::I32, ScalarType::I64] {
        let (min, max) = integer_type_bounds(scalar).unwrap();
        let intervals = [
            (min, min + 2),
            (-64, -31),
            (-8, 8),
            (0, 0),
            (0, 31),
            (1, 4),
            (31, 33),
            (63, 65),
            (max - 2, max),
        ];
        for (a, b) in intervals {
            for (c, d) in intervals {
                for op in [
                    Divide, Remainder, BitAnd, BitOr, BitXor, ShiftLeft, ShiftRight,
                ] {
                    let range = range_of_binary(
                        op,
                        IntegerRange::new(scalar, a, b).unwrap(),
                        IntegerRange::new(scalar, c, d).unwrap(),
                    )
                    .unwrap();
                    for lhs in [a, a + (b - a) / 2, b] {
                        for rhs in [c, c + (d - c) / 2, d] {
                            let value = |n: i64| {
                                if scalar == ScalarType::I32 {
                                    ScalarValue::I32(n as i32)
                                } else {
                                    ScalarValue::I64(n)
                                }
                            };
                            if let Some(result) =
                                crate::constant_eval::binary(op, value(lhs), value(rhs))
                            {
                                let result = match result {
                                    ScalarValue::I32(n) => i64::from(n),
                                    ScalarValue::I64(n) => n,
                                    _ => unreachable!(),
                                };
                                assert!(
                                    range.contains(result),
                                    "{scalar:?} {op:?} {lhs} {rhs}: {result} outside {range:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    let range = |min, max| IntegerRange::new(ScalarType::I32, min, max).unwrap();
    assert_eq!(
        range_of_binary(ShiftLeft, range(0, 511), range(1, 1)),
        Some(range(0, 1022))
    );
    assert_eq!(
        range_of_binary(Remainder, range(0, 10000), range(1024, 1024)),
        Some(range(0, 1023))
    );
    assert_eq!(
        range_of_binary(
            BitAnd,
            range(i64::from(i32::MIN), i64::from(i32::MAX)),
            range(1023, 1023)
        ),
        Some(range(0, 1023))
    );
}

#[test]
fn min_max_keep_one_sided_bounds_for_unknown_operands() {
    let program = range_test_program(vec![], vec![]);
    for scalar in [ScalarType::I32, ScalarType::I64] {
        let (min, max) = integer_type_bounds(scalar).unwrap();
        let constant = match scalar {
            ScalarType::I32 => Value::Constant(ScalarValue::I32(64)),
            _ => Value::Constant(ScalarValue::I64(64)),
        };
        let unknown = Value::Local(LocalId::new(0));
        for args in [vec![unknown, constant], vec![constant, unknown]] {
            for (intrinsic, expected) in [
                (crate::Intrinsic::Min, (min, 64)),
                (crate::Intrinsic::Max, (64, max)),
            ] {
                let range = range_of_rvalue(
                    &program,
                    &program.functions[0],
                    &Rvalue::Intrinsic {
                        intrinsic,
                        args: args.clone(),
                    },
                    &[],
                    &[None],
                    &[],
                )
                .unwrap();
                assert_eq!((range.min(), range.max()), expected);
            }
        }
    }
    assert!(range_of_rvalue(
        &program,
        &program.functions[0],
        &Rvalue::Intrinsic {
            intrinsic: crate::Intrinsic::Min,
            args: vec![
                Value::Local(LocalId::new(0)),
                Value::Constant(ScalarValue::F32(64.0))
            ],
        },
        &[],
        &[None],
        &[],
    )
    .is_none());
}

#[test]
fn integer_ranges_include_the_segment_contract_and_checked_arithmetic() {
    let i32_ty = TypeId::new(0);
    let mut process = Function {
        name: "process".to_owned(),
        kind: FunctionKind::Process,
        attributes: FunctionAttributes::default(),
        params: process_function_params(i32_ty),
        results: Vec::new(),
        locals: vec![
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
        body: Block::default(),
        source: SourceSpan::UNKNOWN,
    };
    process.body.statements.extend([
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(0)),
            value: Rvalue::Load(Place {
                base: PlaceBase::Parameter(ParameterId::new(
                    crate::PROCESS_FRAMES_PARAM_INDEX as u32,
                )),
                projections: Vec::new(),
            }),
        }),
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(1)),
            value: Rvalue::Binary {
                op: BinaryOp::Add,
                lhs: Value::Local(LocalId::new(0)),
                rhs: Value::Constant(ScalarValue::I32(1)),
            },
        }),
    ]);
    let init = Function {
        name: "init".to_owned(),
        kind: FunctionKind::Init,
        attributes: FunctionAttributes::default(),
        params: Vec::new(),
        results: Vec::new(),
        locals: Vec::new(),
        body: Block::default(),
        source: SourceSpan::UNKNOWN,
    };
    let mut program = Program::new(
        CompileConfig {
            sample_rate: 48_000.0,
            block_size: 64,
        },
        FunctionId::new(0),
        FunctionId::new(1),
    );
    program.types.push(Type::Scalar(ScalarType::I32));
    program.functions = vec![init, process];

    let ranges = analyze_integer_ranges(&program, FunctionId::new(1));
    assert_eq!(
        ranges.parameter(ParameterId::new(crate::PROCESS_FRAMES_PARAM_INDEX as u32)),
        IntegerRange::new(ScalarType::I32, 0, 64)
    );
    assert_eq!(
        ranges.local(LocalId::new(1)),
        IntegerRange::new(ScalarType::I32, 1, 65)
    );
}

#[test]
fn integer_ranges_preserve_unmodified_branch_and_loop_state() {
    let i32_ty = TypeId::new(0);
    let local = || Local {
        integer_range: None,
        name: None,
        ty: i32_ty,
    };
    let assign = |local, value| {
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(local)),
            value: Rvalue::Use(Value::Constant(ScalarValue::I32(value))),
        })
    };
    let copy = |destination, source| {
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(destination)),
            value: Rvalue::Use(Value::Local(LocalId::new(source))),
        })
    };

    let mut process = function("process", process_function_params(i32_ty), Block::default());
    process.kind = FunctionKind::Process;
    process.locals = vec![local(), local(), local(), local(), local(), local()];
    process.body.statements.extend([
        assign(0, 10),
        assign(1, 1),
        statement(StatementKind::If {
            condition: Value::Constant(ScalarValue::Bool(true)),
            then_block: Block {
                statements: vec![assign(1, 3)],
            },
            else_block: Block::default(),
            settled_fallback: false,
        }),
        copy(2, 1),
        statement(StatementKind::Loop {
            body: Block {
                statements: vec![assign(3, 8)],
            },
        }),
        copy(4, 0),
        copy(5, 3),
    ]);

    let mut init = function("init", Vec::new(), Block::default());
    init.kind = FunctionKind::Init;
    let mut program = Program::new(
        CompileConfig::new(48_000.0, 64).expect("valid test config"),
        FunctionId::new(0),
        FunctionId::new(1),
    );
    program.types.push(Type::Scalar(ScalarType::I32));
    program.functions = vec![init, process];

    let ranges = analyze_integer_ranges(&program, FunctionId::new(1));
    assert_eq!(
        ranges.local(LocalId::new(2)),
        IntegerRange::new(ScalarType::I32, 1, 3)
    );
    assert_eq!(
        ranges.local(LocalId::new(4)),
        IntegerRange::new(ScalarType::I32, 10, 10)
    );
    assert_eq!(ranges.local(LocalId::new(5)), None);
}

#[test]
fn integer_ranges_flow_through_calls_and_remain_conservative() {
    let i32_ty = TypeId::new(0);
    let value_parameter = || crate::FunctionParam {
        integer_range: None,
        name: "value".to_owned(),
        ty: i32_ty,
        mode: crate::PassingMode::Value,
    };
    let readonly_parameter = || crate::FunctionParam {
        mode: crate::PassingMode::ReadOnlyReference,
        ..value_parameter()
    };
    let ranged_local = || Local {
        integer_range: Some(crate::IntegerRangeInvariant {
            min: ScalarValue::I32(0),
            max: ScalarValue::I32(7),
            mode: crate::IntegerRangeMode::Wrap,
        }),
        name: None,
        ty: i32_ty,
    };
    let plain_local = || Local {
        integer_range: None,
        name: None,
        ty: i32_ty,
    };

    let mut normalize = function("normalize", vec![value_parameter()], Block::default());
    normalize.results.push(i32_ty);
    normalize.locals.push(ranged_local());
    normalize.body.statements.extend([
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(0)),
            value: Rvalue::Load(Place {
                base: PlaceBase::Parameter(ParameterId::new(0)),
                projections: Vec::new(),
            }),
        }),
        statement(StatementKind::Return {
            values: vec![Value::Local(LocalId::new(0))],
        }),
    ]);

    let mut forward = function("forward", vec![value_parameter()], Block::default());
    forward.results.push(i32_ty);
    forward.locals.push(plain_local());
    forward.body.statements.extend([
        statement(StatementKind::Call {
            results: vec![LocalId::new(0)],
            function: FunctionId::new(2),
            args: vec![CallArgument::Place(Place {
                base: PlaceBase::Parameter(ParameterId::new(0)),
                projections: Vec::new(),
            })],
        }),
        statement(StatementKind::Return {
            values: vec![Value::Local(LocalId::new(0))],
        }),
    ]);

    let consume = function("consume", vec![readonly_parameter()], Block::default());
    let mixed = function("mixed", vec![value_parameter()], Block::default());

    let mut known_caller = function("known_caller", Vec::new(), Block::default());
    known_caller.locals.extend([ranged_local(), plain_local()]);
    known_caller.body.statements.extend([
        statement(StatementKind::Call {
            results: vec![LocalId::new(1)],
            function: FunctionId::new(3),
            args: vec![CallArgument::Value(Value::Local(LocalId::new(0)))],
        }),
        statement(StatementKind::Call {
            results: Vec::new(),
            function: FunctionId::new(4),
            args: vec![CallArgument::Place(Place::local(LocalId::new(1)))],
        }),
        statement(StatementKind::Call {
            results: Vec::new(),
            function: FunctionId::new(5),
            args: vec![CallArgument::Value(Value::Local(LocalId::new(1)))],
        }),
    ]);

    let mut unknown_caller = function("unknown_caller", Vec::new(), Block::default());
    unknown_caller.locals.push(plain_local());
    unknown_caller
        .body
        .statements
        .push(statement(StatementKind::Call {
            results: Vec::new(),
            function: FunctionId::new(5),
            args: vec![CallArgument::Value(Value::Local(LocalId::new(0)))],
        }));

    let mut recursive = function("recursive", vec![value_parameter()], Block::default());
    recursive.locals.push(plain_local());
    recursive.body.statements.extend([
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(0)),
            value: Rvalue::Load(Place {
                base: PlaceBase::Parameter(ParameterId::new(0)),
                projections: Vec::new(),
            }),
        }),
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(0)),
            value: Rvalue::Binary {
                op: BinaryOp::Add,
                lhs: Value::Local(LocalId::new(0)),
                rhs: Value::Constant(ScalarValue::I32(1)),
            },
        }),
        statement(StatementKind::Call {
            results: Vec::new(),
            function: FunctionId::new(8),
            args: vec![CallArgument::Value(Value::Local(LocalId::new(0)))],
        }),
    ]);

    let mut recursive_caller = function("recursive_caller", Vec::new(), Block::default());
    recursive_caller.locals.push(ranged_local());
    recursive_caller
        .body
        .statements
        .push(statement(StatementKind::Call {
            results: Vec::new(),
            function: FunctionId::new(8),
            args: vec![CallArgument::Value(Value::Local(LocalId::new(0)))],
        }));

    let mut init = function("init", Vec::new(), Block::default());
    init.kind = FunctionKind::Init;
    let mut process = function("process", process_function_params(i32_ty), Block::default());
    process.kind = FunctionKind::Process;
    let mut program = Program::new(
        CompileConfig {
            sample_rate: 48_000.0,
            block_size: 64,
        },
        FunctionId::new(0),
        FunctionId::new(1),
    );
    program.types.push(Type::Scalar(ScalarType::I32));
    program.functions = vec![
        init,
        process,
        normalize,
        forward,
        consume,
        mixed,
        known_caller,
        unknown_caller,
        recursive,
        recursive_caller,
    ];

    let ranges = analyze_program_integer_ranges(&program);
    let expected = IntegerRange::new(ScalarType::I32, 0, 7);
    assert_eq!(
        ranges
            .function(FunctionId::new(2))
            .and_then(|ranges| ranges.parameter(ParameterId::new(0))),
        expected
    );
    assert_eq!(
        ranges
            .function(FunctionId::new(3))
            .and_then(|ranges| ranges.result(0)),
        expected
    );
    assert_eq!(
        ranges
            .function(FunctionId::new(4))
            .and_then(|ranges| ranges.parameter(ParameterId::new(0))),
        expected
    );
    assert_eq!(
        ranges
            .function(FunctionId::new(6))
            .and_then(|ranges| ranges.local(LocalId::new(1))),
        expected
    );
    assert_eq!(
        ranges
            .function(FunctionId::new(5))
            .and_then(|ranges| ranges.parameter(ParameterId::new(0))),
        None,
        "one unknown call site must invalidate an inferred parameter range"
    );
    assert_eq!(
        ranges
            .function(FunctionId::new(8))
            .and_then(|ranges| ranges.parameter(ParameterId::new(0))),
        None,
        "an unresolved recursive call must prevent external specialization"
    );
}

#[test]
fn readonly_reference_ranges_require_disjoint_writable_arguments() {
    let build = |aliases: bool| {
        let i32_ty = TypeId::new(0);
        let parameter = |name: &str, mode: crate::PassingMode| crate::FunctionParam {
            integer_range: None,
            name: name.to_owned(),
            ty: i32_ty,
            mode,
        };
        let local = || Local {
            integer_range: None,
            name: None,
            ty: i32_ty,
        };

        let mut callee = function(
            "callee",
            vec![
                parameter("read", crate::PassingMode::ReadOnlyReference),
                parameter("write", crate::PassingMode::ReadWriteReference),
            ],
            Block::default(),
        );
        callee.locals.push(local());
        callee.body.statements.extend([
            statement(StatementKind::Assign {
                destination: Place {
                    base: PlaceBase::Parameter(ParameterId::new(1)),
                    projections: Vec::new(),
                },
                value: Rvalue::Use(Value::Constant(ScalarValue::I32(100))),
            }),
            statement(StatementKind::Assign {
                destination: Place::local(LocalId::new(0)),
                value: Rvalue::Load(Place {
                    base: PlaceBase::Parameter(ParameterId::new(0)),
                    projections: Vec::new(),
                }),
            }),
        ]);

        let mut caller = function("caller", Vec::new(), Block::default());
        caller.locals.extend([local(), local()]);
        caller.body.statements.extend([
            statement(StatementKind::Assign {
                destination: Place::local(LocalId::new(0)),
                value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
            }),
            statement(StatementKind::Assign {
                destination: Place::local(LocalId::new(1)),
                value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
            }),
            statement(StatementKind::Call {
                results: Vec::new(),
                function: FunctionId::new(2),
                args: vec![
                    CallArgument::Place(Place::local(LocalId::new(0))),
                    CallArgument::Place(Place::local(LocalId::new(u32::from(!aliases)))),
                ],
            }),
        ]);

        let mut init = function("init", Vec::new(), Block::default());
        init.kind = FunctionKind::Init;
        let mut process = function("process", process_function_params(i32_ty), Block::default());
        process.kind = FunctionKind::Process;
        let mut program = Program::new(
            CompileConfig::new(48_000.0, 64).expect("valid test config"),
            FunctionId::new(0),
            FunctionId::new(1),
        );
        program.types.push(Type::Scalar(ScalarType::I32));
        program.functions = vec![init, process, callee, caller];
        program
    };

    let aliased = analyze_program_integer_ranges(&build(true));
    assert_eq!(
        aliased
            .function(FunctionId::new(2))
            .and_then(|ranges| ranges.parameter(ParameterId::new(0))),
        None,
        "a writable alias must invalidate the readonly entry range"
    );
    assert_eq!(
        aliased
            .function(FunctionId::new(2))
            .and_then(|ranges| ranges.local(LocalId::new(0))),
        None,
        "a load through the invalidated readonly reference must remain unknown"
    );

    let disjoint = analyze_program_integer_ranges(&build(false));
    let zero = IntegerRange::new(ScalarType::I32, 0, 0);
    assert_eq!(
        disjoint
            .function(FunctionId::new(2))
            .and_then(|ranges| ranges.parameter(ParameterId::new(0))),
        zero,
        "a distinct writable local must not discard the readonly range"
    );
    assert_eq!(
        disjoint
            .function(FunctionId::new(2))
            .and_then(|ranges| ranges.local(LocalId::new(0))),
        zero
    );
}

#[test]
fn dynamic_reference_writes_invalidate_only_aliased_caller_ranges() {
    let build = |aliases: bool| {
        let i32_ty = TypeId::new(0);
        let slice_ty = TypeId::new(1);
        let mut callee = function(
            "callee",
            vec![
                test_parameter("read", i32_ty, crate::PassingMode::ReadOnlyReference),
                test_parameter("write", i32_ty, crate::PassingMode::ReadWriteReference),
            ],
            Block::default(),
        );
        callee.locals.push(test_local(i32_ty));
        callee.body.statements.extend([
            statement(StatementKind::Assign {
                destination: Place {
                    base: PlaceBase::Parameter(ParameterId::new(1)),
                    projections: Vec::new(),
                },
                value: Rvalue::Use(Value::Constant(ScalarValue::I32(100))),
            }),
            statement(StatementKind::Assign {
                destination: Place::local(LocalId::new(0)),
                value: Rvalue::Load(Place {
                    base: PlaceBase::Parameter(ParameterId::new(0)),
                    projections: Vec::new(),
                }),
            }),
        ]);

        let mut caller = function("caller", Vec::new(), Block::default());
        caller.locals.extend([
            test_local(i32_ty),
            test_local(i32_ty),
            test_local(slice_ty),
            test_local(i32_ty),
        ]);
        caller.body.statements.extend([
            statement(StatementKind::Assign {
                destination: Place::local(LocalId::new(0)),
                value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
            }),
            statement(StatementKind::Assign {
                destination: Place::local(LocalId::new(1)),
                value: Rvalue::Use(Value::Constant(ScalarValue::I32(1))),
            }),
            statement(StatementKind::Assign {
                destination: Place::local(LocalId::new(2)),
                value: Rvalue::MakeSlice {
                    source: SliceSource::Place(Place::local(LocalId::new(u32::from(!aliases)))),
                    start: Value::Constant(ScalarValue::I32(0)),
                    len: Value::Constant(ScalarValue::I32(1)),
                    bounds: BoundsMode::Unchecked,
                    access: AccessMode::ReadWrite,
                },
            }),
            statement(StatementKind::Call {
                results: Vec::new(),
                function: FunctionId::new(2),
                args: vec![
                    CallArgument::Place(Place::local(LocalId::new(0))),
                    CallArgument::SliceElement {
                        slice: Value::Local(LocalId::new(2)),
                        index: Value::Constant(ScalarValue::I32(0)),
                        bounds: BoundsMode::Unchecked,
                    },
                ],
            }),
            statement(StatementKind::Assign {
                destination: Place::local(LocalId::new(3)),
                value: Rvalue::Use(Value::Local(LocalId::new(0))),
            }),
        ]);

        range_test_program(
            vec![
                Type::Scalar(ScalarType::I32),
                Type::Slice {
                    element: ScalarType::I32,
                    access: AccessMode::ReadWrite,
                },
            ],
            vec![callee, caller],
        )
    };

    let aliased = analyze_program_integer_ranges(&build(true));
    assert_eq!(
        aliased
            .function(FunctionId::new(2))
            .and_then(|ranges| ranges.parameter(ParameterId::new(0))),
        None,
        "a dynamic writable alias must invalidate the callee's readonly range"
    );
    assert_eq!(
        aliased
            .function(FunctionId::new(3))
            .and_then(|ranges| ranges.local(LocalId::new(3))),
        None,
        "a dynamic writable alias must invalidate the caller's surviving fact"
    );

    let disjoint = analyze_program_integer_ranges(&build(false));
    let zero = IntegerRange::new(ScalarType::I32, 0, 0);
    assert_eq!(
        disjoint
            .function(FunctionId::new(2))
            .and_then(|ranges| ranges.parameter(ParameterId::new(0))),
        zero
    );
    assert_eq!(
        disjoint
            .function(FunctionId::new(3))
            .and_then(|ranges| ranges.local(LocalId::new(3))),
        zero,
        "a descriptor backed by another local must preserve the fact"
    );
}

#[test]
fn direct_slice_writes_invalidate_backing_local_ranges() {
    let i32_ty = TypeId::new(0);
    let slice_ty = TypeId::new(1);
    let mut caller = function("caller", Vec::new(), Block::default());
    caller
        .locals
        .extend([test_local(i32_ty), test_local(slice_ty), test_local(i32_ty)]);
    caller.body.statements.extend([
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(0)),
            value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
        }),
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(1)),
            value: Rvalue::MakeSlice {
                source: SliceSource::Place(Place::local(LocalId::new(0))),
                start: Value::Constant(ScalarValue::I32(0)),
                len: Value::Constant(ScalarValue::I32(1)),
                bounds: BoundsMode::Unchecked,
                access: AccessMode::ReadWrite,
            },
        }),
        statement(StatementKind::SliceStore {
            slice: Value::Local(LocalId::new(1)),
            index: Value::Constant(ScalarValue::I32(0)),
            value: Value::Constant(ScalarValue::I32(100)),
            bounds: BoundsMode::Unchecked,
        }),
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(2)),
            value: Rvalue::Use(Value::Local(LocalId::new(0))),
        }),
    ]);
    let program = range_test_program(
        vec![
            Type::Scalar(ScalarType::I32),
            Type::Slice {
                element: ScalarType::I32,
                access: AccessMode::ReadWrite,
            },
        ],
        vec![caller],
    );

    assert_eq!(
        analyze_program_integer_ranges(&program)
            .function(FunctionId::new(2))
            .and_then(|ranges| ranges.local(LocalId::new(2))),
        None
    );
}

#[test]
fn unrelated_indirect_writes_preserve_local_readonly_ranges() {
    let i32_ty = TypeId::new(0);
    let slice_ty = TypeId::new(1);
    let mut callee = function(
        "callee",
        vec![test_parameter(
            "read",
            i32_ty,
            crate::PassingMode::ReadOnlyReference,
        )],
        Block::default(),
    );
    callee
        .locals
        .extend([test_local(i32_ty), test_local(slice_ty), test_local(i32_ty)]);
    callee.body.statements.extend([
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(0)),
            value: Rvalue::Use(Value::Constant(ScalarValue::I32(7))),
        }),
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(1)),
            value: Rvalue::MakeSlice {
                source: SliceSource::Place(Place::local(LocalId::new(0))),
                start: Value::Constant(ScalarValue::I32(0)),
                len: Value::Constant(ScalarValue::I32(1)),
                bounds: BoundsMode::Unchecked,
                access: AccessMode::ReadWrite,
            },
        }),
        statement(StatementKind::SliceStore {
            slice: Value::Local(LocalId::new(1)),
            index: Value::Constant(ScalarValue::I32(0)),
            value: Value::Constant(ScalarValue::I32(9)),
            bounds: BoundsMode::Unchecked,
        }),
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(2)),
            value: Rvalue::Load(Place {
                base: PlaceBase::Parameter(ParameterId::new(0)),
                projections: Vec::new(),
            }),
        }),
    ]);

    let mut caller = function("caller", Vec::new(), Block::default());
    caller.locals.push(test_local(i32_ty));
    caller.body.statements.extend([
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(0)),
            value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
        }),
        statement(StatementKind::Call {
            results: Vec::new(),
            function: FunctionId::new(2),
            args: vec![CallArgument::Place(Place::local(LocalId::new(0)))],
        }),
    ]);
    let program = range_test_program(
        vec![
            Type::Scalar(ScalarType::I32),
            Type::Slice {
                element: ScalarType::I32,
                access: AccessMode::ReadWrite,
            },
        ],
        vec![callee, caller],
    );
    let zero = IntegerRange::new(ScalarType::I32, 0, 0);

    assert_eq!(
        analyze_program_integer_ranges(&program)
            .function(FunctionId::new(2))
            .and_then(|ranges| ranges.local(LocalId::new(2))),
        zero,
        "callee-local indirect writes cannot reach caller-owned local storage"
    );
}

#[test]
fn readonly_init_float_states_excludes_snapshot_and_control_mirror() {
    use crate::{ControlOutputId, StateId};

    let f32_ty = TypeId::new(0);
    let mut init = function("init", Vec::new(), Block::default());
    init.kind = FunctionKind::Init;
    init.body.statements.extend([
        statement(StatementKind::Assign {
            destination: Place {
                base: PlaceBase::State(StateId::new(0)),
                projections: Vec::new(),
            },
            value: Rvalue::Use(Value::Constant(ScalarValue::F32(0.5))),
        }),
        statement(StatementKind::Assign {
            destination: Place {
                base: PlaceBase::State(StateId::new(1)),
                projections: Vec::new(),
            },
            value: Rvalue::Use(Value::Constant(ScalarValue::F32(0.5))),
        }),
    ]);
    let mut process = function("process", Vec::new(), Block::default());
    process.kind = FunctionKind::Process;
    process
        .body
        .statements
        .push(statement(StatementKind::ControlOutputStore {
            output: ControlOutputId::new(0),
            element: None,
            bounds: BoundsMode::Unchecked,
            value: Value::Constant(ScalarValue::F32(1000.0)),
        }));
    let mut program = Program::new(
        CompileConfig {
            sample_rate: 48_000.0,
            block_size: 64,
        },
        FunctionId::new(0),
        FunctionId::new(1),
    );
    program.types = vec![Type::Scalar(ScalarType::F32)];
    program.state = vec![
        StateSlot {
            name: "snap".into(),
            ty: f32_ty,
            integer_range: None,
            persistence: StatePersistence::Snapshot,
            authored: true,
            pinned: false,
        },
        StateSlot {
            name: "scratch".into(),
            ty: f32_ty,
            integer_range: None,
            persistence: StatePersistence::InstanceScratch,
            authored: false,
            pinned: false,
        },
        StateSlot {
            name: "ctrl_mirror".into(),
            ty: f32_ty,
            integer_range: None,
            persistence: StatePersistence::ControlMirror,
            authored: false,
            pinned: false,
        },
    ];
    program
        .interface
        .control_outputs
        .push(crate::ControlOutput {
            enumeration: None,
            name: "meter".into(),
            ty: f32_ty,
            mirror: StateId::new(2),
        });
    program.functions = vec![init, process];

    let ranges = analyze_program_integer_ranges(&program);
    assert!(
        !ranges.state_float(StateId::new(0)).not_nan(),
        "Snapshot float state must not assume init-only bounds across snapshot restore"
    );
    assert!(
        ranges.state_float(StateId::new(1)).is_unit_interval(),
        "read-only InstanceScratch float state written only in init keeps init bounds"
    );
    assert!(
        !ranges.state_float(StateId::new(2)).not_nan(),
        "ControlMirror state written by ControlOutputStore must not be treated as init-only 0.0"
    );
}

#[test]
fn init_reanalysis_does_not_read_post_init_state_floats() {
    use crate::{CallArgument, StateId};

    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);

    // Helper `fn2() -> i32` returns `1` so its result summary updates during
    // the worklist and forces `init` to be visited a second time.
    let mut helper = function("helper", Vec::new(), Block::default());
    helper.results = vec![i32_ty];
    helper
        .body
        .statements
        .push(statement(StatementKind::Return {
            values: vec![Value::Constant(ScalarValue::I32(1))],
        }));

    // `init`: reads `@state0` BEFORE writing `10.0` to `@state0`, and calls `helper()`.
    let mut init = function("init", Vec::new(), Block::default());
    init.kind = FunctionKind::Init;
    init.locals = vec![
        Local {
            name: Some("pre_read".into()),
            ty: f32_ty,
            integer_range: None,
        },
        Local {
            name: Some("h".into()),
            ty: i32_ty,
            integer_range: None,
        },
    ];
    init.body.statements.extend([
        statement(StatementKind::Call {
            results: vec![LocalId::new(1)],
            function: FunctionId::new(2),
            args: Vec::<CallArgument>::new(),
        }),
        statement(StatementKind::Assign {
            destination: Place::local(LocalId::new(0)),
            value: Rvalue::Load(Place {
                base: PlaceBase::State(StateId::new(0)),
                projections: Vec::new(),
            }),
        }),
        statement(StatementKind::Assign {
            destination: Place {
                base: PlaceBase::State(StateId::new(0)),
                projections: Vec::new(),
            },
            value: Rvalue::Use(Value::Constant(ScalarValue::F32(10.0))),
        }),
    ]);
    let mut process = function("process", Vec::new(), Block::default());
    process.kind = FunctionKind::Process;

    let mut program = Program::new(
        CompileConfig {
            sample_rate: 48_000.0,
            block_size: 64,
        },
        FunctionId::new(0),
        FunctionId::new(1),
    );
    program.types = vec![Type::Scalar(ScalarType::F32), Type::Scalar(ScalarType::I32)];
    program.state = vec![StateSlot {
        name: "scratch".into(),
        ty: f32_ty,
        integer_range: None,
        persistence: StatePersistence::InstanceScratch,
        authored: false,
        pinned: false,
    }];
    program.functions = vec![init, process, helper];

    let ranges = analyze_program_integer_ranges(&program);
    assert_eq!(ranges.state_float(StateId::new(0)).lo(), Some(10.0));
    let init_pre_read = ranges
        .function(FunctionId::new(0))
        .expect("init ranges")
        .float_local(LocalId::new(0));
    assert!(
        init_pre_read.lo().is_none(),
        "pre-write read inside init must not observe post-init state_floats (got {init_pre_read:?})"
    );
}
