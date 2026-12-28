//! Native cost decisions using shared MIR facts. These hints do not change
//! legality, floating-point permissions, or the facts available to alias analysis.
use super::*;
use onda_mir::{BinaryOp, Function, ScalarValue};

impl FunctionEmitter<'_, '_> {
    pub(super) unsafe fn mark_short_memory_loop(&self, branch: LLVMValueRef, body: &Block) {
        // LLVM 21's x86 cost model tail-folds tiny runtime-length copies into
        // masked loads/stores. Their setup and masked memory costs exceed
        // scalar code on measured AVX2 hosts. Leave arithmetic-heavy loops and
        // other targets to their ordinary cost models; SLP remains enabled.
        if !self.module.scalar_short_memory_loops || self.parallel_loop.is_some() {
            return;
        }
        let Some(counted) = onda_mir::counted_loop(body) else {
            return;
        };
        let maximum = match counted.limit {
            Value::Local(local) => self.ranges.local(local).map(|range| range.max()),
            Value::Constant(ScalarValue::I32(limit)) => Some(i64::from(limit)),
            _ => None,
        };
        let short_copy = maximum.is_some_and(|maximum| (1..=7).contains(&maximum))
            && self.loops.nonnegative_induction(counted.index)
            && cheap_memory_body(self.module.program, self.function, counted.body);
        // On AVX2 hosts, LLVM 21 also underestimates `masked.gather` +
        // `masked.load/store` cost on tiny (<= 8) voice/partial inner loops
        // containing conditional state-machine writes (e.g. `DecayEnv`). Keep
        // them scalar while leaving SLP and wider voice banks unaffected.
        let short_branchy_voice = !self.loop_stack.is_empty()
            && matches!(self.function.kind, FunctionKind::Process)
            && maximum.is_some_and(|maximum| (2..=8).contains(&maximum))
            && self.loops.nonnegative_induction(counted.index)
            && !contains_nested_loop(counted.body)
            && contains_branchy_state_writes(self.module.program, counted.body, 0);
        if !short_copy && !short_branchy_voice {
            return;
        }
        let context = self.module.context;
        let mut property = [
            LLVMMDStringInContext2(context, c"llvm.loop.vectorize.enable".as_ptr(), 26),
            LLVMValueAsMetadata(LLVMConstInt(LLVMInt1TypeInContext(context), 0, 0)),
        ];
        let property = LLVMMDNodeInContext2(context, property.as_mut_ptr(), property.len());
        let node = self_referential_metadata_node(context, &[property]);
        let kind = LLVMGetMDKindIDInContext(context, c"llvm.loop".as_ptr(), 9);
        LLVMSetMetadata(branch, kind, LLVMMetadataAsValue(context, node));
    }

    /// Encourage full unrolling of tiny constant-trip-count inner loops inside
    /// `onda_process` (e.g., 4-channel bank/encoder loops with libm calls) so
    /// per-channel smoother arrays promote to SSA PHIs in the outer sample loop.
    pub(super) unsafe fn mark_small_fixed_unroll(&self, branch: LLVMValueRef, body: &Block) {
        if self.parallel_loop.is_some() || !matches!(self.function.kind, FunctionKind::Process) {
            return;
        }
        let kind = LLVMGetMDKindIDInContext(self.module.context, c"llvm.loop".as_ptr(), 9);
        if !LLVMGetMetadata(branch, kind).is_null() {
            return;
        }
        let Some(counted) = onda_mir::counted_loop(body) else {
            return;
        };
        let Value::Constant(ScalarValue::I32(limit)) = counted.limit else {
            return;
        };
        if !(2..=4).contains(&limit)
            || !self.loops.nonnegative_induction(counted.index)
            || counted.body.len() > 200
            || contains_nested_loop(counted.body)
        {
            return;
        }
        let context = self.module.context;
        let mut property = [LLVMMDStringInContext2(
            context,
            c"llvm.loop.unroll.full".as_ptr(),
            21,
        )];
        let property = LLVMMDNodeInContext2(context, property.as_mut_ptr(), property.len());
        let node = self_referential_metadata_node(context, &[property]);
        LLVMSetMetadata(branch, kind, LLVMMetadataAsValue(context, node));
    }

