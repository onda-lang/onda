use crate::{
    process_function_params, CompileConfig, FunctionAttributes, FunctionId, FunctionKind, Input,
    Output, Param, SourceSpan, StatePersistence, StateSlot, UnaryOp,
};

use super::*;

fn stmt(kind: StatementKind) -> Statement {
    Statement {
        kind,
        source: SourceSpan::UNKNOWN,
    }
}

#[test]
fn versions_error_smoother_and_hoists_trig_into_settled_branch() {
    // Simulates a smoothed angle feeding `cos` + pointwise audio gain:
    //   e = 0.999 * ((xp - target) + e); xp = target; a = target + e;
    //   g = cos(a); out[f] = in[f] * g;
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let bool_ty = TypeId::new(2);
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
        Type::Scalar(ScalarType::Bool),
    ];
    program.interface.inputs.push(Input {
        name: "in1".into(),
        ty: f32_ty,
        default: Some(crate::ConstantValue::Scalar(ScalarValue::F32(0.0))),
        range: None,
    });
    program.interface.outputs.push(Output {
        name: "out1".into(),
        ty: f32_ty,
    });
    program.interface.params.push(Param {
        enumeration: None,
        name: "angle".into(),
        ty: f32_ty,
        default: crate::ConstantValue::Scalar(ScalarValue::F32(0.0)),
        range: None,
        control: crate::ParamControl::default(),
    });
    // @state0 = e, @state1 = xp
    for name in ["e", "xp"] {
        program.state.push(StateSlot {
            name: name.into(),
            ty: f32_ty,
            integer_range: None,
            persistence: StatePersistence::Snapshot,
            authored: true,
            pinned: false,
        });
    }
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
        params: process_function_params(i32_ty),
        results: vec![],
        locals: vec![
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %0 = frames
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %1 = idx
            Local {
                name: None,
                ty: bool_ty,
                integer_range: None,
            }, // %2 = cond
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %3 = frame
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %4 = target
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %5 = xp
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %6 = xp - target
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %7 = e
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %8 = sum
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %9 = next_e
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %10 = angle
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %11 = cos(angle)
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %12 = in1
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %13 = out
        ],
        body: Block {
            statements: vec![
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Load(Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                        projections: vec![],
                    }),
                }),
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(1)),
                    value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                }),
                stmt(StatementKind::Loop {
                    body: Block {
                        statements: vec![
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(2)),
                                value: Rvalue::Compare {
                                    op: CompareOp::Less,
                                    lhs: Value::Local(LocalId::new(1)),
                                    rhs: Value::Local(LocalId::new(0)),
                                },
                            }),
                            stmt(StatementKind::If {
                                condition: Value::Local(LocalId::new(2)),
                                then_block: Block {
                                    statements: vec![
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(3)),
                                            value: Rvalue::ProcessFrame {
                                                offset: Value::Local(LocalId::new(1)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(4)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::Param(crate::ParamId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(5)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::State(StateId::new(1)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(6)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Subtract,
                                                lhs: Value::Local(LocalId::new(5)),
                                                rhs: Value::Local(LocalId::new(4)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(7)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(8)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(6)),
                                                rhs: Value::Local(LocalId::new(7)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(9)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Multiply,
                                                lhs: Value::Constant(ScalarValue::F32(0.999)),
                                                rhs: Value::Local(LocalId::new(8)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            },
                                            value: Rvalue::Use(Value::Local(LocalId::new(9))),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place {
                                                base: PlaceBase::State(StateId::new(1)),
                                                projections: vec![],
                                            },
                                            value: Rvalue::Use(Value::Local(LocalId::new(4))),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(10)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(4)),
                                                rhs: Value::Local(LocalId::new(9)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(11)),
                                            value: Rvalue::Intrinsic {
                                                intrinsic: Intrinsic::Cos,
                                                args: vec![Value::Local(LocalId::new(10))],
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(12)),
                                            value: Rvalue::InputLoad {
                                                input: crate::InputId::new(0),
                                                element: None,
                                                bounds: crate::BoundsMode::Clamp,
                                                frame: Value::Local(LocalId::new(3)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(13)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Multiply,
                                                lhs: Value::Local(LocalId::new(12)),
                                                rhs: Value::Local(LocalId::new(11)),
                                            },
                                        }),
                                        stmt(StatementKind::OutputStore {
                                            output: crate::OutputId::new(0),
                                            element: None,
                                            bounds: crate::BoundsMode::Clamp,
                                            frame: Value::Local(LocalId::new(3)),
                                            value: Value::Local(LocalId::new(13)),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(1)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(1)),
                                                rhs: Value::Constant(ScalarValue::I32(1)),
                                            },
                                        }),
                                    ],
                                },
                                else_block: Block {
                                    statements: vec![stmt(StatementKind::Break)],
                                },
                                settled_fallback: false,
                            }),
                        ],
                    },
                }),
            ],
        },
        source: SourceSpan::UNKNOWN,
    };
    program.functions = vec![init, process];

    let validated = crate::validate_owned(program).expect("valid test MIR");
    let (optimized, _) = crate::optimize(validated).expect("optimize succeeds");
    let proc_fn = &optimized.as_program().functions[1];

    // Find the settled versioned `If` containing two loops (settled + fallback).
    let versioned_if = proc_fn.body.statements.iter().find_map(|s| match &s.kind {
        StatementKind::If {
            then_block,
            else_block,
            ..
        } if then_block
            .statements
            .iter()
            .any(|x| matches!(x.kind, StatementKind::Loop { .. }))
            && else_block
                .statements
                .iter()
                .any(|x| matches!(x.kind, StatementKind::Loop { .. })) =>
        {
            Some((then_block, else_block))
        }
        _ => None,
    });
    let (then_block, _else_block) = versioned_if.expect("expected MIR settled_loop versioned if");

    // `cos` must be hoisted BEFORE the settled loop, NOT inside it!
    let mut cos_before_loop = false;
    let mut cos_inside_loop = false;
    let mut saw_loop = false;
    for s in &then_block.statements {
        match &s.kind {
            StatementKind::Assign {
                value:
                    Rvalue::Intrinsic {
                        intrinsic: Intrinsic::Cos,
                        ..
                    },
                ..
            } if !saw_loop => cos_before_loop = true,
            StatementKind::Loop { body } => {
                saw_loop = true;
                let counted = crate::counted_loop(body).expect("settled loop is counted");
                cos_inside_loop = counted.body.iter().any(|x| {
                    matches!(
                        x.kind,
                        StatementKind::Assign {
                            value: Rvalue::Intrinsic {
                                intrinsic: Intrinsic::Cos,
                                ..
                            },
                            ..
                        }
                    )
                });
            }
            _ => {}
        }
    }
    assert!(cos_before_loop, "cos(angle) must hoist before settled loop");
    assert!(
        !cos_inside_loop,
        "cos(angle) must not remain inside settled loop"
    );
}

