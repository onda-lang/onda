//! Target-independent floating-point interval and non-NaN analysis for MIR.
//!
//! Tracks conservative value bounds for `f32`/`f64` locals using outward
//! directed rounding so downstream passes and backends can prove:
//! - Exact integer ranges produced by float-to-integer `Cast`s (enabling
//!   shared MIR bounds-check elimination on float-indexed delay reads), and
//! - Whether a float-to-integer `Cast` is provably non-NaN and strictly within
//!   the destination's exact representable integer range (allowing LLVM `fptosi`
//!   and WebAssembly `i32.trunc_s` / `i64.trunc_s` without saturation).

use crate::{
    BinaryOp, Function, IntegerRange, Intrinsic, PlaceBase, Program, Rvalue, ScalarType,
    ScalarValue, Type, UnaryOp, Value,
};

/// Conservative bounds for a floating-point scalar value.
///
/// Invariant:
/// - If `lo == Some(l)`, every non-NaN runtime value satisfies `x >= l` (excluding `-inf`).
/// - If `hi == Some(h)`, every non-NaN runtime value satisfies `x <= h` (excluding `+inf`).
/// - If `not_nan` is `true`, the runtime value is never `NaN`.
/// - Stored `lo`/`hi` bounds are always finite and normalize `-0.0` to `+0.0`,
///   so structural equality is reflexive and transitive.
#[derive(Debug, Clone, Copy, Default)]
pub struct FloatBounds {
    lo: Option<f64>,
    hi: Option<f64>,
    not_nan: bool,
}

impl PartialEq for FloatBounds {
    fn eq(&self, other: &Self) -> bool {
        self.not_nan == other.not_nan
            && self.lo.map(f64::to_bits) == other.lo.map(f64::to_bits)
            && self.hi.map(f64::to_bits) == other.hi.map(f64::to_bits)
    }
}

impl Eq for FloatBounds {}

impl FloatBounds {
    pub fn new(lo: Option<f64>, hi: Option<f64>, not_nan: bool) -> Self {
        let lo = lo.filter(|v| v.is_finite()).map(canonical_zero);
        let hi = hi.filter(|v| v.is_finite()).map(canonical_zero);
        if let (Some(l), Some(h)) = (lo, hi) {
            if l > h {
                return Self::default();
            }
        }
        Self { lo, hi, not_nan }
    }

    pub fn constant(value: f64) -> Self {
        if value.is_finite() {
            let v = canonical_zero(value);
            // Under realtime FTZ/DAZ, a subnormal operand or result can flush to 0.0.
            let (lo, hi) = if v > 0.0 && v < f64::MIN_POSITIVE {
                (0.0, v)
            } else if v < 0.0 && v > -f64::MIN_POSITIVE {
                (v, 0.0)
            } else {
                (v, v)
            };
            Self {
                lo: Some(lo),
                hi: Some(hi),
                not_nan: true,
            }
        } else {
            Self {
                lo: None,
                hi: None,
                not_nan: !value.is_nan(),
            }
        }
    }

    pub fn from_scalar(value: ScalarValue) -> Self {
        match value {
            ScalarValue::F32(v) => {
                if v.is_finite() {
                    let f = canonical_zero(f64::from(v));
                    let (lo, hi) = if v > 0.0 && v < f32::MIN_POSITIVE {
                        (0.0, f)
                    } else if v < 0.0 && v > -f32::MIN_POSITIVE {
                        (f, 0.0)
                    } else {
                        (f, f)
                    };
                    Self {
                        lo: Some(lo),
                        hi: Some(hi),
                        not_nan: true,
                    }
                } else {
                    Self {
                        lo: None,
                        hi: None,
                        not_nan: !v.is_nan(),
                    }
                }
            }
            ScalarValue::F64(v) => Self::constant(v),
            _ => Self::default(),
        }
    }

    pub const fn lo(self) -> Option<f64> {
        self.lo
    }

    pub const fn hi(self) -> Option<f64> {
        self.hi
    }

    pub const fn not_nan(self) -> bool {
        self.not_nan
    }

    pub fn join(self, other: Self) -> Self {
        Self::new(
            self.lo.zip(other.lo).map(|(a, b)| a.min(b)),
            self.hi.zip(other.hi).map(|(a, b)| a.max(b)),
            self.not_nan && other.not_nan,
        )
    }

    pub fn intersect(self, other: Self) -> Self {
        let lo = match (self.lo, other.lo) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let hi = match (self.hi, other.hi) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        Self::new(lo, hi, self.not_nan || other.not_nan)
    }

    /// Returns `true` when every runtime value is proven finite, non-NaN, and in `[0.0, 1.0]`.
    pub fn is_unit_interval(self) -> bool {
        self.not_nan && self.lo.is_some_and(|l| l >= 0.0) && self.hi.is_some_and(|h| h <= 1.0)
    }

    pub fn with_not_nan(self, not_nan: bool) -> Self {
        Self { not_nan, ..self }
    }

    pub fn negate(self) -> Self {
        Self::new(self.hi.map(|h| -h), self.lo.map(|l| -l), self.not_nan)
    }

    pub fn trunc_to_f32(self) -> Self {
        Self::new(
            self.lo.and_then(round_down_f32),
            self.hi.and_then(round_up_f32),
            self.not_nan,
        )
    }

    pub fn from_int_range(min_i: i64, max_i: i64, to: ScalarType) -> Self {
        if min_i > max_i {
            return Self::default();
        }
        Self::new(
            i64_to_float_down(min_i, to),
            i64_to_float_up(max_i, to),
            true,
        )
    }

    /// Outward-rounded interval addition for IEEE-754 `f32`/`f64`.
    pub fn add(self, rhs: Self, scalar: ScalarType) -> Self {
        let lo = self
            .lo
            .zip(rhs.lo)
            .and_then(|(x, y)| add_down(x, y, scalar));
        let hi = self.hi.zip(rhs.hi).and_then(|(x, y)| add_up(x, y, scalar));
        let finite_inputs =
            self.lo.is_some() && self.hi.is_some() && rhs.lo.is_some() && rhs.hi.is_some();
        let not_nan = self.not_nan && rhs.not_nan && finite_inputs && lo.is_some() && hi.is_some();
        Self::new(lo, hi, not_nan)
    }

