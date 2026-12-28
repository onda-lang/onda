//! Target-independent fixed-point settled-loop versioning for MIR `onda_process`.
//!
//! Recognizes scalar state variables inside the process sample loop whose
//! per-sample transition `F(x)` depends solely on loop-invariant values and
//! other pure state variables (parameter smoothers, impulse decays, piecewise
//! crossfade delay controllers, invariant-assigned 1-sample delays).
//!
//! Before entering the sample loop, evaluates one transition step `next = F(x)`
//! and checks `next == x` (with IEEE-754 signed-zero safety). When settled:
//! - Eliminates all settled state updates from the loop body,
//! - Replaces settled state reads with their fixed-point values, and
//! - Hoists all newly loop-invariant pure computations (including trig/pow/exp
//!   and pure memory-free helper calls) out of the sample loop.
//!
//! Both LLVM and WebAssembly (Binaryen) execute the resulting valid Schema-9 MIR,
//! and stateless settled loops automatically unlock Binaryen `f32x4` SIMD and
//! LLVM pointwise auto-vectorization.

use std::collections::{HashMap, HashSet};

use crate::{
    BinaryOp, Block, BufferSpanRef, CallArgument, CompareOp, EffectAnalysis, Function, FunctionId,
    FunctionKind, Intrinsic, Local, LocalId, PassingMode, Place, PlaceBase, Program, Rvalue,
    ScalarType, ScalarValue, SliceSource, SourceSpan, StateId, Statement, StatementKind, Type,
    TypeId, Value,
};

use super::PassStats;

const MAX_VERSIONED_LOOP_STATEMENTS: usize = 4_000;

#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq, Ord, PartialOrd)]
enum StateVar {
    State(StateId),
    Local(LocalId),
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Default)]
enum ShiftForm {
    #[default]
    None,
    /// Value is loop-invariant (depends on no loop-carried state variables).
    Invariant,
    /// Value is a known integer constant (a refinement of `Invariant`).
    ConstInt(i128),
    /// Value equals `var` directly without an invariant additive shift.
    Identity(StateVar),
    /// Value equals `var + delta` for a known nonzero integer constant `delta`.
    ShiftedInt(StateVar, i128),
    /// Value is strictly `var + loop_invariant_offset` (optionally wrapped by
    /// subtracting/adding a loop-invariant period in all branches), characteristic
    /// of wrapping or unbounded phasors rather than converging smoothers.
    Shifted(StateVar),
    /// Value was proven to have no fixed point across all control paths (e.g.
    /// branched integer wrap counters `i += 1; if i >= N { i = 0 }`).
    NoFixedPoint(StateVar),
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct IntCmp {
    var: StateVar,
    delta: i128,
    op: CompareOp,
    bound: i128,
}

fn flip_compare_op(op: CompareOp) -> CompareOp {
    match op {
        CompareOp::Equal => CompareOp::Equal,
        CompareOp::NotEqual => CompareOp::NotEqual,
        CompareOp::Less => CompareOp::Greater,
        CompareOp::LessEqual => CompareOp::GreaterEqual,
        CompareOp::Greater => CompareOp::Less,
        CompareOp::GreaterEqual => CompareOp::LessEqual,
    }
}

impl IntCmp {
    fn eval_at(self, var_val: i128) -> bool {
        let Some(lhs) = var_val.checked_add(self.delta) else {
            return true;
        };
        match self.op {
            CompareOp::Equal => lhs == self.bound,
            CompareOp::NotEqual => lhs != self.bound,
            CompareOp::Less => lhs < self.bound,
            CompareOp::LessEqual => lhs <= self.bound,
            CompareOp::Greater => lhs > self.bound,
            CompareOp::GreaterEqual => lhs >= self.bound,
        }
    }
}

impl ShiftForm {
    fn is_invariant(self) -> bool {
        matches!(self, Self::Invariant | Self::ConstInt(_))
    }

    fn shifted_var(self) -> Option<StateVar> {
        match self {
            Self::Shifted(v) | Self::ShiftedInt(v, _) => Some(v),
            _ => None,
        }
    }

    fn join_branch(self, other: Self, cond: Option<IntCmp>) -> Self {
        if self == other {
            return self;
        }
        if let (Some(v1), Some(v2)) = (self.shifted_var(), other.shifted_var()) {
            if v1 == v2 {
                return Self::Shifted(v1);
            }
        }
        if let Some(cmp) = cond {
            // `then` branch resets to `ConstInt(r)`, `else` branch advances by `d != 0`.
            // If `cmp` is false at `var = r`, then `var = r` does not re-enter the reset
            // branch, and the other branch never satisfies `var + d == var`, so no fixed
            // point exists anywhere in the integer domain (wrap counter, not clamp).
            if let (Self::ConstInt(r), Self::ShiftedInt(v, d)) = (self, other) {
                if v == cmp.var && d != 0 && !cmp.eval_at(r) {
                    return Self::NoFixedPoint(v);
                }
            }
            // Symmetric case: `else` branch resets to `ConstInt(r)` (taken when `!cmp`),
            // `then` branch advances by `d != 0`.
            if let (Self::ShiftedInt(v, d), Self::ConstInt(r)) = (self, other) {
                if v == cmp.var && d != 0 && cmp.eval_at(r) {
                    return Self::NoFixedPoint(v);
                }
            }
        }
        if self.is_invariant() && other.is_invariant() {
            return Self::Invariant;
        }
        Self::None
    }
}

#[derive(Clone, Default)]
struct DepInfo {
    valid: bool,
    deps: HashSet<StateVar>,
    /// Subset of `deps` that flowed through a nonlinear op (`Compare`, `Min`,
    /// `Max`, `RangeClamp`, or `If` condition) along the path to this value.
    nonlinear_deps: HashSet<StateVar>,
    /// Direct dataflow `StateVar` dependencies (excluding control conditions),
    /// used to detect arithmetic coupling across SCC members.
    data_deps: HashSet<StateVar>,
    /// Subset of `data_deps` that participated in at least one arithmetic op.
    arith_deps: HashSet<StateVar>,
    shift: ShiftForm,
    /// When this value is a direct comparison `(var + delta) <op> const`,
    /// records the predicate so `If` joins can distinguish wrap-to-constant
    /// counters (`i += 1; if i >= N { i = 0 }`) from clamping counters.
    int_cmp: Option<IntCmp>,
}

impl DepInfo {
    fn invariant() -> Self {
        Self {
            valid: true,
            deps: HashSet::new(),
            nonlinear_deps: HashSet::new(),
            data_deps: HashSet::new(),
            arith_deps: HashSet::new(),
            shift: ShiftForm::Invariant,
            int_cmp: None,
        }
    }

    fn const_int(value: i128) -> Self {
        Self {
            valid: true,
            deps: HashSet::new(),
            nonlinear_deps: HashSet::new(),
            data_deps: HashSet::new(),
            arith_deps: HashSet::new(),
            shift: ShiftForm::ConstInt(value),
            int_cmp: None,
        }
    }

    fn invalid() -> Self {
        Self::default()
    }

    fn merge_control(&mut self, other: &Self) {
        self.valid &= other.valid;
        if self.valid {
            self.deps.extend(other.deps.iter().copied());
            self.nonlinear_deps
                .extend(other.nonlinear_deps.iter().copied());
        } else {
            self.deps.clear();
            self.nonlinear_deps.clear();
            self.data_deps.clear();
            self.arith_deps.clear();
            self.shift = ShiftForm::None;
            self.int_cmp = None;
        }
    }

    fn merge_data(&mut self, other: &Self, is_arith: bool) {
        self.merge_control(other);
        if self.valid {
            self.data_deps.extend(other.data_deps.iter().copied());
            self.arith_deps.extend(other.arith_deps.iter().copied());
            if is_arith {
                self.arith_deps.extend(self.data_deps.iter().copied());
            }
            self.int_cmp = None;
        }
    }

    fn merge(&mut self, other: &Self) {
        self.merge_branch(other, None);
    }

    fn merge_branch(&mut self, other: &Self, cond: Option<IntCmp>) {
        let joined_shift = self.shift.join_branch(other.shift, cond);
        self.merge_data(other, false);
        if self.valid {
            self.shift = joined_shift;
        }
    }

