use crate::{
    process_function_params, CompileConfig, FunctionAttributes, FunctionId, FunctionKind, Output,
    SourceSpan, StatePersistence, StateSlot,
};

use super::*;

fn stmt(kind: StatementKind) -> Statement {
    Statement {
        kind,
        source: SourceSpan::UNKNOWN,
    }
}

#[test]
fn branched_integer_wrap_counters_are_not_versioned_while_clamp_and_countdown_remain_versioned() {
    #[derive(Clone, Copy)]
    enum CounterKind {
        IncWrapIfGe,
        IncWrapIfEqElse,
        DecWrapIfLt,
        IncSubWrapIfGe,
        ClampAtTen,
        CountdownToZero,
    }

    let run_case = |kind: CounterKind| -> bool {
        let f32_ty = TypeId::new(0);
        let i32_ty = TypeId::new(1);
        let bool_ty = TypeId::new(2);
        let mut program = Program::new(
            CompileConfig {
                sample_rate: 48_000.0,
                block_size: 128,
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
            name: "idx".into(),
            ty: i32_ty,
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
        // %0=frames, %1=i, %2=loop_cond, %3=frame, %4=s, %5=next, %6=cmp, %7=out_f32
        let mut body_stmts = vec![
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
        ];
        match kind {
            CounterKind::IncWrapIfGe => {
                // next = s + 1; if next >= 509 { next = 0 }
                body_stmts.extend([
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(5)),
                        value: Rvalue::Binary {
                            op: BinaryOp::Add,
                            lhs: Value::Local(LocalId::new(4)),
                            rhs: Value::Constant(ScalarValue::I32(1)),
                        },
                    }),
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(6)),
                        value: Rvalue::Compare {
                            op: CompareOp::GreaterEqual,
                            lhs: Value::Local(LocalId::new(5)),
                            rhs: Value::Constant(ScalarValue::I32(509)),
                        },
                    }),
                    stmt(StatementKind::If {
                        condition: Value::Local(LocalId::new(6)),
                        then_block: Block {
                            statements: vec![stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(5)),
                                value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                            })],
                        },
                        else_block: Block::default(),
                        settled_fallback: false,
                    }),
                ]);
            }
            CounterKind::IncWrapIfEqElse => {
                // if s == 508 { next = 0 } else { next = s + 1 }
                body_stmts.extend([
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(6)),
                        value: Rvalue::Compare {
                            op: CompareOp::Equal,
                            lhs: Value::Local(LocalId::new(4)),
                            rhs: Value::Constant(ScalarValue::I32(508)),
                        },
                    }),
                    stmt(StatementKind::If {
                        condition: Value::Local(LocalId::new(6)),
                        then_block: Block {
                            statements: vec![stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(5)),
                                value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                            })],
                        },
                        else_block: Block {
                            statements: vec![stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(5)),
                                value: Rvalue::Binary {
                                    op: BinaryOp::Add,
                                    lhs: Value::Local(LocalId::new(4)),
                                    rhs: Value::Constant(ScalarValue::I32(1)),
                                },
                            })],
                        },
                        settled_fallback: false,
                    }),
                ]);
            }
            CounterKind::DecWrapIfLt => {
                // next = s - 1; if next < 0 { next = 508 }
                body_stmts.extend([
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(5)),
                        value: Rvalue::Binary {
                            op: BinaryOp::Subtract,
                            lhs: Value::Local(LocalId::new(4)),
                            rhs: Value::Constant(ScalarValue::I32(1)),
                        },
                    }),
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(6)),
                        value: Rvalue::Compare {
                            op: CompareOp::Less,
                            lhs: Value::Local(LocalId::new(5)),
                            rhs: Value::Constant(ScalarValue::I32(0)),
                        },
                    }),
                    stmt(StatementKind::If {
                        condition: Value::Local(LocalId::new(6)),
                        then_block: Block {
                            statements: vec![stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(5)),
                                value: Rvalue::Use(Value::Constant(ScalarValue::I32(508))),
                            })],
                        },
                        else_block: Block::default(),
                        settled_fallback: false,
                    }),
                ]);
            }
            CounterKind::IncSubWrapIfGe => {
                // next = s + 1; if next >= 509 { next = next - 509 }
                body_stmts.extend([
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(5)),
                        value: Rvalue::Binary {
                            op: BinaryOp::Add,
                            lhs: Value::Local(LocalId::new(4)),
                            rhs: Value::Constant(ScalarValue::I32(1)),
                        },
                    }),
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(6)),
                        value: Rvalue::Compare {
                            op: CompareOp::GreaterEqual,
                            lhs: Value::Local(LocalId::new(5)),
                            rhs: Value::Constant(ScalarValue::I32(509)),
                        },
                    }),
                    stmt(StatementKind::If {
                        condition: Value::Local(LocalId::new(6)),
                        then_block: Block {
                            statements: vec![stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(5)),
                                value: Rvalue::Binary {
                                    op: BinaryOp::Subtract,
                                    lhs: Value::Local(LocalId::new(5)),
                                    rhs: Value::Constant(ScalarValue::I32(509)),
                                },
                            })],
                        },
                        else_block: Block::default(),
                        settled_fallback: false,
                    }),
                ]);
            }
            CounterKind::ClampAtTen => {
                // next = s + 1; if next >= 10 { next = 10 } (fixed point at s == 10!)
                body_stmts.extend([
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(5)),
                        value: Rvalue::Binary {
                            op: BinaryOp::Add,
                            lhs: Value::Local(LocalId::new(4)),
                            rhs: Value::Constant(ScalarValue::I32(1)),
                        },
                    }),
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(6)),
                        value: Rvalue::Compare {
                            op: CompareOp::GreaterEqual,
                            lhs: Value::Local(LocalId::new(5)),
                            rhs: Value::Constant(ScalarValue::I32(10)),
                        },
                    }),
                    stmt(StatementKind::If {
                        condition: Value::Local(LocalId::new(6)),
                        then_block: Block {
                            statements: vec![stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(5)),
                                value: Rvalue::Use(Value::Constant(ScalarValue::I32(10))),
                            })],
                        },
                        else_block: Block::default(),
                        settled_fallback: false,
                    }),
                ]);
            }
            CounterKind::CountdownToZero => {
                // next = s; if s > 0 { next = s - 1 } (fixed point at s <= 0!)
                body_stmts.extend([
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(5)),
                        value: Rvalue::Use(Value::Local(LocalId::new(4))),
                    }),
                    stmt(StatementKind::Assign {
                        destination: Place::local(LocalId::new(6)),
                        value: Rvalue::Compare {
                            op: CompareOp::Greater,
                            lhs: Value::Local(LocalId::new(4)),
                            rhs: Value::Constant(ScalarValue::I32(0)),
                        },
                    }),
                    stmt(StatementKind::If {
                        condition: Value::Local(LocalId::new(6)),
                        then_block: Block {
                            statements: vec![stmt(StatementKind::Assign {
                                destination: Place::local(LocalId::new(5)),
                                value: Rvalue::Binary {
                                    op: BinaryOp::Subtract,
                                    lhs: Value::Local(LocalId::new(4)),
                                    rhs: Value::Constant(ScalarValue::I32(1)),
                                },
                            })],
                        },
                        else_block: Block::default(),
                        settled_fallback: false,
                    }),
                ]);
            }
        }
        body_stmts.extend([
            stmt(StatementKind::Assign {
                destination: Place {
                    base: PlaceBase::State(StateId::new(0)),
                    projections: vec![],
                },
                value: Rvalue::Use(Value::Local(LocalId::new(5))),
            }),
            stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(9)),
                value: Rvalue::Load(Place {
                    base: PlaceBase::State(StateId::new(0)),
                    projections: vec![],
                }),
            }),
            stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(7)),
                value: Rvalue::Cast {
                    value: Value::Local(LocalId::new(9)),
                    to: ScalarType::F32,
                    exact_int: false,
                },
            }),
            stmt(StatementKind::Assign {
                destination: Place::local(LocalId::new(8)),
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
                value: Value::Local(LocalId::new(8)),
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
                                        statements: body_stmts,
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
        version_settled_process_loop(&mut program, &mut stats)
    };

    assert!(
        !run_case(CounterKind::IncWrapIfGe),
        "ring counter `i += 1; if i >= 509 {{ i = 0 }}` has no fixed point"
    );
    assert!(
        !run_case(CounterKind::IncWrapIfEqElse),
        "ring counter `if i == 508 {{ i = 0 }} else {{ i += 1 }}` has no fixed point"
    );
    assert!(
        !run_case(CounterKind::DecWrapIfLt),
        "decrementing ring counter `i -= 1; if i < 0 {{ i = 508 }}` has no fixed point"
    );
    assert!(
        !run_case(CounterKind::IncSubWrapIfGe),
        "sub-wrapping ring counter `i += 1; if i >= 509 {{ i -= 509 }}` has no fixed point"
    );
    assert!(
        run_case(CounterKind::ClampAtTen),
        "saturating clamp `i += 1; if i >= 10 {{ i = 10 }}` settles at 10 and should version"
    );
    assert!(
        run_case(CounterKind::CountdownToZero),
        "countdown `if i > 0 {{ i -= 1 }}` settles at 0 and should version"
    );
}
