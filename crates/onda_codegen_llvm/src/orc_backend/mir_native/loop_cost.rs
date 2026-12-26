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
        if !maximum.is_some_and(|maximum| (1..=7).contains(&maximum))
            || !self.loops.nonnegative_induction(counted.index)
            || !cheap_memory_body(self.module.program, self.function, counted.body)
        {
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
            || !contains_transcendental_math(counted.body)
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
    /// loop during Stage 1 canonicalization so `settled_loop` and
    /// `loop_distribute` always observe a clean step-1 induction variable while
    /// small inner loops (`for i in 0..4/8/16`) still full-unroll. Cleared
    /// before Stage 3 (`default<O3>`).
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

/// Remove temporary `onda.defer_unroll` loop metadata from `onda_process*`
/// terminators before final `default<O3>` optimization (or for non-O2/O3 builds).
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
                        LLVMSetMetadata(term, kind, std::ptr::null_mut());
                    }
                }
                bb = LLVMGetNextBasicBlock(bb);
            }
        }
        func = LLVMGetNextFunction(func);
    }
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

fn contains_transcendental_math(statements: &[onda_mir::Statement]) -> bool {
    for stmt in statements {
        match &stmt.kind {
            StatementKind::Assign {
                value:
                    Rvalue::Intrinsic {
                        intrinsic:
                            onda_mir::Intrinsic::Sin
                            | onda_mir::Intrinsic::Cos
                            | onda_mir::Intrinsic::Tan
                            | onda_mir::Intrinsic::Tanh
                            | onda_mir::Intrinsic::Exp
                            | onda_mir::Intrinsic::Log
                            | onda_mir::Intrinsic::Pow
                            | onda_mir::Intrinsic::Atan
                            | onda_mir::Intrinsic::Atan2,
                        ..
                    },
                ..
            } => {
                return true;
            }
            StatementKind::If {
                then_block,
                else_block,
                ..
            } if contains_transcendental_math(&then_block.statements)
                || contains_transcendental_math(&else_block.statements) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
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
