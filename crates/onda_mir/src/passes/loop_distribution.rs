//! Separate an ordered sum from independent rendering so vectorizing backends
//! can emit SIMD math (SLEEF/inline) before summing in exact program order.
//! Reuses an already-materialized array when present, or allocates a small
//! stack scratch array (`<= MAX_SCRATCH_ITERATIONS`) when the loop performs
//! expensive transcendental math.
use std::collections::HashSet;

use crate::local_references::collect_direct_local_reads;
use crate::*;

use super::PassStats;

// Below this size the extra traversal can outweigh vector math, especially
// after unrolling. This is a profitability threshold, not a legality rule.
const MIN_ITERATIONS: i32 = 32;
// Upper bound on stack-allocated scratch arrays for non-materialized ordered
// sums (256 f32 = 1 KiB, well within L1 cache).
const MAX_SCRATCH_ITERATIONS: i32 = 256;

pub(super) fn is_applicable(program: &Program, allow_scratch: bool) -> bool {
    for function in &program.functions {
        let mut pending = vec![&function.body];
        while let Some(block) = pending.pop() {
            for (index, statement) in block.statements.iter().enumerate() {
                match &statement.kind {
                    StatementKind::Loop { body } => {
                        let previous = index.checked_sub(1).map(|i| &block.statements[i]);
                        if plan(
                            &program.types,
                            &function.locals,
                            previous,
                            body,
                            allow_scratch,
                        )
                        .is_some()
                        {
                            return true;
                        }
                        pending.push(body);
                    }
                    StatementKind::If {
                        then_block,
                        else_block,
                        ..
                    } => {
                        pending.extend([then_block, else_block]);
                    }
                    _ => {}
                }
            }
        }
    }
    false
}

pub(super) fn distribute(program: &mut Program, allow_scratch: bool, stats: &mut PassStats) {
    let types = &mut program.types;
    for function in &mut program.functions {
        let mut init_stmts = Vec::new();
        visit(
            types,
            &mut function.locals,
            &mut function.body,
            &mut init_stmts,
            allow_scratch,
            stats,
        );
        if !init_stmts.is_empty() {
            init_stmts.append(&mut function.body.statements);
            function.body.statements = init_stmts;
        }
    }
}

fn visit(
    types: &mut Vec<Type>,
    locals: &mut Vec<Local>,
    block: &mut Block,
    init_stmts: &mut Vec<Statement>,
    allow_scratch: bool,
    stats: &mut PassStats,
) {
    let mut output = Vec::with_capacity(block.statements.len());
    for mut statement in std::mem::take(&mut block.statements) {
        match &mut statement.kind {
            StatementKind::If {
                then_block,
                else_block,
                ..
            } => {
                visit(types, locals, then_block, init_stmts, allow_scratch, stats);
                visit(types, locals, else_block, init_stmts, allow_scratch, stats);
            }
            StatementKind::Loop { body } => {
                visit(types, locals, body, init_stmts, allow_scratch, stats);
                if let Some(reduction) = split(
                    types,
                    locals,
                    output.last(),
                    body,
                    init_stmts,
                    allow_scratch,
                ) {
                    output.push(statement);
                    output.extend(reduction);
                    stats.distributed_loops += 1;
                    continue;
                }
            }
            _ => {}
        }
        output.push(statement);
    }
    block.statements = output;
}

fn assignment(statement: &Statement) -> Option<(LocalId, &Rvalue)> {
    let StatementKind::Assign {
        destination:
            Place {
                base: PlaceBase::Local(local),
                projections,
            },
        value,
    } = &statement.kind
    else {
        return None;
    };
    projections.is_empty().then_some((*local, value))
}

struct FixedLoop {
    induction: LocalId,
    index: LocalId,
    limit: i32,
}