    /// Prevent full scalar unrolling of wide constant-trip-count inner loops
    /// (`limit >= 32`) containing transcendental math (`sin`, `cos`, `exp`,
    /// `log`, `pow`, `tan`, `tanh`, `atan*`) inside `onda_process`. Leaving the
    /// loop rolled lets Stage 3 `LoopVectorize` emit a clean native-width SIMD
    /// loop (`<8 x float>` / `<4 x float>`) without exploding live register
    /// pressure via `<64 x float>` SLP trees and stack spills.
    pub(super) unsafe fn mark_wide_transcendental_loop(&self, branch: LLVMValueRef, body: &Block) {
        if self.loop_stack.is_empty()
            || self.parallel_loop.is_some()
            || !matches!(self.function.kind, FunctionKind::Process)
        {
            return;
        }
        let kind = LLVMGetMDKindIDInContext(self.module.context, c"llvm.loop".as_ptr(), 9);
        if !LLVMGetMetadata(branch, kind).is_null() {
            return;
        }
        let Some(counted) = onda_mir::counted_loop(body) else {
            return;
        };
        let Value::Constant(ScalarValue::I32(limit)) = counted.limit else {
            return;
        };
        let min_limit = self
            .module
            .target_tuning
            .wide_transcendental_unroll_threshold();
        if limit < min_limit
            || !self.loops.nonnegative_induction(counted.index)
            || contains_nested_loop(counted.body)
            || !contains_runtime_transcendental_math(counted.body, counted.index)
        {
            return;
        }
        let context = self.module.context;
        let mut disable = [LLVMMDStringInContext2(
            context,
            c"llvm.loop.unroll.disable".as_ptr(),
            24,
        )];
        let disable_node = LLVMMDNodeInContext2(context, disable.as_mut_ptr(), disable.len());
        let node = self_referential_metadata_node(context, &[disable_node]);
        LLVMSetMetadata(branch, kind, LLVMMetadataAsValue(context, node));
    }

    /// Temporarily defer unrolling of the outer stateful `onda_process` sample
    /// loop during Stage 1 simplification (`thinlto-pre-link<O*>`) so
    /// `settled_loop`, `delay_decouple`, and `loop_distribute` observe a clean
    /// step-1 induction variable even for tiny block sizes while small inner
    /// loops still full-unroll. Cleared before Stage 3 (`default<O*>`).
    pub(super) unsafe fn mark_outer_sample_defer_unroll(&self, branch: LLVMValueRef) {
        if !self.loop_stack.is_empty()
            || self.parallel_loop.is_some()
            || !matches!(self.function.kind, FunctionKind::Process)
            || self.module.layouts.state.size == 0
        {
            return;
        }
        let context = self.module.context;
        let kind = LLVMGetMDKindIDInContext(context, c"llvm.loop".as_ptr(), 9);
        if !LLVMGetMetadata(branch, kind).is_null() {
            return;
        }
        let mut disable = [LLVMMDStringInContext2(
            context,
            c"llvm.loop.unroll.disable".as_ptr(),
            24,
        )];
        let disable_node = LLVMMDNodeInContext2(context, disable.as_mut_ptr(), disable.len());
        let mut tag = [LLVMMDStringInContext2(
            context,
            c"onda.defer_unroll".as_ptr(),
            17,
        )];
        let tag_node = LLVMMDNodeInContext2(context, tag.as_mut_ptr(), tag.len());
        let node = if self.in_settled_fallback {
            let mut fb = [LLVMMDStringInContext2(
                context,
                c"onda.settled_fallback".as_ptr(),
                21,
            )];
            let fb_node = LLVMMDNodeInContext2(context, fb.as_mut_ptr(), fb.len());
            self_referential_metadata_node(context, &[disable_node, tag_node, fb_node])
        } else {
            self_referential_metadata_node(context, &[disable_node, tag_node])
        };
        LLVMSetMetadata(branch, kind, LLVMMetadataAsValue(context, node));
    }
}