    /// Outward-rounded interval subtraction for IEEE-754 `f32`/`f64`.
    pub fn sub(self, rhs: Self, scalar: ScalarType) -> Self {
        let lo = self
            .lo
            .zip(rhs.hi)
            .and_then(|(x, y)| add_down(x, -y, scalar));
        let hi = self.hi.zip(rhs.lo).and_then(|(x, y)| add_up(x, -y, scalar));
        let finite_inputs =
            self.lo.is_some() && self.hi.is_some() && rhs.lo.is_some() && rhs.hi.is_some();
        let not_nan = self.not_nan && rhs.not_nan && finite_inputs && lo.is_some() && hi.is_some();
        Self::new(lo, hi, not_nan)
    }

    /// Outward-rounded interval multiplication for IEEE-754 `f32`/`f64`.
    pub fn mul(self, rhs: Self, scalar: ScalarType) -> Self {
        if let (Some(al), Some(ah), Some(bl), Some(bh)) = (self.lo, self.hi, rhs.lo, rhs.hi) {
            let pairs = [(al, bl), (al, bh), (ah, bl), (ah, bh)];
            let mut lo = f64::INFINITY;
            let mut hi = f64::NEG_INFINITY;
            for (x, y) in pairs {
                let (Some(p_lo), Some(p_hi)) = (mul_down(x, y, scalar), mul_up(x, y, scalar))
                else {
                    return Self::default();
                };
                lo = lo.min(p_lo);
                hi = hi.max(p_hi);
            }
            return Self::new(Some(lo), Some(hi), self.not_nan && rhs.not_nan);
        }
        Self::default()
    }
}

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub(crate) struct FloatBoundsSummary {
    pub seen: bool,
    pub bounds: FloatBounds,
}

impl FloatBoundsSummary {
    pub fn record(&mut self, bounds: FloatBounds) {
        if !self.seen {
            self.seen = true;
            self.bounds = bounds;
        } else {
            self.bounds = self.bounds.join(bounds);
        }
    }
}

/// Exact inclusive floating-point interval `[min_ok, max_ok]` for which every
/// value in the source float type truncates without overflow into the signed
/// destination integer type.
pub fn exact_signed_int_bounds(from: ScalarType, to: ScalarType) -> Option<(f64, f64)> {
    match (from, to) {
        // Largest f32 < 2^31 is 2_147_483_520.0 (0x4effffff).
        (ScalarType::F32, ScalarType::I32) => Some((-2_147_483_648.0, 2_147_483_520.0)),
        (ScalarType::F64, ScalarType::I32) => Some((-2_147_483_648.0, 2_147_483_647.0)),
        // Largest f32 < 2^63 is 9_223_371_487_098_961_920.0 (0x5effffff).
        (ScalarType::F32, ScalarType::I64) => {
            Some((-9_223_372_036_854_775_808.0, 9_223_371_487_098_961_920.0))
        }
        // Largest f64 < 2^63 is 9_223_372_036_854_774_784.0 (0x43dfffffffffffff).
        (ScalarType::F64, ScalarType::I64) => {
            Some((-9_223_372_036_854_775_808.0, 9_223_372_036_854_774_784.0))
        }
        _ => None,
    }
}

/// Returns `true` when `bounds` guarantees that casting from `from` to `to`
/// never encounters `NaN` and never overflows the destination integer range,
/// making bare non-saturating conversion (`fptosi` / `trunc_s`) bit-exact.
pub fn cast_fits_exact_int(bounds: FloatBounds, from: ScalarType, to: ScalarType) -> bool {
    let Some((min_ok, max_ok)) = exact_signed_int_bounds(from, to) else {
        return false;
    };
    bounds.not_nan
        && bounds.lo.is_some_and(|lo| lo >= min_ok)
        && bounds.hi.is_some_and(|hi| hi <= max_ok)
}

/// Converts proven floating-point bounds into a sound destination integer range
/// for saturating MIR float-to-integer casts (accounting for `NaN -> 0` when
/// `!bounds.not_nan`).
pub fn cast_integer_range(
    bounds: FloatBounds,
    from: ScalarType,
    to: ScalarType,
) -> Option<IntegerRange> {
    let (min_ok, max_ok) = exact_signed_int_bounds(from, to)?;
    let (lo, hi) = (bounds.lo?, bounds.hi?);
    if lo < min_ok || hi > max_ok || lo > hi {
        return None;
    }
    let mut min = lo.trunc() as i64;
    let mut max = hi.trunc() as i64;
    if !bounds.not_nan {
        min = min.min(0);
        max = max.max(0);
    }
    IntegerRange::new(to, min, max)
}