/// Distribution currently uses the nonempty form with a separate index copy.
fn fixed_loop(previous: &Statement, body: &Block) -> Option<FixedLoop> {
    let statements = &body.statements;
    let (induction, Rvalue::Use(Value::Constant(ScalarValue::I32(0)))) = assignment(previous)?
    else {
        return None;
    };
    let (index, Rvalue::Use(Value::Local(initial))) = assignment(statements.first()?)? else {
        return None;
    };
    let counted = crate::counted_loop(body)?;
    let Value::Constant(ScalarValue::I32(limit)) = counted.limit else {
        return None;
    };
    if *initial != induction
        || counted.index != induction
        || index == induction
        || limit < MIN_ITERATIONS
    {
        return None;
    }
    Some(FixedLoop {
        induction,
        index,
        limit,
    })
}

enum TermStorage {
    /// Already stored to `statements[reduction_at - 1]`'s destination array.
    Materialized,
    /// Needs a fresh stack-allocated `[T; limit]` scratch local array.
    Scratch {
        limit: u32,
        index: LocalId,
        term: Value,
    },
}

struct Distribution {
    reduction_at: usize,
    ty: TypeId,
    storage: TermStorage,
}

fn plan(
    types: &[Type],
    locals: &[Local],
    previous: Option<&Statement>,
    body: &Block,
    allow_scratch: bool,
) -> Option<Distribution> {
    if locals.len() >= MAX_FUNCTION_LOCAL_COUNT {
        return None;
    }
    let previous = previous?;
    let loop_ = fixed_loop(previous, body)?;
    let statements = &body.statements;
    let reduction_at = statements.len().checked_sub(4)?;
    if reduction_at < 2 {
        return None;
    }
    let (
        temporary,
        Rvalue::Binary {
            op: BinaryOp::Add,
            lhs: Value::Local(accumulator),
            rhs: term,
        },
    ) = assignment(&statements[reduction_at])?
    else {
        return None;
    };
    let (destination, Rvalue::Use(Value::Local(result))) =
        assignment(&statements[reduction_at + 1])?
    else {
        return None;
    };
    if destination != *accumulator || *result != temporary || temporary == *accumulator {
        return None;
    }
    let ty = locals[destination.index()].ty;
    if !matches!(
        types[ty.index()],
        Type::Scalar(ScalarType::F32 | ScalarType::F64)
    ) {
        return None;
    }
    let storage = match &statements[reduction_at - 1].kind {
        StatementKind::Assign {
            destination: materialized,
            value: Rvalue::Use(stored),
        } if stored == term && indexed_object(materialized, loop_.index) => {
            TermStorage::Materialized
        }
        _ => {
            if !allow_scratch
                || loop_.limit > MAX_SCRATCH_ITERATIONS
                || locals.len() + 3 > MAX_FUNCTION_LOCAL_COUNT
            {
                return None;
            }
            TermStorage::Scratch {
                limit: loop_.limit as u32,
                index: loop_.index,
                term: *term,
            }
        }
    };
    let map = &statements[1..reduction_at];
    let mut written = HashSet::new();
    collect_writes(map, &mut written);
    if written.contains(&loop_.induction) || written.contains(&loop_.index) {
        return None;
    }
    let forbidden = HashSet::from([temporary, *accumulator]);
    let mut defined = HashSet::new();
    let mut expensive = false;
    let context = MapAnalysisContext {
        types,
        locals,
        index: loop_.index,
        written: &written,
        forbidden: &forbidden,
    };
    if !independent_map(&context, map, &mut defined, &mut expensive) || !expensive {
        return None;
    }
    if let Value::Local(term_local) = term {
        if forbidden.contains(term_local)
            || (written.contains(term_local) && !defined.contains(term_local))
        {
            return None;
        }
    }
    Some(Distribution {
        reduction_at,
        ty,
        storage,
    })
}