/// Returns `true` if any terminator inside `blocks` carries `!llvm.loop`
/// metadata containing the custom marker string `tag`.
pub(super) unsafe fn loop_blocks_have_tag(
    context: LLVMContextRef,
    blocks: &[LLVMBasicBlockRef],
    tag: &str,
) -> bool {
    let kind = LLVMGetMDKindIDInContext(context, c"llvm.loop".as_ptr(), 9);
    for &bb in blocks {
        let term = LLVMGetBasicBlockTerminator(bb);
        if !term.is_null() {
            let md = LLVMGetMetadata(term, kind);
            if !md.is_null() && md_contains_tag(md, tag) {
                return true;
            }
        }
    }
    false
}

/// Attach a custom string tag (e.g. `"onda.skip_settled_versioning"`) to the
/// `!llvm.loop` metadata on `term`, preserving any existing loop properties.
pub(super) unsafe fn add_loop_metadata_tag(context: LLVMContextRef, term: LLVMValueRef, tag: &str) {
    if term.is_null() {
        return;
    }
    let kind = LLVMGetMDKindIDInContext(context, c"llvm.loop".as_ptr(), 9);
    let existing = LLVMGetMetadata(term, kind);
    if !existing.is_null() && md_contains_tag(existing, tag) {
        return;
    }
    let mut props: Vec<LLVMMetadataRef> = Vec::new();
    if !existing.is_null() {
        let n = LLVMGetMDNodeNumOperands(existing) as usize;
        if n > 1 {
            let mut ops = vec![std::ptr::null_mut(); n];
            LLVMGetMDNodeOperands(existing, ops.as_mut_ptr());
            for op in ops.into_iter().skip(1) {
                if !op.is_null() {
                    props.push(LLVMValueAsMetadata(op));
                }
            }
        }
    }
    let mut tag_str = [LLVMMDStringInContext2(
        context,
        tag.as_ptr().cast(),
        tag.len(),
    )];
    let tag_node = LLVMMDNodeInContext2(context, tag_str.as_mut_ptr(), tag_str.len());
    props.push(tag_node);
    let node = self_referential_metadata_node(context, &props);
    LLVMSetMetadata(term, kind, LLVMMetadataAsValue(context, node));
}

/// Attach `llvm.loop.vectorize.enable = true`, `llvm.loop.vectorize.width = width`,
/// and `llvm.loop.interleave.count = 1` to `term`, preserving unrelated loop properties.
pub(super) unsafe fn set_loop_vectorize_width(
    context: LLVMContextRef,
    term: LLVMValueRef,
    width: u32,
) {
    if term.is_null() {
        return;
    }
    let kind = LLVMGetMDKindIDInContext(context, c"llvm.loop".as_ptr(), 9);
    let existing = LLVMGetMetadata(term, kind);
    let mut props = if !existing.is_null() {
        filter_loop_md_properties(existing, |name| {
            !matches!(
                name,
                "llvm.loop.vectorize.enable"
                    | "llvm.loop.vectorize.width"
                    | "llvm.loop.interleave.count"
            )
        })
    } else {
        Vec::new()
    };
    let mut enable_ops = [
        LLVMMDStringInContext2(context, c"llvm.loop.vectorize.enable".as_ptr(), 26),
        LLVMValueAsMetadata(LLVMConstInt(LLVMInt1TypeInContext(context), 1, 0)),
    ];
    props.push(LLVMMDNodeInContext2(
        context,
        enable_ops.as_mut_ptr(),
        enable_ops.len(),
    ));
    let mut width_ops = [
        LLVMMDStringInContext2(context, c"llvm.loop.vectorize.width".as_ptr(), 25),
        LLVMValueAsMetadata(LLVMConstInt(
            LLVMInt32TypeInContext(context),
            u64::from(width),
            0,
        )),
    ];
    props.push(LLVMMDNodeInContext2(
        context,
        width_ops.as_mut_ptr(),
        width_ops.len(),
    ));
    let mut ic_ops = [
        LLVMMDStringInContext2(context, c"llvm.loop.interleave.count".as_ptr(), 26),
        LLVMValueAsMetadata(LLVMConstInt(LLVMInt32TypeInContext(context), 1, 0)),
    ];
    props.push(LLVMMDNodeInContext2(
        context,
        ic_ops.as_mut_ptr(),
        ic_ops.len(),
    ));
    let node = self_referential_metadata_node(context, &props);
    LLVMSetMetadata(term, kind, LLVMMetadataAsValue(context, node));
}