pub(crate) fn bounds_of_value(value: Value, float_env: &[FloatBounds]) -> FloatBounds {
    match value {
        Value::Constant(scalar) => FloatBounds::from_scalar(scalar),
        Value::Local(local) => float_env.get(local.index()).copied().unwrap_or_default(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn bounds_of_rvalue(
    program: &Program,
    function: &Function,
    rvalue: &Rvalue,
    int_params: &[Option<IntegerRange>],
    int_env: &[Option<IntegerRange>],
    float_env: &[FloatBounds],
    state_floats: &[FloatBounds],
    float_rounding: &[Option<(Intrinsic, Value)>],
) -> FloatBounds {
    match rvalue {
        Rvalue::Use(value) => bounds_of_value(*value, float_env),
        Rvalue::Load(place) if place.projections.is_empty() => match place.base {
            PlaceBase::Local(local) => float_env.get(local.index()).copied().unwrap_or_default(),
            PlaceBase::State(state) => state_floats.get(state.index()).copied().unwrap_or_default(),
            _ => FloatBounds::default(),
        },
        Rvalue::Unary {
            op: UnaryOp::Negate,
            operand,
        } => bounds_of_value(*operand, float_env).negate(),
        Rvalue::Binary { op, lhs, rhs } => {
            let Some(scalar) = value_float_scalar(program, function, *lhs) else {
                return FloatBounds::default();
            };
            let a = bounds_of_value(*lhs, float_env);
            let b = bounds_of_value(*rhs, float_env);
            let base = bounds_of_binary(*op, scalar, a, b);
            if *op == BinaryOp::Subtract {
                if let Some(frac) = fractional_part_bounds(*lhs, *rhs, a, b, float_rounding) {
                    return base.intersect(frac);
                }
            }
            base
        }
        Rvalue::Cast { value, to, .. } if matches!(to, ScalarType::F32 | ScalarType::F64) => {
            bounds_of_cast_to_float(
                program, function, *value, *to, int_params, int_env, float_env,
            )
        }
        Rvalue::Intrinsic { intrinsic, args } => {
            let Some(&first) = args.first() else {
                return FloatBounds::default();
            };
            let Some(scalar) = value_float_scalar(program, function, first) else {
                return FloatBounds::default();
            };
            bounds_of_intrinsic(*intrinsic, scalar, args, float_env)
        }
        _ => FloatBounds::default(),
    }
}

/// Bounds for fractional-part subtractions `x - round/floor/ceil/trunc(x)` and
/// their negations. For every finite IEEE-754 `f32`/`f64`, the result lies
/// strictly inside `[-0.5, 0.5]`, `[0.0, 1.0]`, `[-1.0, 0.0]`, or `[-1.0, 1.0]`;
/// `±Inf` and `NaN` yield `NaN`, so `not_nan` holds iff `x` is proven finite and non-NaN.
fn fractional_part_bounds(
    lhs: Value,
    rhs: Value,
    lhs_bounds: FloatBounds,
    rhs_bounds: FloatBounds,
    float_rounding: &[Option<(Intrinsic, Value)>],
) -> Option<FloatBounds> {
    if let Value::Local(rhs_local) = rhs {
        if let Some((intr, orig)) = float_rounding.get(rhs_local.index()).copied().flatten() {
            if orig == lhs {
                let finite_x =
                    lhs_bounds.not_nan && lhs_bounds.lo.is_some() && lhs_bounds.hi.is_some();
                let (lo, hi) = match intr {
                    Intrinsic::Round => (-0.5, 0.5),
                    Intrinsic::Floor => (0.0, 1.0),
                    Intrinsic::Ceil => (-1.0, 0.0),
                    Intrinsic::Trunc => (-1.0, 1.0),
                    _ => return None,
                };
                return Some(FloatBounds::new(Some(lo), Some(hi), finite_x));
            }
        }
    }
    if let Value::Local(lhs_local) = lhs {
        if let Some((intr, orig)) = float_rounding.get(lhs_local.index()).copied().flatten() {
            if orig == rhs {
                let finite_x =
                    rhs_bounds.not_nan && rhs_bounds.lo.is_some() && rhs_bounds.hi.is_some();
                let (lo, hi) = match intr {
                    Intrinsic::Round => (-0.5, 0.5),
                    Intrinsic::Floor => (-1.0, 0.0),
                    Intrinsic::Ceil => (0.0, 1.0),
                    Intrinsic::Trunc => (-1.0, 1.0),
                    _ => return None,
                };
                return Some(FloatBounds::new(Some(lo), Some(hi), finite_x));
            }
        }
    }
    None
}

fn bounds_of_cast_to_float(
    program: &Program,
    function: &Function,
    value: Value,
    to: ScalarType,
    _int_params: &[Option<IntegerRange>],
    int_env: &[Option<IntegerRange>],
    float_env: &[FloatBounds],
) -> FloatBounds {
    let Some(from) = value_scalar(program, function, value) else {
        return FloatBounds::default();
    };
    match from {
        ScalarType::F32 | ScalarType::F64 => {
            let b = bounds_of_value(value, float_env);
            if from == ScalarType::F64 && to == ScalarType::F32 {
                b.trunc_to_f32()
            } else {
                b
            }
        }
        ScalarType::I32 | ScalarType::I64 => {
            let range = match value {
                Value::Constant(ScalarValue::I32(v)) => {
                    IntegerRange::new(ScalarType::I32, i64::from(v), i64::from(v))
                }
                Value::Constant(ScalarValue::I64(v)) => IntegerRange::new(ScalarType::I64, v, v),
                Value::Local(local) => int_env.get(local.index()).copied().flatten(),
                Value::Constant(_) => None,
            };
            let (min_i, max_i) = match (range, from) {
                (Some(r), _) => (r.min(), r.max()),
                (None, ScalarType::I32) => (i64::from(i32::MIN), i64::from(i32::MAX)),
                (None, ScalarType::I64) => (i64::MIN, i64::MAX),
                _ => return FloatBounds::default(),
            };
            FloatBounds::from_int_range(min_i, max_i, to)
        }
        ScalarType::Bool => FloatBounds::new(Some(0.0), Some(1.0), true),
    }
}

fn bounds_of_binary(
    op: BinaryOp,
    scalar: ScalarType,
    a: FloatBounds,
    b: FloatBounds,
) -> FloatBounds {
    match op {
        BinaryOp::Add => a.add(b, scalar),
        BinaryOp::Subtract => a.sub(b, scalar),
        BinaryOp::Multiply => a.mul(b, scalar),
        BinaryOp::Divide => {
            if let (Some(al), Some(ah), Some(bl), Some(bh)) = (a.lo, a.hi, b.lo, b.hi) {
                // Require the divisor to stay strictly outside the subnormal range
                // so FTZ/DAZ realtime execution cannot flush it to zero and yield NaN/Inf.
                let min_normal = match scalar {
                    ScalarType::F32 => f64::from(f32::MIN_POSITIVE),
                    ScalarType::F64 => f64::MIN_POSITIVE,
                    _ => return FloatBounds::default(),
                };
                if bl >= min_normal || bh <= -min_normal {
                    let pairs = [(al, bl), (al, bh), (ah, bl), (ah, bh)];
                    let mut lo = f64::INFINITY;
                    let mut hi = f64::NEG_INFINITY;
                    for (x, y) in pairs {
                        let (Some(q_lo), Some(q_hi)) =
                            (div_down(x, y, scalar), div_up(x, y, scalar))
                        else {
                            return FloatBounds::default();
                        };
                        lo = lo.min(q_lo);
                        hi = hi.max(q_hi);
                    }
                    return FloatBounds::new(Some(lo), Some(hi), a.not_nan && b.not_nan);
                }
            }
            FloatBounds::default()
        }
        _ => FloatBounds::default(),
    }
}

fn bounds_of_intrinsic(
    intrinsic: Intrinsic,
    scalar: ScalarType,
    args: &[Value],
    float_env: &[FloatBounds],
) -> FloatBounds {
    match intrinsic {
        Intrinsic::RangeClamp if args.len() == 3 => {
            let x = bounds_of_value(args[0], float_env);
            let lo_b = bounds_of_value(args[1], float_env);
            let hi_b = bounds_of_value(args[2], float_env);
            if lo_b.not_nan && hi_b.not_nan {
                if let (Some(lo_min), Some(lo_max), Some(hi_min), Some(hi_max)) =
                    (lo_b.lo, lo_b.hi, hi_b.lo, hi_b.hi)
                {
                    if lo_max <= hi_min {
                        // On NaN, `range_clamp` yields `lo`, which lies inside `[lo_min, hi_max]`.
                        // When `x` is non-NaN and `x > hi_min`, runtime clamping can pull `x`
                        // down to `hi_min`, so the tightest sound lower bound is capped at `hi_min`.
                        let lo = if x.not_nan {
                            x.lo.map_or(lo_min, |xl| xl.max(lo_min)).min(hi_min)
                        } else {
                            lo_min
                        };
                        let hi = x.hi.map_or(hi_max, |xh| xh.min(hi_max)).max(lo_max);
                        return FloatBounds::new(Some(lo), Some(hi), true);
                    }
                }
            }
            FloatBounds::default()
        }
        // MIR `min`/`max` are IEEE minimum/maximum (NaN-propagating).
        Intrinsic::Min if args.len() == 2 => {
            let a = bounds_of_value(args[0], float_env);
            let b = bounds_of_value(args[1], float_env);
            let lo = a.lo.zip(b.lo).map(|(x, y)| x.min(y));
            let hi = match (a.hi, b.hi) {
                (Some(x), Some(y)) => Some(x.min(y)),
                (Some(x), None) => Some(x),
                (None, Some(y)) => Some(y),
                (None, None) => None,
            };
            FloatBounds::new(lo, hi, a.not_nan && b.not_nan)
        }
        Intrinsic::Max if args.len() == 2 => {
            let a = bounds_of_value(args[0], float_env);
            let b = bounds_of_value(args[1], float_env);
            let lo = match (a.lo, b.lo) {
                (Some(x), Some(y)) => Some(x.max(y)),
                (Some(x), None) => Some(x),
                (None, Some(y)) => Some(y),
                (None, None) => None,
            };
            let hi = a.hi.zip(b.hi).map(|(x, y)| x.max(y));
            FloatBounds::new(lo, hi, a.not_nan && b.not_nan)
        }
        Intrinsic::Abs if args.len() == 1 => {
            let a = bounds_of_value(args[0], float_env);
            let lo = match (a.lo, a.hi) {
                (Some(al), Some(_)) if al >= 0.0 => Some(al),
                (Some(_), Some(ah)) if ah <= 0.0 => Some(-ah),
                _ => Some(0.0),
            };
            let hi = a.lo.zip(a.hi).map(|(al, ah)| al.abs().max(ah.abs()));
            FloatBounds::new(lo, hi, a.not_nan)
        }
        Intrinsic::Floor if args.len() == 1 => {
            let a = bounds_of_value(args[0], float_env);
            FloatBounds::new(a.lo.map(f64::floor), a.hi.map(f64::floor), a.not_nan)
        }
        Intrinsic::Ceil if args.len() == 1 => {
            let a = bounds_of_value(args[0], float_env);
            FloatBounds::new(a.lo.map(f64::ceil), a.hi.map(f64::ceil), a.not_nan)
        }
        Intrinsic::Trunc if args.len() == 1 => {
            let a = bounds_of_value(args[0], float_env);
            FloatBounds::new(a.lo.map(f64::trunc), a.hi.map(f64::trunc), a.not_nan)
        }
        Intrinsic::Round if args.len() == 1 => {
            let a = bounds_of_value(args[0], float_env);
            FloatBounds::new(a.lo.map(f64::round), a.hi.map(f64::round), a.not_nan)
        }
        Intrinsic::Sin | Intrinsic::Cos if args.len() == 1 => {
            let a = bounds_of_value(args[0], float_env);
            let finite = a.lo.is_some() && a.hi.is_some();
            FloatBounds::new(Some(-1.0), Some(1.0), a.not_nan && finite)
        }
        Intrinsic::Tanh if args.len() == 1 => {
            let a = bounds_of_value(args[0], float_env);
            FloatBounds::new(Some(-1.0), Some(1.0), a.not_nan)
        }
        Intrinsic::Sqrt if args.len() == 1 => {
            let a = bounds_of_value(args[0], float_env);
            let nonneg = a.lo.is_some_and(|l| l >= 0.0);
            let lo =
                a.lo.filter(|&l| l >= 0.0)
                    .and_then(|l| round_down(next_down_f64_if_inexact_sqrt(l), scalar))
                    .or(Some(0.0));
            let hi =
                a.hi.filter(|&h| h >= 0.0)
                    .and_then(|h| round_up(next_up_f64_if_inexact_sqrt(h), scalar));
            FloatBounds::new(lo, hi, a.not_nan && nonneg)
        }
        Intrinsic::Exp if args.len() == 1 => {
            let a = bounds_of_value(args[0], float_env);
            if a.hi.is_some_and(|h| h <= 0.0) {
                FloatBounds::new(Some(0.0), Some(1.0), a.not_nan)
            } else {
                FloatBounds::new(Some(0.0), None, false)
            }
        }
        Intrinsic::Pow if args.len() == 2 => {
            let base = bounds_of_value(args[0], float_env);
            let exp = bounds_of_value(args[1], float_env);
            if base.not_nan
                && exp.not_nan
                && base.lo.is_some_and(|l| l > 0.0)
                && base.hi.is_some_and(|h| h <= 1.0)
                && exp.lo.is_some_and(|l| l >= 0.0)
                && exp.hi.is_some()
            {
                FloatBounds::new(Some(0.0), Some(1.0), true)
            } else {
                FloatBounds::default()
            }
        }
        Intrinsic::Fma if args.len() == 3 => {
            let prod = bounds_of_binary(
                BinaryOp::Multiply,
                scalar,
                bounds_of_value(args[0], float_env),
                bounds_of_value(args[1], float_env),
            );
            bounds_of_binary(
                BinaryOp::Add,
                scalar,
                prod,
                bounds_of_value(args[2], float_env),
            )
        }
        _ => FloatBounds::default(),
    }
}

fn value_scalar(program: &Program, function: &Function, value: Value) -> Option<ScalarType> {
    match value {
        Value::Constant(c) => Some(c.ty()),
        Value::Local(local) => match program
            .types
            .get(function.locals.get(local.index())?.ty.index())?
        {
            Type::Scalar(scalar) => Some(*scalar),
            _ => None,
        },
    }
}

fn value_float_scalar(program: &Program, function: &Function, value: Value) -> Option<ScalarType> {
    value_scalar(program, function, value)
        .filter(|s| matches!(s, ScalarType::F32 | ScalarType::F64))
}

fn canonical_zero(v: f64) -> f64 {
    if v == 0.0 {
        0.0
    } else {
        v
    }
}

fn next_up_f64(x: f64) -> f64 {
    if x == 0.0 {
        return f64::from_bits(1);
    }
    let bits = x.to_bits();
    f64::from_bits(if x > 0.0 { bits + 1 } else { bits - 1 })
}

fn next_down_f64(x: f64) -> f64 {
    -next_up_f64(-x)
}

fn next_up_f32(x: f32) -> f32 {
    if x == 0.0 {
        return f32::from_bits(1);
    }
    let bits = x.to_bits();
    f32::from_bits(if x > 0.0 { bits + 1 } else { bits - 1 })
}

fn next_down_f32(x: f32) -> f32 {
    -next_up_f32(-x)
}

fn round_down_f32(x: f64) -> Option<f64> {
    if !x.is_finite() {
        return None;
    }
    let f = x as f32;
    let d = if !f.is_finite() {
        if f.is_sign_positive() {
            f32::MAX
        } else {
            return None;
        }
    } else if f64::from(f) > x {
        next_down_f32(f)
    } else {
        f
    };
    if !d.is_finite() {
        return None;
    }
    // Under realtime FTZ/DAZ, positive f32 subnormals can flush down to 0.0.
    let d = if d > 0.0 && d < f32::MIN_POSITIVE {
        0.0
    } else {
        d
    };
    Some(canonical_zero(f64::from(d)))
}

fn round_up_f32(x: f64) -> Option<f64> {
    if !x.is_finite() {
        return None;
    }
    let f = x as f32;
    let u = if !f.is_finite() {
        if f.is_sign_negative() {
            f32::MIN
        } else {
            return None;
        }
    } else if f64::from(f) < x {
        next_up_f32(f)
    } else {
        f
    };
    if !u.is_finite() {
        return None;
    }
    // Under realtime FTZ/DAZ, negative f32 subnormals can flush up to 0.0.
    let u = if u < 0.0 && u > -f32::MIN_POSITIVE {
        0.0
    } else {
        u
    };
    Some(canonical_zero(f64::from(u)))
}

fn round_down(x: f64, scalar: ScalarType) -> Option<f64> {
    match scalar {
        ScalarType::F32 => round_down_f32(x),
        ScalarType::F64 => x.is_finite().then(|| {
            if x > 0.0 && x < f64::MIN_POSITIVE {
                0.0
            } else {
                canonical_zero(x)
            }
        }),
        _ => None,
    }
}

fn round_up(x: f64, scalar: ScalarType) -> Option<f64> {
    match scalar {
        ScalarType::F32 => round_up_f32(x),
        ScalarType::F64 => x.is_finite().then(|| {
            if x < 0.0 && x > -f64::MIN_POSITIVE {
                0.0
            } else {
                canonical_zero(x)
            }
        }),
        _ => None,
    }
}

fn i64_to_float_down(v: i64, to: ScalarType) -> Option<f64> {
    let f = v as f64;
    // If `v` rounded upward during `i64 -> f64` conversion, step down 1 ULP.
    let exact_or_down = if f >= 9_223_372_036_854_775_808.0 || (f as i64) > v {
        next_down_f64(f)
    } else {
        f
    };
    round_down(exact_or_down, to)
}

fn i64_to_float_up(v: i64, to: ScalarType) -> Option<f64> {
    let f = v as f64;
    let exact_or_up = if f < 9_223_372_036_854_775_808.0 && (f as i64) < v {
        next_up_f64(f)
    } else {
        f
    };
    round_up(exact_or_up, to)
}

/// Knuth TwoSum exact error-bound addition, directed downward.
fn add_down(a: f64, b: f64, scalar: ScalarType) -> Option<f64> {
    let s = a + b;
    if !s.is_finite() {
        return None;
    }
    let v = s - a;
    let err = (a - (s - v)) + (b - v);
    if err.is_nan() {
        return None;
    }
    let exact_down = if err < 0.0 { next_down_f64(s) } else { s };
    round_down(exact_down, scalar)
}

/// Knuth TwoSum exact error-bound addition, directed upward.
fn add_up(a: f64, b: f64, scalar: ScalarType) -> Option<f64> {
    let s = a + b;
    if !s.is_finite() {
        return None;
    }
    let v = s - a;
    let err = (a - (s - v)) + (b - v);
    if err.is_nan() {
        return None;
    }
    let exact_up = if err > 0.0 { next_up_f64(s) } else { s };
    round_up(exact_up, scalar)
}

/// Below `2^-969 = 2^(emin + 53)`, exact FMA error terms (`a.mul_add(b, -p)` /
/// `(-q).mul_add(b, a)`) can underflow to `0.0` despite a nonzero rounding error.
/// Conservatively step 1 ULP outward when an FMA residual is `0.0` in this zone.
const FMA_UNDERFLOW_THRESHOLD: f64 = f64::from_bits((1023 - 969) << 52);

/// Exact error-bound multiplication via `mul_add` (TwoProd), directed downward.
fn mul_down(a: f64, b: f64, scalar: ScalarType) -> Option<f64> {
    let p = a * b;
    if !p.is_finite() {
        return None;
    }
    let err = a.mul_add(b, -p);
    let may_underflow = err == 0.0
        && a != 0.0
        && b != 0.0
        && p.abs() < FMA_UNDERFLOW_THRESHOLD
        && (p != 0.0 || (a < 0.0) != (b < 0.0));
    let exact_down = if err < 0.0 || may_underflow {
        next_down_f64(p)
    } else {
        p
    };
    round_down(exact_down, scalar)
}

/// Exact error-bound multiplication via `mul_add` (TwoProd), directed upward.
fn mul_up(a: f64, b: f64, scalar: ScalarType) -> Option<f64> {
    let p = a * b;
    if !p.is_finite() {
        return None;
    }
    let err = a.mul_add(b, -p);
    let may_underflow = err == 0.0
        && a != 0.0
        && b != 0.0
        && p.abs() < FMA_UNDERFLOW_THRESHOLD
        && (p != 0.0 || (a < 0.0) == (b < 0.0));
    let exact_up = if err > 0.0 || may_underflow {
        next_up_f64(p)
    } else {
        p
    };
    round_up(exact_up, scalar)
}

fn div_down(a: f64, b: f64, scalar: ScalarType) -> Option<f64> {
    let q = a / b;
    if !q.is_finite() {
        return None;
    }
    // Check `q * b` vs `a` to detect inexact upward rounding.
    let rem = (-q).mul_add(b, a);
    let too_high = (b > 0.0 && rem < 0.0) || (b < 0.0 && rem > 0.0);
    let may_underflow = rem == 0.0
        && a != 0.0
        && a.abs() < FMA_UNDERFLOW_THRESHOLD
        && (q != 0.0 || (a < 0.0) != (b < 0.0));
    let exact_down = if too_high || rem.is_nan() || may_underflow {
        next_down_f64(q)
    } else {
        q
    };
    round_down(exact_down, scalar)
}

fn div_up(a: f64, b: f64, scalar: ScalarType) -> Option<f64> {
    let q = a / b;
    if !q.is_finite() {
        return None;
    }
    let rem = (-q).mul_add(b, a);
    let too_low = (b > 0.0 && rem > 0.0) || (b < 0.0 && rem < 0.0);
    let may_underflow = rem == 0.0
        && a != 0.0
        && a.abs() < FMA_UNDERFLOW_THRESHOLD
        && (q != 0.0 || (a < 0.0) == (b < 0.0));
    let exact_up = if too_low || rem.is_nan() || may_underflow {
        next_up_f64(q)
    } else {
        q
    };
    round_up(exact_up, scalar)
}

fn next_down_f64_if_inexact_sqrt(x: f64) -> f64 {
    let s = x.sqrt();
    let rem = s.mul_add(s, -x);
    let may_underflow = rem == 0.0 && x > 0.0 && x < FMA_UNDERFLOW_THRESHOLD;
    if rem > 0.0 || may_underflow {
        next_down_f64(s)
    } else {
        s
    }
}

fn next_up_f64_if_inexact_sqrt(x: f64) -> f64 {
    let s = x.sqrt();
    let rem = s.mul_add(s, -x);
    let may_underflow = rem == 0.0 && x > 0.0 && x < FMA_UNDERFLOW_THRESHOLD;
    if rem < 0.0 || may_underflow {
        next_up_f64(s)
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cast_range_includes_zero_when_nan_possible() {
        let maybe_nan = FloatBounds::new(Some(4.0), Some(100.0), false);
        assert!(!cast_fits_exact_int(
            maybe_nan,
            ScalarType::F32,
            ScalarType::I32
        ));
        let range = cast_integer_range(maybe_nan, ScalarType::F32, ScalarType::I32)
            .expect("bounded cast produces range");
        assert_eq!(range.min(), 0);
        assert_eq!(range.max(), 100);

        let non_nan = FloatBounds::new(Some(4.0), Some(100.0), true);
        assert!(cast_fits_exact_int(
            non_nan,
            ScalarType::F32,
            ScalarType::I32
        ));
        let tight = cast_integer_range(non_nan, ScalarType::F32, ScalarType::I32)
            .expect("non-NaN bounded cast produces tight range");
        assert_eq!(tight.min(), 4);
        assert_eq!(tight.max(), 100);
    }

    #[test]
    fn exact_bounds_reject_overflowing_f32_max_i32() {
        let just_below = FloatBounds::new(Some(0.0), Some(2_147_483_520.0), true);
        assert!(cast_fits_exact_int(
            just_below,
            ScalarType::F32,
            ScalarType::I32
        ));
        let overflow = FloatBounds::new(Some(0.0), Some(2_147_483_648.0), true);
        assert!(!cast_fits_exact_int(
            overflow,
            ScalarType::F32,
            ScalarType::I32
        ));
        assert!(cast_integer_range(overflow, ScalarType::F32, ScalarType::I32).is_none());
    }

    #[test]
    fn directed_rounding_preserves_exact_integers_and_bounds_inexact_f32() {
        assert_eq!(add_down(1.0, 2.0, ScalarType::F32), Some(3.0));
        assert_eq!(add_up(1.0, 2.0, ScalarType::F32), Some(3.0));
        // 16777216.0f32 + 1.5f32 rounds to 16777218.0f32 in round-to-nearest-even;
        // directed bounds must bracket 16777217.5 in f32: [16777216.0, 16777218.0].
        assert_eq!(
            add_down(16_777_216.0, 1.5, ScalarType::F32),
            Some(16_777_216.0)
        );
        assert_eq!(
            add_up(16_777_216.0, 1.5, ScalarType::F32),
            Some(16_777_218.0)
        );
    }

    #[test]
    fn fractional_part_and_unit_pole_bounds() {
        let local_x = crate::LocalId::new(0);
        let local_r = crate::LocalId::new(1);
        let finite_x = FloatBounds::new(Some(-100.0), Some(100.0), true);
        let unknown_x = FloatBounds::default();
        let rounding_floor = [None, Some((Intrinsic::Floor, Value::Local(local_x)))];
        let frac_finite = fractional_part_bounds(
            Value::Local(local_x),
            Value::Local(local_r),
            finite_x,
            FloatBounds::default(),
            &rounding_floor,
        )
        .expect("x - floor(x) produces fractional bounds");
        assert_eq!(frac_finite.lo(), Some(0.0));
        assert_eq!(frac_finite.hi(), Some(1.0));
        assert!(frac_finite.not_nan());

        let rounding_round = [None, Some((Intrinsic::Round, Value::Local(local_x)))];
        let frac_unknown = fractional_part_bounds(
            Value::Local(local_x),
            Value::Local(local_r),
            unknown_x,
            FloatBounds::default(),
            &rounding_round,
        )
        .expect("x - round(x) produces [-0.5, 0.5]");
        assert_eq!(frac_unknown.lo(), Some(-0.5));
        assert_eq!(frac_unknown.hi(), Some(0.5));
        assert!(!frac_unknown.not_nan());

        let env = [FloatBounds::new(Some(-1.0), Some(0.0), true)];
        let exp_b = bounds_of_intrinsic(
            Intrinsic::Exp,
            ScalarType::F32,
            &[Value::Local(local_x)],
            &env,
        );
        assert!(exp_b.is_unit_interval());

        let pow_b = bounds_of_intrinsic(
            Intrinsic::Pow,
            ScalarType::F32,
            &[
                Value::Constant(ScalarValue::F32(0.999)),
                Value::Constant(ScalarValue::F32(44100.0 / 48000.0)),
            ],
            &[],
        );
        assert!(pow_b.is_unit_interval());
    }

    #[test]
    fn range_clamp_lower_bound_caps_at_hi_min_not_hi_max() {
        let local_x = crate::LocalId::new(0);
        let local_lo = crate::LocalId::new(1);
        let local_hi = crate::LocalId::new(2);
        let env = [
            FloatBounds::new(Some(5.0), Some(10.0), true),
            FloatBounds::new(Some(0.0), Some(1.0), true),
            FloatBounds::new(Some(2.0), Some(3.0), true),
        ];
        let clamped = bounds_of_intrinsic(
            Intrinsic::RangeClamp,
            ScalarType::F32,
            &[
                Value::Local(local_x),
                Value::Local(local_lo),
                Value::Local(local_hi),
            ],
            &env,
        );
        // Runtime `range_clamp(5.0, 0.0, 2.0) == 2.0`, so `lo` must not exceed `hi_min = 2.0`.
        assert_eq!(clamped.lo(), Some(2.0));
        assert_eq!(clamped.hi(), Some(3.0));
        assert!(clamped.not_nan());
    }

    #[test]
    fn divide_rejects_subnormal_divisor_under_ftz_and_two_sum_handles_max() {
        let sub = FloatBounds::new(Some(1.0e-40), Some(1.0e-40), true);
        let q = bounds_of_binary(BinaryOp::Divide, ScalarType::F32, sub, sub);
        assert!(
            !q.not_nan() && q.lo().is_none() && q.hi().is_none(),
            "subnormal f32 divisor can flush to 0.0 under FTZ/DAZ"
        );
        // Normal positive divisor still proves tight bounds.
        let norm = FloatBounds::new(Some(1.0), Some(2.0), true);
        let qn = bounds_of_binary(BinaryOp::Divide, ScalarType::F32, norm, norm);
        assert!(qn.not_nan());
        assert!(qn.lo().is_some_and(|l| l <= 0.5));
        assert!(qn.hi().is_some_and(|h| h >= 2.0));

        // Near `f64::MAX`, TwoSum must never return NaN.
        if let Some(d) = add_down(f64::MAX, -1.0, ScalarType::F64) {
            assert!(d.is_finite());
        }
        if let Some(u) = add_up(f64::MAX, -1.0, ScalarType::F64) {
            assert!(u.is_finite());
        }
    }

    #[test]
    fn ftz_subnormal_bounds_widen_toward_zero_for_floor_and_ceil() {
        let neg_small = FloatBounds::from_scalar(ScalarValue::F32(-1.0e-20));
        let pos_small = FloatBounds::from_scalar(ScalarValue::F32(1.0e-20));
        let neg_sub = bounds_of_binary(BinaryOp::Multiply, ScalarType::F32, neg_small, pos_small);
        assert_eq!(
            neg_sub.hi(),
            Some(0.0),
            "negative f32 subnormal product must widen upper bound to 0.0 under FTZ/DAZ"
        );
        let local_x = crate::LocalId::new(0);
        let floor_b = bounds_of_intrinsic(
            Intrinsic::Floor,
            ScalarType::F32,
            &[Value::Local(local_x)],
            &[neg_sub],
        );
        assert_eq!(floor_b.lo(), Some(-1.0));
        assert_eq!(floor_b.hi(), Some(0.0));

        let pos_sub = bounds_of_binary(BinaryOp::Multiply, ScalarType::F32, pos_small, pos_small);
        assert_eq!(
            pos_sub.lo(),
            Some(0.0),
            "positive f32 subnormal product must widen lower bound to 0.0 under FTZ/DAZ"
        );
        let ceil_b = bounds_of_intrinsic(
            Intrinsic::Ceil,
            ScalarType::F32,
            &[Value::Local(local_x)],
            &[pos_sub],
        );
        assert_eq!(ceil_b.lo(), Some(0.0));
        assert_eq!(ceil_b.hi(), Some(1.0));
    }

    #[test]
    fn init_conditional_early_return_keeps_zero_in_state_float_bounds() {
        use crate::{
            Block, CompileConfig, FunctionAttributes, FunctionId, FunctionKind, Param,
            ParamControl, Place, SourceSpan, StateId, StatePersistence, StateSlot, Statement,
            StatementKind, TypeId,
        };

        let f32_ty = TypeId::new(0);
        let bool_ty = TypeId::new(1);
        let s = |kind| Statement {
            kind,
            source: SourceSpan::UNKNOWN,
        };

        let init = Function {
            name: "init".into(),
            kind: FunctionKind::Init,
            attributes: FunctionAttributes::default(),
            params: Vec::new(),
            results: Vec::new(),
            locals: vec![
                crate::Local {
                    name: None,
                    ty: f32_ty,
                    integer_range: None,
                },
                crate::Local {
                    name: None,
                    ty: bool_ty,
                    integer_range: None,
                },
            ],
            body: Block {
                statements: vec![
                    s(StatementKind::Assign {
                        destination: Place::local(crate::LocalId::new(0)),
                        value: Rvalue::Load(Place {
                            base: PlaceBase::Param(crate::ParamId::new(0)),
                            projections: Vec::new(),
                        }),
                    }),
                    s(StatementKind::Assign {
                        destination: Place::local(crate::LocalId::new(1)),
                        value: Rvalue::Compare {
                            op: crate::CompareOp::Greater,
                            lhs: Value::Local(crate::LocalId::new(0)),
                            rhs: Value::Constant(ScalarValue::F32(0.5)),
                        },
                    }),
                    s(StatementKind::If {
                        condition: Value::Local(crate::LocalId::new(1)),
                        then_block: Block {
                            statements: vec![s(StatementKind::Return { values: Vec::new() })],
                        },
                        else_block: Block::default(),
                        settled_fallback: false,
                    }),
                    s(StatementKind::Assign {
                        destination: Place {
                            base: PlaceBase::State(StateId::new(0)),
                            projections: Vec::new(),
                        },
                        value: Rvalue::Use(Value::Constant(ScalarValue::F32(5.0))),
                    }),
                ],
            },
            source: SourceSpan::UNKNOWN,
        };
        let process = Function {
            name: "process".into(),
            kind: FunctionKind::Process,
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
        program.types = vec![
            Type::Scalar(ScalarType::F32),
            Type::Scalar(ScalarType::Bool),
        ];
        program.interface.params.push(Param {
            enumeration: None,
            name: "p".into(),
            ty: f32_ty,
            default: crate::ConstantValue::Scalar(ScalarValue::F32(0.0)),
            range: None,
            control: ParamControl::default(),
        });
        program.state = vec![StateSlot {
            name: "scratch".into(),
            ty: f32_ty,
            integer_range: None,
            persistence: StatePersistence::InstanceScratch,
            authored: false,
            pinned: false,
        }];
        program.functions = vec![init, process];

        let ranges = crate::analyze_program_integer_ranges(&program);
        let sf = ranges.state_float(StateId::new(0));
        assert_eq!(
            sf.lo(),
            Some(0.0),
            "early return inside if in init must keep zero-initialized 0.0 in state float bounds (got {sf:?})"
        );
        assert_eq!(sf.hi(), Some(5.0));
    }

    #[test]
    fn subnormal_mul_and_div_bounds_round_outward_when_fma_error_underflows() {
        let min_sub = f64::from_bits(1); // 2^-1074
        let two_sub = f64::from_bits(2); // 2 * 2^-1074

        // `min_sub * 1.25` rounds to `min_sub`, and `mul_add` error `+0.25 * min_sub`
        // underflows to `0.0`; directed-upward bound must still exceed exact `1.25 * min_sub`.
        assert_eq!(min_sub * 1.25, min_sub);
        assert_eq!(min_sub.mul_add(1.25, -(min_sub * 1.25)), 0.0);
        assert_eq!(mul_up(min_sub, 1.25, ScalarType::F64), Some(two_sub));
        assert_eq!(mul_down(-min_sub, 1.25, ScalarType::F64), Some(-two_sub));

        // Positive/negative products that underflow to 0.0 must preserve sign bounds.
        assert_eq!(mul_down(min_sub, 0.25, ScalarType::F64), Some(0.0));
        assert_eq!(mul_up(-min_sub, 0.25, ScalarType::F64), Some(0.0));

        // Symmetric division case: `min_sub / 0.75 = 1.333... * min_sub` rounds down to
        // `min_sub` while `(-q).mul_add(0.75, min_sub)` underflows to `0.0`.
        assert_eq!(min_sub / 0.75, min_sub);
        assert_eq!((-min_sub).mul_add(0.75, min_sub), 0.0);
        assert_eq!(div_up(min_sub, 0.75, ScalarType::F64), Some(two_sub));
        assert_eq!(div_down(-min_sub, 0.75, ScalarType::F64), Some(-two_sub));

        // Subnormal `sqrt` cases where `s.mul_add(s, -x)` underflows to `0.0`:
        // `sqrt(2 * 2^-1074)` rounds upward while `sqrt(3 * 2^-1074)` rounds downward.
        let three_sub = f64::from_bits(3);
        let s2 = two_sub.sqrt();
        let s3 = three_sub.sqrt();
        assert_eq!(s2.mul_add(s2, -two_sub), 0.0);
        assert_eq!(s3.mul_add(s3, -three_sub), 0.0);
        assert_eq!(next_down_f64_if_inexact_sqrt(two_sub), next_down_f64(s2));
        assert_eq!(next_up_f64_if_inexact_sqrt(three_sub), next_up_f64(s3));
        assert_eq!(next_down_f64_if_inexact_sqrt(0.0), 0.0);
        assert_eq!(next_up_f64_if_inexact_sqrt(0.0), 0.0);
    }
}