#[test]
fn does_not_hoist_reads_of_locals_mutated_by_writable_reference_call() {
    // Sample loop with both a settled smoother (`@state0`) and a helper call
    // writing local `%10` via `ReadWriteReference` (followed by a load of `%10`).
    // The smoother versions and hoists `cos(s)`, while `load %10` MUST stay
    // inside the loop after the mutating call and pass MIR validation.
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let bool_ty = TypeId::new(2);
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
        Type::Scalar(ScalarType::Bool),
    ];
    program.interface.inputs.push(Input {
        name: "in1".into(),
        ty: f32_ty,
        default: Some(crate::ConstantValue::Scalar(ScalarValue::F32(0.0))),
        range: None,
    });
    program.interface.outputs.push(Output {
        name: "out1".into(),
        ty: f32_ty,
    });
    program.interface.params.push(Param {
        enumeration: None,
        name: "angle".into(),
        ty: f32_ty,
        default: crate::ConstantValue::Scalar(ScalarValue::F32(0.0)),
        range: None,
        control: crate::ParamControl::default(),
    });
    program.state.push(StateSlot {
        name: "s".into(),
        ty: f32_ty,
        integer_range: None,
        persistence: StatePersistence::Snapshot,
        authored: true,
        pinned: false,
    });

    // Helper `fn2(dst: &mut f32, x: f32)` writes `dst = x + 1.0`.
    let helper = Function {
        name: "bump".into(),
        kind: FunctionKind::User,
        attributes: FunctionAttributes {
            origin: crate::FunctionOrigin::Source,
            inline: crate::InlineHint::Never,
            runtime_context: false,
        },
        params: vec![
            crate::FunctionParam {
                name: "dst".into(),
                ty: f32_ty,
                mode: PassingMode::ReadWriteReference,
                integer_range: None,
            },
            crate::FunctionParam {
                name: "x".into(),
                ty: f32_ty,
                mode: PassingMode::Value,
                integer_range: None,
            },
        ],
        results: vec![],
        locals: vec![
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %0 = x
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %1 = x + 1.0
        ],
        body: Block {
            statements: vec![
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Load(Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                        projections: vec![],
                    }),
                }),
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(1)),
                    value: Rvalue::Binary {
                        op: BinaryOp::Add,
                        lhs: Value::Local(LocalId::new(0)),
                        rhs: Value::Constant(ScalarValue::F32(1.0)),
                    },
                }),
                stmt(StatementKind::Assign {
                    destination: Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(0)),
                        projections: vec![],
                    },
                    value: Rvalue::Use(Value::Local(LocalId::new(1))),
                }),
            ],
        },
        source: SourceSpan::UNKNOWN,
    };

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
        params: process_function_params(i32_ty),
        results: vec![],
        locals: vec![
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %0 = frames
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %1 = idx
            Local {
                name: None,
                ty: bool_ty,
                integer_range: None,
            }, // %2 = cond
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %3 = frame
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %4 = target
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %5 = s
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %6 = next_s
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %7 = cos(next_s)
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %8 = in1
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %9 = dst (ref-written)
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %10 = load %9
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %11 = out
        ],
        body: Block {
            statements: vec![
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Load(Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                        projections: vec![],
                    }),
                }),
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(9)),
                    value: Rvalue::Use(Value::Constant(ScalarValue::F32(0.0))),
                }),
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(1)),
                    value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                }),
                stmt(StatementKind::Loop {
                    body: Block {
                        statements: vec![
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(2)),
                                value: Rvalue::Compare {
                                    op: CompareOp::Less,
                                    lhs: Value::Local(LocalId::new(1)),
                                    rhs: Value::Local(LocalId::new(0)),
                                },
                            }),
                            stmt(StatementKind::If {
                                condition: Value::Local(LocalId::new(2)),
                                then_block: Block {
                                    statements: vec![
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(3)),
                                            value: Rvalue::ProcessFrame {
                                                offset: Value::Local(LocalId::new(1)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(4)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::Param(crate::ParamId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(5)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(6)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(5)),
                                                rhs: Value::Local(LocalId::new(4)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            },
                                            value: Rvalue::Use(Value::Local(LocalId::new(6))),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(7)),
                                            value: Rvalue::Intrinsic {
                                                intrinsic: Intrinsic::Cos,
                                                args: vec![Value::Local(LocalId::new(6))],
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(8)),
                                            value: Rvalue::InputLoad {
                                                input: crate::InputId::new(0),
                                                element: None,
                                                bounds: crate::BoundsMode::Clamp,
                                                frame: Value::Local(LocalId::new(3)),
                                            },
                                        }),
                                        stmt(StatementKind::Call {
                                            results: vec![],
                                            function: FunctionId::new(2),
                                            args: vec![
                                                CallArgument::Place(Place::local(LocalId::new(9))),
                                                CallArgument::Value(Value::Local(LocalId::new(8))),
                                            ],
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(10)),
                                            value: Rvalue::Load(Place::local(LocalId::new(9))),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(11)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Multiply,
                                                lhs: Value::Local(LocalId::new(10)),
                                                rhs: Value::Local(LocalId::new(7)),
                                            },
                                        }),
                                        stmt(StatementKind::OutputStore {
                                            output: crate::OutputId::new(0),
                                            element: None,
                                            bounds: crate::BoundsMode::Clamp,
                                            frame: Value::Local(LocalId::new(3)),
                                            value: Value::Local(LocalId::new(11)),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(1)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(1)),
                                                rhs: Value::Constant(ScalarValue::I32(1)),
                                            },
                                        }),
                                    ],
                                },
                                else_block: Block {
                                    statements: vec![stmt(StatementKind::Break)],
                                },
                                settled_fallback: false,
                            }),
                        ],
                    },
                }),
            ],
        },
        source: SourceSpan::UNKNOWN,
    };
    program.functions = vec![init, process, helper];

    let validated = crate::validate_owned(program).expect("valid test MIR");
    let (optimized, _) = crate::optimize(validated).expect("optimize succeeds");
    let proc_fn = &optimized.as_program().functions[1];

    let versioned_if = proc_fn
        .body
        .statements
        .iter()
        .find_map(|s| match &s.kind {
            StatementKind::If {
                then_block,
                else_block,
                ..
            } if then_block
                .statements
                .iter()
                .any(|x| matches!(x.kind, StatementKind::Loop { .. }))
                && else_block
                    .statements
                    .iter()
                    .any(|x| matches!(x.kind, StatementKind::Loop { .. })) =>
            {
                Some(then_block)
            }
            _ => None,
        })
        .expect("expected settled_loop versioned if");

    // `load %9` MUST remain inside the settled loop after `call @bump`, never hoisted.
    let mut saw_call_then_load = false;
    let mut saw_call = false;
    let mut hoisted_load_of_ref = false;
    let mut saw_loop = false;
    for s in &versioned_if.statements {
        match &s.kind {
            StatementKind::Assign {
                value: Rvalue::Load(place),
                ..
            } if !saw_loop && matches!(place.base, PlaceBase::Local(l) if l == LocalId::new(9)) => {
                hoisted_load_of_ref = true;
            }
            StatementKind::Loop { body } => {
                saw_loop = true;
                let counted = crate::counted_loop(body).expect("settled loop is counted");
                for inner in counted.body {
                    match &inner.kind {
                        StatementKind::Call { .. } => saw_call = true,
                        StatementKind::Assign {
                            value: Rvalue::Load(place),
                            ..
                        } if saw_call && matches!(place.base, PlaceBase::Local(_)) => {
                            saw_call_then_load = true;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    assert!(
        !hoisted_load_of_ref,
        "load of call-mutated local must not be hoisted before loop"
    );
    assert!(
        saw_call_then_load,
        "load of call-mutated local must remain after call inside settled loop"
    );
}

#[test]
fn preserves_result_reference_local_without_cloning_or_hoisting() {
    // Sample loop with a settled smoother and a helper call initializing an
    // uninitialized local `%9` via `ResultReference` inside the loop.
    // MIR validation must succeed after `settled_loop` runs.
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let bool_ty = TypeId::new(2);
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
        Type::Scalar(ScalarType::Bool),
    ];
    program.interface.inputs.push(Input {
        name: "in1".into(),
        ty: f32_ty,
        default: Some(crate::ConstantValue::Scalar(ScalarValue::F32(0.0))),
        range: None,
    });
    program.interface.outputs.push(Output {
        name: "out1".into(),
        ty: f32_ty,
    });
    program.interface.params.push(Param {
        enumeration: None,
        name: "angle".into(),
        ty: f32_ty,
        default: crate::ConstantValue::Scalar(ScalarValue::F32(0.0)),
        range: None,
        control: crate::ParamControl::default(),
    });
    program.state.push(StateSlot {
        name: "s".into(),
        ty: f32_ty,
        integer_range: None,
        persistence: StatePersistence::Snapshot,
        authored: true,
        pinned: false,
    });

    let producer = Function {
        name: "write_out".into(),
        kind: FunctionKind::User,
        attributes: FunctionAttributes {
            origin: crate::FunctionOrigin::Source,
            inline: crate::InlineHint::Never,
            runtime_context: false,
        },
        params: vec![
            crate::FunctionParam {
                name: "out".into(),
                ty: f32_ty,
                mode: PassingMode::ResultReference,
                integer_range: None,
            },
            crate::FunctionParam {
                name: "x".into(),
                ty: f32_ty,
                mode: PassingMode::Value,
                integer_range: None,
            },
        ],
        results: vec![],
        locals: vec![Local {
            name: None,
            ty: f32_ty,
            integer_range: None,
        }],
        body: Block {
            statements: vec![
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Load(Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                        projections: vec![],
                    }),
                }),
                stmt(StatementKind::Assign {
                    destination: Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(0)),
                        projections: vec![],
                    },
                    value: Rvalue::Use(Value::Local(LocalId::new(0))),
                }),
            ],
        },
        source: SourceSpan::UNKNOWN,
    };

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
        params: process_function_params(i32_ty),
        results: vec![],
        locals: vec![
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %0 = frames
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %1 = idx
            Local {
                name: None,
                ty: bool_ty,
                integer_range: None,
            }, // %2 = cond
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %3 = frame
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %4 = target
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %5 = s
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %6 = next_s
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %7 = cos(next_s)
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %8 = in1
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %9 = result_ref local (uninit pre-loop!)
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %10 = load %9
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %11 = out
        ],
        body: Block {
            statements: vec![
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Load(Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                        projections: vec![],
                    }),
                }),
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(1)),
                    value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                }),
                stmt(StatementKind::Loop {
                    body: Block {
                        statements: vec![
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(2)),
                                value: Rvalue::Compare {
                                    op: CompareOp::Less,
                                    lhs: Value::Local(LocalId::new(1)),
                                    rhs: Value::Local(LocalId::new(0)),
                                },
                            }),
                            stmt(StatementKind::If {
                                condition: Value::Local(LocalId::new(2)),
                                then_block: Block {
                                    statements: vec![
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(3)),
                                            value: Rvalue::ProcessFrame {
                                                offset: Value::Local(LocalId::new(1)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(4)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::Param(crate::ParamId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(5)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(6)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(5)),
                                                rhs: Value::Local(LocalId::new(4)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            },
                                            value: Rvalue::Use(Value::Local(LocalId::new(6))),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(7)),
                                            value: Rvalue::Intrinsic {
                                                intrinsic: Intrinsic::Cos,
                                                args: vec![Value::Local(LocalId::new(6))],
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(8)),
                                            value: Rvalue::InputLoad {
                                                input: crate::InputId::new(0),
                                                element: None,
                                                bounds: crate::BoundsMode::Clamp,
                                                frame: Value::Local(LocalId::new(3)),
                                            },
                                        }),
                                        stmt(StatementKind::Call {
                                            results: vec![],
                                            function: FunctionId::new(2),
                                            args: vec![
                                                CallArgument::Place(Place::local(LocalId::new(9))),
                                                CallArgument::Value(Value::Local(LocalId::new(8))),
                                            ],
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(10)),
                                            value: Rvalue::Load(Place::local(LocalId::new(9))),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(11)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Multiply,
                                                lhs: Value::Local(LocalId::new(10)),
                                                rhs: Value::Local(LocalId::new(7)),
                                            },
                                        }),
                                        stmt(StatementKind::OutputStore {
                                            output: crate::OutputId::new(0),
                                            element: None,
                                            bounds: crate::BoundsMode::Clamp,
                                            frame: Value::Local(LocalId::new(3)),
                                            value: Value::Local(LocalId::new(11)),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(1)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(1)),
                                                rhs: Value::Constant(ScalarValue::I32(1)),
                                            },
                                        }),
                                    ],
                                },
                                else_block: Block {
                                    statements: vec![stmt(StatementKind::Break)],
                                },
                                settled_fallback: false,
                            }),
                        ],
                    },
                }),
            ],
        },
        source: SourceSpan::UNKNOWN,
    };
    program.functions = vec![init, process, producer];

    // SAFETY: `write_out` unconditionally writes its `ResultReference` parameter
    // before returning, satisfying the trusted producer contract.
    let validated =
        unsafe { crate::validate_owned_with_producer_proofs(program) }.expect("valid test MIR");
    let (optimized, _) = crate::optimize(validated).expect("optimize must preserve validity");
    // Re-validate explicitly to guarantee all definite-assignment invariants hold.
    // SAFETY: `optimize` preserves the producer proof of `write_out`.
    unsafe { crate::validate_with_producer_proofs(optimized.as_program()) }
        .expect("optimized MIR must validate");
}

#[test]
fn control_output_store_prevents_hoisting_control_mirror_reads() {
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let bool_ty = TypeId::new(2);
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
        Type::Scalar(ScalarType::Bool),
    ];
    program.interface.inputs.push(Input {
        name: "in1".into(),
        ty: f32_ty,
        default: Some(crate::ConstantValue::Scalar(ScalarValue::F32(0.0))),
        range: None,
    });
    program.interface.outputs.push(Output {
        name: "out1".into(),
        ty: f32_ty,
    });
    program.interface.params.push(Param {
        enumeration: None,
        name: "angle".into(),
        ty: f32_ty,
        default: crate::ConstantValue::Scalar(ScalarValue::F32(0.0)),
        range: None,
        control: crate::ParamControl::default(),
    });
    // @state0 = smoother s, @state1 = control mirror
    program.state.push(StateSlot {
        name: "s".into(),
        ty: f32_ty,
        integer_range: None,
        persistence: StatePersistence::Snapshot,
        authored: true,
        pinned: false,
    });
    program.state.push(StateSlot {
        name: "meter_mirror".into(),
        ty: f32_ty,
        integer_range: None,
        persistence: StatePersistence::ControlMirror,
        authored: false,
        pinned: false,
    });
    program
        .interface
        .control_outputs
        .push(crate::ControlOutput {
            enumeration: None,
            name: "meter".into(),
            ty: f32_ty,
            mirror: StateId::new(1),
        });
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
    // Loop updates smoother `@state0`, stores `in1` via `ControlOutputStore` (mirror `@state1`),
    // then reads `@state1` and computes `cos(mirror) * cos(s)` -> `out1`.
    let process = Function {
        name: "onda_process".into(),
        kind: FunctionKind::Process,
        attributes: FunctionAttributes::default(),
        params: process_function_params(i32_ty),
        results: vec![],
        locals: vec![
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %0 = frames
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %1 = idx
            Local {
                name: None,
                ty: bool_ty,
                integer_range: None,
            }, // %2 = cond
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %3 = frame
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %4 = param angle
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %5 = s
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %6 = next_s
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %7 = cos(next_s)
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %8 = in1
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %9 = load @state1 (mirror)
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %10 = cos(%9)
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %11 = %10 * %7
        ],
        body: Block {
            statements: vec![
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Load(Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                        projections: vec![],
                    }),
                }),
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(1)),
                    value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                }),
                stmt(StatementKind::Loop {
                    body: Block {
                        statements: vec![
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(2)),
                                value: Rvalue::Compare {
                                    op: CompareOp::Less,
                                    lhs: Value::Local(LocalId::new(1)),
                                    rhs: Value::Local(LocalId::new(0)),
                                },
                            }),
                            stmt(StatementKind::If {
                                condition: Value::Local(LocalId::new(2)),
                                then_block: Block {
                                    statements: vec![
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(3)),
                                            value: Rvalue::ProcessFrame {
                                                offset: Value::Local(LocalId::new(1)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(4)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::Param(crate::ParamId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(5)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(6)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(5)),
                                                rhs: Value::Local(LocalId::new(4)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            },
                                            value: Rvalue::Use(Value::Local(LocalId::new(6))),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(7)),
                                            value: Rvalue::Intrinsic {
                                                intrinsic: Intrinsic::Cos,
                                                args: vec![Value::Local(LocalId::new(6))],
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(8)),
                                            value: Rvalue::InputLoad {
                                                input: crate::InputId::new(0),
                                                element: None,
                                                bounds: crate::BoundsMode::Clamp,
                                                frame: Value::Local(LocalId::new(3)),
                                            },
                                        }),
                                        stmt(StatementKind::ControlOutputStore {
                                            output: crate::ControlOutputId::new(0),
                                            element: None,
                                            bounds: crate::BoundsMode::Clamp,
                                            value: Value::Local(LocalId::new(8)),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(9)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::State(StateId::new(1)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(10)),
                                            value: Rvalue::Intrinsic {
                                                intrinsic: Intrinsic::Cos,
                                                args: vec![Value::Local(LocalId::new(9))],
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(11)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Multiply,
                                                lhs: Value::Local(LocalId::new(10)),
                                                rhs: Value::Local(LocalId::new(7)),
                                            },
                                        }),
                                        stmt(StatementKind::OutputStore {
                                            output: crate::OutputId::new(0),
                                            element: None,
                                            bounds: crate::BoundsMode::Clamp,
                                            frame: Value::Local(LocalId::new(3)),
                                            value: Value::Local(LocalId::new(11)),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(1)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(1)),
                                                rhs: Value::Constant(ScalarValue::I32(1)),
                                            },
                                        }),
                                    ],
                                },
                                else_block: Block {
                                    statements: vec![stmt(StatementKind::Break)],
                                },
                                settled_fallback: false,
                            }),
                        ],
                    },
                }),
            ],
        },
        source: SourceSpan::UNKNOWN,
    };
    program.functions = vec![init, process];

    let validated = crate::validate_owned(program).expect("valid test MIR");
    let (optimized, _) = crate::optimize(validated).expect("optimize succeeds");
    let proc_fn = &optimized.as_program().functions[1];

    // If settled versioning fired, `@state1` (control mirror) must NEVER be
    // hoisted before the settled loop because `ControlOutputStore` mutates it.
    if let Some(then_block) = proc_fn.body.statements.iter().find_map(|s| match &s.kind {
        StatementKind::If {
            then_block,
            else_block,
            ..
        } if then_block
            .statements
            .iter()
            .any(|x| matches!(x.kind, StatementKind::Loop { .. }))
            && else_block
                .statements
                .iter()
                .any(|x| matches!(x.kind, StatementKind::Loop { .. })) =>
        {
            Some(then_block)
        }
        _ => None,
    }) {
        let mut saw_loop = false;
        let mut hoisted_mirror = false;
        for s in &then_block.statements {
            match &s.kind {
                StatementKind::Assign {
                    value:
                        Rvalue::Load(Place {
                            base: PlaceBase::State(st),
                            ..
                        }),
                    ..
                } if !saw_loop && *st == StateId::new(1) => {
                    hoisted_mirror = true;
                }
                StatementKind::Loop { .. } => {
                    saw_loop = true;
                }
                _ => {}
            }
        }
        assert!(
            !hoisted_mirror,
            "control mirror mutated by ControlOutputStore must not be hoisted out of settled loop"
        );
    }
}