/// Remove temporary `onda.defer_unroll` metadata from loop terminators before
/// final `default<O*>` optimization, preserving any unrelated loop metadata
/// (such as `llvm.loop.unroll.disable` on wide transcendental loops or
/// `llvm.loop.isvectorized` on Stage-2 vectorized loops).
pub(super) unsafe fn clear_deferred_unroll_metadata(module: LLVMModuleRef) {
    let context = LLVMGetModuleContext(module);
    let kind = LLVMGetMDKindIDInContext(context, c"llvm.loop".as_ptr(), 9);
    let mut func = LLVMGetFirstFunction(module);
    while !func.is_null() {
        if LLVMIsDeclaration(func) == 0 {
            let mut bb = LLVMGetFirstBasicBlock(func);
            while !bb.is_null() {
                let term = LLVMGetBasicBlockTerminator(bb);
                if !term.is_null() {
                    let md = LLVMGetMetadata(term, kind);
                    if !md.is_null() && md_contains_tag(md, "onda.defer_unroll") {
                        let kept = filter_loop_md_properties(md, |name| {
                            !matches!(
                                name,
                                "llvm.loop.unroll.disable"
                                    | "onda.defer_unroll"
                                    | "onda.settled_fallback"
                            )
                        });
                        if kept.is_empty() {
                            LLVMSetMetadata(term, kind, std::ptr::null_mut());
                        } else {
                            let node = self_referential_metadata_node(context, &kept);
                            LLVMSetMetadata(term, kind, LLVMMetadataAsValue(context, node));
                        }
                    }
                }
                bb = LLVMGetNextBasicBlock(bb);
            }
        }
        func = LLVMGetNextFunction(func);
    }
}

unsafe fn filter_loop_md_properties(
    md_val: LLVMValueRef,
    keep: impl Fn(&str) -> bool,
) -> Vec<LLVMMetadataRef> {
    let n = LLVMGetMDNodeNumOperands(md_val) as usize;
    if n <= 1 {
        return Vec::new();
    }
    let mut ops = vec![std::ptr::null_mut(); n];
    LLVMGetMDNodeOperands(md_val, ops.as_mut_ptr());
    let mut kept = Vec::new();
    for op in ops.into_iter().skip(1) {
        if op.is_null() {
            continue;
        }
        let sub_n = LLVMGetMDNodeNumOperands(op) as usize;
        let mut keep_op = true;
        if sub_n >= 1 {
            let mut sub_ops = vec![std::ptr::null_mut(); sub_n];
            LLVMGetMDNodeOperands(op, sub_ops.as_mut_ptr());
            let mut len = 0u32;
            let ptr = LLVMGetMDString(sub_ops[0], &mut len);
            if !ptr.is_null() {
                if let Ok(s) =
                    std::str::from_utf8(std::slice::from_raw_parts(ptr.cast::<u8>(), len as usize))
                {
                    keep_op = keep(s);
                }
            }
        }
        if keep_op {
            kept.push(LLVMValueAsMetadata(op));
        }
    }
    kept
}

