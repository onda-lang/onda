//! Canonicalizes single-use float clamps feeding integer casts into
//! `Intrinsic::RangeClamp`, which guarantees non-NaN bounds for both LLVM
//! (`fptosi`) and WebAssembly (`i32.trunc_s` / `i64.trunc_s`).

use std::collections::HashMap;

use crate::{
    Block, Intrinsic, LocalId, Place, PlaceBase, Rvalue, ScalarType, ScalarValue, Statement,
    StatementKind, Type, Value,
};

use super::Context;

pub(super) fn canonicalize(context: &Context<'_>, body: &mut Block) -> u64 {
    let local_count = context.function.locals.len();
    let (reads, writes) = crate::local_references::count_local_accesses(body, local_count);
    let mut cast_consumers = vec![None::<ScalarType>; local_count];
    collect_float_to_int_cast_consumers(body, &mut cast_consumers);
    let info = UsageInfo {
        reads,
        writes,
        cast_consumers,
    };
    rewrite_block(context, &info, body)
}

struct UsageInfo {
    reads: Vec<u32>,
    writes: Vec<u32>,
    cast_consumers: Vec<Option<ScalarType>>,
}

fn collect_float_to_int_cast_consumers(block: &Block, consumers: &mut [Option<ScalarType>]) {
    for statement in &block.statements {
        match &statement.kind {
            StatementKind::Assign {
                value:
                    Rvalue::Cast {
                        value: Value::Local(local),
                        to: to @ (ScalarType::I32 | ScalarType::I64),
                        ..
                    },
                ..
            } => {
                consumers[local.index()] = Some(*to);
            }
            StatementKind::If {
                then_block,
                else_block,
                ..
            } => {
                collect_float_to_int_cast_consumers(then_block, consumers);
                collect_float_to_int_cast_consumers(else_block, consumers);
            }
            StatementKind::Loop { body } => collect_float_to_int_cast_consumers(body, consumers),
            _ => {}
        }
    }
}

fn rewrite_block(context: &Context<'_>, info: &UsageInfo, block: &mut Block) -> u64 {
    let mut rewritten = 0_u64;
    // Maps single-write locals defined earlier in this straight-line block to
    // `(statement_index, intrinsic, args)`.
    let mut local_minmax: HashMap<LocalId, (usize, Intrinsic, [Value; 2])> = HashMap::new();

    for index in 0..block.statements.len() {
        let mut replacement: Option<Rvalue> = None;
        if let StatementKind::Assign {
            destination:
                Place {
                    base: PlaceBase::Local(outer),
                    projections,
                },
            value: Rvalue::Intrinsic { intrinsic, args },
        } = &block.statements[index].kind
        {
            if projections.is_empty()
                && args.len() == 2
                && matches!(intrinsic, Intrinsic::Min | Intrinsic::Max)
                && info.writes[outer.index()] == 1
                && info.reads[outer.index()] == 1
            {
                if let Some(to) = info.cast_consumers[outer.index()] {
                    if let Some(from) = local_float_scalar(context, *outer) {
                        if let Some((_, max_exact)) = crate::exact_signed_int_bounds(from, to) {
                            replacement = match_cast_clamp_to_range_clamp(
                                context,
                                &block.statements,
                                index,
                                *intrinsic,
                                [args[0], args[1]],
                                from,
                                max_exact,
                                &local_minmax,
                            );
                        }
                    }
                }
            }
        }

        if let Some(new_rvalue) = replacement {
            if let StatementKind::Assign { value, .. } = &mut block.statements[index].kind {
                *value = new_rvalue;
                rewritten += 1;
            }
            continue;
        }

        match &mut block.statements[index].kind {
            StatementKind::Assign {
                destination:
                    Place {
                        base: PlaceBase::Local(local),
                        projections,
                    },
                value: Rvalue::Intrinsic { intrinsic, args },
            } if projections.is_empty()
                && args.len() == 2
                && matches!(intrinsic, Intrinsic::Min | Intrinsic::Max)
                && info.writes[local.index()] == 1 =>
            {
                local_minmax.insert(*local, (index, *intrinsic, [args[0], args[1]]));
            }
            StatementKind::If {
                then_block,
                else_block,
                ..
            } => {
                rewritten += rewrite_block(context, info, then_block);
                rewritten += rewrite_block(context, info, else_block);
            }
            StatementKind::Loop { body } => {
                rewritten += rewrite_block(context, info, body);
            }
            _ => {}
        }
    }
    rewritten
}