#[test]
fn guard_uses_atan2_same_zero_sign_without_division() {
    let mut func = Function {
        name: "f".into(),
        kind: FunctionKind::Process,
        attributes: FunctionAttributes::default(),
        params: Vec::new(),
        results: Vec::new(),
        locals: vec![
            Local {
                name: None,
                ty: TypeId::new(0),
                integer_range: None,
            }, // %0 = cur
            Local {
                name: None,
                ty: TypeId::new(0),
                integer_range: None,
            }, // %1 = next
            Local {
                name: None,
                ty: TypeId::new(1),
                integer_range: None,
            }, // %2 = guard_local
        ],
        body: Block::default(),
        source: SourceSpan::UNKNOWN,
    };
    let mut out = Vec::new();
    emit_guard_same_zero_sign(
        &mut func,
        TypeId::new(1),
        TypeId::new(0),
        ScalarType::F32,
        SourceSpan::UNKNOWN,
        LocalId::new(0),
        LocalId::new(1),
        LocalId::new(2),
        &mut out,
    );
    let mut atan2_count = 0usize;
    let mut saw_div = false;
    fn scan(stmts: &[Statement], atan2_count: &mut usize, saw_div: &mut bool) {
        for st in stmts {
            match &st.kind {
                StatementKind::Assign {
                    value:
                        Rvalue::Intrinsic {
                            intrinsic: Intrinsic::Atan2,
                            ..
                        },
                    ..
                } => *atan2_count += 1,
                StatementKind::Assign {
                    value:
                        Rvalue::Binary {
                            op: BinaryOp::Divide,
                            ..
                        },
                    ..
                } => *saw_div = true,
                StatementKind::If {
                    then_block,
                    else_block,
                    ..
                } => {
                    scan(&then_block.statements, atan2_count, saw_div);
                    scan(&else_block.statements, atan2_count, saw_div);
                }
                _ => {}
            }
        }
    }
    scan(&out, &mut atan2_count, &mut saw_div);
    assert!(
        atan2_count == 2 && !saw_div,
        "emit_guard_same_zero_sign must compare finite atan2(cur, -1.0) and atan2(next, -1.0) rather than 1.0 / 0.0"
    );
}

#[test]
fn compute_cone_slice_kills_reused_non_cone_temp_before_guard_cloning() {
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let bool_ty = TypeId::new(2);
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
        Type::Scalar(ScalarType::Bool),
    ];
    program.interface.inputs.push(Input {
        name: "in1".into(),
        ty: f32_ty,
        default: Some(crate::ConstantValue::Scalar(ScalarValue::F32(0.0))),
        range: None,
    });
    program.interface.outputs.push(Output {
        name: "out1".into(),
        ty: f32_ty,
    });
    program.interface.params.push(Param {
        enumeration: None,
        name: "target".into(),
        ty: f32_ty,
        default: crate::ConstantValue::Scalar(ScalarValue::F32(1.0)),
        range: None,
        control: crate::ParamControl::default(),
    });
    program.state.push(StateSlot {
        name: "s".into(),
        ty: f32_ty,
        integer_range: None,
        persistence: StatePersistence::Snapshot,
        authored: true,
        pinned: false,
    });
    let init = Function {
        name: "onda_init".into(),
        kind: FunctionKind::Init,
        attributes: FunctionAttributes::default(),
        params: Vec::new(),
        results: Vec::new(),
        locals: Vec::new(),
        body: Block::default(),
        source: SourceSpan::UNKNOWN,
    };
    // `%4` is reused: first holds `InputLoad { frame }` for audio output, then
    // is unconditionally overwritten by the cone (`%4 = @state0; @state0 = %4 * 0.5 + target * 0.5`).
    let process = Function {
        name: "onda_process".into(),
        kind: FunctionKind::Process,
        attributes: FunctionAttributes::default(),
        params: process_function_params(i32_ty),
        results: Vec::new(),
        locals: vec![
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %0 = frames
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %1 = idx
            Local {
                name: None,
                ty: bool_ty,
                integer_range: None,
            }, // %2 = cond
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %3 = frame
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %4 = reused temp
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %5 = target
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %6 = s * 0.5
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %7 = target * 0.5
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %8 = next_s
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %9 = cos(next_s)
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %10 = out
        ],
        body: Block {
            statements: vec![
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Load(Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                        projections: Vec::new(),
                    }),
                }),
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(1)),
                    value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                }),
                stmt(StatementKind::Loop {
                    body: Block {
                        statements: vec![
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(2)),
                                value: Rvalue::Compare {
                                    op: CompareOp::Less,
                                    lhs: Value::Local(LocalId::new(1)),
                                    rhs: Value::Local(LocalId::new(0)),
                                },
                            }),
                            stmt(StatementKind::If {
                                condition: Value::Local(LocalId::new(2)),
                                then_block: Block {
                                    statements: vec![
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(3)),
                                            value: Rvalue::ProcessFrame {
                                                offset: Value::Local(LocalId::new(1)),
                                            },
                                        }),
                                        // Non-cone write to `%4`:
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(4)),
                                            value: Rvalue::InputLoad {
                                                input: crate::InputId::new(0),
                                                element: None,
                                                bounds: crate::BoundsMode::Clamp,
                                                frame: Value::Local(LocalId::new(3)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(10)),
                                            value: Rvalue::Use(Value::Local(LocalId::new(4))),
                                        }),
                                        // Unconditional overwrite of `%4` inside the cone:
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(4)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: Vec::new(),
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(5)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::Param(crate::ParamId::new(0)),
                                                projections: Vec::new(),
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(6)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Multiply,
                                                lhs: Value::Local(LocalId::new(4)),
                                                rhs: Value::Constant(ScalarValue::F32(0.5)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(7)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Multiply,
                                                lhs: Value::Local(LocalId::new(5)),
                                                rhs: Value::Constant(ScalarValue::F32(0.5)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(8)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(6)),
                                                rhs: Value::Local(LocalId::new(7)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: Vec::new(),
                                            },
                                            value: Rvalue::Use(Value::Local(LocalId::new(8))),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(9)),
                                            value: Rvalue::Intrinsic {
                                                intrinsic: Intrinsic::Cos,
                                                args: vec![Value::Local(LocalId::new(8))],
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(10)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Multiply,
                                                lhs: Value::Local(LocalId::new(10)),
                                                rhs: Value::Local(LocalId::new(9)),
                                            },
                                        }),
                                        stmt(StatementKind::OutputStore {
                                            output: crate::OutputId::new(0),
                                            element: None,
                                            bounds: crate::BoundsMode::Clamp,
                                            frame: Value::Local(LocalId::new(3)),
                                            value: Value::Local(LocalId::new(10)),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(1)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(1)),
                                                rhs: Value::Constant(ScalarValue::I32(1)),
                                            },
                                        }),
                                    ],
                                },
                                else_block: Block {
                                    statements: vec![stmt(StatementKind::Break)],
                                },
                                settled_fallback: false,
                            }),
                        ],
                    },
                }),
            ],
        },
        source: SourceSpan::UNKNOWN,
    };
    program.functions = vec![init, process];
    let mut program = crate::validate_owned(program)
        .expect("initial MIR valid")
        .into_program();

    let mut stats = PassStats::default();
    let changed = version_settled_process_loop(&mut program, &mut stats);
    assert!(
        changed,
        "reused temp killed by cone should still version cleanly"
    );
    crate::validate_owned(program)
        .expect("versioned MIR must validate without pulling InputLoad into pre-loop guard");
}

#[test]
fn does_not_hoist_multi_write_local_across_intervening_read() {
    // Sample loop where a single local `%t` is written twice by hoistable ops
    // (`%t = sin(@state0)` then `%t = cos(@state0)`) with a non-hoistable read
    // (`out1 = in1 * %t`) in between. Hoisting both writes before the loop would
    // overwrite `%t` with `cos(@state0)` before `out1` reads it.
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let bool_ty = TypeId::new(2);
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
        Type::Scalar(ScalarType::Bool),
    ];
    program.interface.inputs.push(Input {
        name: "in1".into(),
        ty: f32_ty,
        default: Some(crate::ConstantValue::Scalar(ScalarValue::F32(0.0))),
        range: None,
    });
    for name in ["out1", "out2"] {
        program.interface.outputs.push(Output {
            name: name.into(),
            ty: f32_ty,
        });
    }
    program.interface.params.push(Param {
        enumeration: None,
        name: "target".into(),
        ty: f32_ty,
        default: crate::ConstantValue::Scalar(ScalarValue::F32(0.5)),
        range: None,
        control: crate::ParamControl::default(),
    });
    program.state.push(StateSlot {
        name: "s".into(),
        ty: f32_ty,
        integer_range: None,
        persistence: StatePersistence::Snapshot,
        authored: true,
        pinned: false,
    });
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
        params: process_function_params(i32_ty),
        results: vec![],
        locals: vec![
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %0 = frames
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %1 = idx
            Local {
                name: None,
                ty: bool_ty,
                integer_range: None,
            }, // %2 = cond
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %3 = frame
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %4 = s_cur
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %5 = target
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %6 = s_next
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %7 = reusable %t (written by sin AND cos)
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %8 = in1
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %9 = prod
        ],
        body: Block {
            statements: vec![
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Load(Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                        projections: vec![],
                    }),
                }),
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(1)),
                    value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                }),
                stmt(StatementKind::Loop {
                    body: Block {
                        statements: vec![
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(2)),
                                value: Rvalue::Compare {
                                    op: CompareOp::Less,
                                    lhs: Value::Local(LocalId::new(1)),
                                    rhs: Value::Local(LocalId::new(0)),
                                },
                            }),
                            stmt(StatementKind::If {
                                condition: Value::Local(LocalId::new(2)),
                                then_block: Block {
                                    statements: vec![
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(3)),
                                            value: Rvalue::ProcessFrame {
                                                offset: Value::Local(LocalId::new(1)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(4)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(5)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::Param(crate::ParamId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(6)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(4)),
                                                rhs: Value::Local(LocalId::new(5)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(6)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Multiply,
                                                lhs: Value::Local(LocalId::new(6)),
                                                rhs: Value::Constant(ScalarValue::F32(0.5)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            },
                                            value: Rvalue::Use(Value::Local(LocalId::new(6))),
                                        }),
                                        // Write #1 to %7: sin(s_next)
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(7)),
                                            value: Rvalue::Intrinsic {
                                                intrinsic: Intrinsic::Sin,
                                                args: vec![Value::Local(LocalId::new(6))],
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(8)),
                                            value: Rvalue::InputLoad {
                                                input: crate::InputId::new(0),
                                                element: None,
                                                bounds: crate::BoundsMode::Clamp,
                                                frame: Value::Local(LocalId::new(3)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(9)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Multiply,
                                                lhs: Value::Local(LocalId::new(8)),
                                                rhs: Value::Local(LocalId::new(7)),
                                            },
                                        }),
                                        stmt(StatementKind::OutputStore {
                                            output: crate::OutputId::new(0),
                                            element: None,
                                            bounds: crate::BoundsMode::Clamp,
                                            frame: Value::Local(LocalId::new(3)),
                                            value: Value::Local(LocalId::new(9)),
                                        }),
                                        // Write #2 to %7: cos(s_next)
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(7)),
                                            value: Rvalue::Intrinsic {
                                                intrinsic: Intrinsic::Cos,
                                                args: vec![Value::Local(LocalId::new(6))],
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(9)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Multiply,
                                                lhs: Value::Local(LocalId::new(8)),
                                                rhs: Value::Local(LocalId::new(7)),
                                            },
                                        }),
                                        stmt(StatementKind::OutputStore {
                                            output: crate::OutputId::new(1),
                                            element: None,
                                            bounds: crate::BoundsMode::Clamp,
                                            frame: Value::Local(LocalId::new(3)),
                                            value: Value::Local(LocalId::new(9)),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(1)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(1)),
                                                rhs: Value::Constant(ScalarValue::I32(1)),
                                            },
                                        }),
                                    ],
                                },
                                else_block: Block {
                                    statements: vec![stmt(StatementKind::Break)],
                                },
                                settled_fallback: false,
                            }),
                        ],
                    },
                }),
            ],
        },
        source: SourceSpan::UNKNOWN,
    };
    program.functions = vec![init, process];
    let mut program = crate::validate_owned(program)
        .expect("initial MIR valid")
        .into_program();
    let mut stats = PassStats::default();
    let changed = version_settled_process_loop(&mut program, &mut stats);
    if changed {
        // If the loop still versioned (e.g. for statelessness), neither `sin` nor `cos`
        // writing to multi-def `%7` may be hoisted out of the settled loop.
        let proc_fn = &program.functions[1];
        for s in &proc_fn.body.statements {
            if let StatementKind::If { then_block, .. } = &s.kind {
                let mut before_loop = true;
                for ts in &then_block.statements {
                    if matches!(ts.kind, StatementKind::Loop { .. }) {
                        before_loop = false;
                    } else if before_loop {
                        assert!(
                            !matches!(
                                ts.kind,
                                StatementKind::Assign {
                                    value: Rvalue::Intrinsic {
                                        intrinsic: Intrinsic::Sin | Intrinsic::Cos,
                                        ..
                                    },
                                    ..
                                }
                            ),
                            "multi-write local `%7` must not be hoisted before settled loop"
                        );
                    }
                }
            }
        }
    }
    crate::validate_owned(program).expect("MIR remains valid");
}