unsafe fn md_contains_tag(md_val: LLVMValueRef, tag: &str) -> bool {
    let n = LLVMGetMDNodeNumOperands(md_val) as usize;
    if n == 0 {
        return false;
    }
    let mut ops = vec![std::ptr::null_mut(); n];
    LLVMGetMDNodeOperands(md_val, ops.as_mut_ptr());
    for op in ops.into_iter().skip(1) {
        if op.is_null() {
            continue;
        }
        let sub_n = LLVMGetMDNodeNumOperands(op) as usize;
        if sub_n == 1 {
            let mut sub_ops = [std::ptr::null_mut(); 1];
            LLVMGetMDNodeOperands(op, sub_ops.as_mut_ptr());
            let mut len = 0u32;
            let ptr = LLVMGetMDString(sub_ops[0], &mut len);
            if !ptr.is_null() {
                let s =
                    std::str::from_utf8(std::slice::from_raw_parts(ptr.cast::<u8>(), len as usize));
                if s == Ok(tag) {
                    return true;
                }
            }
        }
    }
    false
}

fn is_transcendental_intrinsic(intrinsic: onda_mir::Intrinsic) -> bool {
    matches!(
        intrinsic,
        onda_mir::Intrinsic::Sin
            | onda_mir::Intrinsic::Cos
            | onda_mir::Intrinsic::Tan
            | onda_mir::Intrinsic::Tanh
            | onda_mir::Intrinsic::Exp
            | onda_mir::Intrinsic::Log
            | onda_mir::Intrinsic::Pow
            | onda_mir::Intrinsic::Atan
            | onda_mir::Intrinsic::Atan2
    )
}

fn count_local_writes(
    statements: &[onda_mir::Statement],
    in_branch: bool,
    counts: &mut std::collections::HashMap<onda_mir::LocalId, usize>,
    branch_written: &mut std::collections::HashSet<onda_mir::LocalId>,
) {
    for stmt in statements {
        match &stmt.kind {
            StatementKind::Assign { destination, .. } => {
                if let onda_mir::PlaceBase::Local(local) = destination.base {
                    *counts.entry(local).or_insert(0) += 1;
                    if in_branch || !destination.projections.is_empty() {
                        branch_written.insert(local);
                    }
                }
            }
            StatementKind::Call { results, args, .. } => {
                for &local in results {
                    *counts.entry(local).or_insert(0) += 1;
                    branch_written.insert(local);
                }
                for arg in args {
                    if let onda_mir::CallArgument::Place(place)
                    | onda_mir::CallArgument::ArrayWindow { array: place, .. } = arg
                    {
                        if let onda_mir::PlaceBase::Local(local) = place.base {
                            *counts.entry(local).or_insert(0) += 1;
                            branch_written.insert(local);
                        }
                    }
                }
            }
            StatementKind::If {
                then_block,
                else_block,
                ..
            } => {
                count_local_writes(&then_block.statements, true, counts, branch_written);
                count_local_writes(&else_block.statements, true, counts, branch_written);
            }
            StatementKind::Loop { body } => {
                count_local_writes(&body.statements, true, counts, branch_written);
            }
            _ => {}
        }
    }
}

fn value_is_index_pure(
    value: Value,
    index_pure: &std::collections::HashSet<onda_mir::LocalId>,
) -> bool {
    match value {
        Value::Constant(_) => true,
        Value::Local(local) => index_pure.contains(&local),
    }
}

fn rvalue_is_index_pure(
    rvalue: &Rvalue,
    index_pure: &std::collections::HashSet<onda_mir::LocalId>,
) -> bool {
    match rvalue {
        Rvalue::Use(v) => value_is_index_pure(*v, index_pure),
        Rvalue::Load(place) if place.projections.is_empty() => {
            matches!(place.base, onda_mir::PlaceBase::Local(local) if index_pure.contains(&local))
        }
        Rvalue::Unary { operand, .. } => value_is_index_pure(*operand, index_pure),
        Rvalue::Binary { lhs, rhs, .. } | Rvalue::Compare { lhs, rhs, .. } => {
            value_is_index_pure(*lhs, index_pure) && value_is_index_pure(*rhs, index_pure)
        }
        Rvalue::Cast { value, .. } => value_is_index_pure(*value, index_pure),
        Rvalue::Intrinsic { args, .. } => args.iter().all(|v| value_is_index_pure(*v, index_pure)),
        _ => false,
    }
}