fn intern_type(types: &mut Vec<Type>, candidate: Type) -> TypeId {
    if let Some(index) = types.iter().position(|t| *t == candidate) {
        return TypeId::new(index as u32);
    }
    let id = TypeId::new(types.len() as u32);
    types.push(candidate);
    id
}

fn split(
    types: &mut Vec<Type>,
    locals: &mut Vec<Local>,
    previous: Option<&Statement>,
    body: &mut Block,
    init_stmts: &mut Vec<Statement>,
    allow_scratch: bool,
) -> Option<Vec<Statement>> {
    let Distribution {
        reduction_at,
        ty,
        storage,
    } = plan(types, locals, previous, body, allow_scratch)?;
    let previous = previous?;
    let materialized = match storage {
        TermStorage::Materialized => {
            let StatementKind::Assign { destination, .. } = &body.statements[reduction_at - 1].kind
            else {
                unreachable!("planned materialized reduction term")
            };
            destination.clone()
        }
        TermStorage::Scratch { limit, index, term } => {
            let Type::Scalar(scalar) = types[ty.index()] else {
                return None;
            };
            let array_ty = intern_type(
                types,
                Type::Array {
                    element: ty,
                    len: limit,
                },
            );
            let slice_ty = intern_type(
                types,
                Type::Slice {
                    element: scalar,
                    access: AccessMode::ReadWrite,
                },
            );
            let scratch = LocalId::new(locals.len() as u32);
            locals.push(Local {
                name: Some("$distributed.scratch".into()),
                ty: array_ty,
                integer_range: None,
            });
            let init_slice = LocalId::new(locals.len() as u32);
            locals.push(Local {
                name: Some("$distributed.scratch.init".into()),
                ty: slice_ty,
                integer_range: None,
            });
            let zero = match scalar {
                ScalarType::F32 => ScalarValue::F32(0.0),
                ScalarType::F64 => ScalarValue::F64(0.0),
                _ => return None,
            };
            let source = body.statements[reduction_at].source;
            init_stmts.push(Statement {
                source,
                kind: StatementKind::Assign {
                    destination: Place::local(init_slice),
                    value: Rvalue::MakeSlice {
                        source: SliceSource::Place(Place::local(scratch)),
                        start: Value::Constant(ScalarValue::I32(0)),
                        len: Value::Constant(ScalarValue::I32(limit as i32)),
                        bounds: BoundsMode::Unchecked,
                        access: AccessMode::ReadWrite,
                    },
                },
            });
            init_stmts.push(Statement {
                source,
                kind: StatementKind::SliceFill {
                    destination: Value::Local(init_slice),
                    value: Value::Constant(zero),
                },
            });
            let place = Place {
                base: PlaceBase::Local(scratch),
                projections: vec![Projection::Index {
                    index: Value::Local(index),
                    bounds: BoundsMode::Unchecked,
                }],
            };
            body.statements.insert(
                reduction_at,
                Statement {
                    source,
                    kind: StatementKind::Assign {
                        destination: place.clone(),
                        value: Rvalue::Use(term),
                    },
                },
            );
            place
        }
    };
    let reduction_at = match storage {
        TermStorage::Materialized => reduction_at,
        TermStorage::Scratch { .. } => reduction_at + 1,
    };
    let statements = &body.statements;
    let loaded = LocalId::new(locals.len() as u32);
    locals.push(Local {
        name: Some("$distributed.term".into()),
        ty,
        integer_range: None,
    });
    let mut reduction = vec![
        statements[0].clone(),
        Statement {
            source: statements[reduction_at].source,
            kind: StatementKind::Assign {
                destination: Place::local(loaded),
                value: Rvalue::Load(materialized),
            },
        },
    ];
    let mut addition = statements[reduction_at].clone();
    if let StatementKind::Assign {
        value: Rvalue::Binary { rhs, .. },
        ..
    } = &mut addition.kind
    {
        *rhs = Value::Local(loaded);
    }
    reduction.push(addition);
    reduction.extend_from_slice(&statements[reduction_at + 1..]);
    let source = previous.source;
    let result = vec![
        previous.clone(),
        Statement {
            source,
            kind: StatementKind::Loop {
                body: Block {
                    statements: reduction,
                },
            },
        },
    ];
    body.statements.drain(reduction_at..reduction_at + 2);
    Some(result)
}