    fn mark_nonlinear(&mut self) {
        if self.valid {
            self.nonlinear_deps.extend(self.deps.iter().copied());
            self.shift = ShiftForm::None;
        }
    }
}

pub(super) fn version_settled_process_loop(program: &mut Program, stats: &mut PassStats) -> bool {
    let process_id = program.entry_points.process;
    let Some(process) = program.functions.get(process_id.index()) else {
        return false;
    };
    if process.kind != FunctionKind::Process {
        return false;
    }

    let effects = crate::analyze_effects(program);
    let Some((loop_stmt_idx, reset_stmt_idx)) = find_process_sample_loop(process) else {
        return false;
    };

    let plan = match analyze_loop(program, process_id, &effects, loop_stmt_idx) {
        Some(plan) => plan,
        None => return false,
    };

    if !apply_plan(program, process_id, loop_stmt_idx, reset_stmt_idx, plan) {
        return false;
    }
    stats.algebraic_simplifications = stats.algebraic_simplifications.saturating_add(1);
    true
}

/// Locates the unique top-level counted sample loop in `onda_process` and its
/// immediately preceding zero reset (if the induction local is not read after).
fn find_process_sample_loop(process: &Function) -> Option<(usize, Option<usize>)> {
    let mut found = None;
    for (idx, stmt) in process.body.statements.iter().enumerate() {
        if let StatementKind::Loop { body } = &stmt.kind {
            if let Some(counted) = crate::loops::guarded_loop(body) {
                if found.is_some() {
                    return None;
                }
                // Require canonical `process_frame` sample loop.
                let has_process_frame = counted.body.iter().any(|s| {
                    matches!(
                        &s.kind,
                        StatementKind::Assign {
                            value: Rvalue::ProcessFrame { offset },
                            ..
                        } if *offset == Value::Local(counted.index)
                    )
                });
                if !has_process_frame {
                    continue;
                }
                let mut post_reads = HashSet::new();
                for post in &process.body.statements[idx + 1..] {
                    crate::collect_direct_local_references(post, &mut post_reads);
                    collect_nested_local_references(post, &mut post_reads);
                }
                let reset_idx = if !post_reads.contains(&counted.index) && idx > 0 {
                    match &process.body.statements[idx - 1].kind {
                        StatementKind::Assign {
                            destination:
                                Place {
                                    base: PlaceBase::Local(local),
                                    projections,
                                },
                            value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
                        } if projections.is_empty() && *local == counted.index => Some(idx - 1),
                        _ => None,
                    }
                } else {
                    None
                };
                found = Some((idx, reset_idx));
            }
        }
    }
    found
}

struct SettledPlan {
    index_local: LocalId,
    limit_value: Value,
    cond_local: LocalId,
    source: SourceSpan,
    candidates: Vec<StateVar>,
    candidate_types: HashMap<StateVar, (TypeId, ScalarType)>,
    first_write_stmt: HashMap<StateVar, usize>,
    guard_cone_stmts: Vec<bool>,
    hoist_stmts: Vec<bool>,
    /// All locals written inside the loop body (including via call ref args / aliases).
    body_written_locals: HashSet<LocalId>,
    /// All locals that must keep their original `LocalId` in the settled branch
    /// (loop-carried, escaped, pre-loop written, or post-loop referenced).
    unclonable_locals: HashSet<LocalId>,
}

fn analyze_loop(
    program: &Program,
    process_id: FunctionId,
    effects: &EffectAnalysis,
    loop_stmt_idx: usize,
) -> Option<SettledPlan> {
    let process = &program.functions[process_id.index()];
    let StatementKind::Loop { body: loop_body } = &process.body.statements[loop_stmt_idx].kind
    else {
        return None;
    };
    let source = process.body.statements[loop_stmt_idx].source;
    let counted = crate::loops::guarded_loop(loop_body)?;
    let body_stmts = counted.body;
    if body_stmts.is_empty() || count_total_statements(body_stmts) > MAX_VERSIONED_LOOP_STATEMENTS {
        return None;
    }

    // Reject non-local control flow (`Return`, or `Break`/`Continue` targeting the
    // outer sample loop). Disjoint bounded nested loops (e.g. inner filter-bank
    // `for` loops alongside outer parameter smoothers) are allowed: every state
    // and local written inside a nested loop is invalidated as a smoother candidate.
    if has_non_local_exit(body_stmts, false) {
        return None;
    }

    // Extract the `cond` local from the guarded loop header.
    let StatementKind::Assign {
        destination:
            Place {
                base: PlaceBase::Local(cond_local),
                projections,
            },
        ..
    } = &loop_body.statements.first()?.kind
    else {
        return None;
    };
    if !projections.is_empty() {
        return None;
    }

    // Collect locals referenced after the sample loop (e.g., promoted state writeback).
    let mut post_loop_locals = HashSet::new();
    for stmt in &process.body.statements[loop_stmt_idx + 1..] {
        collect_nested_local_references(stmt, &mut post_loop_locals);
    }

    // Track locals written and definitely assigned prior to entering the sample loop.
    let mut pre_loop_written_locals = HashSet::new();
    let mut pre_loop_definite_locals = HashSet::new();
    collect_pre_loop_local_init(
        program,
        &process.body.statements[..loop_stmt_idx],
        &mut pre_loop_written_locals,
        &mut pre_loop_definite_locals,
    );

    // Collect escaped/projected state slots & locals in the process function so
    // aliased or address-taken storage is never treated as a pure scalar StateVar.
    let mut escaped_states = HashSet::new();
    let mut escaped_locals = HashSet::new();
    collect_escaped_storage(&process.body, &mut escaped_states, &mut escaped_locals);

    // Determine all state slots and locals written/read in `body_stmts`, including
    // writes through reference call arguments, indirect slice/buffer stores, and
    // opaque state-writing calls.
    let mut written_states = HashSet::new();
    let mut written_locals = HashSet::new();
    let mut read_before_def_locals = HashSet::new();
    let mut definite_written_locals = HashSet::new();
    let mut opaque_writes_state = false;
    let mut has_indirect_writes = false;
    scan_loop_read_write(
        program,
        effects,
        body_stmts,
        &mut written_states,
        &mut written_locals,
        &mut read_before_def_locals,
        &mut definite_written_locals,
        &mut opaque_writes_state,
        &mut has_indirect_writes,
    );
    if opaque_writes_state {
        for idx in 0..program.state.len() {
            written_states.insert(StateId::new(idx as u32));
        }
    }
    if has_indirect_writes {
        written_states.extend(escaped_states.iter().copied());
        written_locals.extend(escaped_locals.iter().copied());
        read_before_def_locals.extend(escaped_locals.iter().copied());
    }

    let mut loop_carried_locals = HashSet::new();
    for &local in &written_locals {
        if local == counted.index || local == *cond_local {
            continue;
        }
        if read_before_def_locals.contains(&local) || post_loop_locals.contains(&local) {
            loop_carried_locals.insert(local);
        }
    }

    let mut candidate_set: HashSet<StateVar> = HashSet::new();
    let mut candidate_types: HashMap<StateVar, (TypeId, ScalarType)> = HashMap::new();

    if !opaque_writes_state {
        for &state in &written_states {
            if escaped_states.contains(&state) {
                continue;
            }
            let slot = program.state.get(state.index())?;
            if slot.persistence == crate::StatePersistence::ControlMirror {
                continue;
            }
            let ty = slot.ty;
            if let Some(Type::Scalar(scalar)) = program.types.get(ty.index()) {
                let var = StateVar::State(state);
                candidate_set.insert(var);
                candidate_types.insert(var, (ty, *scalar));
            }
        }
    }
    for &local in &loop_carried_locals {
        if escaped_locals.contains(&local) || !pre_loop_definite_locals.contains(&local) {
            continue;
        }
        let ty = process.locals.get(local.index())?.ty;
        if let Some(Type::Scalar(scalar)) = program.types.get(ty.index()) {
            let var = StateVar::Local(local);
            candidate_set.insert(var);
            candidate_types.insert(var, (ty, *scalar));
        }
    }
    if candidate_set.is_empty() {
        return None;
    }

    // Track forward dependencies through `body_stmts` under the cone-eligibility rules.
    let mut state_deps: HashMap<StateVar, DepInfo> = candidate_set
        .iter()
        .map(|&v| {
            let mut info = DepInfo::invariant();
            info.deps.insert(v);
            info.data_deps.insert(v);
            info.shift = ShiftForm::Identity(v);
            (v, info)
        })
        .collect();
    let mut local_deps: HashMap<LocalId, DepInfo> = HashMap::new();
    // Definitely-assigned pre-loop locals not written in `body_stmts` are loop-invariant.
    for index in 0..process.locals.len() {
        let local = LocalId::new(index as u32);
        if local == counted.index || local == *cond_local {
            local_deps.insert(local, DepInfo::invalid());
        } else if let Some(info) = state_deps.get(&StateVar::Local(local)) {
            local_deps.insert(local, info.clone());
        } else if !written_locals.contains(&local) && pre_loop_definite_locals.contains(&local) {
            local_deps.insert(local, DepInfo::invariant());
        } else {
            local_deps.insert(local, DepInfo::invalid());
        }
    }

    let mut invalid_vars: HashSet<StateVar> = HashSet::new();
    let mut first_write_stmt: HashMap<StateVar, usize> = HashMap::new();
    let mut last_write_stmt: HashMap<StateVar, usize> = HashMap::new();

    for (stmt_idx, stmt) in body_stmts.iter().enumerate() {
        let mut stmt_writes = HashSet::new();
        collect_stmt_state_var_writes(stmt, &candidate_set, &mut stmt_writes);
        for &v in &stmt_writes {
            first_write_stmt.entry(v).or_insert(stmt_idx);
            last_write_stmt.insert(v, stmt_idx);
        }
        eval_stmt_cone_deps(
            program,
            process,
            effects,
            stmt,
            &written_states,
            &escaped_locals,
            &candidate_set,
            &DepInfo::invariant(),
            &mut state_deps,
            &mut local_deps,
            &mut invalid_vars,
        );
    }

    for v in invalid_vars {
        candidate_set.remove(&v);
    }
    // Prune candidates whose final dep info is invalid or references non-candidates.
    prune_candidates(&mut candidate_set, &state_deps);
    if candidate_set.is_empty() {
        return None;
    }

    // Exclude coupled linear oscillators (SCC of size >= 2 with no nonlinear op)
    // and linear integer self-recurrences (counters / ring-buffer pointers).
    let mut to_remove = HashSet::new();
    let cand_list: Vec<StateVar> = {
        let mut list: Vec<_> = candidate_set.iter().copied().collect();
        list.sort_unstable();
        list
    };
    let cand_idx: HashMap<StateVar, usize> =
        cand_list.iter().enumerate().map(|(i, &v)| (v, i)).collect();
    let nc = cand_list.len();
    let mut reach = vec![vec![false; nc]; nc];
    for (i, &v) in cand_list.iter().enumerate() {
        let mut stack = vec![i];
        reach[i][i] = true;
        while let Some(u) = stack.pop() {
            if let Some(info) = state_deps.get(&cand_list[u]) {
                for &dep in &info.deps {
                    if let Some(&d_idx) = cand_idx.get(&dep) {
                        if !reach[i][d_idx] {
                            reach[i][d_idx] = true;
                            stack.push(d_idx);
                        }
                    }
                }
            }
        }
        // Integer self-recurrences whose own value never feeds a comparison, clamp,
        // or branch condition into their own update (e.g. `w = (w + 1) & mask`,
        // sawtooth phase `ph = (ph + inc) & mask`, or resettable sample counters
        // `if trig { t = 1 } else { t += 1 }`) cannot converge to a fixed point.
        if let Some(&(_, scalar)) = candidate_types.get(&v) {
            let info = &state_deps[&v];
            if matches!(scalar, ScalarType::I32 | ScalarType::I64) {
                if (info.deps.contains(&v) && !info.nonlinear_deps.contains(&v))
                    || info.shift == ShiftForm::Shifted(v)
                    || matches!(info.shift, ShiftForm::ShiftedInt(sv, d) if sv == v && d != 0)
                    || info.shift == ShiftForm::NoFixedPoint(v)
                {
                    to_remove.insert(v);
                }
            } else if matches!(scalar, ScalarType::F32 | ScalarType::F64) {
                // Single-variable floating-point wrapping phasors
                // (`phase = phase + inc; if phase > P { phase -= P }`) advance
                // by a loop-invariant shift across all wrap paths and never
                // converge to a fixed point while running. Excluding them
                // avoids dead versioning guards and spurious `atan2` checks.
                if info.shift == ShiftForm::Shifted(v) && info.nonlinear_deps.contains(&v) {
                    to_remove.insert(v);
                }
            }
        }
    }
    for i in 0..nc {
        let scc: Vec<usize> = (0..nc).filter(|&j| reach[i][j] && reach[j][i]).collect();
        if scc.len() >= 2 {
            let all_linear = scc
                .iter()
                .all(|&j| state_deps[&cand_list[j]].nonlinear_deps.is_empty());
            // Exclude coupled oscillators (both linear `(oscS, oscC)` and
            // nonlinear bouncing/triangle LFOs `(lfo, dir)` where `dir` feeds
            // `lfo` arithmetically and `lfo`'s bounds flip `dir`), while
            // preserving piecewise-constant mode/crossfade delay controllers
            // whose cross-variable coupling is solely through conditions/copies.
            let has_cross_arith = scc.iter().any(|&u| {
                let arith = &state_deps[&cand_list[u]].arith_deps;
                scc.iter().any(|&v| v != u && arith.contains(&cand_list[v]))
            });
            if all_linear || has_cross_arith {
                to_remove.insert(cand_list[i]);
            }
        }
    }
    if !to_remove.is_empty() {
        for v in to_remove {
            candidate_set.remove(&v);
        }
        prune_candidates(&mut candidate_set, &state_deps);
        if candidate_set.is_empty() {
            return None;
        }
    }

    // Compute exact backwards slice (`cone_stmts`) for `candidate_set`, and verify
    // no non-cone statement reads any `v` between its first and last writes (which
    // would observe a transient mid-iteration value rather than the fixed point).
    let cone_stmts = loop {
        let cone = compute_cone_slice(
            program,
            effects,
            body_stmts,
            &candidate_set,
            &loop_carried_locals,
            &escaped_locals,
        );
        let mut bad = HashSet::new();
        // Track locals transitively consumed by non-cone statements so cone
        // statements whose results escape the cone still have their pre-write
        // and mid-write state reads checked.
        let mut non_cone_used_locals: HashSet<LocalId> = HashSet::new();
        for (idx, stmt) in body_stmts.iter().enumerate() {
            if !cone[idx] {
                collect_stmt_all_local_reads(stmt, &mut non_cone_used_locals);
            }
        }
        for (idx, stmt) in body_stmts.iter().enumerate().rev() {
            if !cone[idx] {
                continue;
            }
            let mut local_writes = HashSet::new();
            collect_non_candidate_local_writes(
                program,
                effects,
                stmt,
                &candidate_set,
                &escaped_locals,
                &mut local_writes,
            );
            if local_writes
                .iter()
                .any(|l| non_cone_used_locals.contains(l))
            {
                collect_stmt_all_local_reads(stmt, &mut non_cone_used_locals);
            }
        }
        let mut cone_definite_locals: HashSet<LocalId> = pre_loop_definite_locals
            .iter()
            .copied()
            .filter(|&l| {
                l != counted.index
                    && l != *cond_local
                    && (candidate_set.contains(&StateVar::Local(l)) || !written_locals.contains(&l))
            })
            .collect();
        for (idx, stmt) in body_stmts.iter().enumerate() {
            if cone[idx] {
                // Any statement in the cone must not perform non-cone side effects
                // or read loop-varying / uninitialized / impure rvalues.
                if !stmt_is_pure_cone_only(
                    program,
                    process,
                    stmt,
                    &candidate_set,
                    &written_states,
                    &loop_carried_locals,
                    &mut cone_definite_locals,
                ) {
                    let mut ws = HashSet::new();
                    collect_stmt_state_var_writes(stmt, &candidate_set, &mut ws);
                    if ws.is_empty() {
                        return None;
                    }
                    bad.extend(ws);
                }
                let mut local_writes = HashSet::new();
                collect_non_candidate_local_writes(
                    program,
                    effects,
                    stmt,
                    &candidate_set,
                    &escaped_locals,
                    &mut local_writes,
                );
                if !local_writes
                    .iter()
                    .any(|l| non_cone_used_locals.contains(l))
                {
                    continue;
                }
            }
            let mut reads = HashSet::new();
            collect_stmt_state_var_reads(effects, stmt, &candidate_set, &mut reads);
            for v in reads {
                let first_w = first_write_stmt[&v];
                let last_w = last_write_stmt[&v];
                if idx >= first_w && idx <= last_w {
                    bad.insert(v);
                }
            }
        }
        if bad.is_empty() {
            break cone;
        }
        for v in bad {
            candidate_set.remove(&v);
        }
        prune_candidates(&mut candidate_set, &state_deps);
        if candidate_set.is_empty() {
            return None;
        }
    };

    let mut candidates: Vec<StateVar> = candidate_set.iter().copied().collect();
    candidates.sort_unstable();

    // Determine which statements become loop-invariant (hoistable) once every
    // `v` in `candidate_set` is held constant at its fixed point.
    let (hoist_stmts, saved_stats) = compute_hoistable_statements(
        program,
        process,
        effects,
        body_stmts,
        &candidate_set,
        &written_states,
        &written_locals,
        &pre_loop_definite_locals,
        &escaped_locals,
        &loop_carried_locals,
        counted.index,
        *cond_local,
    );

    // Profitability gate: require either at least one hoisted expensive math/branch/call,
    // a meaningful float smoother bank (>= 2 float states and >= 8 saved ops), or full loop
    // statelessness (unlocking Binaryen `f32x4` SIMD + LLVM pointwise vectorization).
    let remaining_state_writes = body_stmts.iter().enumerate().any(|(idx, stmt)| {
        !hoist_stmts[idx] && stmt_writes_non_candidate_state(stmt, &candidate_set)
    });
    let becomes_stateless = !remaining_state_writes && saved_stats.hoisted_ops > 0;
    let float_candidates = candidates
        .iter()
        .filter(|v| matches!(candidate_types[v].1, ScalarType::F32 | ScalarType::F64))
        .count();
    let profitable = saved_stats.hoisted_expensive >= 1
        || (float_candidates >= 2 && saved_stats.total_saved_ops >= 8)
        || becomes_stateless;
    if !profitable {
        return None;
    }

    let mut unclonable_locals = loop_carried_locals;
    unclonable_locals.extend(escaped_locals);
    unclonable_locals.extend(pre_loop_written_locals);
    unclonable_locals.extend(post_loop_locals);

    Some(SettledPlan {
        index_local: counted.index,
        limit_value: counted.limit,
        cond_local: *cond_local,
        source,
        candidates,
        candidate_types,
        first_write_stmt,
        guard_cone_stmts: cone_stmts,
        hoist_stmts,
        body_written_locals: written_locals,
        unclonable_locals,
    })
}

#[derive(Default)]
struct SavedStats {
    hoisted_expensive: usize,
    hoisted_ops: usize,
    total_saved_ops: usize,
}

#[allow(clippy::too_many_arguments)]
fn compute_hoistable_statements(
    program: &Program,
    process: &Function,
    effects: &EffectAnalysis,
    body_stmts: &[Statement],
    candidates: &HashSet<StateVar>,
    written_states: &HashSet<StateId>,
    written_locals: &HashSet<LocalId>,
    pre_loop_definite_locals: &HashSet<LocalId>,
    escaped_locals: &HashSet<LocalId>,
    loop_carried_locals: &HashSet<LocalId>,
    index_local: LocalId,
    cond_local: LocalId,
) -> (Vec<bool>, SavedStats) {
    let invariant_states: HashSet<StateId> = (0..program.state.len())
        .map(|i| StateId::new(i as u32))
        .filter(|s| !written_states.contains(s) || candidates.contains(&StateVar::State(*s)))
        .collect();

    let base_inv_locals: HashSet<LocalId> = (0..process.locals.len())
        .map(|i| LocalId::new(i as u32))
        .filter(|&l| {
            l != index_local
                && l != cond_local
                && pre_loop_definite_locals.contains(&l)
                && (!written_locals.contains(&l) || candidates.contains(&StateVar::Local(l)))
        })
        .collect();

    // Fixed-point: a local written by ANY non-hoistable statement, written by
    // more than one top-level statement in `body_stmts` (where hoisting both
    // writes before the loop would clobber intervening non-hoistable reads), or
    // escaped / loop-carried cannot be hoisted out of the loop.
    let mut unhoistable_locals: HashSet<LocalId> = loop_carried_locals
        .iter()
        .copied()
        .filter(|l| !candidates.contains(&StateVar::Local(*l)))
        .collect();
    unhoistable_locals.extend(escaped_locals.iter().copied());
    unhoistable_locals.insert(index_local);
    unhoistable_locals.insert(cond_local);
    let mut top_level_write_counts: HashMap<LocalId, usize> = HashMap::new();
    for stmt in body_stmts {
        let mut writes = HashSet::new();
        collect_non_candidate_local_writes(
            program,
            effects,
            stmt,
            candidates,
            escaped_locals,
            &mut writes,
        );
        for l in writes {
            let count = top_level_write_counts.entry(l).or_insert(0);
            *count += 1;
            if *count > 1 {
                unhoistable_locals.insert(l);
            }
        }
    }

    let mut hoist = vec![false; body_stmts.len()];
    loop {
        let mut inv_locals = base_inv_locals.clone();
        let mut next_hoist = vec![false; body_stmts.len()];
        let mut added_unhoistable = false;

        for (idx, stmt) in body_stmts.iter().enumerate() {
            if stmt_is_hoistable_after_settling(
                program,
                process,
                effects,
                stmt,
                candidates,
                &invariant_states,
                &inv_locals,
                &unhoistable_locals,
                escaped_locals,
            ) {
                next_hoist[idx] = true;
                let mut writes = HashSet::new();
                collect_non_candidate_local_writes(
                    program,
                    effects,
                    stmt,
                    candidates,
                    escaped_locals,
                    &mut writes,
                );
                inv_locals.extend(writes);
            } else {
                let mut writes = HashSet::new();
                collect_non_candidate_local_writes(
                    program,
                    effects,
                    stmt,
                    candidates,
                    escaped_locals,
                    &mut writes,
                );
                for l in writes {
                    if unhoistable_locals.insert(l) {
                        added_unhoistable = true;
                    }
                }
            }
        }
        hoist = next_hoist;
        if !added_unhoistable {
            break;
        }
    }

    // Measure savings from statements hoisted out or dropped as settled state updates.
    let mut stats = SavedStats::default();
    let mut used_in_remaining = HashSet::new();
    for (idx, stmt) in body_stmts.iter().enumerate() {
        if !hoist[idx] {
            collect_nested_local_references(stmt, &mut used_in_remaining);
        }
    }
    for (idx, stmt) in body_stmts.iter().enumerate() {
        if !hoist[idx] {
            continue;
        }
        let (exp, ops) = count_stmt_cost(stmt);
        stats.hoisted_expensive += exp;
        stats.total_saved_ops += ops;
        if stmt_defines_any_local(stmt, &used_in_remaining) || exp > 0 {
            stats.hoisted_ops += ops;
        }
    }

    (hoist, stats)
}

#[allow(clippy::too_many_arguments)]
fn stmt_is_hoistable_after_settling(
    program: &Program,
    process: &Function,
    effects: &EffectAnalysis,
    stmt: &Statement,
    candidates: &HashSet<StateVar>,
    invariant_states: &HashSet<StateId>,
    inv_locals: &HashSet<LocalId>,
    unhoistable_locals: &HashSet<LocalId>,
    escaped_locals: &HashSet<LocalId>,
) -> bool {
    match &stmt.kind {
        StatementKind::Assign { destination, value } => {
            if !destination.projections.is_empty() {
                return false;
            }
            match destination.base {
                PlaceBase::State(s) => {
                    candidates.contains(&StateVar::State(s))
                        && rvalue_is_hoistable(
                            program,
                            process,
                            value,
                            invariant_states,
                            inv_locals,
                        )
                }
                PlaceBase::Local(l) => {
                    if candidates.contains(&StateVar::Local(l)) {
                        rvalue_is_hoistable(program, process, value, invariant_states, inv_locals)
                    } else {
                        !unhoistable_locals.contains(&l)
                            && rvalue_is_hoistable(
                                program,
                                process,
                                value,
                                invariant_states,
                                inv_locals,
                            )
                    }
                }
                _ => false,
            }
        }
        StatementKind::Call {
            results,
            function: callee,
            args,
        } => {
            let fn_effects = effects.function(*callee);
            if !fn_effects.is_memory_free() || fn_effects.may_fail || fn_effects.may_not_return {
                return false;
            }
            if results.iter().any(|l| unhoistable_locals.contains(l)) {
                return false;
            }
            args.iter().all(|arg| match arg {
                CallArgument::Value(v) => value_is_invariant(*v, inv_locals),
                _ => false,
            })
        }
        StatementKind::If {
            condition,
            then_block,
            else_block,
            ..
        } => {
            if !value_is_invariant(*condition, inv_locals) {
                return false;
            }
            // Allow pure nested ifs whose statements depend only on `inv_locals`
            // (or earlier hoisted locals inside the same branch).
            block_is_hoistable_after_settling(
                program,
                process,
                effects,
                then_block,
                candidates,
                invariant_states,
                inv_locals,
                unhoistable_locals,
                escaped_locals,
            ) && block_is_hoistable_after_settling(
                program,
                process,
                effects,
                else_block,
                candidates,
                invariant_states,
                inv_locals,
                unhoistable_locals,
                escaped_locals,
            )
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn block_is_hoistable_after_settling(
    program: &Program,
    process: &Function,
    effects: &EffectAnalysis,
    block: &Block,
    candidates: &HashSet<StateVar>,
    invariant_states: &HashSet<StateId>,
    outer_inv_locals: &HashSet<LocalId>,
    unhoistable_locals: &HashSet<LocalId>,
    escaped_locals: &HashSet<LocalId>,
) -> bool {
    let mut local_inv = outer_inv_locals.clone();
    for stmt in &block.statements {
        if !stmt_is_hoistable_after_settling(
            program,
            process,
            effects,
            stmt,
            candidates,
            invariant_states,
            &local_inv,
            unhoistable_locals,
            escaped_locals,
        ) {
            return false;
        }
        let mut writes = HashSet::new();
        collect_non_candidate_local_writes(
            program,
            effects,
            stmt,
            candidates,
            escaped_locals,
            &mut writes,
        );
        local_inv.extend(writes);
    }
    true
}

fn rvalue_is_hoistable(
    program: &Program,
    process: &Function,
    rvalue: &Rvalue,
    invariant_states: &HashSet<StateId>,
    inv_locals: &HashSet<LocalId>,
) -> bool {
    match rvalue {
        Rvalue::Use(v) => value_is_invariant(*v, inv_locals),
        Rvalue::Load(place) => {
            if !place.projections.is_empty() {
                return false;
            }
            match place.base {
                PlaceBase::Local(l) => inv_locals.contains(&l),
                PlaceBase::State(s) => invariant_states.contains(&s),
                PlaceBase::Param(_) | PlaceBase::Parameter(_) => true,
                PlaceBase::EventParam(_) => false,
            }
        }
        Rvalue::Unary { operand, .. } => value_is_invariant(*operand, inv_locals),
        Rvalue::Binary { op, lhs, rhs } => {
            if !value_is_invariant(*lhs, inv_locals) || !value_is_invariant(*rhs, inv_locals) {
                return false;
            }
            // Never hoist integer div/rem unless divisor is a nonzero constant.
            if matches!(op, BinaryOp::Divide | BinaryOp::Remainder) {
                let is_int = matches!(
                    value_scalar_type(program, process, *lhs),
                    Some(ScalarType::I32 | ScalarType::I64)
                );
                if is_int {
                    return matches!(
                        rhs,
                        Value::Constant(ScalarValue::I32(v)) if *v != 0
                    ) || matches!(
                        rhs,
                        Value::Constant(ScalarValue::I64(v)) if *v != 0
                    );
                }
            }
            true
        }
        Rvalue::Compare { lhs, rhs, .. } => {
            value_is_invariant(*lhs, inv_locals) && value_is_invariant(*rhs, inv_locals)
        }
        Rvalue::Cast { value, .. } => value_is_invariant(*value, inv_locals),
        Rvalue::Intrinsic { args, .. } => args.iter().all(|a| value_is_invariant(*a, inv_locals)),
        _ => false,
    }
}

fn value_is_invariant(value: Value, inv_locals: &HashSet<LocalId>) -> bool {
    match value {
        Value::Constant(_) => true,
        Value::Local(l) => inv_locals.contains(&l),
    }
}

fn apply_plan(
    program: &mut Program,
    process_id: FunctionId,
    loop_stmt_idx: usize,
    reset_stmt_idx: Option<usize>,
    plan: SettledPlan,
) -> bool {
    let process_locals_len = program.functions[process_id.index()].locals.len();
    let original_loop =
        program.functions[process_id.index()].body.statements[loop_stmt_idx].clone();
    let StatementKind::Loop { body: orig_body } = &original_loop.kind else {
        return false;
    };
    let Some(counted) = crate::loops::guarded_loop(orig_body) else {
        return false;
    };
    let orig_body_stmts = counted.body.to_vec();

    // Count all assignments recursively inside `guard_cone_stmts` (including
    // nested `If` branches). Each assignment allocates at most 1 cloned temp
    // local, and each float candidate allocates up to 5 locals (`cur_v`,
    // `next_v`, plus 3 locals in `emit_guard_same_zero_sign`).
    let guard_cone_assigns: usize = orig_body_stmts
        .iter()
        .enumerate()
        .filter(|(idx, _)| plan.guard_cone_stmts[*idx])
        .map(|(_, stmt)| count_guard_cone_assigns(stmt))
        .sum();
    let max_new_locals = plan
        .candidates
        .len()
        .saturating_mul(5)
        .saturating_add(guard_cone_assigns)
        .saturating_add(plan.body_written_locals.len())
        .saturating_add(8);
    if process_locals_len.saturating_add(max_new_locals) > crate::MAX_FUNCTION_LOCAL_COUNT {
        return false;
    }

    let bool_ty = ensure_scalar_type(&mut program.types, ScalarType::Bool);
    let i32_ty = ensure_scalar_type(&mut program.types, ScalarType::I32);
    let process = &mut program.functions[process_id.index()];
    let source = plan.source;

    // 1. Allocate guard locals: `cur_v`, `next_v` per candidate, plus `%settled`.
    let mut cur_locals: HashMap<StateVar, LocalId> = HashMap::new();
    let mut next_locals: HashMap<StateVar, LocalId> = HashMap::new();
    for &v in &plan.candidates {
        let (ty, _) = plan.candidate_types[&v];
        let cur_id = alloc_local(process, ty, None);
        let next_id = alloc_local(process, ty, None);
        cur_locals.insert(v, cur_id);
        next_locals.insert(v, next_id);
    }
    let settled_local = alloc_local(process, bool_ty, None);

    // 2. Emit guard prelude: load `cur_v`, initialize `next_v = cur_v`,
    //    and execute cloned transition cone targeting `next_v`.
    let mut guard_stmts = Vec::new();
    for &v in &plan.candidates {
        let cur_id = cur_locals[&v];
        let next_id = next_locals[&v];
        let load_rvalue = match v {
            StateVar::State(s) => Rvalue::Load(Place {
                base: PlaceBase::State(s),
                projections: Vec::new(),
            }),
            StateVar::Local(l) => Rvalue::Use(Value::Local(l)),
        };
        guard_stmts.push(Statement {
            source,
            kind: StatementKind::Assign {
                destination: Place::local(cur_id),
                value: load_rvalue,
            },
        });
        guard_stmts.push(Statement {
            source,
            kind: StatementKind::Assign {
                destination: Place::local(next_id),
                value: Rvalue::Use(Value::Local(cur_id)),
            },
        });
    }

    // Clone transition cone statements into guard with fresh locals.
    let mut guard_temp_map: HashMap<LocalId, LocalId> = HashMap::new();
    let candidate_set: HashSet<StateVar> = plan.candidates.iter().copied().collect();
    for (idx, stmt) in orig_body_stmts.iter().enumerate() {
        if !plan.guard_cone_stmts[idx] {
            continue;
        }
        emit_guard_cone_stmt(
            process,
            stmt,
            &candidate_set,
            &next_locals,
            &mut guard_temp_map,
            &mut guard_stmts,
        );
    }

    // 3. Build `%settled`: for each candidate `v`, check `%next_v == %cur_v` and,
    //    for float candidates, enforce exact signed-zero preservation via
    //    `atan2(±0.0, -1.0)` so `cur_v` and `next_v` are bit-identical (preventing
    //    `+0.0 <-> -0.0` flips, multi-state swaps, or read-before-write sign mismatches).
    guard_stmts.push(Statement {
        source,
        kind: StatementKind::Assign {
            destination: Place::local(settled_local),
            value: Rvalue::Use(Value::Constant(ScalarValue::Bool(true))),
        },
    });
    for &v in &plan.candidates {
        let cur_id = cur_locals[&v];
        let next_id = next_locals[&v];
        emit_guard_and(
            &mut guard_stmts,
            source,
            settled_local,
            Rvalue::Compare {
                op: CompareOp::Equal,
                lhs: Value::Local(next_id),
                rhs: Value::Local(cur_id),
            },
        );
        let (val_ty, scalar) = plan.candidate_types[&v];
        if matches!(scalar, ScalarType::F32 | ScalarType::F64) {
            emit_guard_same_zero_sign(
                process,
                bool_ty,
                val_ty,
                scalar,
                source,
                cur_id,
                next_id,
                settled_local,
                &mut guard_stmts,
            );
        }
    }

    // 4. Build `then_block` (settled path):
    //    - Clone all non-loop-carried locals to fresh IDs so `process_frame`,
    //      loop induction, and ranges stay completely disjoint from `else_block`.
    let mut then_local_map: HashMap<LocalId, LocalId> = HashMap::new();
    let settled_idx = if reset_stmt_idx.is_some() {
        let fresh = alloc_local(process, i32_ty, None);
        then_local_map.insert(plan.index_local, fresh);
        fresh
    } else {
        plan.index_local
    };
    let settled_cond = if plan.unclonable_locals.contains(&plan.cond_local) {
        plan.cond_local
    } else {
        let fresh = alloc_local(process, bool_ty, None);
        then_local_map.insert(plan.cond_local, fresh);
        fresh
    };

    let mut sorted_written: Vec<LocalId> = plan.body_written_locals.iter().copied().collect();
    sorted_written.sort_unstable();
    for local in sorted_written {
        if local == plan.index_local
            || local == plan.cond_local
            || plan.unclonable_locals.contains(&local)
        {
            continue;
        }
        let orig = &process.locals[local.index()];
        let ty = orig.ty;
        let range = orig.integer_range;
        let fresh = alloc_local(process, ty, range);
        then_local_map.insert(local, fresh);
    }

    let mut then_hoisted = Vec::new();
    let mut then_loop_body_stmts = Vec::new();
    for (idx, stmt) in orig_body_stmts.iter().enumerate() {
        let Some(rewritten) = rewrite_settled_stmt(
            stmt,
            idx,
            &candidate_set,
            &plan.first_write_stmt,
            &cur_locals,
            &next_locals,
            &then_local_map,
        ) else {
            continue;
        };
        if plan.hoist_stmts[idx] {
            then_hoisted.push(rewritten);
        } else {
            then_loop_body_stmts.push(rewritten);
        }
    }

    // Append `settled_idx = add settled_idx, 1` to the settled loop body.
    then_loop_body_stmts.push(Statement {
        source,
        kind: StatementKind::Assign {
            destination: Place::local(settled_idx),
            value: Rvalue::Binary {
                op: BinaryOp::Add,
                lhs: Value::Local(settled_idx),
                rhs: Value::Constant(ScalarValue::I32(1)),
            },
        },
    });

    let settled_loop = Statement {
        source,
        kind: StatementKind::Loop {
            body: Block {
                statements: vec![
                    Statement {
                        source,
                        kind: StatementKind::Assign {
                            destination: Place::local(settled_cond),
                            value: Rvalue::Compare {
                                op: CompareOp::Less,
                                lhs: Value::Local(settled_idx),
                                rhs: plan.limit_value,
                            },
                        },
                    },
                    Statement {
                        source,
                        kind: StatementKind::If {
                            condition: Value::Local(settled_cond),
                            then_block: Block {
                                statements: then_loop_body_stmts,
                            },
                            else_block: Block {
                                statements: vec![Statement {
                                    source,
                                    kind: StatementKind::Break,
                                }],
                            },
                            settled_fallback: false,
                        },
                    },
                ],
            },
        },
    };

    let mut then_stmts = Vec::new();
    then_stmts.extend(then_hoisted);
    if reset_stmt_idx.is_some() {
        then_stmts.push(Statement {
            source,
            kind: StatementKind::Assign {
                destination: Place::local(settled_idx),
                value: Rvalue::Use(Value::Constant(ScalarValue::I32(0))),
            },
        });
    }

    then_stmts.push(settled_loop);

    let mut else_stmts = Vec::new();
    if let Some(reset_idx) = reset_stmt_idx {
        else_stmts.push(process.body.statements[reset_idx].clone());
    }
    else_stmts.push(original_loop);

    let versioned_if = Statement {
        source,
        kind: StatementKind::If {
            condition: Value::Local(settled_local),
            then_block: Block {
                statements: then_stmts,
            },
            else_block: Block {
                statements: else_stmts,
            },
            settled_fallback: true,
        },
    };

    let replace_start = reset_stmt_idx.unwrap_or(loop_stmt_idx);
    let mut replacement = guard_stmts;
    replacement.push(versioned_if);
    process
        .body
        .statements
        .splice(replace_start..=loop_stmt_idx, replacement);
    debug_assert!(
        process.locals.len() <= crate::MAX_FUNCTION_LOCAL_COUNT,
        "settled_loop exceeded MAX_FUNCTION_LOCAL_COUNT: {} > {}",
        process.locals.len(),
        crate::MAX_FUNCTION_LOCAL_COUNT
    );
    true
}

fn count_guard_cone_assigns(stmt: &Statement) -> usize {
    match &stmt.kind {
        StatementKind::Assign { destination, .. } if destination.projections.is_empty() => 1,
        StatementKind::If {
            then_block,
            else_block,
            ..
        } => then_block
            .statements
            .iter()
            .chain(else_block.statements.iter())
            .map(count_guard_cone_assigns)
            .sum(),
        _ => 0,
    }
}

fn emit_guard_cone_stmt(
    process: &mut Function,
    stmt: &Statement,
    candidates: &HashSet<StateVar>,
    next_locals: &HashMap<StateVar, LocalId>,
    temp_map: &mut HashMap<LocalId, LocalId>,
    out: &mut Vec<Statement>,
) {
    let source = stmt.source;
    match &stmt.kind {
        StatementKind::Assign { destination, value } if destination.projections.is_empty() => {
            let mapped_val = remap_guard_rvalue(value, candidates, next_locals, temp_map);
            let dst_local = match destination.base {
                PlaceBase::State(s) if candidates.contains(&StateVar::State(s)) => {
                    next_locals[&StateVar::State(s)]
                }
                PlaceBase::Local(l) if candidates.contains(&StateVar::Local(l)) => {
                    next_locals[&StateVar::Local(l)]
                }
                PlaceBase::Local(l) => *temp_map.entry(l).or_insert_with(|| {
                    let ty = process.locals[l.index()].ty;
                    let range = process.locals[l.index()].integer_range;
                    alloc_local(process, ty, range)
                }),
                _ => return,
            };
            out.push(Statement {
                source,
                kind: StatementKind::Assign {
                    destination: Place::local(dst_local),
                    value: mapped_val,
                },
            });
        }
        StatementKind::If {
            condition,
            then_block,
            else_block,
            ..
        } => {
            let mapped_cond = remap_guard_value(*condition, candidates, next_locals, temp_map);
            let mut then_out = Vec::new();
            for s in &then_block.statements {
                emit_guard_cone_stmt(process, s, candidates, next_locals, temp_map, &mut then_out);
            }
            let mut else_out = Vec::new();
            for s in &else_block.statements {
                emit_guard_cone_stmt(process, s, candidates, next_locals, temp_map, &mut else_out);
            }
            out.push(Statement {
                source,
                kind: StatementKind::If {
                    condition: mapped_cond,
                    then_block: Block {
                        statements: then_out,
                    },
                    else_block: Block {
                        statements: else_out,
                    },
                    settled_fallback: false,
                },
            });
        }
        _ => {}
    }
}

fn emit_guard_and(
    out: &mut Vec<Statement>,
    source: SourceSpan,
    flag: LocalId,
    cond_rvalue: Rvalue,
) {
    out.push(Statement {
        source,
        kind: StatementKind::If {
            condition: Value::Local(flag),
            then_block: Block {
                statements: vec![Statement {
                    source,
                    kind: StatementKind::Assign {
                        destination: Place::local(flag),
                        value: cond_rvalue,
                    },
                }],
            },
            else_block: Block::default(),
            settled_fallback: false,
        },
    });
}

fn remap_guard_value(
    value: Value,
    candidates: &HashSet<StateVar>,
    next_locals: &HashMap<StateVar, LocalId>,
    temp_map: &HashMap<LocalId, LocalId>,
) -> Value {
    match value {
        Value::Constant(c) => Value::Constant(c),
        Value::Local(l) => {
            if candidates.contains(&StateVar::Local(l)) {
                Value::Local(next_locals[&StateVar::Local(l)])
            } else if let Some(&mapped) = temp_map.get(&l) {
                Value::Local(mapped)
            } else {
                Value::Local(l)
            }
        }
    }
}

fn remap_guard_rvalue(
    rvalue: &Rvalue,
    candidates: &HashSet<StateVar>,
    next_locals: &HashMap<StateVar, LocalId>,
    temp_map: &HashMap<LocalId, LocalId>,
) -> Rvalue {
    let mv = |v| remap_guard_value(v, candidates, next_locals, temp_map);
    match rvalue {
        Rvalue::Use(v) => Rvalue::Use(mv(*v)),
        Rvalue::Load(place) if place.projections.is_empty() => match place.base {
            PlaceBase::State(s) if candidates.contains(&StateVar::State(s)) => {
                Rvalue::Use(Value::Local(next_locals[&StateVar::State(s)]))
            }
            PlaceBase::Local(l) if candidates.contains(&StateVar::Local(l)) => {
                Rvalue::Use(Value::Local(next_locals[&StateVar::Local(l)]))
            }
            PlaceBase::Local(l) => {
                if let Some(&mapped) = temp_map.get(&l) {
                    Rvalue::Use(Value::Local(mapped))
                } else {
                    Rvalue::Load(place.clone())
                }
            }
            _ => Rvalue::Load(place.clone()),
        },
        Rvalue::Unary { op, operand } => Rvalue::Unary {
            op: *op,
            operand: mv(*operand),
        },
        Rvalue::Binary { op, lhs, rhs } => Rvalue::Binary {
            op: *op,
            lhs: mv(*lhs),
            rhs: mv(*rhs),
        },
        Rvalue::Compare { op, lhs, rhs } => Rvalue::Compare {
            op: *op,
            lhs: mv(*lhs),
            rhs: mv(*rhs),
        },
        Rvalue::Cast {
            value,
            to,
            exact_int,
        } => Rvalue::Cast {
            value: mv(*value),
            to: *to,
            exact_int: *exact_int,
        },
        Rvalue::Intrinsic { intrinsic, args } => Rvalue::Intrinsic {
            intrinsic: *intrinsic,
            args: args.iter().copied().map(mv).collect(),
        },
        other => other.clone(),
    }
}

/// Rewrites one statement for the settled `then` branch:
/// - Drops assignments to `v ∈ candidates`,
/// - Replaces reads of `v ∈ candidates` with `%cur_v` (if before `first_write_stmt[v]`)
///   or `%next_v` (if after), and
/// - Remaps iteration-local temporaries via `local_map`.
fn rewrite_settled_stmt(
    stmt: &Statement,
    top_idx: usize,
    candidates: &HashSet<StateVar>,
    first_write_stmt: &HashMap<StateVar, usize>,
    cur_locals: &HashMap<StateVar, LocalId>,
    next_locals: &HashMap<StateVar, LocalId>,
    local_map: &HashMap<LocalId, LocalId>,
) -> Option<Statement> {
    let source = stmt.source;
    let settled_var_local = |v: StateVar| -> LocalId {
        if top_idx < first_write_stmt[&v] {
            cur_locals[&v]
        } else {
            next_locals[&v]
        }
    };
    let map_val = |v: Value| -> Value {
        match v {
            Value::Constant(c) => Value::Constant(c),
            Value::Local(l) => {
                if candidates.contains(&StateVar::Local(l)) {
                    Value::Local(settled_var_local(StateVar::Local(l)))
                } else {
                    Value::Local(local_map.get(&l).copied().unwrap_or(l))
                }
            }
        }
    };
    let map_place = |place: &Place| -> Place {
        let base = match place.base {
            PlaceBase::Local(l) => PlaceBase::Local(local_map.get(&l).copied().unwrap_or(l)),
            other => other,
        };
        let projections = place
            .projections
            .iter()
            .map(|p| match p {
                crate::Projection::Index { index, bounds } => crate::Projection::Index {
                    index: map_val(*index),
                    bounds: *bounds,
                },
                crate::Projection::Field(f) => crate::Projection::Field(*f),
            })
            .collect();
        Place { base, projections }
    };

    match &stmt.kind {
        StatementKind::Assign { destination, value } => {
            if destination.projections.is_empty() {
                match destination.base {
                    PlaceBase::State(s) if candidates.contains(&StateVar::State(s)) => {
                        return None;
                    }
                    PlaceBase::Local(l) if candidates.contains(&StateVar::Local(l)) => {
                        return None;
                    }
                    _ => {}
                }
            }
            let new_value = match value {
                Rvalue::Load(place) if place.projections.is_empty() => match place.base {
                    PlaceBase::State(s) if candidates.contains(&StateVar::State(s)) => {
                        Rvalue::Use(Value::Local(settled_var_local(StateVar::State(s))))
                    }
                    PlaceBase::Local(l) if candidates.contains(&StateVar::Local(l)) => {
                        Rvalue::Use(Value::Local(settled_var_local(StateVar::Local(l))))
                    }
                    _ => Rvalue::Load(map_place(place)),
                },
                other => remap_settled_rvalue(other, &map_val, &map_place),
            };
            Some(Statement {
                source,
                kind: StatementKind::Assign {
                    destination: map_place(destination),
                    value: new_value,
                },
            })
        }
        StatementKind::If {
            condition,
            then_block,
            else_block,
            settled_fallback,
        } => {
            let then_stmts: Vec<Statement> = then_block
                .statements
                .iter()
                .filter_map(|s| {
                    rewrite_settled_stmt(
                        s,
                        top_idx,
                        candidates,
                        first_write_stmt,
                        cur_locals,
                        next_locals,
                        local_map,
                    )
                })
                .collect();
            let else_stmts: Vec<Statement> = else_block
                .statements
                .iter()
                .filter_map(|s| {
                    rewrite_settled_stmt(
                        s,
                        top_idx,
                        candidates,
                        first_write_stmt,
                        cur_locals,
                        next_locals,
                        local_map,
                    )
                })
                .collect();
            if then_stmts.is_empty() && else_stmts.is_empty() {
                return None;
            }
            Some(Statement {
                source,
                kind: StatementKind::If {
                    condition: map_val(*condition),
                    then_block: Block {
                        statements: then_stmts,
                    },
                    else_block: Block {
                        statements: else_stmts,
                    },
                    settled_fallback: *settled_fallback,
                },
            })
        }
        StatementKind::Loop { body } => {
            let loop_stmts: Vec<Statement> = body
                .statements
                .iter()
                .filter_map(|s| {
                    rewrite_settled_stmt(
                        s,
                        top_idx,
                        candidates,
                        first_write_stmt,
                        cur_locals,
                        next_locals,
                        local_map,
                    )
                })
                .collect();
            Some(Statement {
                source,
                kind: StatementKind::Loop {
                    body: Block {
                        statements: loop_stmts,
                    },
                },
            })
        }
        other => {
            let mut cloned = Statement {
                source,
                kind: other.clone(),
            };
            remap_generic_stmt_locals(&mut cloned, &map_val, &map_place, local_map);
            Some(cloned)
        }
    }
}

fn remap_settled_rvalue(
    rvalue: &Rvalue,
    map_val: &impl Fn(Value) -> Value,
    map_place: &impl Fn(&Place) -> Place,
) -> Rvalue {
    match rvalue {
        Rvalue::Use(v) => Rvalue::Use(map_val(*v)),
        Rvalue::Load(place) => Rvalue::Load(map_place(place)),
        Rvalue::InitAll => Rvalue::InitAll,
        Rvalue::Unary { op, operand } => Rvalue::Unary {
            op: *op,
            operand: map_val(*operand),
        },
        Rvalue::Binary { op, lhs, rhs } => Rvalue::Binary {
            op: *op,
            lhs: map_val(*lhs),
            rhs: map_val(*rhs),
        },
        Rvalue::Compare { op, lhs, rhs } => Rvalue::Compare {
            op: *op,
            lhs: map_val(*lhs),
            rhs: map_val(*rhs),
        },
        Rvalue::Cast {
            value,
            to,
            exact_int,
        } => Rvalue::Cast {
            value: map_val(*value),
            to: *to,
            exact_int: *exact_int,
        },
        Rvalue::Intrinsic { intrinsic, args } => Rvalue::Intrinsic {
            intrinsic: *intrinsic,
            args: args.iter().copied().map(map_val).collect(),
        },
        Rvalue::ProcessFrame { offset } => Rvalue::ProcessFrame {
            offset: map_val(*offset),
        },
        Rvalue::NormalizeIndex {
            index,
            length,
            bounds,
        } => Rvalue::NormalizeIndex {
            index: map_val(*index),
            length: map_val(*length),
            bounds: *bounds,
        },
        Rvalue::InputLoad {
            input,
            element,
            bounds,
            frame,
        } => Rvalue::InputLoad {
            input: *input,
            element: element.map(map_val),
            bounds: *bounds,
            frame: map_val(*frame),
        },
        Rvalue::OutputLoad {
            output,
            element,
            bounds,
            frame,
        } => Rvalue::OutputLoad {
            output: *output,
            element: element.map(map_val),
            bounds: *bounds,
            frame: map_val(*frame),
        },
        Rvalue::ConstDataLoad {
            data,
            index,
            bounds,
        } => Rvalue::ConstDataLoad {
            data: *data,
            index: map_val(*index),
            bounds: *bounds,
        },
        Rvalue::BufferLoad {
            buffer,
            channel,
            index,
            bounds,
        } => Rvalue::BufferLoad {
            buffer: map_buffer_ref(*buffer, map_val),
            channel: channel.map(map_val),
            index: map_val(*index),
            bounds: *bounds,
        },
        Rvalue::BufferParamLoad {
            parameter,
            channel,
            index,
            bounds,
        } => Rvalue::BufferParamLoad {
            parameter: map_buffer_param_ref(*parameter, map_val),
            channel: channel.map(map_val),
            index: map_val(*index),
            bounds: *bounds,
        },
        Rvalue::BufferSamples(b) => Rvalue::BufferSamples(map_buffer_ref(*b, map_val)),
        Rvalue::BufferChannels(b) => Rvalue::BufferChannels(map_buffer_ref(*b, map_val)),
        Rvalue::BufferSampleRate(b) => Rvalue::BufferSampleRate(map_buffer_ref(*b, map_val)),
        Rvalue::BufferIsBound(b) => Rvalue::BufferIsBound(map_buffer_ref(*b, map_val)),
        Rvalue::BufferParamSamples(p) => {
            Rvalue::BufferParamSamples(map_buffer_param_ref(*p, map_val))
        }
        Rvalue::BufferParamChannels(p) => {
            Rvalue::BufferParamChannels(map_buffer_param_ref(*p, map_val))
        }
        Rvalue::BufferParamSampleRate(p) => {
            Rvalue::BufferParamSampleRate(map_buffer_param_ref(*p, map_val))
        }
        Rvalue::BufferParamIsBound(p) => {
            Rvalue::BufferParamIsBound(map_buffer_param_ref(*p, map_val))
        }
        Rvalue::MakeSlice {
            source,
            start,
            len,
            bounds,
            access,
        } => Rvalue::MakeSlice {
            source: match source {
                SliceSource::Place(p) => SliceSource::Place(map_place(p)),
                SliceSource::Buffer { buffer, channel } => SliceSource::Buffer {
                    buffer: map_buffer_ref(*buffer, map_val),
                    channel: channel.map(map_val),
                },
                SliceSource::BufferParam { parameter, channel } => SliceSource::BufferParam {
                    parameter: map_buffer_param_ref(*parameter, map_val),
                    channel: channel.map(map_val),
                },
                SliceSource::ConstData(d) => SliceSource::ConstData(*d),
            },
            start: map_val(*start),
            len: map_val(*len),
            bounds: *bounds,
            access: *access,
        },
        Rvalue::SliceLoad {
            slice,
            index,
            bounds,
        } => Rvalue::SliceLoad {
            slice: map_val(*slice),
            index: map_val(*index),
            bounds: *bounds,
        },
        Rvalue::SliceLen(slice) => Rvalue::SliceLen(map_val(*slice)),
        Rvalue::MakeBuffer { source, ty } => Rvalue::MakeBuffer {
            source: map_call_arg(source, map_val, map_place),
            ty: *ty,
        },
    }
}

fn remap_generic_stmt_locals(
    stmt: &mut Statement,
    map_val: &impl Fn(Value) -> Value,
    map_place: &impl Fn(&Place) -> Place,
    local_map: &HashMap<LocalId, LocalId>,
) {
    match &mut stmt.kind {
        StatementKind::Call { results, args, .. } => {
            for r in results {
                *r = local_map.get(r).copied().unwrap_or(*r);
            }
            for a in args {
                *a = map_call_arg(a, map_val, map_place);
            }
        }
        StatementKind::PublishDelegate { args, .. } => {
            for a in args {
                *a = map_call_arg(a, map_val, map_place);
            }
        }
        StatementKind::PublishLog { arguments, .. }
        | StatementKind::Return { values: arguments } => {
            for v in arguments {
                *v = map_val(*v);
            }
        }
        StatementKind::OutputStore {
            element,
            frame,
            value,
            ..
        } => {
            *element = element.map(map_val);
            *frame = map_val(*frame);
            *value = map_val(*value);
        }
        StatementKind::ControlOutputStore { element, value, .. } => {
            *element = element.map(map_val);
            *value = map_val(*value);
        }
        StatementKind::BufferStore {
            buffer,
            channel,
            index,
            value,
            ..
        } => {
            *buffer = map_buffer_ref(*buffer, map_val);
            *channel = channel.map(map_val);
            *index = map_val(*index);
            *value = map_val(*value);
        }
        StatementKind::BufferParamStore {
            parameter,
            channel,
            index,
            value,
            ..
        } => {
            *parameter = map_buffer_param_ref(*parameter, map_val);
            *channel = channel.map(map_val);
            *index = map_val(*index);
            *value = map_val(*value);
        }
        StatementKind::SliceStore {
            slice,
            index,
            value,
            ..
        } => {
            *slice = map_val(*slice);
            *index = map_val(*index);
            *value = map_val(*value);
        }
        StatementKind::SliceFill { destination, value } => {
            *destination = map_val(*destination);
            *value = map_val(*value);
        }
        StatementKind::SliceCopy { copies, .. } => {
            for c in copies {
                c.destination = map_val(c.destination);
                c.source = map_val(c.source);
            }
        }
        _ => {}
    }
}

fn map_buffer_ref(buffer: crate::BufferRef, map_val: &impl Fn(Value) -> Value) -> crate::BufferRef {
    match buffer {
        crate::BufferRef::Direct(b) => crate::BufferRef::Direct(b),
        crate::BufferRef::ArrayElement {
            first,
            len,
            selector,
            bounds,
        } => crate::BufferRef::ArrayElement {
            first,
            len,
            selector: map_val(selector),
            bounds,
        },
    }
}

fn map_buffer_param_ref(
    param: crate::BufferParamRef,
    map_val: &impl Fn(Value) -> Value,
) -> crate::BufferParamRef {
    match param {
        crate::BufferParamRef::Direct(p) => crate::BufferParamRef::Direct(p),
        crate::BufferParamRef::Local(l) => match map_val(Value::Local(l)) {
            Value::Local(nl) => crate::BufferParamRef::Local(nl),
            _ => crate::BufferParamRef::Local(l),
        },
        crate::BufferParamRef::ArrayElement {
            span,
            selector,
            bounds,
        } => crate::BufferParamRef::ArrayElement {
            span,
            selector: map_val(selector),
            bounds,
        },
        crate::BufferParamRef::LocalElement {
            collection,
            selector,
            bounds,
        } => {
            let collection = match map_val(Value::Local(collection)) {
                Value::Local(nl) => nl,
                _ => collection,
            };
            crate::BufferParamRef::LocalElement {
                collection,
                selector: map_val(selector),
                bounds,
            }
        }
    }
}

fn map_call_arg(
    arg: &CallArgument,
    map_val: &impl Fn(Value) -> Value,
    map_place: &impl Fn(&Place) -> Place,
) -> CallArgument {
    match arg {
        CallArgument::Value(v) => CallArgument::Value(map_val(*v)),
        CallArgument::Place(p) => CallArgument::Place(map_place(p)),
        CallArgument::SliceElement {
            slice,
            index,
            bounds,
        } => CallArgument::SliceElement {
            slice: map_val(*slice),
            index: map_val(*index),
            bounds: *bounds,
        },
        CallArgument::ArrayWindow {
            array,
            start,
            bounds,
        } => CallArgument::ArrayWindow {
            array: map_place(array),
            start: map_val(*start),
            bounds: *bounds,
        },
        CallArgument::SliceWindow {
            slice,
            start,
            bounds,
        } => CallArgument::SliceWindow {
            slice: map_val(*slice),
            start: map_val(*start),
            bounds: *bounds,
        },
        CallArgument::Buffer(b) => CallArgument::Buffer(map_buffer_ref(*b, map_val)),
        CallArgument::BufferParam(p) => {
            CallArgument::BufferParam(map_buffer_param_ref(*p, map_val))
        }
        CallArgument::BufferSpan(span) => CallArgument::BufferSpan(match *span {
            crate::BufferSpanRef::Local {
                collection,
                start,
                len,
                bounds,
            } => {
                let collection = match map_val(Value::Local(collection)) {
                    Value::Local(nl) => nl,
                    _ => collection,
                };
                crate::BufferSpanRef::Local {
                    collection,
                    start: map_val(start),
                    len,
                    bounds,
                }
            }
            other => other,
        }),
    }
}

// ---------- Analysis helpers ----------

fn count_total_statements(statements: &[Statement]) -> usize {
    let mut total = statements.len();
    for stmt in statements {
        match &stmt.kind {
            StatementKind::If {
                then_block,
                else_block,
                ..
            } => {
                total += count_total_statements(&then_block.statements);
                total += count_total_statements(&else_block.statements);
            }
            StatementKind::Loop { body } => {
                total += count_total_statements(&body.statements);
            }
            _ => {}
        }
    }
    total
}

fn has_non_local_exit(statements: &[Statement], in_nested_loop: bool) -> bool {
    statements.iter().any(|stmt| match &stmt.kind {
        StatementKind::Return { .. } => true,
        StatementKind::Break | StatementKind::Continue => !in_nested_loop,
        StatementKind::Loop { body } => has_non_local_exit(&body.statements, true),
        StatementKind::If {
            then_block,
            else_block,
            ..
        } => {
            has_non_local_exit(&then_block.statements, in_nested_loop)
                || has_non_local_exit(&else_block.statements, in_nested_loop)
        }
        _ => false,
    })
}

fn collect_nested_local_references(stmt: &Statement, out: &mut HashSet<LocalId>) {
    crate::collect_direct_local_references(stmt, out);
    match &stmt.kind {
        StatementKind::If {
            then_block,
            else_block,
            ..
        } => {
            for s in &then_block.statements {
                collect_nested_local_references(s, out);
            }
            for s in &else_block.statements {
                collect_nested_local_references(s, out);
            }
        }
        StatementKind::Loop { body } => {
            for s in &body.statements {
                collect_nested_local_references(s, out);
            }
        }
        _ => {}
    }
}

fn collect_pre_loop_local_init(
    program: &Program,
    statements: &[Statement],
    written: &mut HashSet<LocalId>,
    definite: &mut HashSet<LocalId>,
) {
    for stmt in statements {
        match &stmt.kind {
            StatementKind::Assign { destination, .. } => {
                if let PlaceBase::Local(l) = destination.base {
                    written.insert(l);
                    if destination.projections.is_empty() {
                        definite.insert(l);
                    }
                }
            }
            StatementKind::Call {
                function,
                results,
                args,
            } => {
                for &r in results {
                    written.insert(r);
                    definite.insert(r);
                }
                let callee = program.functions.get(function.index());
                for (idx, arg) in args.iter().enumerate() {
                    let mode = callee.and_then(|f| f.params.get(idx)).map(|p| p.mode);
                    if mode.is_none_or(PassingMode::is_writable_reference) {
                        match arg {
                            CallArgument::Place(place) => {
                                if let PlaceBase::Local(l) = place.base {
                                    written.insert(l);
                                    if mode == Some(PassingMode::ResultReference)
                                        && place.projections.is_empty()
                                    {
                                        definite.insert(l);
                                    }
                                }
                            }
                            CallArgument::ArrayWindow { array, .. } => {
                                if let PlaceBase::Local(l) = array.base {
                                    written.insert(l);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            StatementKind::If {
                then_block,
                else_block,
                ..
            } => {
                let mut then_def = definite.clone();
                let mut else_def = definite.clone();
                collect_pre_loop_local_init(
                    program,
                    &then_block.statements,
                    written,
                    &mut then_def,
                );
                collect_pre_loop_local_init(
                    program,
                    &else_block.statements,
                    written,
                    &mut else_def,
                );
                for l in then_def {
                    if else_def.contains(&l) {
                        definite.insert(l);
                    }
                }
            }
            StatementKind::Loop { body } => {
                let mut loop_def = definite.clone();
                collect_pre_loop_local_init(program, &body.statements, written, &mut loop_def);
            }
            _ => {}
        }
    }
}

fn mark_call_arg_escaped(
    arg: &CallArgument,
    escaped_states: &mut HashSet<StateId>,
    escaped_locals: &mut HashSet<LocalId>,
) {
    match arg {
        CallArgument::Place(place) | CallArgument::ArrayWindow { array: place, .. } => {
            match place.base {
                PlaceBase::State(s) => {
                    escaped_states.insert(s);
                }
                PlaceBase::Local(l) => {
                    escaped_locals.insert(l);
                }
                _ => {}
            }
        }
        CallArgument::BufferSpan(BufferSpanRef::Local { collection, .. }) => {
            escaped_locals.insert(*collection);
        }
        _ => {}
    }
}

fn collect_escaped_storage(
    block: &Block,
    escaped_states: &mut HashSet<StateId>,
    escaped_locals: &mut HashSet<LocalId>,
) {
    let mark_place = |place: &Place,
                      projected_only: bool,
                      es: &mut HashSet<StateId>,
                      el: &mut HashSet<LocalId>| {
        if projected_only && place.projections.is_empty() {
            return;
        }
        match place.base {
            PlaceBase::State(s) => {
                es.insert(s);
            }
            PlaceBase::Local(l) => {
                el.insert(l);
            }
            _ => {}
        }
    };
    for stmt in &block.statements {
        match &stmt.kind {
            StatementKind::Assign { destination, value } => {
                mark_place(destination, true, escaped_states, escaped_locals);
                match value {
                    Rvalue::Load(place) => mark_place(place, true, escaped_states, escaped_locals),
                    Rvalue::MakeSlice {
                        source: SliceSource::Place(place),
                        ..
                    } => mark_place(place, false, escaped_states, escaped_locals),
                    Rvalue::MakeBuffer { source, .. } => {
                        mark_call_arg_escaped(source, escaped_states, escaped_locals);
                    }
                    _ => {}
                }
            }
            StatementKind::Call { args, .. } | StatementKind::PublishDelegate { args, .. } => {
                for arg in args {
                    mark_call_arg_escaped(arg, escaped_states, escaped_locals);
                }
            }
            StatementKind::If {
                then_block,
                else_block,
                ..
            } => {
                collect_escaped_storage(then_block, escaped_states, escaped_locals);
                collect_escaped_storage(else_block, escaped_states, escaped_locals);
            }
            StatementKind::Loop { body } => {
                collect_escaped_storage(body, escaped_states, escaped_locals);
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_loop_read_write(
    program: &Program,
    effects: &EffectAnalysis,
    statements: &[Statement],
    written_states: &mut HashSet<StateId>,
    written_locals: &mut HashSet<LocalId>,
    read_before_def: &mut HashSet<LocalId>,
    definite_written: &mut HashSet<LocalId>,
    opaque_writes_state: &mut bool,
    has_indirect_writes: &mut bool,
) {
    for stmt in statements {
        let mut direct_reads = HashSet::new();
        crate::local_references::collect_direct_local_reads(stmt, &mut direct_reads);
        for l in direct_reads {
            if !definite_written.contains(&l) {
                read_before_def.insert(l);
            }
        }
        match &stmt.kind {
            StatementKind::Assign { destination, .. } => match destination.base {
                PlaceBase::State(s) => {
                    written_states.insert(s);
                }
                PlaceBase::Local(l) => {
                    written_locals.insert(l);
                    if destination.projections.is_empty() {
                        definite_written.insert(l);
                    } else if !definite_written.contains(&l) {
                        read_before_def.insert(l);
                    }
                }
                _ => {}
            },
            StatementKind::Call {
                function,
                results,
                args,
            } => {
                for &r in results {
                    written_locals.insert(r);
                    definite_written.insert(r);
                }
                let callee = program.functions.get(function.index());
                for (idx, arg) in args.iter().enumerate() {
                    let mode = callee.and_then(|f| f.params.get(idx)).map(|p| p.mode);
                    if mode.is_none_or(PassingMode::is_writable_reference) {
                        match arg {
                            CallArgument::Place(place) => match place.base {
                                PlaceBase::State(s) => {
                                    written_states.insert(s);
                                }
                                PlaceBase::Local(l) => {
                                    written_locals.insert(l);
                                    if mode == Some(PassingMode::ResultReference)
                                        && place.projections.is_empty()
                                    {
                                        definite_written.insert(l);
                                    }
                                }
                                _ => {}
                            },
                            CallArgument::ArrayWindow { array, .. } => match array.base {
                                PlaceBase::State(s) => {
                                    written_states.insert(s);
                                }
                                PlaceBase::Local(l) => {
                                    written_locals.insert(l);
                                }
                                _ => {}
                            },
                            CallArgument::SliceElement { .. }
                            | CallArgument::SliceWindow { .. } => {
                                *has_indirect_writes = true;
                            }
                            _ => {}
                        }
                    }
                }
                let eff = effects.function(*function);
                if eff.writes.intersects(crate::MemoryRegionSet::STATE) {
                    *opaque_writes_state = true;
                }
                if eff.writes.intersects(crate::MemoryRegionSet::INDIRECT) {
                    *has_indirect_writes = true;
                }
            }
            StatementKind::ControlOutputStore { output, .. } => {
                if let Some(ctrl) = program.interface.control_outputs.get(output.index()) {
                    written_states.insert(ctrl.mirror);
                }
            }
            StatementKind::SliceStore { .. }
            | StatementKind::SliceFill { .. }
            | StatementKind::SliceCopy { .. }
            | StatementKind::BufferParamStore { .. } => {
                *has_indirect_writes = true;
            }
            StatementKind::If {
                then_block,
                else_block,
                ..
            } => {
                let mut then_def = definite_written.clone();
                let mut else_def = definite_written.clone();
                scan_loop_read_write(
                    program,
                    effects,
                    &then_block.statements,
                    written_states,
                    written_locals,
                    read_before_def,
                    &mut then_def,
                    opaque_writes_state,
                    has_indirect_writes,
                );
                scan_loop_read_write(
                    program,
                    effects,
                    &else_block.statements,
                    written_states,
                    written_locals,
                    read_before_def,
                    &mut else_def,
                    opaque_writes_state,
                    has_indirect_writes,
                );
                for l in then_def {
                    if else_def.contains(&l) {
                        definite_written.insert(l);
                    }
                }
            }
            StatementKind::Loop { body } => {
                // Writes inside a nested loop are not guaranteed definite after
                // the loop (it may execute zero times), but every read before a
                // definite pre-loop write is conservatively loop-carried.
                let mut loop_def = definite_written.clone();
                scan_loop_read_write(
                    program,
                    effects,
                    &body.statements,
                    written_states,
                    written_locals,
                    read_before_def,
                    &mut loop_def,
                    opaque_writes_state,
                    has_indirect_writes,
                );
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_stmt_cone_deps(
    program: &Program,
    process: &Function,
    effects: &EffectAnalysis,
    stmt: &Statement,
    written_states: &HashSet<StateId>,
    escaped_locals: &HashSet<LocalId>,
    candidates: &HashSet<StateVar>,
    cond_dep: &DepInfo,
    state_deps: &mut HashMap<StateVar, DepInfo>,
    local_deps: &mut HashMap<LocalId, DepInfo>,
    invalid_vars: &mut HashSet<StateVar>,
) {
    match &stmt.kind {
        StatementKind::Assign { destination, value } if destination.projections.is_empty() => {
            let mut dep = eval_rvalue_cone_dep(
                program,
                process,
                value,
                written_states,
                candidates,
                state_deps,
                local_deps,
            );
            dep.merge_control(cond_dep);
            match destination.base {
                PlaceBase::State(s) if candidates.contains(&StateVar::State(s)) => {
                    let var = StateVar::State(s);
                    if !dep.valid {
                        invalid_vars.insert(var);
                    }
                    state_deps.insert(var, dep);
                }
                PlaceBase::Local(l) => {
                    local_deps.insert(l, dep.clone());
                    if candidates.contains(&StateVar::Local(l)) {
                        let var = StateVar::Local(l);
                        if !dep.valid {
                            invalid_vars.insert(var);
                        }
                        state_deps.insert(var, dep);
                    }
                }
                _ => {}
            }
        }
        StatementKind::Assign { destination, .. } => {
            if let PlaceBase::Local(l) = destination.base {
                local_deps.insert(l, DepInfo::invalid());
            }
        }
        StatementKind::ControlOutputStore { output, .. } => {
            if let Some(ctrl) = program.interface.control_outputs.get(output.index()) {
                invalid_vars.insert(StateVar::State(ctrl.mirror));
            }
        }
        StatementKind::If {
            condition,
            then_block,
            else_block,
            ..
        } => {
            let mut branch_cond = eval_value_dep(*condition, local_deps);
            let branch_int_cmp = if cond_dep.deps.is_empty() {
                branch_cond.int_cmp
            } else {
                None
            };
            branch_cond.mark_nonlinear();
            branch_cond.merge_control(cond_dep);

            let orig_state_deps = state_deps.clone();
            let orig_local_deps = local_deps.clone();
            let mut then_state = orig_state_deps.clone();
            let mut then_local = orig_local_deps.clone();
            for s in &then_block.statements {
                eval_stmt_cone_deps(
                    program,
                    process,
                    effects,
                    s,
                    written_states,
                    escaped_locals,
                    candidates,
                    &branch_cond,
                    &mut then_state,
                    &mut then_local,
                    invalid_vars,
                );
            }
            let mut else_state = orig_state_deps;
            let mut else_local = orig_local_deps;
            for s in &else_block.statements {
                eval_stmt_cone_deps(
                    program,
                    process,
                    effects,
                    s,
                    written_states,
                    escaped_locals,
                    candidates,
                    &branch_cond,
                    &mut else_state,
                    &mut else_local,
                    invalid_vars,
                );
            }
            for (&v, then_info) in &then_state {
                let else_info = &else_state[&v];
                let mut joined = then_info.clone();
                joined.merge_branch(else_info, branch_int_cmp);
                if !joined.valid {
                    invalid_vars.insert(v);
                }
                state_deps.insert(v, joined);
            }
            for (&l, then_info) in &then_local {
                let else_info = else_local.get(&l).cloned().unwrap_or_else(DepInfo::invalid);
                let mut joined = then_info.clone();
                joined.merge_branch(&else_info, branch_int_cmp);
                local_deps.insert(l, joined);
            }
        }
        StatementKind::Call {
            function,
            results,
            args,
        } => {
            for &r in results {
                local_deps.insert(r, DepInfo::invalid());
                if candidates.contains(&StateVar::Local(r)) {
                    invalid_vars.insert(StateVar::Local(r));
                    state_deps.insert(StateVar::Local(r), DepInfo::invalid());
                }
            }
            let callee = program.functions.get(function.index());
            for (idx, arg) in args.iter().enumerate() {
                let writable = callee
                    .and_then(|f| f.params.get(idx))
                    .is_none_or(|p| p.mode.is_writable_reference());
                if writable {
                    if let CallArgument::Place(p) | CallArgument::ArrayWindow { array: p, .. } = arg
                    {
                        if let PlaceBase::Local(l) = p.base {
                            local_deps.insert(l, DepInfo::invalid());
                        }
                    }
                }
            }
            if effects
                .function(*function)
                .writes
                .intersects(crate::MemoryRegionSet::INDIRECT)
            {
                for &l in escaped_locals {
                    local_deps.insert(l, DepInfo::invalid());
                }
            }
        }
        StatementKind::Loop { body } => {
            // Conservatively invalidate every candidate state/local written
            // inside a nested loop so inner loops never enter the smoother cone.
            let mut ws = HashSet::new();
            let mut wl = HashSet::new();
            let mut dummy_rbd = HashSet::new();
            let mut dummy_def = HashSet::new();
            let mut inner_opaque = false;
            let mut inner_indirect = false;
            scan_loop_read_write(
                program,
                effects,
                &body.statements,
                &mut ws,
                &mut wl,
                &mut dummy_rbd,
                &mut dummy_def,
                &mut inner_opaque,
                &mut inner_indirect,
            );
            if inner_opaque {
                for &v in candidates {
                    if matches!(v, StateVar::State(_)) {
                        invalid_vars.insert(v);
                        state_deps.insert(v, DepInfo::invalid());
                    }
                }
            } else {
                for s in ws {
                    let var = StateVar::State(s);
                    if candidates.contains(&var) {
                        invalid_vars.insert(var);
                        state_deps.insert(var, DepInfo::invalid());
                    }
                }
            }
            for l in wl {
                local_deps.insert(l, DepInfo::invalid());
                let var = StateVar::Local(l);
                if candidates.contains(&var) {
                    invalid_vars.insert(var);
                    state_deps.insert(var, DepInfo::invalid());
                }
            }
            if inner_indirect {
                for &l in escaped_locals {
                    local_deps.insert(l, DepInfo::invalid());
                }
            }
        }
        StatementKind::SliceStore { .. }
        | StatementKind::SliceFill { .. }
        | StatementKind::SliceCopy { .. }
        | StatementKind::BufferParamStore { .. } => {
            for &l in escaped_locals {
                local_deps.insert(l, DepInfo::invalid());
            }
        }
        _ => {}
    }
}

fn eval_value_dep(value: Value, local_deps: &HashMap<LocalId, DepInfo>) -> DepInfo {
    match value {
        Value::Constant(ScalarValue::I32(v)) => DepInfo::const_int(i128::from(v)),
        Value::Constant(ScalarValue::I64(v)) => DepInfo::const_int(i128::from(v)),
        Value::Constant(_) => DepInfo::invariant(),
        Value::Local(l) => local_deps.get(&l).cloned().unwrap_or_else(DepInfo::invalid),
    }
}

fn eval_rvalue_cone_dep(
    program: &Program,
    process: &Function,
    rvalue: &Rvalue,
    written_states: &HashSet<StateId>,
    candidates: &HashSet<StateVar>,
    state_deps: &HashMap<StateVar, DepInfo>,
    local_deps: &HashMap<LocalId, DepInfo>,
) -> DepInfo {
    match rvalue {
        Rvalue::Use(v) => eval_value_dep(*v, local_deps),
        Rvalue::Load(place) if place.projections.is_empty() => match place.base {
            PlaceBase::Local(l) => eval_value_dep(Value::Local(l), local_deps),
            PlaceBase::State(s) => {
                if !written_states.contains(&s) {
                    DepInfo::invariant()
                } else if candidates.contains(&StateVar::State(s)) {
                    state_deps
                        .get(&StateVar::State(s))
                        .cloned()
                        .unwrap_or_else(DepInfo::invalid)
                } else {
                    DepInfo::invalid()
                }
            }
            PlaceBase::Param(_) | PlaceBase::Parameter(_) => DepInfo::invariant(),
            PlaceBase::EventParam(_) => DepInfo::invalid(),
        },
        Rvalue::Unary { operand, .. } => {
            let mut dep = eval_value_dep(*operand, local_deps);
            if dep.valid {
                dep.arith_deps.extend(dep.data_deps.iter().copied());
            }
            if !dep.shift.is_invariant() {
                dep.shift = ShiftForm::None;
            }
            dep.int_cmp = None;
            dep
        }
        Rvalue::Binary { op, lhs, rhs } => {
            let scalar = value_scalar_type(program, process, *lhs);
            let allowed = match scalar {
                Some(ScalarType::F32 | ScalarType::F64) => matches!(
                    op,
                    BinaryOp::Add | BinaryOp::Subtract | BinaryOp::Multiply | BinaryOp::Divide
                ),
                Some(ScalarType::I32 | ScalarType::I64) => matches!(
                    op,
                    BinaryOp::Add
                        | BinaryOp::Subtract
                        | BinaryOp::Multiply
                        | BinaryOp::BitAnd
                        | BinaryOp::BitOr
                        | BinaryOp::BitXor
                        | BinaryOp::ShiftLeft
                        | BinaryOp::ShiftRight
                ),
                _ => false,
            };
            if !allowed {
                return DepInfo::invalid();
            }
            let lhs_dep = eval_value_dep(*lhs, local_deps);
            let rhs_dep = eval_value_dep(*rhs, local_deps);
            let shift = match op {
                BinaryOp::Add => match (lhs_dep.shift, rhs_dep.shift) {
                    (ShiftForm::ConstInt(a), ShiftForm::ConstInt(b)) => a
                        .checked_add(b)
                        .map_or(ShiftForm::Invariant, ShiftForm::ConstInt),
                    (a, b) if a.is_invariant() && b.is_invariant() => ShiftForm::Invariant,
                    (ShiftForm::Identity(v), ShiftForm::ConstInt(k))
                    | (ShiftForm::ConstInt(k), ShiftForm::Identity(v)) => {
                        if k == 0 {
                            ShiftForm::Identity(v)
                        } else {
                            ShiftForm::ShiftedInt(v, k)
                        }
                    }
                    (ShiftForm::ShiftedInt(v, d), ShiftForm::ConstInt(k))
                    | (ShiftForm::ConstInt(k), ShiftForm::ShiftedInt(v, d)) => {
                        match d.checked_add(k) {
                            Some(0) => ShiftForm::Identity(v),
                            Some(sum) => ShiftForm::ShiftedInt(v, sum),
                            None => ShiftForm::None,
                        }
                    }
                    (
                        ShiftForm::Identity(v)
                        | ShiftForm::Shifted(v)
                        | ShiftForm::ShiftedInt(v, _),
                        b,
                    ) if b.is_invariant() => ShiftForm::Shifted(v),
                    (
                        a,
                        ShiftForm::Identity(v)
                        | ShiftForm::Shifted(v)
                        | ShiftForm::ShiftedInt(v, _),
                    ) if a.is_invariant() => ShiftForm::Shifted(v),
                    _ => ShiftForm::None,
                },
                BinaryOp::Subtract => match (lhs_dep.shift, rhs_dep.shift) {
                    (ShiftForm::ConstInt(a), ShiftForm::ConstInt(b)) => a
                        .checked_sub(b)
                        .map_or(ShiftForm::Invariant, ShiftForm::ConstInt),
                    (a, b) if a.is_invariant() && b.is_invariant() => ShiftForm::Invariant,
                    (ShiftForm::Identity(v), ShiftForm::ConstInt(k)) => {
                        if k == 0 {
                            ShiftForm::Identity(v)
                        } else {
                            k.checked_neg()
                                .map_or(ShiftForm::None, |nk| ShiftForm::ShiftedInt(v, nk))
                        }
                    }
                    (ShiftForm::ShiftedInt(v, d), ShiftForm::ConstInt(k)) => {
                        match d.checked_sub(k) {
                            Some(0) => ShiftForm::Identity(v),
                            Some(diff) => ShiftForm::ShiftedInt(v, diff),
                            None => ShiftForm::None,
                        }
                    }
                    (
                        ShiftForm::Identity(v)
                        | ShiftForm::Shifted(v)
                        | ShiftForm::ShiftedInt(v, _),
                        b,
                    ) if b.is_invariant() => ShiftForm::Shifted(v),
                    _ => ShiftForm::None,
                },
                _ => {
                    if lhs_dep.shift.is_invariant() && rhs_dep.shift.is_invariant() {
                        ShiftForm::Invariant
                    } else {
                        ShiftForm::None
                    }
                }
            };
            let mut dep = lhs_dep;
            dep.merge_data(&rhs_dep, true);
            if dep.valid {
                dep.shift = shift;
            }
            dep
        }
        Rvalue::Compare { op, lhs, rhs } => {
            let lhs_dep = eval_value_dep(*lhs, local_deps);
            let rhs_dep = eval_value_dep(*rhs, local_deps);
            let int_cmp = match (lhs_dep.shift, rhs_dep.shift) {
                (ShiftForm::Identity(var), ShiftForm::ConstInt(bound)) => Some(IntCmp {
                    var,
                    delta: 0,
                    op: *op,
                    bound,
                }),
                (ShiftForm::ShiftedInt(var, delta), ShiftForm::ConstInt(bound)) => Some(IntCmp {
                    var,
                    delta,
                    op: *op,
                    bound,
                }),
                (ShiftForm::ConstInt(bound), ShiftForm::Identity(var)) => Some(IntCmp {
                    var,
                    delta: 0,
                    op: flip_compare_op(*op),
                    bound,
                }),
                (ShiftForm::ConstInt(bound), ShiftForm::ShiftedInt(var, delta)) => Some(IntCmp {
                    var,
                    delta,
                    op: flip_compare_op(*op),
                    bound,
                }),
                _ => None,
            };
            let mut dep = lhs_dep;
            dep.merge(&rhs_dep);
            dep.data_deps.clear();
            dep.arith_deps.clear();
            dep.mark_nonlinear();
            if dep.valid {
                dep.int_cmp = int_cmp;
            }
            dep
        }
        Rvalue::Cast { value, .. } => {
            let mut dep = eval_value_dep(*value, local_deps);
            if !dep.shift.is_invariant() {
                dep.shift = ShiftForm::None;
            }
            dep.int_cmp = None;
            dep
        }
        Rvalue::Intrinsic { intrinsic, args } => {
            let allowed = matches!(
                intrinsic,
                Intrinsic::Abs
                    | Intrinsic::Min
                    | Intrinsic::Max
                    | Intrinsic::RangeClamp
                    | Intrinsic::Fma
                    | Intrinsic::Sqrt
            );
            if !allowed {
                return DepInfo::invalid();
            }
            let is_arith = matches!(intrinsic, Intrinsic::Abs | Intrinsic::Fma | Intrinsic::Sqrt);
            let mut dep = DepInfo::invariant();
            for &arg in args {
                let arg_dep = eval_value_dep(arg, local_deps);
                let both_inv = dep.shift.is_invariant() && arg_dep.shift.is_invariant();
                dep.merge_data(&arg_dep, is_arith);
                if dep.valid {
                    dep.shift = if both_inv {
                        ShiftForm::Invariant
                    } else {
                        ShiftForm::None
                    };
                }
            }
            if matches!(
                intrinsic,
                Intrinsic::Min | Intrinsic::Max | Intrinsic::RangeClamp
            ) {
                dep.mark_nonlinear();
            }
            dep
        }
        _ => DepInfo::invalid(),
    }
}

fn prune_candidates(candidates: &mut HashSet<StateVar>, state_deps: &HashMap<StateVar, DepInfo>) {
    loop {
        let mut removed = Vec::new();
        for &v in candidates.iter() {
            let Some(info) = state_deps.get(&v) else {
                removed.push(v);
                continue;
            };
            if !info.valid || info.deps.iter().any(|d| !candidates.contains(d)) {
                removed.push(v);
            }
        }
        if removed.is_empty() {
            break;
        }
        for v in removed {
            candidates.remove(&v);
        }
    }
}

fn compute_cone_slice(
    program: &Program,
    effects: &EffectAnalysis,
    body_stmts: &[Statement],
    candidates: &HashSet<StateVar>,
    loop_carried_locals: &HashSet<LocalId>,
    escaped_locals: &HashSet<LocalId>,
) -> Vec<bool> {
    let mut cone = vec![false; body_stmts.len()];
    let mut needed_locals: HashSet<LocalId> = HashSet::new();
    for (idx, stmt) in body_stmts.iter().enumerate().rev() {
        let mut writes_cand = HashSet::new();
        collect_stmt_state_var_writes(stmt, candidates, &mut writes_cand);
        let mut writes_temp = HashSet::new();
        collect_non_candidate_local_writes(
            program,
            effects,
            stmt,
            candidates,
            escaped_locals,
            &mut writes_temp,
        );
        let touches_needed_temp = writes_temp
            .iter()
            .any(|l| !loop_carried_locals.contains(l) && needed_locals.contains(l));
        if let StatementKind::Assign { destination, .. } = &stmt.kind {
            if destination.projections.is_empty() {
                if let PlaceBase::Local(l) = destination.base {
                    needed_locals.remove(&l);
                }
            }
        }
        if !writes_cand.is_empty() || touches_needed_temp {
            cone[idx] = true;
            let mut reads = HashSet::new();
            collect_stmt_all_local_reads(stmt, &mut reads);
            for l in reads {
                if !loop_carried_locals.contains(&l) {
                    needed_locals.insert(l);
                }
            }
        }
    }
    cone
}

fn value_is_cone_definite(value: Value, cone_definite_locals: &HashSet<LocalId>) -> bool {
    match value {
        Value::Constant(_) => true,
        Value::Local(local) => cone_definite_locals.contains(&local),
    }
}

fn rvalue_is_cone_pure(
    program: &Program,
    process: &Function,
    rvalue: &Rvalue,
    candidates: &HashSet<StateVar>,
    written_states: &HashSet<StateId>,
    cone_definite_locals: &HashSet<LocalId>,
) -> bool {
    match rvalue {
        Rvalue::Use(v) => value_is_cone_definite(*v, cone_definite_locals),
        Rvalue::Load(place) => {
            if !place.projections.is_empty() {
                return false;
            }
            match place.base {
                PlaceBase::Local(l) => cone_definite_locals.contains(&l),
                PlaceBase::Param(_) | PlaceBase::Parameter(_) => true,
                PlaceBase::State(s) => {
                    candidates.contains(&StateVar::State(s)) || !written_states.contains(&s)
                }
                PlaceBase::EventParam(_) => false,
            }
        }
        Rvalue::Unary { operand, .. } => value_is_cone_definite(*operand, cone_definite_locals),
        Rvalue::Compare { lhs, rhs, .. } => {
            value_is_cone_definite(*lhs, cone_definite_locals)
                && value_is_cone_definite(*rhs, cone_definite_locals)
        }
        Rvalue::Cast { value, .. } => value_is_cone_definite(*value, cone_definite_locals),
        Rvalue::Intrinsic { args, .. } => args
            .iter()
            .all(|&arg| value_is_cone_definite(arg, cone_definite_locals)),
        Rvalue::Binary { op, lhs, rhs } => {
            if !value_is_cone_definite(*lhs, cone_definite_locals)
                || !value_is_cone_definite(*rhs, cone_definite_locals)
            {
                return false;
            }
            if matches!(op, BinaryOp::Divide | BinaryOp::Remainder)
                && matches!(
                    value_scalar_type(program, process, *lhs),
                    Some(ScalarType::I32 | ScalarType::I64)
                )
            {
                return matches!(rhs, Value::Constant(ScalarValue::I32(v)) if *v != 0)
                    || matches!(rhs, Value::Constant(ScalarValue::I64(v)) if *v != 0);
            }
            true
        }
        _ => false,
    }
}

fn stmt_is_pure_cone_only(
    program: &Program,
    process: &Function,
    stmt: &Statement,
    candidates: &HashSet<StateVar>,
    written_states: &HashSet<StateId>,
    loop_carried_locals: &HashSet<LocalId>,
    cone_definite_locals: &mut HashSet<LocalId>,
) -> bool {
    match &stmt.kind {
        StatementKind::Assign { destination, value } => {
            if !destination.projections.is_empty()
                || !rvalue_is_cone_pure(
                    program,
                    process,
                    value,
                    candidates,
                    written_states,
                    cone_definite_locals,
                )
            {
                return false;
            }
            match destination.base {
                PlaceBase::State(s) => candidates.contains(&StateVar::State(s)),
                PlaceBase::Local(l)
                    if candidates.contains(&StateVar::Local(l))
                        || !loop_carried_locals.contains(&l) =>
                {
                    cone_definite_locals.insert(l);
                    true
                }
                _ => false,
            }
        }
        StatementKind::If {
            condition,
            then_block,
            else_block,
            ..
        } => {
            if !value_is_cone_definite(*condition, cone_definite_locals) {
                return false;
            }
            let mut then_def = cone_definite_locals.clone();
            let mut else_def = cone_definite_locals.clone();
            let ok = then_block.statements.iter().all(|s| {
                stmt_is_pure_cone_only(
                    program,
                    process,
                    s,
                    candidates,
                    written_states,
                    loop_carried_locals,
                    &mut then_def,
                )
            }) && else_block.statements.iter().all(|s| {
                stmt_is_pure_cone_only(
                    program,
                    process,
                    s,
                    candidates,
                    written_states,
                    loop_carried_locals,
                    &mut else_def,
                )
            });
            if ok {
                *cone_definite_locals = then_def.intersection(&else_def).copied().collect();
            }
            ok
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_guard_same_zero_sign(
    process: &mut Function,
    bool_ty: TypeId,
    val_ty: TypeId,
    scalar: ScalarType,
    source: SourceSpan,
    cur_id: LocalId,
    next_id: LocalId,
    guard_local: LocalId,
    out: &mut Vec<Statement>,
) {
    let (zero, neg_one) = if scalar == ScalarType::F64 {
        (
            Value::Constant(ScalarValue::F64(0.0)),
            Value::Constant(ScalarValue::F64(-1.0)),
        )
    } else {
        (
            Value::Constant(ScalarValue::F32(0.0)),
            Value::Constant(ScalarValue::F32(-1.0)),
        )
    };
    let is_zero_l = alloc_local(process, bool_ty, None);
    let cur_sign_l = alloc_local(process, val_ty, None);
    let next_sign_l = alloc_local(process, val_ty, None);
    // Gate the zero-sign check on `guard_local` and `cur_id == 0.0` so nonzero
    // steady-state values never invoke `atan2`. `atan2(±0.0, -1.0)` yields
    // finite `±pi`, avoiding `1.0 / 0.0` poison under `--fast-math`.
    let check_stmts = vec![
        Statement {
            source,
            kind: StatementKind::Assign {
                destination: Place::local(cur_sign_l),
                value: Rvalue::Intrinsic {
                    intrinsic: Intrinsic::Atan2,
                    args: vec![Value::Local(cur_id), neg_one],
                },
            },
        },
        Statement {
            source,
            kind: StatementKind::Assign {
                destination: Place::local(next_sign_l),
                value: Rvalue::Intrinsic {
                    intrinsic: Intrinsic::Atan2,
                    args: vec![Value::Local(next_id), neg_one],
                },
            },
        },
        Statement {
            source,
            kind: StatementKind::Assign {
                destination: Place::local(guard_local),
                value: Rvalue::Compare {
                    op: CompareOp::Equal,
                    lhs: Value::Local(cur_sign_l),
                    rhs: Value::Local(next_sign_l),
                },
            },
        },
    ];
    out.push(Statement {
        source,
        kind: StatementKind::If {
            condition: Value::Local(guard_local),
            then_block: Block {
                statements: vec![
                    Statement {
                        source,
                        kind: StatementKind::Assign {
                            destination: Place::local(is_zero_l),
                            value: Rvalue::Compare {
                                op: CompareOp::Equal,
                                lhs: Value::Local(cur_id),
                                rhs: zero,
                            },
                        },
                    },
                    Statement {
                        source,
                        kind: StatementKind::If {
                            condition: Value::Local(is_zero_l),
                            then_block: Block {
                                statements: check_stmts,
                            },
                            else_block: Block::default(),
                            settled_fallback: false,
                        },
                    },
                ],
            },
            else_block: Block::default(),
            settled_fallback: false,
        },
    });
}

fn collect_stmt_state_var_writes(
    stmt: &Statement,
    candidates: &HashSet<StateVar>,
    out: &mut HashSet<StateVar>,
) {
    match &stmt.kind {
        StatementKind::Assign { destination, .. } => match destination.base {
            PlaceBase::State(s) if candidates.contains(&StateVar::State(s)) => {
                out.insert(StateVar::State(s));
            }
            PlaceBase::Local(l) if candidates.contains(&StateVar::Local(l)) => {
                out.insert(StateVar::Local(l));
            }
            _ => {}
        },
        StatementKind::Call { results, .. } => {
            for &r in results {
                if candidates.contains(&StateVar::Local(r)) {
                    out.insert(StateVar::Local(r));
                }
            }
        }
        StatementKind::If {
            then_block,
            else_block,
            ..
        } => {
            for s in &then_block.statements {
                collect_stmt_state_var_writes(s, candidates, out);
            }
            for s in &else_block.statements {
                collect_stmt_state_var_writes(s, candidates, out);
            }
        }
        StatementKind::Loop { body } => {
            for s in &body.statements {
                collect_stmt_state_var_writes(s, candidates, out);
            }
        }
        _ => {}
    }
}

fn collect_non_candidate_local_writes(
    program: &Program,
    effects: &EffectAnalysis,
    stmt: &Statement,
    candidates: &HashSet<StateVar>,
    escaped_locals: &HashSet<LocalId>,
    out: &mut HashSet<LocalId>,
) {
    match &stmt.kind {
        StatementKind::Assign { destination, .. } => {
            if let PlaceBase::Local(l) = destination.base {
                if !candidates.contains(&StateVar::Local(l)) {
                    out.insert(l);
                }
            }
        }
        StatementKind::Call {
            function,
            results,
            args,
        } => {
            for &r in results {
                if !candidates.contains(&StateVar::Local(r)) {
                    out.insert(r);
                }
            }
            let callee = program.functions.get(function.index());
            for (idx, arg) in args.iter().enumerate() {
                let writable = callee
                    .and_then(|f| f.params.get(idx))
                    .is_none_or(|p| p.mode.is_writable_reference());
                if writable {
                    match arg {
                        CallArgument::Place(p) | CallArgument::ArrayWindow { array: p, .. } => {
                            if let PlaceBase::Local(l) = p.base {
                                if !candidates.contains(&StateVar::Local(l)) {
                                    out.insert(l);
                                }
                            }
                        }
                        CallArgument::SliceElement { .. } | CallArgument::SliceWindow { .. } => {
                            out.extend(escaped_locals.iter().copied());
                        }
                        _ => {}
                    }
                }
            }
            if effects
                .function(*function)
                .writes
                .intersects(crate::MemoryRegionSet::INDIRECT)
            {
                out.extend(escaped_locals.iter().copied());
            }
        }
        StatementKind::SliceStore { .. }
        | StatementKind::SliceFill { .. }
        | StatementKind::SliceCopy { .. }
        | StatementKind::BufferParamStore { .. } => {
            out.extend(escaped_locals.iter().copied());
        }
        StatementKind::If {
            then_block,
            else_block,
            ..
        } => {
            for s in &then_block.statements {
                collect_non_candidate_local_writes(
                    program,
                    effects,
                    s,
                    candidates,
                    escaped_locals,
                    out,
                );
            }
            for s in &else_block.statements {
                collect_non_candidate_local_writes(
                    program,
                    effects,
                    s,
                    candidates,
                    escaped_locals,
                    out,
                );
            }
        }
        StatementKind::Loop { body } => {
            for s in &body.statements {
                collect_non_candidate_local_writes(
                    program,
                    effects,
                    s,
                    candidates,
                    escaped_locals,
                    out,
                );
            }
        }
        _ => {}
    }
}

fn collect_stmt_all_local_reads(stmt: &Statement, out: &mut HashSet<LocalId>) {
    crate::local_references::collect_direct_local_reads(stmt, out);
    match &stmt.kind {
        StatementKind::If {
            then_block,
            else_block,
            ..
        } => {
            for s in &then_block.statements {
                collect_stmt_all_local_reads(s, out);
            }
            for s in &else_block.statements {
                collect_stmt_all_local_reads(s, out);
            }
        }
        StatementKind::Loop { body } => {
            for s in &body.statements {
                collect_stmt_all_local_reads(s, out);
            }
        }
        _ => {}
    }
}

fn collect_stmt_state_var_reads(
    effects: &EffectAnalysis,
    stmt: &Statement,
    candidates: &HashSet<StateVar>,
    out: &mut HashSet<StateVar>,
) {
    let mut local_reads = HashSet::new();
    collect_stmt_all_local_reads(stmt, &mut local_reads);
    for l in local_reads {
        if candidates.contains(&StateVar::Local(l)) {
            out.insert(StateVar::Local(l));
        }
    }
    collect_stmt_state_reads(effects, stmt, candidates, out);
}

fn collect_stmt_state_reads(
    effects: &EffectAnalysis,
    stmt: &Statement,
    candidates: &HashSet<StateVar>,
    out: &mut HashSet<StateVar>,
) {
    match &stmt.kind {
        StatementKind::Assign {
            value: Rvalue::Load(place),
            ..
        } => {
            if let PlaceBase::State(s) = place.base {
                if candidates.contains(&StateVar::State(s)) {
                    out.insert(StateVar::State(s));
                }
            }
        }
        StatementKind::Call { function, .. } => {
            if effects
                .function(*function)
                .reads
                .intersects(crate::MemoryRegionSet::STATE)
            {
                for &v in candidates {
                    if matches!(v, StateVar::State(_)) {
                        out.insert(v);
                    }
                }
            }
        }
        StatementKind::If {
            then_block,
            else_block,
            ..
        } => {
            for s in &then_block.statements {
                collect_stmt_state_reads(effects, s, candidates, out);
            }
            for s in &else_block.statements {
                collect_stmt_state_reads(effects, s, candidates, out);
            }
        }
        StatementKind::Loop { body } => {
            for s in &body.statements {
                collect_stmt_state_reads(effects, s, candidates, out);
            }
        }
        _ => {}
    }
}

fn stmt_writes_non_candidate_state(stmt: &Statement, candidates: &HashSet<StateVar>) -> bool {
    match &stmt.kind {
        StatementKind::Assign { destination, .. } => match destination.base {
            PlaceBase::State(s) => !candidates.contains(&StateVar::State(s)),
            _ => false,
        },
        StatementKind::BufferStore { .. }
        | StatementKind::BufferParamStore { .. }
        | StatementKind::SliceStore { .. }
        | StatementKind::SliceFill { .. }
        | StatementKind::SliceCopy { .. }
        | StatementKind::ControlOutputStore { .. }
        | StatementKind::PublishDelegate { .. }
        | StatementKind::PublishLog { .. }
        | StatementKind::Call { .. } => true,
        StatementKind::If {
            then_block,
            else_block,
            ..
        } => {
            then_block
                .statements
                .iter()
                .any(|s| stmt_writes_non_candidate_state(s, candidates))
                || else_block
                    .statements
                    .iter()
                    .any(|s| stmt_writes_non_candidate_state(s, candidates))
        }
        StatementKind::Loop { body } => body
            .statements
            .iter()
            .any(|s| stmt_writes_non_candidate_state(s, candidates)),
        _ => false,
    }
}

fn stmt_defines_any_local(stmt: &Statement, set: &HashSet<LocalId>) -> bool {
    match &stmt.kind {
        StatementKind::Assign { destination, .. } => {
            matches!(destination.base, PlaceBase::Local(l) if set.contains(&l))
        }
        StatementKind::Call { results, .. } => results.iter().any(|l| set.contains(l)),
        StatementKind::If {
            then_block,
            else_block,
            ..
        } => {
            then_block
                .statements
                .iter()
                .any(|s| stmt_defines_any_local(s, set))
                || else_block
                    .statements
                    .iter()
                    .any(|s| stmt_defines_any_local(s, set))
        }
        StatementKind::Loop { body } => body
            .statements
            .iter()
            .any(|s| stmt_defines_any_local(s, set)),
        _ => false,
    }
}

fn count_stmt_cost(stmt: &Statement) -> (usize, usize) {
    match &stmt.kind {
        StatementKind::Assign { value, .. } => match value {
            Rvalue::Use(_) | Rvalue::Load(_) => (0, 0),
            Rvalue::Binary {
                op: BinaryOp::Divide | BinaryOp::Remainder,
                ..
            } => (1, 1),
            Rvalue::Intrinsic {
                intrinsic:
                    Intrinsic::Sin
                    | Intrinsic::Cos
                    | Intrinsic::Tan
                    | Intrinsic::Tanh
                    | Intrinsic::Atan
                    | Intrinsic::Atan2
                    | Intrinsic::Exp
                    | Intrinsic::Log
                    | Intrinsic::Pow
                    | Intrinsic::Sqrt,
                ..
            } => (1, 1),
            _ => (0, 1),
        },
        StatementKind::Call { .. } => (1, 1),
        StatementKind::If {
            then_block,
            else_block,
            ..
        } => {
            let mut exp = 1;
            let mut ops = 1;
            for s in then_block.statements.iter().chain(&else_block.statements) {
                let (e, o) = count_stmt_cost(s);
                exp += e;
                ops += o;
            }
            (exp, ops)
        }
        _ => (0, 0),
    }
}

fn value_scalar_type(program: &Program, function: &Function, value: Value) -> Option<ScalarType> {
    local_or_const_scalar(&program.types, function, value)
}

fn local_or_const_scalar(types: &[Type], function: &Function, value: Value) -> Option<ScalarType> {
    match value {
        Value::Constant(c) => Some(c.ty()),
        Value::Local(l) => match types.get(function.locals.get(l.index())?.ty.index())? {
            Type::Scalar(s) => Some(*s),
            _ => None,
        },
    }
}

fn ensure_scalar_type(types: &mut Vec<Type>, scalar: ScalarType) -> TypeId {
    if let Some(index) = types.iter().position(|ty| *ty == Type::Scalar(scalar)) {
        TypeId::new(index as u32)
    } else {
        let id = TypeId::new(types.len() as u32);
        types.push(Type::Scalar(scalar));
        id
    }
}

fn alloc_local(
    function: &mut Function,
    ty: TypeId,
    integer_range: Option<crate::IntegerRangeInvariant>,
) -> LocalId {
    let id = LocalId::new(function.locals.len() as u32);
    function.locals.push(Local {
        name: None,
        ty,
        integer_range,
    });
    id
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod wrap_counter_tests;