#[test]
fn guards_signed_zero_negation_when_temp_is_overwritten_later_in_loop() {
    // Regression: `%t = @s; %neg = -%t; @s = %neg; %t = 0.0` (later overwrite of `%t`
    // in the same loop body) must be protected against `-0.0 <-> +0.0` oscillation
    // by the authoritative `atan2(cur, -1.0) == atan2(next, -1.0)` zero-sign guard.
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let bool_ty = TypeId::new(2);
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
        Type::Scalar(ScalarType::Bool),
    ];
    program.interface.outputs.push(Output {
        name: "out1".into(),
        ty: f32_ty,
    });
    program.state.push(StateSlot {
        name: "s".into(),
        ty: f32_ty,
        integer_range: None,
        persistence: StatePersistence::Snapshot,
        authored: true,
        pinned: false,
    });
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
        params: process_function_params(i32_ty),
        results: vec![],
        locals: vec![
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %0 = frames
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %1 = idx
            Local {
                name: None,
                ty: bool_ty,
                integer_range: None,
            }, // %2 = cond
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %3 = frame
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %4 = temp %t (holds @s, later overwritten with 0.0)
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %5 = -%t
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %6 = sin(@s)
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %7 = post-store @s
        ],
        body: Block {
            statements: vec![
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Load(Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                        projections: vec![],
                    }),
                }),
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(1)),
                    value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                }),
                stmt(StatementKind::Loop {
                    body: Block {
                        statements: vec![
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(2)),
                                value: Rvalue::Compare {
                                    op: CompareOp::Less,
                                    lhs: Value::Local(LocalId::new(1)),
                                    rhs: Value::Local(LocalId::new(0)),
                                },
                            }),
                            stmt(StatementKind::If {
                                condition: Value::Local(LocalId::new(2)),
                                then_block: Block {
                                    statements: vec![
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(3)),
                                            value: Rvalue::ProcessFrame {
                                                offset: Value::Local(LocalId::new(1)),
                                            },
                                        }),
                                        // %4 = @s
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(4)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        // %5 = -%4
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(5)),
                                            value: Rvalue::Unary {
                                                op: UnaryOp::Negate,
                                                operand: Value::Local(LocalId::new(4)),
                                            },
                                        }),
                                        // @s = %5
                                        stmt(StatementKind::Assign {
                                            destination: Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            },
                                            value: Rvalue::Use(Value::Local(LocalId::new(5))),
                                        }),
                                        // %7 = @s; %6 = sin(%7) (expensive hoistable op after settling)
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(7)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(6)),
                                            value: Rvalue::Intrinsic {
                                                intrinsic: Intrinsic::Sin,
                                                args: vec![Value::Local(LocalId::new(7))],
                                            },
                                        }),
                                        // Overwrite %4 with invariant constant 0.0 after the cone!
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(4)),
                                            value: Rvalue::Use(Value::Constant(ScalarValue::F32(
                                                0.0,
                                            ))),
                                        }),
                                        stmt(StatementKind::OutputStore {
                                            output: crate::OutputId::new(0),
                                            element: None,
                                            frame: Value::Local(LocalId::new(3)),
                                            value: Value::Local(LocalId::new(6)),
                                            bounds: crate::BoundsMode::Checked,
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(1)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(1)),
                                                rhs: Value::Constant(ScalarValue::I32(1)),
                                            },
                                        }),
                                    ],
                                },
                                else_block: Block {
                                    statements: vec![stmt(StatementKind::Break)],
                                },
                                settled_fallback: false,
                            }),
                        ],
                    },
                }),
            ],
        },
        source: SourceSpan::UNKNOWN,
    };
    program.functions = vec![init, process];
    let mut program = crate::validate_owned(program)
        .expect("initial MIR valid")
        .into_program();
    let mut stats = PassStats::default();
    let changed = version_settled_process_loop(&mut program, &mut stats);
    assert!(
        changed,
        "negation cone can be safely versioned when guarded by exact same-zero-sign check"
    );
    fn count_atan2(stmts: &[Statement]) -> usize {
        stmts
            .iter()
            .map(|s| match &s.kind {
                StatementKind::Assign {
                    value:
                        Rvalue::Intrinsic {
                            intrinsic: Intrinsic::Atan2,
                            ..
                        },
                    ..
                } => 1,
                StatementKind::If {
                    then_block,
                    else_block,
                    ..
                } => count_atan2(&then_block.statements) + count_atan2(&else_block.statements),
                _ => 0,
            })
            .sum()
    }
    let proc_fn = &program.functions[1];
    let versioned_if_idx = proc_fn
        .body
        .statements
        .len()
        .checked_sub(1)
        .expect("versioned if at end of process");
    assert!(
        count_atan2(&proc_fn.body.statements[..versioned_if_idx]) >= 2,
        "guard must emit atan2(cur, -1.0) == atan2(next, -1.0) zero-sign check before versioned if"
    );
    crate::validate_owned(program).expect("MIR remains valid");
}

#[test]
fn skips_nonempty_process_loop_without_corrupting_mir() {
    // Regression: `nonempty_loop` form (no leading `cond = idx < limit` guard;
    // exit check is at the end) must be skipped instead of misbinding `cond_local`
    // to statement 0 (`i32` frame local) and producing ill-typed MIR.
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let bool_ty = TypeId::new(2);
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
        Type::Scalar(ScalarType::Bool),
    ];
    program.interface.outputs.push(Output {
        name: "out1".into(),
        ty: f32_ty,
    });
    program.interface.params.push(Param {
        enumeration: None,
        name: "target".into(),
        ty: f32_ty,
        default: crate::ConstantValue::Scalar(ScalarValue::F32(0.5)),
        range: None,
        control: crate::ParamControl::default(),
    });
    program.state.push(StateSlot {
        name: "s".into(),
        ty: f32_ty,
        integer_range: None,
        persistence: StatePersistence::Snapshot,
        authored: true,
        pinned: false,
    });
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
        params: process_function_params(i32_ty),
        results: vec![],
        locals: vec![
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %0 = idx
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %1 = frame
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %2 = target
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %3 = s_cur
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %4 = s_next
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %5 = sin(s_next)
            Local {
                name: None,
                ty: bool_ty,
                integer_range: None,
            }, // %6 = cond (at end)
        ],
        body: Block {
            statements: vec![
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                }),
                stmt(StatementKind::Loop {
                    body: Block {
                        statements: vec![
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(1)),
                                value: Rvalue::ProcessFrame {
                                    offset: Value::Local(LocalId::new(0)),
                                },
                            }),
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(2)),
                                value: Rvalue::Load(Place {
                                    base: PlaceBase::Param(crate::ParamId::new(0)),
                                    projections: vec![],
                                }),
                            }),
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(3)),
                                value: Rvalue::Load(Place {
                                    base: PlaceBase::State(StateId::new(0)),
                                    projections: vec![],
                                }),
                            }),
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(4)),
                                value: Rvalue::Binary {
                                    op: BinaryOp::Add,
                                    lhs: Value::Local(LocalId::new(3)),
                                    rhs: Value::Local(LocalId::new(2)),
                                },
                            }),
                            stmt(StatementKind::Assign {
                                destination: Place {
                                    base: PlaceBase::State(StateId::new(0)),
                                    projections: vec![],
                                },
                                value: Rvalue::Use(Value::Local(LocalId::new(4))),
                            }),
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(5)),
                                value: Rvalue::Intrinsic {
                                    intrinsic: Intrinsic::Sin,
                                    args: vec![Value::Local(LocalId::new(4))],
                                },
                            }),
                            stmt(StatementKind::OutputStore {
                                output: crate::OutputId::new(0),
                                element: None,
                                frame: Value::Local(LocalId::new(1)),
                                value: Value::Local(LocalId::new(5)),
                                bounds: crate::BoundsMode::Checked,
                            }),
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(0)),
                                value: Rvalue::Binary {
                                    op: BinaryOp::Add,
                                    lhs: Value::Local(LocalId::new(0)),
                                    rhs: Value::Constant(ScalarValue::I32(1)),
                                },
                            }),
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(6)),
                                value: Rvalue::Compare {
                                    op: CompareOp::Less,
                                    lhs: Value::Local(LocalId::new(0)),
                                    rhs: Value::Constant(ScalarValue::I32(64)),
                                },
                            }),
                            stmt(StatementKind::If {
                                condition: Value::Local(LocalId::new(6)),
                                then_block: Block::default(),
                                else_block: Block {
                                    statements: vec![stmt(StatementKind::Break)],
                                },
                                settled_fallback: false,
                            }),
                        ],
                    },
                }),
            ],
        },
        source: SourceSpan::UNKNOWN,
    };
    program.functions = vec![init, process];
    let mut program = crate::validate_owned(program)
        .expect("initial MIR valid")
        .into_program();
    let mut stats = PassStats::default();
    let changed = version_settled_process_loop(&mut program, &mut stats);
    assert!(!changed, "nonempty_loop form must not be versioned");
    crate::validate_owned(program).expect("MIR remains valid");
}