/// Returns `true` if `statements` contains a transcendental math call whose
/// arguments depend on runtime/state data (not purely constants and the loop
/// induction variable `index`). Index-only transcendentals (e.g. fixed panning
/// or modal phase tables `sin(f32(i) * c0 + c1)`) constant-fold to zero runtime
/// cost when LLVM unrolls the loop, so keeping them rolled would cause a ~10x
/// slowdown.
fn contains_runtime_transcendental_math(
    statements: &[onda_mir::Statement],
    index: onda_mir::LocalId,
) -> bool {
    let mut counts = std::collections::HashMap::new();
    let mut branch_written = std::collections::HashSet::new();
    count_local_writes(statements, false, &mut counts, &mut branch_written);

    let mut index_pure = std::collections::HashSet::new();
    index_pure.insert(index);

    fn scan(
        statements: &[onda_mir::Statement],
        in_branch: bool,
        counts: &std::collections::HashMap<onda_mir::LocalId, usize>,
        branch_written: &std::collections::HashSet<onda_mir::LocalId>,
        index_pure: &mut std::collections::HashSet<onda_mir::LocalId>,
    ) -> bool {
        for stmt in statements {
            match &stmt.kind {
                StatementKind::Assign { destination, value } => {
                    if let Rvalue::Intrinsic { intrinsic, args } = value {
                        if is_transcendental_intrinsic(*intrinsic)
                            && !args.iter().all(|v| value_is_index_pure(*v, index_pure))
                        {
                            return true;
                        }
                    }
                    if !in_branch {
                        if let onda_mir::PlaceBase::Local(dst) = destination.base {
                            if destination.projections.is_empty()
                                && !branch_written.contains(&dst)
                                && counts.get(&dst).copied().unwrap_or(0) == 1
                                && rvalue_is_index_pure(value, index_pure)
                            {
                                index_pure.insert(dst);
                            }
                        }
                    }
                }
                StatementKind::If {
                    then_block,
                    else_block,
                    ..
                } if scan(
                    &then_block.statements,
                    true,
                    counts,
                    branch_written,
                    index_pure,
                ) || scan(
                    &else_block.statements,
                    true,
                    counts,
                    branch_written,
                    index_pure,
                ) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    scan(statements, false, &counts, &branch_written, &mut index_pure)
}

fn contains_nested_loop(statements: &[onda_mir::Statement]) -> bool {
    for stmt in statements {
        match &stmt.kind {
            StatementKind::Loop { .. } => return true,
            StatementKind::If {
                then_block,
                else_block,
                ..
            } if contains_nested_loop(&then_block.statements)
                || contains_nested_loop(&else_block.statements) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn contains_branchy_state_writes(
    program: &Program,
    statements: &[onda_mir::Statement],
    depth: usize,
) -> bool {
    if depth > 4 {
        return false;
    }
    let mut masked_writes = 0usize;
    for stmt in statements {
        match &stmt.kind {
            StatementKind::If {
                then_block,
                else_block,
                ..
            } => {
                let mut then_bases = std::collections::HashSet::new();
                let mut else_bases = std::collections::HashSet::new();
                let mut nested_if_writes = false;
                collect_branch_state_writes(
                    program,
                    &then_block.statements,
                    depth + 1,
                    &mut then_bases,
                    &mut nested_if_writes,
                );
                collect_branch_state_writes(
                    program,
                    &else_block.statements,
                    depth + 1,
                    &mut else_bases,
                    &mut nested_if_writes,
                );
                // Nested conditional state writes (e.g. multi-stage envelope
                // state machines like `DecayEnv`) or an `if` that writes >= 2
                // distinct state slots produce expensive masked gathers/stores
                // when vectorized on narrow AVX2 loops. A simple `if/else` that
                // updates the same single state slot on both sides lowers to a
                // branchless `select` + unconditional store and stays vectorizable.
                let mut union_bases = then_bases.clone();
                union_bases.extend(else_bases.iter().copied());
                if nested_if_writes || union_bases.len() >= 2 {
                    return true;
                }
                if then_bases != else_bases {
                    masked_writes += 1;
                    if masked_writes >= 2 {
                        return true;
                    }
                }
            }
            StatementKind::Call { function, .. } => {
                if let Some(callee) = program.functions.get(function.index()) {
                    if contains_branchy_state_writes(program, &callee.body.statements, depth + 1) {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

fn state_base_key(base: onda_mir::PlaceBase) -> Option<(u8, usize)> {
    match base {
        onda_mir::PlaceBase::State(id) => Some((0, id.index())),
        onda_mir::PlaceBase::Parameter(id) => Some((1, id.index())),
        _ => None,
    }
}

fn collect_branch_state_writes(
    program: &Program,
    statements: &[onda_mir::Statement],
    depth: usize,
    bases: &mut std::collections::HashSet<(u8, usize)>,
    nested_if_writes: &mut bool,
) {
    if depth > 4 || *nested_if_writes || bases.len() >= 2 {
        return;
    }
    for stmt in statements {
        match &stmt.kind {
            StatementKind::Assign { destination, .. } => {
                if let Some(key) = state_base_key(destination.base) {
                    bases.insert(key);
                }
            }
            StatementKind::If {
                then_block,
                else_block,
                ..
            } => {
                let mut sub_bases = std::collections::HashSet::new();
                collect_branch_state_writes(
                    program,
                    &then_block.statements,
                    depth + 1,
                    &mut sub_bases,
                    nested_if_writes,
                );
                collect_branch_state_writes(
                    program,
                    &else_block.statements,
                    depth + 1,
                    &mut sub_bases,
                    nested_if_writes,
                );
                if !sub_bases.is_empty() {
                    *nested_if_writes = true;
                    bases.extend(sub_bases);
                }
            }
            StatementKind::Call { function, .. } => {
                if let Some(callee) = program.functions.get(function.index()) {
                    collect_branch_state_writes(
                        program,
                        &callee.body.statements,
                        depth + 1,
                        bases,
                        nested_if_writes,
                    );
                }
            }
            _ => {}
        }
    }
}

fn cheap_memory_body(program: &Program, function: &Function, body: &[onda_mir::Statement]) -> bool {
    let mut reads = 0;
    let mut writes = 0;
    for statement in body {
        match &statement.kind {
            StatementKind::Assign {
                destination:
                    Place {
                        base: onda_mir::PlaceBase::Local(local),
                        projections,
                    },
                value,
            } if projections.is_empty() => match value {
                Rvalue::SliceLoad { .. } => reads += 1,
                Rvalue::Use(_) | Rvalue::SliceLen(_) => {}
                Rvalue::Binary { op, .. }
                    if !matches!(op, BinaryOp::Divide | BinaryOp::Remainder)
                        && matches!(
                            program.types[function.locals[local.index()].ty.index()],
                            Type::Scalar(ScalarType::I32 | ScalarType::I64)
                        ) => {}
                Rvalue::Cast { .. } | Rvalue::Compare { .. } | Rvalue::NormalizeIndex { .. }
                    if matches!(
                        program.types[function.locals[local.index()].ty.index()],
                        Type::Scalar(ScalarType::I32 | ScalarType::I64 | ScalarType::Bool)
                    ) => {}
                _ => return false,
            },
            StatementKind::SliceStore { .. } => writes += 1,
            _ => return false,
        }
    }
    reads > 0 && writes > 0
}