#[allow(clippy::too_many_arguments)]
fn match_cast_clamp_to_range_clamp(
    context: &Context<'_>,
    statements: &[Statement],
    outer_index: usize,
    outer_op: Intrinsic,
    args: [Value; 2],
    from: ScalarType,
    max_exact: f64,
    local_minmax: &HashMap<LocalId, (usize, Intrinsic, [Value; 2])>,
) -> Option<Rvalue> {
    let zero = zero_const(from);
    match outer_op {
        Intrinsic::Min => {
            let (other, hi_val, hi_f64) = split_const_bound(args)?;
            if !(0.0..=max_exact).contains(&hi_f64) {
                return None;
            }
            if let Value::Local(inner) = other {
                if let Some(&(inner_index, Intrinsic::Max, inner_args)) = local_minmax.get(&inner) {
                    if let Some((x, _, lo_f64)) = split_const_bound(inner_args) {
                        if lo_f64 == 0.0
                            && value_unchanged_between(statements, inner_index, outer_index, x)
                        {
                            return Some(Rvalue::Intrinsic {
                                intrinsic: Intrinsic::RangeClamp,
                                args: vec![x, zero, hi_val],
                            });
                        }
                    }
                }
            }
            let bounds = value_float_bounds(context, other);
            if bounds.lo().is_some_and(|l| l >= 0.0) {
                return Some(Rvalue::Intrinsic {
                    intrinsic: Intrinsic::RangeClamp,
                    args: vec![other, zero, hi_val],
                });
            }
            None
        }
        Intrinsic::Max => {
            let (other, _, lo_f64) = split_const_bound(args)?;
            if lo_f64 != 0.0 {
                return None;
            }
            let Value::Local(inner) = other else {
                return None;
            };
            let &(inner_index, Intrinsic::Min, inner_args) = local_minmax.get(&inner)? else {
                return None;
            };
            let (x, hi_val, hi_f64) = split_const_bound(inner_args)?;
            if !(0.0..=max_exact).contains(&hi_f64) {
                return None;
            }
            if !value_unchanged_between(statements, inner_index, outer_index, x) {
                return None;
            }
            Some(Rvalue::Intrinsic {
                intrinsic: Intrinsic::RangeClamp,
                args: vec![x, zero, hi_val],
            })
        }
        _ => None,
    }
}

fn value_unchanged_between(
    statements: &[Statement],
    start_index: usize,
    end_index: usize,
    value: Value,
) -> bool {
    let Value::Local(target) = value else {
        return true;
    };
    for statement in &statements[start_index + 1..end_index] {
        match &statement.kind {
            StatementKind::Assign { destination, .. } => {
                if destination.base == PlaceBase::Local(target) {
                    return false;
                }
            }
            StatementKind::Call { .. }
            | StatementKind::SliceStore { .. }
            | StatementKind::SliceFill { .. }
            | StatementKind::SliceCopy { .. }
            | StatementKind::If { .. }
            | StatementKind::Loop { .. } => return false,
            _ => {}
        }
    }
    true
}

fn split_const_bound(args: [Value; 2]) -> Option<(Value, Value, f64)> {
    if let Some(c) = finite_float_const(args[1]) {
        Some((args[0], args[1], c))
    } else {
        finite_float_const(args[0]).map(|c| (args[1], args[0], c))
    }
}

fn finite_float_const(value: Value) -> Option<f64> {
    let v = match value {
        Value::Constant(ScalarValue::F32(v)) => f64::from(v),
        Value::Constant(ScalarValue::F64(v)) => v,
        _ => return None,
    };
    v.is_finite().then_some(v)
}

fn zero_const(scalar: ScalarType) -> Value {
    match scalar {
        ScalarType::F64 => Value::Constant(ScalarValue::F64(0.0)),
        _ => Value::Constant(ScalarValue::F32(0.0)),
    }
}

fn local_float_scalar(context: &Context<'_>, local: LocalId) -> Option<ScalarType> {
    let ty = context.function.locals.get(local.index())?.ty;
    match context.program.types.get(ty.index())? {
        Type::Scalar(scalar @ (ScalarType::F32 | ScalarType::F64)) => Some(*scalar),
        _ => None,
    }
}

fn value_float_bounds(context: &Context<'_>, value: Value) -> crate::FloatBounds {
    match value {
        Value::Constant(c) => crate::FloatBounds::from_scalar(c),
        Value::Local(local) => context.ranges.float_local(local),
    }
}