#[test]
fn versions_without_zero_reset_and_omits_redundant_state_commit() {
    // Regression: when `reset_stmt_idx` is None (e.g. `idx` initialized to a
    // non-zero value before the loop), the settled branch preserves the
    // pre-loop index and relies on the bit-exact `atan2` zero-sign guard
    // without emitting a redundant post-loop state commit.
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let bool_ty = TypeId::new(2);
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
        Type::Scalar(ScalarType::Bool),
    ];
    program.interface.outputs.push(Output {
        name: "out1".into(),
        ty: f32_ty,
    });
    program.interface.params.push(Param {
        enumeration: None,
        name: "target".into(),
        ty: f32_ty,
        default: crate::ConstantValue::Scalar(ScalarValue::F32(0.5)),
        range: None,
        control: crate::ParamControl::default(),
    });
    program.state.push(StateSlot {
        name: "s".into(),
        ty: f32_ty,
        integer_range: None,
        persistence: StatePersistence::Snapshot,
        authored: true,
        pinned: false,
    });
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
        params: process_function_params(i32_ty),
        results: vec![],
        locals: vec![
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %0 = frames
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %1 = idx (initialized to 8, NOT 0)
            Local {
                name: None,
                ty: bool_ty,
                integer_range: None,
            }, // %2 = cond
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %3 = frame
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %4 = target
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %5 = s_cur
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %6 = s_next
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %7 = sin(s_next)
        ],
        body: Block {
            statements: vec![
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Load(Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                        projections: vec![],
                    }),
                }),
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(1)),
                    value: Rvalue::Use(Value::Constant(ScalarValue::I32(8))),
                }),
                stmt(StatementKind::Loop {
                    body: Block {
                        statements: vec![
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(2)),
                                value: Rvalue::Compare {
                                    op: CompareOp::Less,
                                    lhs: Value::Local(LocalId::new(1)),
                                    rhs: Value::Local(LocalId::new(0)),
                                },
                            }),
                            stmt(StatementKind::If {
                                condition: Value::Local(LocalId::new(2)),
                                then_block: Block {
                                    statements: vec![
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(3)),
                                            value: Rvalue::ProcessFrame {
                                                offset: Value::Local(LocalId::new(1)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(4)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::Param(crate::ParamId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(5)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(6)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(5)),
                                                rhs: Value::Local(LocalId::new(4)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            },
                                            value: Rvalue::Use(Value::Local(LocalId::new(6))),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(7)),
                                            value: Rvalue::Intrinsic {
                                                intrinsic: Intrinsic::Sin,
                                                args: vec![Value::Local(LocalId::new(6))],
                                            },
                                        }),
                                        stmt(StatementKind::OutputStore {
                                            output: crate::OutputId::new(0),
                                            element: None,
                                            frame: Value::Local(LocalId::new(3)),
                                            value: Value::Local(LocalId::new(7)),
                                            bounds: crate::BoundsMode::Checked,
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(1)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(1)),
                                                rhs: Value::Constant(ScalarValue::I32(1)),
                                            },
                                        }),
                                    ],
                                },
                                else_block: Block {
                                    statements: vec![stmt(StatementKind::Break)],
                                },
                                settled_fallback: false,
                            }),
                        ],
                    },
                }),
            ],
        },
        source: SourceSpan::UNKNOWN,
    };
    program.functions = vec![init, process];
    let mut program = crate::validate_owned(program)
        .expect("initial MIR valid")
        .into_program();
    let mut stats = PassStats::default();
    let changed = version_settled_process_loop(&mut program, &mut stats);
    assert!(
        changed,
        "guarded sample loop without zero reset should version"
    );
    let proc_fn = &program.functions[1];
    let then_block = proc_fn
        .body
        .statements
        .iter()
        .rev()
        .find_map(|s| match &s.kind {
            StatementKind::If { then_block, .. } => Some(then_block),
            _ => None,
        })
        .expect("versioned if statement");
    let loop_pos = then_block
        .statements
        .iter()
        .position(|s| matches!(s.kind, StatementKind::Loop { .. }))
        .expect("settled loop in then_block");
    assert_eq!(
        loop_pos + 1,
        then_block.statements.len(),
        "bit-exact zero-sign guard eliminates post-loop state commit statements"
    );
    crate::validate_owned(program).expect("versioned MIR validates");
}

#[test]
fn emits_signed_zero_guard_when_temp_overwritten_by_invariant_or_sibling_branch() {
    // Regression: both (a) overwriting a candidate-dependent temp with a
    // loop-invariant parameter before multiplying by a candidate, and (b)
    // mutating a temp to depend on a candidate in `then_block` while `else_block`
    // multiplies a candidate by that temp, must emit the authoritative runtime
    // `atan2(cur, -1.0) == atan2(next, -1.0)` same-zero-sign guard for every
    // float candidate before the versioned `If`.
    fn count_atan2_guards(stmts: &[Statement]) -> usize {
        stmts
            .iter()
            .map(|s| match &s.kind {
                StatementKind::Assign {
                    value:
                        Rvalue::Intrinsic {
                            intrinsic: Intrinsic::Atan2,
                            ..
                        },
                    ..
                } => 1,
                StatementKind::If {
                    then_block,
                    else_block,
                    ..
                } => {
                    count_atan2_guards(&then_block.statements)
                        + count_atan2_guards(&else_block.statements)
                }
                _ => 0,
            })
            .sum()
    }

    let build_program = |sibling_branch: bool| -> Program {
        let f32_ty = TypeId::new(0);
        let i32_ty = TypeId::new(1);
        let bool_ty = TypeId::new(2);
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
            Type::Scalar(ScalarType::Bool),
        ];
        program.interface.outputs.push(Output {
            name: "out1".into(),
            ty: f32_ty,
        });
        program.interface.params.push(Param {
            enumeration: None,
            name: "factor".into(),
            ty: f32_ty,
            default: crate::ConstantValue::Scalar(ScalarValue::F32(-1.0)),
            range: None,
            control: crate::ParamControl::default(),
        });
        program.state.push(StateSlot {
            name: "s".into(),
            ty: f32_ty,
            integer_range: None,
            persistence: StatePersistence::Snapshot,
            authored: true,
            pinned: false,
        });
        program.state.push(StateSlot {
            name: "s2".into(),
            ty: f32_ty,
            integer_range: None,
            persistence: StatePersistence::Snapshot,
            authored: true,
            pinned: false,
        });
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
        let state0_place = || Place {
            base: PlaceBase::State(StateId::new(0)),
            projections: vec![],
        };
        let state1_place = || Place {
            base: PlaceBase::State(StateId::new(1)),
            projections: vec![],
        };
        let mut loop_body = vec![
            stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(3)),
                value: Rvalue::ProcessFrame {
                    offset: Value::Local(LocalId::new(1)),
                },
            }),
            // %4 = factor (invariant)
            stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(4)),
                value: Rvalue::Load(Place {
                    base: PlaceBase::Param(crate::ParamId::new(0)),
                    projections: vec![],
                }),
            }),
            // %5 = @s
            stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(5)),
                value: Rvalue::Load(state0_place()),
            }),
        ];
        if sibling_branch {
            // %6 = %4 (temp initially invariant)
            // if %4 > 10.0 { %6 = %5; @s2 = %6 } else { %7 = %5 * %6; @s = %7 }
            loop_body.push(stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(6)),
                value: Rvalue::Use(Value::Local(LocalId::new(4))),
            }));
            loop_body.push(stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(9)),
                value: Rvalue::Compare {
                    op: CompareOp::Greater,
                    lhs: Value::Local(LocalId::new(4)),
                    rhs: Value::Constant(ScalarValue::F32(10.0)),
                },
            }));
            loop_body.push(stmt(StatementKind::If {
                condition: Value::Local(LocalId::new(9)),
                then_block: Block {
                    statements: vec![
                        stmt(StatementKind::Assign {
                            destination: Place::local(LocalId::new(6)),
                            value: Rvalue::Use(Value::Local(LocalId::new(5))),
                        }),
                        stmt(StatementKind::Assign {
                            destination: state1_place(),
                            value: Rvalue::Use(Value::Local(LocalId::new(6))),
                        }),
                    ],
                },
                else_block: Block {
                    statements: vec![
                        stmt(StatementKind::Assign {
                            destination: Place::local(LocalId::new(7)),
                            value: Rvalue::Binary {
                                op: BinaryOp::Multiply,
                                lhs: Value::Local(LocalId::new(5)),
                                rhs: Value::Local(LocalId::new(6)),
                            },
                        }),
                        stmt(StatementKind::Assign {
                            destination: state0_place(),
                            value: Rvalue::Use(Value::Local(LocalId::new(7))),
                        }),
                    ],
                },
                settled_fallback: false,
            }));
        } else {
            // %6 = %5 + 1.0 (candidate-dependent, live into @s2 so it stays in the cone),
            // then %6 = %4 (invariant overwrite), then %7 = %5 * %6; @s = %7.
            loop_body.push(stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(6)),
                value: Rvalue::Binary {
                    op: BinaryOp::Add,
                    lhs: Value::Local(LocalId::new(5)),
                    rhs: Value::Constant(ScalarValue::F32(1.0)),
                },
            }));
            loop_body.push(stmt(StatementKind::Assign {
                destination: state1_place(),
                value: Rvalue::Use(Value::Local(LocalId::new(6))),
            }));
            loop_body.push(stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(6)),
                value: Rvalue::Use(Value::Local(LocalId::new(4))),
            }));
            loop_body.push(stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(7)),
                value: Rvalue::Binary {
                    op: BinaryOp::Multiply,
                    lhs: Value::Local(LocalId::new(5)),
                    rhs: Value::Local(LocalId::new(6)),
                },
            }));
            loop_body.push(stmt(StatementKind::Assign {
                destination: state0_place(),
                value: Rvalue::Use(Value::Local(LocalId::new(7))),
            }));
        }
        // Expensive pure read of @s (distinct local %10) so hoisting is profitable.
        loop_body.extend([
            stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(10)),
                value: Rvalue::Load(state0_place()),
            }),
            stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(8)),
                value: Rvalue::Intrinsic {
                    intrinsic: Intrinsic::Sin,
                    args: vec![Value::Local(LocalId::new(10))],
                },
            }),
            stmt(StatementKind::OutputStore {
                output: crate::OutputId::new(0),
                element: None,
                frame: Value::Local(LocalId::new(3)),
                value: Value::Local(LocalId::new(8)),
                bounds: crate::BoundsMode::Checked,
            }),
            stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(1)),
                value: Rvalue::Binary {
                    op: BinaryOp::Add,
                    lhs: Value::Local(LocalId::new(1)),
                    rhs: Value::Constant(ScalarValue::I32(1)),
                },
            }),
        ]);
        let process = Function {
            name: "onda_process".into(),
            kind: FunctionKind::Process,
            attributes: FunctionAttributes::default(),
            params: process_function_params(i32_ty),
            results: vec![],
            locals: vec![
                Local {
                    name: None,
                    ty: i32_ty,
                    integer_range: None,
                }, // %0 = frames
                Local {
                    name: None,
                    ty: i32_ty,
                    integer_range: None,
                }, // %1 = idx
                Local {
                    name: None,
                    ty: bool_ty,
                    integer_range: None,
                }, // %2 = cond
                Local {
                    name: None,
                    ty: i32_ty,
                    integer_range: None,
                }, // %3 = frame
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %4 = factor
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %5 = @s
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %6 = reused temp
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %7 = next_s
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %8 = sin(s)
                Local {
                    name: None,
                    ty: bool_ty,
                    integer_range: None,
                }, // %9 = branch cond
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %10 = post-store @s
            ],
            body: Block {
                statements: vec![
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(0)),
                        value: Rvalue::Load(Place {
                            base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                            projections: vec![],
                        }),
                    }),
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(1)),
                        value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                    }),
                    stmt(StatementKind::Loop {
                        body: Block {
                            statements: vec![
                                stmt(StatementKind::Assign {
                                    destination: Place::local(LocalId::new(2)),
                                    value: Rvalue::Compare {
                                        op: CompareOp::Less,
                                        lhs: Value::Local(LocalId::new(1)),
                                        rhs: Value::Local(LocalId::new(0)),
                                    },
                                }),
                                stmt(StatementKind::If {
                                    condition: Value::Local(LocalId::new(2)),
                                    then_block: Block {
                                        statements: loop_body,
                                    },
                                    else_block: Block {
                                        statements: vec![stmt(StatementKind::Break)],
                                    },
                                    settled_fallback: false,
                                }),
                            ],
                        },
                    }),
                ],
            },
            source: SourceSpan::UNKNOWN,
        };
        program.functions = vec![init, process];
        crate::validate_owned(program)
            .expect("initial MIR valid")
            .into_program()
    };

    for (name, sibling_branch) in [
        ("invariant_overwrite", false),
        ("sibling_branch_leak", true),
    ] {
        let mut program = build_program(sibling_branch);
        let mut stats = PassStats::default();
        let changed = version_settled_process_loop(&mut program, &mut stats);
        assert!(changed, "{name}: loop should version");
        let proc_fn = &program.functions[1];
        let versioned_if_idx = proc_fn
            .body
            .statements
            .len()
            .checked_sub(1)
            .expect("versioned if at end of process");
        assert!(
            count_atan2_guards(&proc_fn.body.statements[..versioned_if_idx]) >= 4,
            "{name}: guard must emit atan2 same-zero-sign checks for both float candidates before versioned if"
        );
        crate::validate_owned(program).expect("versioned MIR validates");
    }
}