fn indexed_object(place: &Place, index: LocalId) -> bool {
    matches!(place.base, PlaceBase::State(_) | PlaceBase::Local(_))
        && matches!(place.projections.as_slice(), [Projection::Index { index: Value::Local(at), bounds: BoundsMode::Unchecked }] if *at == index)
}

fn collect_writes(statements: &[Statement], written: &mut HashSet<LocalId>) {
    for statement in statements {
        if let Some((local, _)) = assignment(statement) {
            written.insert(local);
        }
        if let StatementKind::If {
            then_block,
            else_block,
            ..
        } = &statement.kind
        {
            collect_writes(&then_block.statements, written);
            collect_writes(&else_block.statements, written);
        }
    }
}

struct MapAnalysisContext<'a> {
    types: &'a [Type],
    locals: &'a [Local],
    index: LocalId,
    written: &'a HashSet<LocalId>,
    forbidden: &'a HashSet<LocalId>,
}

fn independent_map(
    context: &MapAnalysisContext<'_>,
    statements: &[Statement],
    defined: &mut HashSet<LocalId>,
    expensive: &mut bool,
) -> bool {
    for statement in statements {
        let mut reads = HashSet::new();
        collect_direct_local_reads(statement, &mut reads);
        if reads.iter().any(|local| {
            context.forbidden.contains(local)
                || context.written.contains(local) && !defined.contains(local)
        }) {
            return false;
        }
        match &statement.kind {
            StatementKind::Assign { destination, value } => {
                if let Some((local, _)) = assignment(statement) {
                    if context.forbidden.contains(&local)
                        || !matches!(
                            context.types[context.locals[local.index()].ty.index()],
                            Type::Scalar(_)
                        )
                    {
                        return false;
                    }
                    defined.insert(local);
                } else if !indexed_object(destination, context.index) {
                    return false;
                }
                if crate::analysis::rvalue_may_fail(context.types, context.locals, value) {
                    return false;
                }
                match value {
                    Rvalue::Use(_)
                    | Rvalue::Unary { .. }
                    | Rvalue::Binary { .. }
                    | Rvalue::Compare { .. }
                    | Rvalue::Cast { .. }
                    | Rvalue::ConstDataLoad { .. } => {}
                    Rvalue::Load(place)
                        if indexed_object(place, context.index)
                            || place.projections.is_empty()
                                && matches!(
                                    place.base,
                                    PlaceBase::Local(_) | PlaceBase::State(_) | PlaceBase::Param(_)
                                ) => {}
                    Rvalue::Intrinsic { intrinsic, .. } => {
                        *expensive |= matches!(
                            intrinsic,
                            Intrinsic::Sin
                                | Intrinsic::Cos
                                | Intrinsic::Tan
                                | Intrinsic::Tanh
                                | Intrinsic::Atan
                                | Intrinsic::Atan2
                                | Intrinsic::Exp
                                | Intrinsic::Log
                                | Intrinsic::Pow
                        );
                    }
                    _ => return false,
                }
            }
            StatementKind::If {
                then_block,
                else_block,
                ..
            } => {
                let mut yes = defined.clone();
                let mut no = defined.clone();
                if !independent_map(context, &then_block.statements, &mut yes, expensive)
                    || !independent_map(context, &else_block.statements, &mut no, expensive)
                {
                    return false;
                }
                *defined = yes.intersection(&no).copied().collect();
            }
            // In particular: no calls, observable events, runtime failures,
            // shared RNG, early exits, or memory with unresolved aliases.
            _ => return false,
        }
    }
    true
}