#[test]
fn nested_if_guard_cone_near_local_limit_declines_without_overflowing_locals() {
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let bool_ty = TypeId::new(2);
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
        Type::Scalar(ScalarType::Bool),
    ];
    program.interface.outputs.push(Output {
        name: "out1".into(),
        ty: f32_ty,
    });
    program.interface.params.push(Param {
        enumeration: None,
        name: "factor".into(),
        ty: f32_ty,
        default: crate::ConstantValue::Scalar(ScalarValue::F32(0.5)),
        range: None,
        control: crate::ParamControl::default(),
    });
    program.state.push(StateSlot {
        name: "s".into(),
        ty: f32_ty,
        integer_range: None,
        persistence: StatePersistence::Snapshot,
        authored: true,
        pinned: false,
    });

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

    // Build a single top-level `If` inside the loop body whose branches contain
    // 20 `s = s * factor` assignments (each needing 2 locals in
    // `emit_guard_not_neg_zero` plus temps = ~40+ guard locals), while the
    // top-level `guard_cone_stmts` count is small.
    let mut nested_branch = Vec::new();
    for _ in 0..10 {
        nested_branch.push(stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(5)),
            value: Rvalue::Load(Place {
                base: PlaceBase::State(StateId::new(0)),
                projections: vec![],
            }),
        }));
        nested_branch.push(stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(6)),
            value: Rvalue::Binary {
                op: BinaryOp::Multiply,
                lhs: Value::Local(LocalId::new(5)),
                rhs: Value::Local(LocalId::new(4)),
            },
        }));
        nested_branch.push(stmt(StatementKind::Assign {
            destination: Place {
                base: PlaceBase::State(StateId::new(0)),
                projections: vec![],
            },
            value: Rvalue::Use(Value::Local(LocalId::new(6))),
        }));
    }
    let nested_if = stmt(StatementKind::If {
        condition: Value::Local(LocalId::new(8)),
        then_block: Block {
            statements: nested_branch.clone(),
        },
        else_block: Block {
            statements: nested_branch,
        },
        settled_fallback: false,
    });
    let loop_body = vec![
        stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(3)),
            value: Rvalue::ProcessFrame {
                offset: Value::Local(LocalId::new(1)),
            },
        }),
        stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(4)),
            value: Rvalue::Load(Place {
                base: PlaceBase::Param(crate::ParamId::new(0)),
                projections: vec![],
            }),
        }),
        stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(8)),
            value: Rvalue::Compare {
                op: CompareOp::Greater,
                lhs: Value::Local(LocalId::new(4)),
                rhs: Value::Constant(ScalarValue::F32(0.0)),
            },
        }),
        nested_if,
        stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(9)),
            value: Rvalue::Load(Place {
                base: PlaceBase::State(StateId::new(0)),
                projections: vec![],
            }),
        }),
        stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(7)),
            value: Rvalue::Intrinsic {
                intrinsic: Intrinsic::Sin,
                args: vec![Value::Local(LocalId::new(9))],
            },
        }),
        stmt(StatementKind::OutputStore {
            output: crate::OutputId::new(0),
            element: None,
            bounds: crate::BoundsMode::Checked,
            frame: Value::Local(LocalId::new(3)),
            value: Value::Local(LocalId::new(7)),
        }),
        stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(1)),
            value: Rvalue::Binary {
                op: BinaryOp::Add,
                lhs: Value::Local(LocalId::new(1)),
                rhs: Value::Constant(ScalarValue::I32(1)),
            },
        }),
    ];

    let mut locals = vec![
        Local {
            name: None,
            ty: i32_ty,
            integer_range: None,
        }, // %0 = frames
        Local {
            name: None,
            ty: i32_ty,
            integer_range: None,
        }, // %1 = idx
        Local {
            name: None,
            ty: bool_ty,
            integer_range: None,
        }, // %2 = cond
        Local {
            name: None,
            ty: i32_ty,
            integer_range: None,
        }, // %3 = frame
        Local {
            name: None,
            ty: f32_ty,
            integer_range: None,
        }, // %4 = factor
        Local {
            name: None,
            ty: f32_ty,
            integer_range: None,
        }, // %5 = s
        Local {
            name: None,
            ty: f32_ty,
            integer_range: None,
        }, // %6 = next_s
        Local {
            name: None,
            ty: f32_ty,
            integer_range: None,
        }, // %7 = sin(s)
        Local {
            name: None,
            ty: bool_ty,
            integer_range: None,
        }, // %8 = branch cond
        Local {
            name: None,
            ty: f32_ty,
            integer_range: None,
        }, // %9 = post-store @s
    ];
    // Leave only 40 locals of headroom: enough to fool a top-level statement
    // estimate, but fewer than the recursive nested `If` guard actually needs.
    while locals.len() < crate::MAX_FUNCTION_LOCAL_COUNT - 40 {
        locals.push(Local {
            name: None,
            ty: f32_ty,
            integer_range: None,
        });
    }

    let process = Function {
        name: "onda_process".into(),
        kind: FunctionKind::Process,
        attributes: FunctionAttributes::default(),
        params: process_function_params(i32_ty),
        results: vec![],
        locals,
        body: Block {
            statements: vec![
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Load(Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                        projections: vec![],
                    }),
                }),
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(1)),
                    value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                }),
                stmt(StatementKind::Loop {
                    body: Block {
                        statements: vec![
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(2)),
                                value: Rvalue::Compare {
                                    op: CompareOp::Less,
                                    lhs: Value::Local(LocalId::new(1)),
                                    rhs: Value::Local(LocalId::new(0)),
                                },
                            }),
                            stmt(StatementKind::If {
                                condition: Value::Local(LocalId::new(2)),
                                then_block: Block {
                                    statements: loop_body,
                                },
                                else_block: Block {
                                    statements: vec![stmt(StatementKind::Break)],
                                },
                                settled_fallback: false,
                            }),
                        ],
                    },
                }),
            ],
        },
        source: SourceSpan::UNKNOWN,
    };
    program.functions = vec![init, process];

    let mut program = crate::validate_owned(program)
        .expect("initial MIR valid")
        .into_program();
    let mut stats = PassStats::default();
    let changed = version_settled_process_loop(&mut program, &mut stats);
    assert!(
        !changed,
        "must decline versioning when recursive guard cone locals would exceed MAX_FUNCTION_LOCAL_COUNT"
    );
    assert!(program.functions[1].locals.len() <= crate::MAX_FUNCTION_LOCAL_COUNT);
    crate::validate_owned(program).expect("declined MIR stays valid");
}

#[test]
fn declines_cone_if_with_sibling_assignment_reading_loop_index() {
    // Regression: when a cone `If` with a loop-invariant condition updates a
    // candidate state `@s` AND executes a sibling pure local assignment reading
    // `counted.index` (`%1`), cloning the `If` into pre-loop `guard_stmts`
    // (before `%1 = 0`) would read an uninitialized local and fail
    // `validate_definite_assignment`.
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let bool_ty = TypeId::new(2);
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
        Type::Scalar(ScalarType::Bool),
    ];
    program.interface.params.push(Param {
        enumeration: None,
        name: "enable".into(),
        ty: f32_ty,
        default: crate::ConstantValue::Scalar(ScalarValue::F32(1.0)),
        range: None,
        control: crate::ParamControl::default(),
    });
    program.interface.outputs.push(Output {
        name: "out1".into(),
        ty: f32_ty,
    });
    program.state.push(StateSlot {
        name: "s".into(),
        ty: f32_ty,
        integer_range: None,
        persistence: StatePersistence::Snapshot,
        authored: true,
        pinned: false,
    });

    let init = Function {
        name: "onda_processor_init".into(),
        kind: FunctionKind::Init,
        attributes: FunctionAttributes::default(),
        params: vec![],
        results: vec![],
        locals: vec![],
        body: Block::default(),
        source: SourceSpan::UNKNOWN,
    };

    // Locals:
    // %0: frames (i32)
    // %1: loop index i (i32)
    // %2: loop cond (bool)
    // %3: p = param(enable) (f32)
    // %4: cond = p > 0.5 (bool)
    // %5: y (i32) — sibling local written with `i + 1` inside cone `If`
    // %6: s_cur (f32)
    // %7: s_next (f32)
    // %8: y_f (f32)
    // %9: out (f32)
    let locals = vec![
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
            ty: bool_ty,
            integer_range: None,
        },
        Local {
            name: None,
            ty: f32_ty,
            integer_range: None,
        },
        Local {
            name: None,
            ty: bool_ty,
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
    ];

    let loop_body = vec![
        stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(10)),
            value: Rvalue::ProcessFrame {
                offset: Value::Local(LocalId::new(1)),
            },
        }),
        stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(3)),
            value: Rvalue::Load(Place {
                base: PlaceBase::Param(crate::ParamId::new(0)),
                projections: vec![],
            }),
        }),
        stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(4)),
            value: Rvalue::Compare {
                op: CompareOp::Greater,
                lhs: Value::Local(LocalId::new(3)),
                rhs: Value::Constant(ScalarValue::F32(0.5)),
            },
        }),
        stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(5)),
            value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
        }),
        stmt(StatementKind::If {
            condition: Value::Local(LocalId::new(4)),
            then_block: Block {
                statements: vec![
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(6)),
                        value: Rvalue::Load(Place {
                            base: PlaceBase::State(StateId::new(0)),
                            projections: vec![],
                        }),
                    }),
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(7)),
                        value: Rvalue::Binary {
                            op: BinaryOp::Multiply,
                            lhs: Value::Local(LocalId::new(6)),
                            rhs: Value::Constant(ScalarValue::F32(0.5)),
                        },
                    }),
                    stmt(StatementKind::Assign {
                        destination: Place {
                            base: PlaceBase::State(StateId::new(0)),
                            projections: vec![],
                        },
                        value: Rvalue::Use(Value::Local(LocalId::new(7))),
                    }),
                    // Sibling assignment reading `counted.index` (`%1`).
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(5)),
                        value: Rvalue::Binary {
                            op: BinaryOp::Add,
                            lhs: Value::Local(LocalId::new(1)),
                            rhs: Value::Constant(ScalarValue::I32(1)),
                        },
                    }),
                ],
            },
            else_block: Block::default(),
            settled_fallback: false,
        }),
        stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(6)),
            value: Rvalue::Load(Place {
                base: PlaceBase::State(StateId::new(0)),
                projections: vec![],
            }),
        }),
        stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(8)),
            value: Rvalue::Cast {
                value: Value::Local(LocalId::new(5)),
                to: ScalarType::F32,
                exact_int: false,
            },
        }),
        stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(9)),
            value: Rvalue::Binary {
                op: BinaryOp::Add,
                lhs: Value::Local(LocalId::new(6)),
                rhs: Value::Local(LocalId::new(8)),
            },
        }),
        stmt(StatementKind::OutputStore {
            output: crate::OutputId::new(0),
            element: None,
            bounds: crate::BoundsMode::Checked,
            frame: Value::Local(LocalId::new(10)),
            value: Value::Local(LocalId::new(9)),
        }),
        stmt(StatementKind::Assign {
            destination: Place::local(LocalId::new(1)),
            value: Rvalue::Binary {
                op: BinaryOp::Add,
                lhs: Value::Local(LocalId::new(1)),
                rhs: Value::Constant(ScalarValue::I32(1)),
            },
        }),
    ];

    let process = Function {
        name: "onda_process".into(),
        kind: FunctionKind::Process,
        attributes: FunctionAttributes::default(),
        params: process_function_params(i32_ty),
        results: vec![],
        locals,
        body: Block {
            statements: vec![
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Load(Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                        projections: vec![],
                    }),
                }),
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(1)),
                    value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                }),
                stmt(StatementKind::Loop {
                    body: Block {
                        statements: vec![
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(2)),
                                value: Rvalue::Compare {
                                    op: CompareOp::Less,
                                    lhs: Value::Local(LocalId::new(1)),
                                    rhs: Value::Local(LocalId::new(0)),
                                },
                            }),
                            stmt(StatementKind::If {
                                condition: Value::Local(LocalId::new(2)),
                                then_block: Block {
                                    statements: loop_body,
                                },
                                else_block: Block {
                                    statements: vec![stmt(StatementKind::Break)],
                                },
                                settled_fallback: false,
                            }),
                        ],
                    },
                }),
            ],
        },
        source: SourceSpan::UNKNOWN,
    };
    program.functions = vec![init, process];

    let mut program = crate::validate_owned(program)
        .expect("initial MIR valid")
        .into_program();
    let mut stats = PassStats::default();
    let changed = version_settled_process_loop(&mut program, &mut stats);
    assert!(
        !changed,
        "must decline cone If containing a sibling assignment that reads counted.index"
    );
    crate::validate_owned(program).expect("MIR remains valid after declining");
}

#[test]
fn declines_candidate_when_call_reads_state_between_writes() {
    // Regression: a user helper `read_s() -> f32` that reads `State(0)` directly
    // (without writing `STATE` or taking `State(0)` by reference) placed between
    // two writes to `State(0)` (`s = 1.0; y = read_s(); s = 0.0; out1 = y + sin(s)`)
    // observes the transient mid-iteration value `1.0` and must disqualify `State(0)`.
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let bool_ty = TypeId::new(2);
    let make_program = |wrap_call_in_if: bool| {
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
            Type::Scalar(ScalarType::Bool),
        ];
        program.interface.outputs.push(Output {
            name: "out1".into(),
            ty: f32_ty,
        });
        program.state.push(StateSlot {
            name: "s".into(),
            ty: f32_ty,
            integer_range: None,
            persistence: StatePersistence::Snapshot,
            authored: true,
            pinned: false,
        });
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
        let read_s = Function {
            name: "read_s".into(),
            kind: FunctionKind::User,
            attributes: FunctionAttributes::default(),
            params: vec![],
            results: vec![f32_ty],
            locals: vec![Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }],
            body: Block {
                statements: vec![
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(0)),
                        value: Rvalue::Load(Place {
                            base: PlaceBase::State(StateId::new(0)),
                            projections: vec![],
                        }),
                    }),
                    stmt(StatementKind::Return {
                        values: vec![Value::Local(LocalId::new(0))],
                    }),
                ],
            },
            source: SourceSpan::UNKNOWN,
        };
        let call_stmt = stmt(StatementKind::Call {
            results: vec![LocalId::new(4)],
            function: FunctionId::new(2),
            args: vec![],
        });
        let mid_stmt = if wrap_call_in_if {
            stmt(StatementKind::If {
                condition: Value::Constant(ScalarValue::Bool(true)),
                then_block: Block {
                    statements: vec![call_stmt],
                },
                else_block: Block {
                    statements: vec![stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(4)),
                        value: Rvalue::Use(Value::Constant(ScalarValue::F32(0.0))),
                    })],
                },
                settled_fallback: false,
            })
        } else {
            call_stmt
        };
        let process = Function {
            name: "onda_process".into(),
            kind: FunctionKind::Process,
            attributes: FunctionAttributes::default(),
            params: process_function_params(i32_ty),
            results: vec![],
            locals: vec![
                Local {
                    name: None,
                    ty: i32_ty,
                    integer_range: None,
                }, // %0 = frames
                Local {
                    name: None,
                    ty: i32_ty,
                    integer_range: None,
                }, // %1 = idx
                Local {
                    name: None,
                    ty: bool_ty,
                    integer_range: None,
                }, // %2 = cond
                Local {
                    name: None,
                    ty: i32_ty,
                    integer_range: None,
                }, // %3 = frame
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %4 = y = read_s()
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %5 = s_after
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %6 = sin(s_after)
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %7 = y + sin(s_after)
            ],
            body: Block {
                statements: vec![
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(0)),
                        value: Rvalue::Load(Place {
                            base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                            projections: vec![],
                        }),
                    }),
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(1)),
                        value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                    }),
                    stmt(StatementKind::Loop {
                        body: Block {
                            statements: vec![
                                stmt(StatementKind::Assign {
                                    destination: Place::local(LocalId::new(2)),
                                    value: Rvalue::Compare {
                                        op: CompareOp::Less,
                                        lhs: Value::Local(LocalId::new(1)),
                                        rhs: Value::Local(LocalId::new(0)),
                                    },
                                }),
                                stmt(StatementKind::If {
                                    condition: Value::Local(LocalId::new(2)),
                                    then_block: Block {
                                        statements: vec![
                                            stmt(StatementKind::Assign {
                                                destination: Place::local(LocalId::new(3)),
                                                value: Rvalue::ProcessFrame {
                                                    offset: Value::Local(LocalId::new(1)),
                                                },
                                            }),
                                            // First write: s = 1.0
                                            stmt(StatementKind::Assign {
                                                destination: Place {
                                                    base: PlaceBase::State(StateId::new(0)),
                                                    projections: vec![],
                                                },
                                                value: Rvalue::Use(Value::Constant(
                                                    ScalarValue::F32(1.0),
                                                )),
                                            }),
                                            // Mid-write helper call reading State(0)
                                            mid_stmt,
                                            // Second write: s = 0.0 (matches initial 0.0!)
                                            stmt(StatementKind::Assign {
                                                destination: Place {
                                                    base: PlaceBase::State(StateId::new(0)),
                                                    projections: vec![],
                                                },
                                                value: Rvalue::Use(Value::Constant(
                                                    ScalarValue::F32(0.0),
                                                )),
                                            }),
                                            stmt(StatementKind::Assign {
                                                destination: Place::local(LocalId::new(5)),
                                                value: Rvalue::Load(Place {
                                                    base: PlaceBase::State(StateId::new(0)),
                                                    projections: vec![],
                                                }),
                                            }),
                                            stmt(StatementKind::Assign {
                                                destination: Place::local(LocalId::new(6)),
                                                value: Rvalue::Intrinsic {
                                                    intrinsic: Intrinsic::Sin,
                                                    args: vec![Value::Local(LocalId::new(5))],
                                                },
                                            }),
                                            stmt(StatementKind::Assign {
                                                destination: Place::local(LocalId::new(7)),
                                                value: Rvalue::Binary {
                                                    op: BinaryOp::Add,
                                                    lhs: Value::Local(LocalId::new(4)),
                                                    rhs: Value::Local(LocalId::new(6)),
                                                },
                                            }),
                                            stmt(StatementKind::OutputStore {
                                                output: crate::OutputId::new(0),
                                                element: None,
                                                frame: Value::Local(LocalId::new(3)),
                                                value: Value::Local(LocalId::new(7)),
                                                bounds: crate::BoundsMode::Checked,
                                            }),
                                            stmt(StatementKind::Assign {
                                                destination: Place::local(LocalId::new(1)),
                                                value: Rvalue::Binary {
                                                    op: BinaryOp::Add,
                                                    lhs: Value::Local(LocalId::new(1)),
                                                    rhs: Value::Constant(ScalarValue::I32(1)),
                                                },
                                            }),
                                        ],
                                    },
                                    else_block: Block {
                                        statements: vec![stmt(StatementKind::Break)],
                                    },
                                    settled_fallback: false,
                                }),
                            ],
                        },
                    }),
                ],
            },
            source: SourceSpan::UNKNOWN,
        };
        program.functions = vec![init, process, read_s];
        program
    };

    for wrap_call_in_if in [false, true] {
        let mut program = crate::validate_owned(make_program(wrap_call_in_if))
            .expect("initial MIR valid")
            .into_program();
        let mut stats = PassStats::default();
        let changed = version_settled_process_loop(&mut program, &mut stats);
        assert!(
            !changed,
            "must not version when Call reading STATE occurs between writes (wrap_call_in_if={wrap_call_in_if})"
        );
        crate::validate_owned(program).expect("MIR remains valid");
    }
}

#[test]
fn preserves_cond_local_when_read_after_loop() {
    // Regression: when the sample loop's header condition local `cond` is read
    // after the loop, `apply_plan` must reuse `plan.cond_local` in the settled
    // `then` branch instead of cloning a fresh local (which otherwise fails MIR
    // definite-assignment validation when `cond` has no pre-loop write, or leaves
    // `cond` holding a stale pre-loop value when it does).
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let bool_ty = TypeId::new(2);

    let make_program = |pre_init_cond: bool| {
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
            Type::Scalar(ScalarType::Bool),
        ];
        program.interface.params.push(Param {
            enumeration: None,
            name: "target".into(),
            ty: f32_ty,
            default: crate::ConstantValue::Scalar(ScalarValue::F32(1.0)),
            range: None,
            control: crate::ParamControl::default(),
        });
        program.interface.outputs.push(Output {
            name: "out1".into(),
            ty: f32_ty,
        });
        program.state.push(StateSlot {
            name: "s".into(),
            ty: f32_ty,
            integer_range: None,
            persistence: StatePersistence::Snapshot,
            authored: true,
            pinned: false,
        });
        program.state.push(StateSlot {
            name: "post_flag".into(),
            ty: bool_ty,
            integer_range: None,
            persistence: StatePersistence::Snapshot,
            authored: true,
            pinned: false,
        });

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

        let mut stmts = vec![
            stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(0)),
                value: Rvalue::Load(Place {
                    base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                    projections: vec![],
                }),
            }),
            stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(1)),
                value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
            }),
        ];
        if pre_init_cond {
            stmts.push(stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(2)),
                value: Rvalue::Use(Value::Constant(ScalarValue::Bool(true))),
            }));
        }
        stmts.push(stmt(StatementKind::Loop {
            body: Block {
                statements: vec![
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(2)),
                        value: Rvalue::Compare {
                            op: CompareOp::Less,
                            lhs: Value::Local(LocalId::new(1)),
                            rhs: Value::Local(LocalId::new(0)),
                        },
                    }),
                    stmt(StatementKind::If {
                        condition: Value::Local(LocalId::new(2)),
                        then_block: Block {
                            statements: vec![
                                stmt(StatementKind::Assign {
                                    destination: Place::local(LocalId::new(3)),
                                    value: Rvalue::ProcessFrame {
                                        offset: Value::Local(LocalId::new(1)),
                                    },
                                }),
                                stmt(StatementKind::Assign {
                                    destination: Place::local(LocalId::new(4)),
                                    value: Rvalue::Load(Place {
                                        base: PlaceBase::State(StateId::new(0)),
                                        projections: vec![],
                                    }),
                                }),
                                stmt(StatementKind::Assign {
                                    destination: Place::local(LocalId::new(5)),
                                    value: Rvalue::Load(Place {
                                        base: PlaceBase::Param(crate::ParamId::new(0)),
                                        projections: vec![],
                                    }),
                                }),
                                stmt(StatementKind::Assign {
                                    destination: Place::local(LocalId::new(6)),
                                    value: Rvalue::Binary {
                                        op: BinaryOp::Subtract,
                                        lhs: Value::Local(LocalId::new(5)),
                                        rhs: Value::Local(LocalId::new(4)),
                                    },
                                }),
                                stmt(StatementKind::Assign {
                                    destination: Place::local(LocalId::new(7)),
                                    value: Rvalue::Binary {
                                        op: BinaryOp::Multiply,
                                        lhs: Value::Local(LocalId::new(6)),
                                        rhs: Value::Constant(ScalarValue::F32(0.1)),
                                    },
                                }),
                                stmt(StatementKind::Assign {
                                    destination: Place::local(LocalId::new(8)),
                                    value: Rvalue::Binary {
                                        op: BinaryOp::Add,
                                        lhs: Value::Local(LocalId::new(4)),
                                        rhs: Value::Local(LocalId::new(7)),
                                    },
                                }),
                                stmt(StatementKind::Assign {
                                    destination: Place {
                                        base: PlaceBase::State(StateId::new(0)),
                                        projections: vec![],
                                    },
                                    value: Rvalue::Use(Value::Local(LocalId::new(8))),
                                }),
                                stmt(StatementKind::Assign {
                                    destination: Place::local(LocalId::new(9)),
                                    value: Rvalue::Intrinsic {
                                        intrinsic: Intrinsic::Sin,
                                        args: vec![Value::Local(LocalId::new(8))],
                                    },
                                }),
                                stmt(StatementKind::OutputStore {
                                    output: crate::OutputId::new(0),
                                    element: None,
                                    frame: Value::Local(LocalId::new(3)),
                                    value: Value::Local(LocalId::new(9)),
                                    bounds: crate::BoundsMode::Checked,
                                }),
                                stmt(StatementKind::Assign {
                                    destination: Place::local(LocalId::new(1)),
                                    value: Rvalue::Binary {
                                        op: BinaryOp::Add,
                                        lhs: Value::Local(LocalId::new(1)),
                                        rhs: Value::Constant(ScalarValue::I32(1)),
                                    },
                                }),
                            ],
                        },
                        else_block: Block {
                            statements: vec![stmt(StatementKind::Break)],
                        },
                        settled_fallback: false,
                    }),
                ],
            },
        }));
        // Read `cond` (`LocalId::new(2)`) after the sample loop.
        stmts.push(stmt(StatementKind::Assign {
            destination: Place {
                base: PlaceBase::State(StateId::new(1)),
                projections: vec![],
            },
            value: Rvalue::Use(Value::Local(LocalId::new(2))),
        }));

        let process = Function {
            name: "onda_process".into(),
            kind: FunctionKind::Process,
            attributes: FunctionAttributes::default(),
            params: process_function_params(i32_ty),
            results: vec![],
            locals: vec![
                Local {
                    name: None,
                    ty: i32_ty,
                    integer_range: None,
                }, // %0 = frames
                Local {
                    name: None,
                    ty: i32_ty,
                    integer_range: None,
                }, // %1 = idx
                Local {
                    name: None,
                    ty: bool_ty,
                    integer_range: None,
                }, // %2 = cond (read after loop)
                Local {
                    name: None,
                    ty: i32_ty,
                    integer_range: None,
                }, // %3 = frame
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %4 = s
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %5 = target
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %6 = diff
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %7 = step
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %8 = next_s
                Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                }, // %9 = sin(next_s)
            ],
            body: Block { statements: stmts },
            source: SourceSpan::UNKNOWN,
        };
        program.functions = vec![init, process];
        program
    };

    for pre_init_cond in [false, true] {
        let mut program = crate::validate_owned(make_program(pre_init_cond))
            .expect("initial MIR valid")
            .into_program();
        let mut stats = PassStats::default();
        let changed = version_settled_process_loop(&mut program, &mut stats);
        assert!(
            changed,
            "expected loop to version cleanly (pre_init_cond={pre_init_cond})"
        );
        let validated = crate::validate_owned(program)
            .expect("versioned MIR must remain valid when cond_local is read post-loop");
        let process = &validated.as_program().functions[1];
        let settled_loop_cond = process
            .body
            .statements
            .iter()
            .find_map(|s| match &s.kind {
                StatementKind::If { then_block, .. } => {
                    then_block.statements.iter().find_map(|ts| match &ts.kind {
                        StatementKind::Loop { body } => match &body.statements.first()?.kind {
                            StatementKind::Assign {
                                destination:
                                    Place {
                                        base: PlaceBase::Local(cond),
                                        ..
                                    },
                                ..
                            } => Some(*cond),
                            _ => None,
                        },
                        _ => None,
                    })
                }
                _ => None,
            })
            .expect("settled loop header condition");
        assert_eq!(
            settled_loop_cond,
            LocalId::new(2),
            "settled branch must reuse original cond_local when referenced after loop (pre_init_cond={pre_init_cond})"
        );
    }
}

#[test]
fn wrapping_float_phasor_is_not_treated_as_settling_candidate() {
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let bool_ty = TypeId::new(2);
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
        Type::Scalar(ScalarType::Bool),
    ];
    program.interface.outputs.push(Output {
        name: "out1".into(),
        ty: f32_ty,
    });
    program.interface.params.push(Param {
        enumeration: None,
        name: "inc".into(),
        ty: f32_ty,
        default: crate::ConstantValue::Scalar(ScalarValue::F32(0.01)),
        range: None,
        control: crate::ParamControl::default(),
    });
    program.state.push(StateSlot {
        name: "phase".into(),
        ty: f32_ty,
        integer_range: None,
        persistence: StatePersistence::Snapshot,
        authored: true,
        pinned: false,
    });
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
    // `phase = phase + inc; if phase >= 1.0 { phase = phase - 1.0 }; out1 = sin(phase)`
    let process = Function {
        name: "onda_process".into(),
        kind: FunctionKind::Process,
        attributes: FunctionAttributes::default(),
        params: process_function_params(i32_ty),
        results: vec![],
        locals: vec![
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %0 = frames
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %1 = idx
            Local {
                name: None,
                ty: bool_ty,
                integer_range: None,
            }, // %2 = cond
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %3 = frame
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %4 = phase
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %5 = inc
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %6 = next
            Local {
                name: None,
                ty: bool_ty,
                integer_range: None,
            }, // %7 = wrap_cond
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %8 = wrapped
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %9 = sin(next)
        ],
        body: Block {
            statements: vec![
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Load(Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                        projections: vec![],
                    }),
                }),
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(1)),
                    value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                }),
                stmt(StatementKind::Loop {
                    body: Block {
                        statements: vec![
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(2)),
                                value: Rvalue::Compare {
                                    op: CompareOp::Less,
                                    lhs: Value::Local(LocalId::new(1)),
                                    rhs: Value::Local(LocalId::new(0)),
                                },
                            }),
                            stmt(StatementKind::If {
                                condition: Value::Local(LocalId::new(2)),
                                then_block: Block {
                                    statements: vec![
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(3)),
                                            value: Rvalue::ProcessFrame {
                                                offset: Value::Local(LocalId::new(1)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(4)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(5)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::Param(crate::ParamId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(6)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(4)),
                                                rhs: Value::Local(LocalId::new(5)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(7)),
                                            value: Rvalue::Compare {
                                                op: CompareOp::GreaterEqual,
                                                lhs: Value::Local(LocalId::new(6)),
                                                rhs: Value::Constant(ScalarValue::F32(1.0)),
                                            },
                                        }),
                                        stmt(StatementKind::If {
                                            condition: Value::Local(LocalId::new(7)),
                                            then_block: Block {
                                                statements: vec![
                                                    stmt(StatementKind::Assign {
                                                        destination: Place::local(LocalId::new(8)),
                                                        value: Rvalue::Binary {
                                                            op: BinaryOp::Subtract,
                                                            lhs: Value::Local(LocalId::new(6)),
                                                            rhs: Value::Constant(ScalarValue::F32(
                                                                1.0,
                                                            )),
                                                        },
                                                    }),
                                                    stmt(StatementKind::Assign {
                                                        destination: Place::local(LocalId::new(6)),
                                                        value: Rvalue::Use(Value::Local(
                                                            LocalId::new(8),
                                                        )),
                                                    }),
                                                ],
                                            },
                                            else_block: Block::default(),
                                            settled_fallback: false,
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            },
                                            value: Rvalue::Use(Value::Local(LocalId::new(6))),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(9)),
                                            value: Rvalue::Intrinsic {
                                                intrinsic: Intrinsic::Sin,
                                                args: vec![Value::Local(LocalId::new(6))],
                                            },
                                        }),
                                        stmt(StatementKind::OutputStore {
                                            output: crate::OutputId::new(0),
                                            element: None,
                                            bounds: crate::BoundsMode::Clamp,
                                            frame: Value::Local(LocalId::new(3)),
                                            value: Value::Local(LocalId::new(9)),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(1)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(1)),
                                                rhs: Value::Constant(ScalarValue::I32(1)),
                                            },
                                        }),
                                    ],
                                },
                                else_block: Block {
                                    statements: vec![stmt(StatementKind::Break)],
                                },
                                settled_fallback: false,
                            }),
                        ],
                    },
                }),
            ],
        },
        source: SourceSpan::UNKNOWN,
    };
    program.functions = vec![init, process];

    let mut program = crate::validate_owned(program)
        .expect("initial MIR valid")
        .into_program();
    let mut stats = PassStats::default();
    let changed = version_settled_process_loop(&mut program, &mut stats);
    assert!(
        !changed,
        "wrapping floating-point phasor must not be treated as a settling candidate"
    );
}

#[test]
fn coupled_nonlinear_triangle_lfo_is_not_treated_as_settling_candidate() {
    // Regression (`adv-settled-triangle-lfo`): a coupled nonlinear oscillator
    // `(lfo, dir)` where `lfo = lfo + dir * 0.0017` and boundary checks flip
    // `dir = ±1.0` forms an arithmetically-coupled SCC that never settles and
    // must not emit dead versioning / `atan2` guards.
    let f32_ty = TypeId::new(0);
    let i32_ty = TypeId::new(1);
    let bool_ty = TypeId::new(2);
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
        Type::Scalar(ScalarType::Bool),
    ];
    program.interface.outputs.push(Output {
        name: "out1".into(),
        ty: f32_ty,
    });
    for name in ["lfo", "dir"] {
        program.state.push(StateSlot {
            name: name.into(),
            ty: f32_ty,
            integer_range: None,
            persistence: StatePersistence::Snapshot,
            authored: true,
            pinned: false,
        });
    }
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
        params: process_function_params(i32_ty),
        results: vec![],
        locals: vec![
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %0 frames
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %1 idx
            Local {
                name: None,
                ty: bool_ty,
                integer_range: None,
            }, // %2 cond
            Local {
                name: None,
                ty: i32_ty,
                integer_range: None,
            }, // %3 frame
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %4 lfo
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %5 dir
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %6 step
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %7 next_lfo
            Local {
                name: None,
                ty: bool_ty,
                integer_range: None,
            }, // %8 hi_cond
            Local {
                name: None,
                ty: bool_ty,
                integer_range: None,
            }, // %9 lo_cond
            Local {
                name: None,
                ty: f32_ty,
                integer_range: None,
            }, // %10 out_sin
        ],
        body: Block {
            statements: vec![
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(0)),
                    value: Rvalue::Load(Place {
                        base: PlaceBase::Parameter(crate::ParameterId::new(1)),
                        projections: vec![],
                    }),
                }),
                stmt(StatementKind::Assign {
                    destination: Place::local(LocalId::new(1)),
                    value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                }),
                stmt(StatementKind::Loop {
                    body: Block {
                        statements: vec![
                            stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(2)),
                                value: Rvalue::Compare {
                                    op: CompareOp::Less,
                                    lhs: Value::Local(LocalId::new(1)),
                                    rhs: Value::Local(LocalId::new(0)),
                                },
                            }),
                            stmt(StatementKind::If {
                                condition: Value::Local(LocalId::new(2)),
                                then_block: Block {
                                    statements: vec![
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(3)),
                                            value: Rvalue::ProcessFrame {
                                                offset: Value::Local(LocalId::new(1)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(4)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(5)),
                                            value: Rvalue::Load(Place {
                                                base: PlaceBase::State(StateId::new(1)),
                                                projections: vec![],
                                            }),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(6)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Multiply,
                                                lhs: Value::Local(LocalId::new(5)),
                                                rhs: Value::Constant(ScalarValue::F32(0.0017)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(7)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(4)),
                                                rhs: Value::Local(LocalId::new(6)),
                                            },
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(8)),
                                            value: Rvalue::Compare {
                                                op: CompareOp::GreaterEqual,
                                                lhs: Value::Local(LocalId::new(7)),
                                                rhs: Value::Constant(ScalarValue::F32(1.0)),
                                            },
                                        }),
                                        stmt(StatementKind::If {
                                            condition: Value::Local(LocalId::new(8)),
                                            then_block: Block {
                                                statements: vec![
                                                    stmt(StatementKind::Assign {
                                                        destination: Place::local(LocalId::new(7)),
                                                        value: Rvalue::Use(Value::Constant(
                                                            ScalarValue::F32(1.0),
                                                        )),
                                                    }),
                                                    stmt(StatementKind::Assign {
                                                        destination: Place::local(LocalId::new(5)),
                                                        value: Rvalue::Use(Value::Constant(
                                                            ScalarValue::F32(-1.0),
                                                        )),
                                                    }),
                                                ],
                                            },
                                            else_block: Block {
                                                statements: vec![
                                                    stmt(StatementKind::Assign {
                                                        destination: Place::local(LocalId::new(9)),
                                                        value: Rvalue::Compare {
                                                            op: CompareOp::LessEqual,
                                                            lhs: Value::Local(LocalId::new(7)),
                                                            rhs: Value::Constant(ScalarValue::F32(
                                                                -1.0,
                                                            )),
                                                        },
                                                    }),
                                                    stmt(StatementKind::If {
                                                        condition: Value::Local(LocalId::new(9)),
                                                        then_block: Block {
                                                            statements: vec![
                                                                stmt(StatementKind::Assign {
                                                                    destination: Place::local(
                                                                        LocalId::new(7),
                                                                    ),
                                                                    value: Rvalue::Use(
                                                                        Value::Constant(
                                                                            ScalarValue::F32(-1.0),
                                                                        ),
                                                                    ),
                                                                }),
                                                                stmt(StatementKind::Assign {
                                                                    destination: Place::local(
                                                                        LocalId::new(5),
                                                                    ),
                                                                    value: Rvalue::Use(
                                                                        Value::Constant(
                                                                            ScalarValue::F32(1.0),
                                                                        ),
                                                                    ),
                                                                }),
                                                            ],
                                                        },
                                                        else_block: Block::default(),
                                                        settled_fallback: false,
                                                    }),
                                                ],
                                            },
                                            settled_fallback: false,
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place {
                                                base: PlaceBase::State(StateId::new(0)),
                                                projections: vec![],
                                            },
                                            value: Rvalue::Use(Value::Local(LocalId::new(7))),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place {
                                                base: PlaceBase::State(StateId::new(1)),
                                                projections: vec![],
                                            },
                                            value: Rvalue::Use(Value::Local(LocalId::new(5))),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(10)),
                                            value: Rvalue::Intrinsic {
                                                intrinsic: Intrinsic::Sin,
                                                args: vec![Value::Local(LocalId::new(7))],
                                            },
                                        }),
                                        stmt(StatementKind::OutputStore {
                                            output: crate::OutputId::new(0),
                                            element: None,
                                            bounds: crate::BoundsMode::Clamp,
                                            frame: Value::Local(LocalId::new(3)),
                                            value: Value::Local(LocalId::new(10)),
                                        }),
                                        stmt(StatementKind::Assign {
                                            destination: Place::local(LocalId::new(1)),
                                            value: Rvalue::Binary {
                                                op: BinaryOp::Add,
                                                lhs: Value::Local(LocalId::new(1)),
                                                rhs: Value::Constant(ScalarValue::I32(1)),
                                            },
                                        }),
                                    ],
                                },
                                else_block: Block {
                                    statements: vec![stmt(StatementKind::Break)],
                                },
                                settled_fallback: false,
                            }),
                        ],
                    },
                }),
            ],
        },
        source: SourceSpan::UNKNOWN,
    };
    program.functions = vec![init, process];

    let mut program = crate::validate_owned(program)
        .expect("initial MIR valid")
        .into_program();
    let mut stats = PassStats::default();
    let changed = version_settled_process_loop(&mut program, &mut stats);
    assert!(
        !changed,
        "coupled nonlinear triangle LFO must not be treated as a settling candidate"
    );
}
