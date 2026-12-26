//! Chunked SCC sample-loop distribution for LLVM IR (`onda_process*`).
//!
//! Runs after inlining, SROA, state promotion, and settled-smoother versioning
//! (while sample loops are still unvectorized scalar SSA). Computes Tarjan's
//! strongly connected components over each single-block sample loop's SSA and
//! memory dependence graph, then tiles the loop into L1-resident 64-sample
//! chunks (`[64 x T]`, 32-byte aligned stack buffers) to:
//!
//! 1. Decouple heavy acyclic pointwise math (`sin`, `cos`, `tan`, `tanh`,
//!    `exp`, `log`, `pow`, waveshapers, mixers) from cheap scalar recurrences
//!    (phasors, smoothers, filters, delay lines) so LLVM's `LoopVectorize`
//!    emits full-width AVX2/NEON SIMD with `llvm.loop.parallel_accesses`.
//! 2. Partition high-register-pressure multi-band filter loops (e.g.
//!    `filter_bank`, `peq10`, `frenchbell`) into register-clean stages
//!    (`<= MAX_STAGE_PHIS` live states per stage) so LLVM LICM promotes every
//!    stage's state slots into registers without stack spilling.
//!
//! Uses only the portable LLVM-C API (`llvm_sys`).
use std::collections::{HashMap, HashSet};
use std::ffi::CString;

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target_machine::{LLVMCodeGenOptLevel, LLVMTargetMachineRef};
use llvm_sys::transforms::pass_builder::*;
use llvm_sys::{
    LLVMFastMathAllowReassoc, LLVMFastMathAllowReciprocal, LLVMIntPredicate, LLVMOpcode,
    LLVMTypeKind,
};

use super::codegen_diagnostic;
use super::inline_math::mark_likely_branch;
use super::llvm_ir_utils::{
    has_external_uses_outside_blocks, is_process_function, state_array_byte_range,
};
use super::loop_metadata::ParallelLoop;
use super::settled_loop::{
    can_wire_exit_edge, constant_state_offset, expand_vector_reductions_in_block,
    find_innermost_loops, fn_name, header_phis, is_defined_in_loop, is_pure_math_callee_name,
    is_volatile_or_atomic, phi_incoming_for, redirect_terminator_target, replace_phi_incoming_edge,
    scalar_or_vec_byte_size, wire_exit_edge, SimpleLoop,
};
use super::target_tuning::TargetTuning;
use crate::MirCodegenError;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CanonicalLatchKind {
    Eq,
    Signed,
    Unsigned,
}

#[derive(Clone, Copy)]
pub(super) struct CanonicalIv {
    pub phi: LLVMValueRef,
    pub ty: LLVMTypeRef,
    pub init: LLVMValueRef,
    pub back: LLVMValueRef,
    pub end: LLVMValueRef,
    pub latch_cmp: LLVMValueRef,
    pub latch_br: LLVMValueRef,
    pub latch_kind: CanonicalLatchKind,
}

impl CanonicalIv {
    /// Returns true if `init` and `end` are integer constants proven to produce
    /// at least one iteration under `latch_kind`'s comparison semantics.
    pub(super) unsafe fn is_proven_positive(&self) -> bool {
        if LLVMIsAConstantInt(self.init).is_null() || LLVMIsAConstantInt(self.end).is_null() {
            return false;
        }
        match self.latch_kind {
            CanonicalLatchKind::Signed => {
                LLVMConstIntGetSExtValue(self.init) < LLVMConstIntGetSExtValue(self.end)
            }
            CanonicalLatchKind::Unsigned => {
                LLVMConstIntGetZExtValue(self.init) < LLVMConstIntGetZExtValue(self.end)
            }
            CanonicalLatchKind::Eq => {
                LLVMConstIntGetZExtValue(self.init) != LLVMConstIntGetZExtValue(self.end)
            }
        }
    }

    /// Returns true if `init` and `end` are integer constants whose exact trip
    /// count is a nonzero multiple of `chunk_size`.
    pub(super) unsafe fn is_exact_chunk_multiple(&self, chunk_size: u64) -> bool {
        if chunk_size == 0
            || LLVMIsAConstantInt(self.init).is_null()
            || LLVMIsAConstantInt(self.end).is_null()
        {
            return false;
        }
        let trips = match self.latch_kind {
            CanonicalLatchKind::Signed => {
                let s = LLVMConstIntGetSExtValue(self.init);
                let e = LLVMConstIntGetSExtValue(self.end);
                if e <= s {
                    return false;
                }
                (i128::from(e) - i128::from(s)) as u64
            }
            CanonicalLatchKind::Unsigned | CanonicalLatchKind::Eq => {
                let s = LLVMConstIntGetZExtValue(self.init);
                let e = LLVMConstIntGetZExtValue(self.end);
                if e <= s {
                    return false;
                }
                e - s
            }
        };
        trips >= chunk_size && trips.is_multiple_of(chunk_size)
    }

    /// Build a runtime `i1` guard proving that the loop executes `end - init >= 1`
    /// iterations (excluding post-tested loops entered with `end <= init`).
    pub(super) unsafe fn build_positive_trip_guard(&self, b: LLVMBuilderRef) -> LLVMValueRef {
        let pred = match self.latch_kind {
            CanonicalLatchKind::Signed => LLVMIntPredicate::LLVMIntSLT,
            CanonicalLatchKind::Unsigned => LLVMIntPredicate::LLVMIntULT,
            CanonicalLatchKind::Eq => LLVMIntPredicate::LLVMIntNE,
        };
        LLVMBuildICmp(b, pred, self.init, self.end, c"iv.pos".as_ptr())
    }

    /// Add an induction offset/step to a rewritten IV value, preserving `nsw`
    /// only when the loop's signed latch guarantees no signed wraparound.
    pub(super) unsafe fn build_iv_add(
        &self,
        b: LLVMBuilderRef,
        lhs: LLVMValueRef,
        rhs: LLVMValueRef,
        name: &std::ffi::CStr,
    ) -> LLVMValueRef {
        if self.latch_kind == CanonicalLatchKind::Signed {
            LLVMBuildNSWAdd(b, lhs, rhs, name.as_ptr())
        } else {
            LLVMBuildAdd(b, lhs, rhs, name.as_ptr())
        }
    }

    /// Returns true if `self.back` is referenced inside `orig_bb` by any
    /// instruction outside the loop IV skeleton (`self.phi`, `self.latch_cmp`).
    pub(super) unsafe fn back_used_in_body(&self, orig_bb: LLVMBasicBlockRef) -> bool {
        let mut u = LLVMGetFirstUse(self.back);
        while !u.is_null() {
            let ui = LLVMIsAInstruction(LLVMGetUser(u));
            if !ui.is_null()
                && LLVMGetInstructionParent(ui) == orig_bb
                && ui != self.phi
                && ui != self.latch_cmp
            {
                return true;
            }
            u = LLVMGetNextUse(u);
        }
        false
    }

    /// Map `self.phi -> mapped_iv` into `val_map`, and when `self.back` has
    /// in-body users in `orig_bb`, also materialize and map `self.back ->
    /// mapped_iv + 1` so cloned instructions never retain stale references to
    /// `self.back` in `orig_bb`.
    pub(super) unsafe fn insert_mapped(
        &self,
        b: LLVMBuilderRef,
        orig_bb: LLVMBasicBlockRef,
        mapped_iv: LLVMValueRef,
        val_map: &mut HashMap<LLVMValueRef, LLVMValueRef>,
    ) {
        val_map.insert(self.phi, mapped_iv);
        if self.back_used_in_body(orig_bb) {
            let one = LLVMConstInt(self.ty, 1, 0);
            let mapped_back = self.build_iv_add(b, mapped_iv, one, c"iv.next");
            val_map.insert(self.back, mapped_back);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MemAccess {
    ReadOnly,
    AudioInput {
        base: LLVMValueRef,
        elem_bytes: u64,
        offset: Option<LLVMValueRef>,
    },
    AudioOutput {
        base: LLVMValueRef,
        elem_bytes: u64,
        offset: Option<LLVMValueRef>,
    },
    StateRegion {
        root_off: i64,
        byte_len: i64,
    },
    LocalAlloca(LLVMValueRef),
    Unknown,
}

unsafe fn is_bufferable_type(ty: LLVMTypeRef) -> bool {
    match LLVMGetTypeKind(ty) {
        LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind => true,
        LLVMTypeKind::LLVMIntegerTypeKind => matches!(LLVMGetIntTypeWidth(ty), 8 | 16 | 32 | 64),
        LLVMTypeKind::LLVMVectorTypeKind => {
            let elem = LLVMGetElementType(ty);
            matches!(
                LLVMGetTypeKind(elem),
                LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind
            ) || (LLVMGetTypeKind(elem) == LLVMTypeKind::LLVMIntegerTypeKind
                && matches!(LLVMGetIntTypeWidth(elem), 8 | 16 | 32 | 64))
        }
        _ => false,
    }
}

pub(super) unsafe fn match_canonical_iv(lp: &SimpleLoop) -> Option<CanonicalIv> {
    if lp.blocks.len() != 1 || lp.header != lp.latch || lp.exit_from != lp.latch {
        return None;
    }
    let bb = lp.header;
    let latch_br = LLVMGetBasicBlockTerminator(bb);
    if latch_br.is_null()
        || LLVMGetInstructionOpcode(latch_br) != LLVMOpcode::LLVMBr
        || LLVMGetNumSuccessors(latch_br) != 2
    {
        return None;
    }
    let cond = LLVMGetCondition(latch_br);
    let latch_cmp = LLVMIsAInstruction(cond);
    if latch_cmp.is_null()
        || LLVMGetInstructionOpcode(latch_cmp) != LLVMOpcode::LLVMICmp
        || LLVMGetInstructionParent(latch_cmp) != bb
    {
        return None;
    }
    // Rewriting passes omit `latch_cmp` and rebuild their own loop exit check,
    // so require `latch_br` to be `latch_cmp`'s sole user (neither in-block
    // CSE'd users nor external uses).
    let first_cmp_use = LLVMGetFirstUse(latch_cmp);
    if first_cmp_use.is_null()
        || !LLVMGetNextUse(first_cmp_use).is_null()
        || LLVMGetUser(first_cmp_use) != latch_br
    {
        return None;
    }
    let pred = LLVMGetICmpPredicate(latch_cmp);
    let c0 = LLVMGetOperand(latch_cmp, 0);
    let c1 = LLVMGetOperand(latch_cmp, 1);

    for phi in header_phis(bb) {
        let ty = LLVMTypeOf(phi);
        if LLVMGetTypeKind(ty) != LLVMTypeKind::LLVMIntegerTypeKind {
            continue;
        }
        let width = LLVMGetIntTypeWidth(ty);
        if width != 32 && width != 64 {
            continue;
        }
        let Some(init) = phi_incoming_for(phi, lp.preheader) else {
            continue;
        };
        let Some(back) = phi_incoming_for(phi, bb) else {
            continue;
        };
        let back_inst = LLVMIsAInstruction(back);
        if back_inst.is_null()
            || LLVMGetInstructionOpcode(back_inst) != LLVMOpcode::LLVMAdd
            || LLVMGetInstructionParent(back_inst) != bb
        {
            continue;
        }
        let a0 = LLVMGetOperand(back_inst, 0);
        let a1 = LLVMGetOperand(back_inst, 1);
        let is_unit_step =
            (a0 == phi && !LLVMIsAConstantInt(a1).is_null() && LLVMConstIntGetSExtValue(a1) == 1)
                || (a1 == phi
                    && !LLVMIsAConstantInt(a0).is_null()
                    && LLVMConstIntGetSExtValue(a0) == 1);
        if !is_unit_step {
            continue;
        }

        // Check `back == end` (exit on true if !continue_on_true) or `back < end` etc.
        let (end_val, latch_kind) = if c0 == back && !is_defined_in_loop(c1, &lp.block_set) {
            let kind = match pred {
                LLVMIntPredicate::LLVMIntEQ if !lp.continue_on_true => Some(CanonicalLatchKind::Eq),
                LLVMIntPredicate::LLVMIntNE if lp.continue_on_true => Some(CanonicalLatchKind::Eq),
                LLVMIntPredicate::LLVMIntULT if lp.continue_on_true => {
                    Some(CanonicalLatchKind::Unsigned)
                }
                LLVMIntPredicate::LLVMIntUGE if !lp.continue_on_true => {
                    Some(CanonicalLatchKind::Unsigned)
                }
                LLVMIntPredicate::LLVMIntSLT if lp.continue_on_true => {
                    Some(CanonicalLatchKind::Signed)
                }
                LLVMIntPredicate::LLVMIntSGE if !lp.continue_on_true => {
                    Some(CanonicalLatchKind::Signed)
                }
                _ => None,
            };
            (c1, kind)
        } else if c1 == back && !is_defined_in_loop(c0, &lp.block_set) {
            let kind = match pred {
                LLVMIntPredicate::LLVMIntEQ if !lp.continue_on_true => Some(CanonicalLatchKind::Eq),
                LLVMIntPredicate::LLVMIntNE if lp.continue_on_true => Some(CanonicalLatchKind::Eq),
                LLVMIntPredicate::LLVMIntUGT if lp.continue_on_true => {
                    Some(CanonicalLatchKind::Unsigned)
                }
                LLVMIntPredicate::LLVMIntULE if !lp.continue_on_true => {
                    Some(CanonicalLatchKind::Unsigned)
                }
                LLVMIntPredicate::LLVMIntSGT if lp.continue_on_true => {
                    Some(CanonicalLatchKind::Signed)
                }
                LLVMIntPredicate::LLVMIntSLE if !lp.continue_on_true => {
                    Some(CanonicalLatchKind::Signed)
                }
                _ => None,
            };
            (c0, kind)
        } else {
            continue;
        };
        let Some(latch_kind) = latch_kind else {
            continue;
        };

        return Some(CanonicalIv {
            phi,
            ty,
            init,
            back,
            end: end_val,
            latch_cmp,
            latch_br,
            latch_kind,
        });
    }
    None
}

pub(super) unsafe fn root_pointer(mut ptr: LLVMValueRef) -> LLVMValueRef {
    for _ in 0..16 {
        let inst = LLVMIsAInstruction(ptr);
        if inst.is_null() {
            return ptr;
        }
        match LLVMGetInstructionOpcode(inst) {
            LLVMOpcode::LLVMGetElementPtr
            | LLVMOpcode::LLVMBitCast
            | LLVMOpcode::LLVMAddrSpaceCast => {
                ptr = LLVMGetOperand(inst, 0);
            }
            _ => return ptr,
        }
    }
    ptr
}

pub(super) unsafe fn classify_mem_access(
    inst: LLVMValueRef,
    is_store: bool,
    iv: LLVMValueRef,
    lp: &SimpleLoop,
    state_param: LLVMValueRef,
    param_param: LLVMValueRef,
) -> Option<MemAccess> {
    if is_volatile_or_atomic(inst) {
        return None;
    }
    let ptr = LLVMGetOperand(inst, if is_store { 1 } else { 0 });
    let val_ty = if is_store {
        LLVMTypeOf(LLVMGetOperand(inst, 0))
    } else {
        LLVMTypeOf(inst)
    };
    let elem_bytes = scalar_or_vec_byte_size(val_ty)? as u64;

    // 1. Constant global or read-only parameter storage.
    let root = root_pointer(ptr);
    if !is_store {
        if !LLVMIsAGlobalVariable(root).is_null() && LLVMIsGlobalConstant(root) != 0 {
            return Some(MemAccess::ReadOnly);
        }
        if !param_param.is_null() && root == param_param {
            return Some(MemAccess::ReadOnly);
        }
    }

    // 2. State storage (`state_param` + constant offset, scalar or fixed array).
    if root == state_param {
        if let Some(off) = constant_state_offset(ptr, state_param) {
            return Some(MemAccess::StateRegion {
                root_off: off,
                byte_len: elem_bytes as i64,
            });
        }
        // Check `gep inbounds [N x T], base_state_ptr, 0, dyn_idx` (e.g. delay line).
        if let Some((lo, hi)) = state_array_byte_range(ptr, state_param) {
            return Some(MemAccess::StateRegion {
                root_off: lo,
                byte_len: hi - lo,
            });
        }
        return Some(MemAccess::Unknown);
    }

    // 3. Stack `alloca`.
    if !LLVMIsAAllocaInst(root).is_null() {
        return Some(MemAccess::LocalAlloca(root));
    }

    // 4. Linearly-indexed loop-invariant channel pointer (`gep T, base, iv` or `gep T, base, add(inv, iv)`).
    //    Ensure `base` cannot alias `state_param` or a local stack `alloca`
    //    (e.g. a hoisted `select`/`phi` between local arrays or a slice pointer loaded from an alloca).
    let gep = LLVMIsAInstruction(ptr);
    if !gep.is_null()
        && LLVMGetInstructionOpcode(gep) == LLVMOpcode::LLVMGetElementPtr
        && LLVMGetNumOperands(gep) == 2
    {
        let base = LLVMGetOperand(gep, 0);
        let idx = LLVMGetOperand(gep, 1);
        let idx_offset = if idx == iv {
            Some(None)
        } else {
            let idx_inst = LLVMIsAInstruction(idx);
            if !idx_inst.is_null()
                && LLVMGetInstructionParent(idx_inst) == lp.header
                && LLVMGetInstructionOpcode(idx_inst) == LLVMOpcode::LLVMAdd
            {
                let a = LLVMGetOperand(idx_inst, 0);
                let b = LLVMGetOperand(idx_inst, 1);
                if a == iv && !is_defined_in_loop(b, &lp.block_set) {
                    Some(Some(b))
                } else if b == iv && !is_defined_in_loop(a, &lp.block_set) {
                    Some(Some(a))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(offset) = idx_offset {
            if !is_defined_in_loop(base, &lp.block_set)
                && !pointer_may_alias_state_or_alloca(base, state_param, 8)
            {
                if let Some(gep_bytes) = scalar_or_vec_byte_size(LLVMGetGEPSourceElementType(gep)) {
                    if gep_bytes as u64 == elem_bytes {
                        return Some(if is_store {
                            MemAccess::AudioOutput {
                                base,
                                elem_bytes,
                                offset,
                            }
                        } else {
                            MemAccess::AudioInput {
                                base,
                                elem_bytes,
                                offset,
                            }
                        });
                    }
                }
            }
        }
    }

    Some(MemAccess::Unknown)
}

/// Conservatively returns `true` when `ptr` might derive from `state_param` or
/// any local stack `alloca` (directly, through `select`/`phi`, or loaded from
/// state/alloca storage such as a slice descriptor).
unsafe fn pointer_may_alias_state_or_alloca(
    ptr: LLVMValueRef,
    state_param: LLVMValueRef,
    depth: u8,
) -> bool {
    let root = root_pointer(ptr);
    if (!state_param.is_null() && root == state_param) || !LLVMIsAAllocaInst(root).is_null() {
        return true;
    }
    let inst = LLVMIsAInstruction(root);
    if inst.is_null() {
        return false;
    }
    if depth == 0 {
        return true;
    }
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMSelect => {
            pointer_may_alias_state_or_alloca(LLVMGetOperand(inst, 1), state_param, depth - 1)
                || pointer_may_alias_state_or_alloca(
                    LLVMGetOperand(inst, 2),
                    state_param,
                    depth - 1,
                )
        }
        LLVMOpcode::LLVMPHI => {
            let count = LLVMCountIncoming(inst);
            (0..count).any(|i| {
                pointer_may_alias_state_or_alloca(
                    LLVMGetIncomingValue(inst, i),
                    state_param,
                    depth - 1,
                )
            })
        }
        LLVMOpcode::LLVMLoad => {
            pointer_may_alias_state_or_alloca(LLVMGetOperand(inst, 0), state_param, depth - 1)
        }
        _ => true,
    }
}

fn state_regions_overlap(a_off: i64, a_len: i64, b_off: i64, b_len: i64) -> bool {
    a_off < b_off.saturating_add(b_len) && b_off < a_off.saturating_add(a_len)
}

unsafe fn is_rematerializable_iv_expr(
    inst: LLVMValueRef,
    iv: LLVMValueRef,
    remat_set: &HashSet<LLVMValueRef>,
    written_local_allocas: &HashMap<LLVMValueRef, usize>,
    has_unknown_store: bool,
    body: &HashSet<LLVMBasicBlockRef>,
) -> bool {
    if has_external_uses_outside_blocks(inst, body) {
        return false;
    }
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMAdd | LLVMOpcode::LLVMAnd => {
            let a = LLVMGetOperand(inst, 0);
            let b = LLVMGetOperand(inst, 1);
            let a_ok = a == iv || remat_set.contains(&a);
            let b_ok = b == iv || remat_set.contains(&b);
            (a_ok && !is_defined_in_loop(b, body)) || (b_ok && !is_defined_in_loop(a, body))
        }
        LLVMOpcode::LLVMZExt | LLVMOpcode::LLVMSExt | LLVMOpcode::LLVMTrunc => {
            let src = LLVMGetOperand(inst, 0);
            src == iv || remat_set.contains(&src)
        }
        LLVMOpcode::LLVMGetElementPtr => {
            let n = LLVMGetNumOperands(inst) as u32;
            let mut uses_iv_or_remat = false;
            for oi in 0..n {
                let op = LLVMGetOperand(inst, oi);
                if op == iv || remat_set.contains(&op) {
                    uses_iv_or_remat = true;
                } else if is_defined_in_loop(op, body) {
                    return false;
                }
            }
            uses_iv_or_remat
        }
        // Read-only IV-indexed stack buffer load (e.g. delay-decouple `dd.rd[k]`):
        // already resident in an immutable `[64 x T]` L1 array, so rematerializing
        // avoids allocating redundant inter-stage `dist.buf` copies.
        LLVMOpcode::LLVMLoad => {
            if has_unknown_store || is_volatile_or_atomic(inst) {
                return false;
            }
            let ptr = LLVMGetOperand(inst, 0);
            if !remat_set.contains(&ptr) {
                return false;
            }
            let root = root_pointer(ptr);
            !LLVMIsAAllocaInst(root).is_null() && !written_local_allocas.contains_key(&root)
        }
        _ => false,
    }
}

/// Returns `true` when `ptr` is a provably injective affine GEP into `alloca`
/// indexed by `iv` (no bitwise masking or constant-slot overwrite), ensuring
/// distinct loop iterations write disjoint elements of `alloca`.
unsafe fn is_injective_iv_alloca_gep(
    ptr: LLVMValueRef,
    alloca: LLVMValueRef,
    iv: LLVMValueRef,
    body: &HashSet<LLVMBasicBlockRef>,
) -> bool {
    let gep = LLVMIsAInstruction(ptr);
    if gep.is_null() || LLVMGetInstructionOpcode(gep) != LLVMOpcode::LLVMGetElementPtr {
        return false;
    }
    let n = LLVMGetNumOperands(gep) as u32;
    if n < 2 {
        return false;
    }
    // Base pointer must be `alloca` itself or a loop-invariant GEP from `alloca`.
    let base = LLVMGetOperand(gep, 0);
    if base != alloca && (is_defined_in_loop(base, body) || root_pointer(base) != alloca) {
        return false;
    }
    // All leading indices (if any) must be loop-invariant; the final index must
    // be an injective unit-stride function of `iv` (`iv`, `zext/sext(iv)`, or
    // `add(iv_or_ext, invariant)`).
    for oi in 1..n - 1 {
        if is_defined_in_loop(LLVMGetOperand(gep, oi), body) {
            return false;
        }
    }
    let mut idx = LLVMGetOperand(gep, n - 1);
    let mut depth = 0u8;
    while depth < 4 {
        if idx == iv {
            return true;
        }
        let inst = LLVMIsAInstruction(idx);
        if inst.is_null() {
            return false;
        }
        match LLVMGetInstructionOpcode(inst) {
            LLVMOpcode::LLVMZExt | LLVMOpcode::LLVMSExt => {
                idx = LLVMGetOperand(inst, 0);
            }
            LLVMOpcode::LLVMAdd => {
                let a = LLVMGetOperand(inst, 0);
                let b = LLVMGetOperand(inst, 1);
                if !is_defined_in_loop(b, body) {
                    idx = a;
                } else if !is_defined_in_loop(a, body) {
                    idx = b;
                } else {
                    return false;
                }
            }
            _ => return false,
        }
        depth += 1;
    }
    false
}

/// Iterative Tarjan's SCC returning components in topological order
/// (producers before consumers).
pub(super) fn tarjan_scc(n: usize, adj: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let mut index = 0usize;
    let mut indices = vec![usize::MAX; n];
    let mut lowlink = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut stack = Vec::new();
    let mut sccs = Vec::new();

    struct Frame {
        v: usize,
        next_edge: usize,
    }
    let mut call_stack: Vec<Frame> = Vec::new();

    for start in 0..n {
        if indices[start] != usize::MAX {
            continue;
        }
        indices[start] = index;
        lowlink[start] = index;
        index += 1;
        stack.push(start);
        on_stack[start] = true;
        call_stack.push(Frame {
            v: start,
            next_edge: 0,
        });

        while let Some(top) = call_stack.last_mut() {
            let v = top.v;
            if top.next_edge < adj[v].len() {
                let w = adj[v][top.next_edge];
                top.next_edge += 1;
                if indices[w] == usize::MAX {
                    indices[w] = index;
                    lowlink[w] = index;
                    index += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    call_stack.push(Frame { v: w, next_edge: 0 });
                } else if on_stack[w] {
                    lowlink[v] = lowlink[v].min(indices[w]);
                }
            } else {
                if lowlink[v] == indices[v] {
                    let mut comp = Vec::new();
                    while let Some(w) = stack.pop() {
                        on_stack[w] = false;
                        comp.push(w);
                        if w == v {
                            break;
                        }
                    }
                    comp.sort_unstable();
                    sccs.push(comp);
                }
                let finished_low = lowlink[v];
                call_stack.pop();
                if let Some(parent) = call_stack.last() {
                    lowlink[parent.v] = lowlink[parent.v].min(finished_low);
                }
            }
        }
    }

    sccs.reverse();
    sccs
}

/// True when `inst` is an `fdiv` with `arcp` (allow-reciprocal) whose
/// denominator is loop-invariant: LLVM lowers `x / inv_d` to `x * (1 / inv_d)`
/// with the reciprocal hoisted to the preheader, so it costs a single `fmul`,
/// not an in-loop division.
unsafe fn is_hoistable_arcp_fdiv(inst: LLVMValueRef, lp: &SimpleLoop) -> bool {
    LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMFDiv
        && (LLVMGetFastMathFlags(inst) & LLVMFastMathAllowReciprocal) != 0
        && !is_defined_in_loop(LLVMGetOperand(inst, 1), &lp.block_set)
}

unsafe fn inst_is_expensive_math(inst: LLVMValueRef, lp: &SimpleLoop) -> bool {
    match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMFDiv => !is_hoistable_arcp_fdiv(inst, lp),
        LLVMOpcode::LLVMCall => {
            let name = fn_name(LLVMGetCalledValue(inst));
            name.starts_with("llvm.rint.")
                || name.starts_with("llvm.sqrt.")
                || name.starts_with("llvm.sin.")
                || name.starts_with("llvm.cos.")
                || name.starts_with("llvm.tan.")
                || name.starts_with("llvm.tanh.")
                || name.starts_with("llvm.exp.")
                || name.starts_with("llvm.exp2.")
                || name.starts_with("llvm.log.")
                || name.starts_with("llvm.log2.")
                || name.starts_with("llvm.log10.")
                || name.starts_with("llvm.pow.")
                || name.starts_with("llvm.atan.")
                || name.starts_with("llvm.atan2.")
                || name.starts_with("Sleef_")
                || name.starts_with("__onda_fast_")
                || matches!(
                    name.as_str(),
                    "sinf"
                        | "cosf"
                        | "tanf"
                        | "tanhf"
                        | "expf"
                        | "exp2f"
                        | "logf"
                        | "log2f"
                        | "log10f"
                        | "powf"
                        | "atan2f"
                        | "atanf"
                        | "asinf"
                        | "acosf"
                        | "sqrtf"
                        | "sin"
                        | "cos"
                        | "tan"
                        | "tanh"
                        | "exp"
                        | "exp2"
                        | "log"
                        | "log2"
                        | "log10"
                        | "pow"
                        | "atan2"
                        | "sqrt"
                )
        }
        _ => false,
    }
}

/// SIMD work weight for an instruction inside a candidate acyclic stage.
/// Higher weights reflect multi-cycle or multi-instruction scalar ops (`fdiv`,
/// `floor`/`fptosi` rounding/clamping) that gain full SIMD-width throughput
/// when distributed into a vectorizable chunk loop.
unsafe fn inst_simd_work_weight(inst: LLVMValueRef, lp: &SimpleLoop) -> usize {
    let ty = LLVMTypeOf(inst);
    let lanes = if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMVectorTypeKind {
        (LLVMGetVectorSize(ty) as usize).max(1)
    } else {
        1
    };
    let base = match LLVMGetInstructionOpcode(inst) {
        LLVMOpcode::LLVMFDiv => {
            if is_hoistable_arcp_fdiv(inst, lp) {
                1
            } else {
                8
            }
        }
        LLVMOpcode::LLVMFPToSI
        | LLVMOpcode::LLVMFPToUI
        | LLVMOpcode::LLVMSIToFP
        | LLVMOpcode::LLVMUIToFP => 3,
        LLVMOpcode::LLVMFAdd
        | LLVMOpcode::LLVMFSub
        | LLVMOpcode::LLVMFMul
        | LLVMOpcode::LLVMFNeg
        | LLVMOpcode::LLVMFCmp => 1,
        LLVMOpcode::LLVMSelect => {
            let elem = if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMVectorTypeKind {
                LLVMGetElementType(ty)
            } else {
                ty
            };
            usize::from(matches!(
                LLVMGetTypeKind(elem),
                LLVMTypeKind::LLVMFloatTypeKind | LLVMTypeKind::LLVMDoubleTypeKind
            ))
        }
        LLVMOpcode::LLVMCall => {
            let name = fn_name(LLVMGetCalledValue(inst));
            if name.starts_with("llvm.floor.")
                || name.starts_with("llvm.ceil.")
                || name.starts_with("llvm.trunc.")
                || name.starts_with("llvm.round.")
                || name.starts_with("llvm.rint.")
                || name.starts_with("llvm.fptosi.sat.")
                || name.starts_with("llvm.fptoui.sat.")
            {
                3
            } else if name.starts_with("llvm.minnum.")
                || name.starts_with("llvm.maxnum.")
                || name.starts_with("llvm.minimum.")
                || name.starts_with("llvm.maximum.")
            {
                2
            } else if name.starts_with("llvm.fma.")
                || name.starts_with("llvm.fmuladd.")
                || name.starts_with("llvm.fabs.")
                || name.starts_with("llvm.smax.")
                || name.starts_with("llvm.smin.")
                || name.starts_with("llvm.umax.")
                || name.starts_with("llvm.umin.")
                || inst_is_expensive_math(inst, lp)
            {
                1
            } else {
                0
            }
        }
        _ => 0,
    };
    base * lanes
}

#[derive(Clone)]
struct Stage {
    nodes: Vec<usize>,
    is_cyclic: bool,
    fp_pressure: usize,
    int_pressure: usize,
    expensive_math_ops: usize,
    fp_ops: usize,
}

impl Stage {
    fn absorb(&mut self, other: &Stage) {
        self.nodes.extend_from_slice(&other.nodes);
        self.nodes.sort_unstable();
        self.is_cyclic |= other.is_cyclic;
        self.fp_pressure += other.fp_pressure;
        self.int_pressure += other.int_pressure;
        self.expensive_math_ops += other.expensive_math_ops;
        self.fp_ops += other.fp_ops;
    }
}

/// Authoritative validation and emission boundary for runtime audio-buffer
/// alias guards across loop transforms.
///
/// Enforces:
/// 1. Same-base read/write or duplicate accesses must agree on element width.
/// 2. Mixed element widths require `iv.init == 0` (so base-pointer distances
///    align with iteration 0) and always use full trip-count extent rather than
///    a fixed window extent (different strides close initial gaps mid-loop).
/// 3. Fixed window extents are permitted only when every read and write buffer
///    advances at the exact same element byte stride.
pub(super) struct AudioAliasGuardPlan {
    writes: Vec<(LLVMValueRef, u64)>,
    reads_only: Vec<(LLVMValueRef, u64)>,
    max_elem_bytes: u64,
    window_elems: Option<u64>,
}

impl AudioAliasGuardPlan {
    pub(super) unsafe fn new(
        writes_raw: &[(LLVMValueRef, u64)],
        reads_raw: &[(LLVMValueRef, u64)],
        iv: &CanonicalIv,
        window_elems: Option<u64>,
    ) -> Option<Self> {
        let mut writes: Vec<(LLVMValueRef, u64)> = Vec::with_capacity(writes_raw.len());
        let mut max_elem_bytes: u64 = 0;
        for &(wb, web) in writes_raw {
            if web == 0 {
                return None;
            }
            if let Some(&(_, prev_eb)) = writes.iter().find(|&&(b, _)| b == wb) {
                if prev_eb != web {
                    return None;
                }
            } else {
                writes.push((wb, web));
                max_elem_bytes = max_elem_bytes.max(web);
            }
        }
        let mut reads_only: Vec<(LLVMValueRef, u64)> = Vec::with_capacity(reads_raw.len());
        for &(rb, reb) in reads_raw {
            if reb == 0 {
                return None;
            }
            if let Some(&(_, web)) = writes.iter().find(|&&(wb, _)| wb == rb) {
                if web != reb {
                    return None;
                }
                continue;
            }
            if let Some(&(_, prev_eb)) = reads_only.iter().find(|&&(b, _)| b == rb) {
                if prev_eb != reb {
                    return None;
                }
            } else {
                reads_only.push((rb, reb));
                max_elem_bytes = max_elem_bytes.max(reb);
            }
        }
        let all_same_elem = writes
            .iter()
            .chain(reads_only.iter())
            .all(|&(_, eb)| eb == max_elem_bytes);
        let init_is_zero =
            !LLVMIsAConstantInt(iv.init).is_null() && LLVMConstIntGetZExtValue(iv.init) == 0;
        if !all_same_elem && !init_is_zero {
            return None;
        }
        Some(Self {
            writes,
            reads_only,
            max_elem_bytes,
            // Window-sized base-pointer checks are only invariant across
            // iterations/chunks when all buffers advance at the same stride.
            window_elems: all_same_elem.then_some(window_elems).flatten(),
        })
    }

    pub(super) fn needs_guard(&self) -> bool {
        !self.writes.is_empty() && (!self.reads_only.is_empty() || self.writes.len() >= 2)
    }

    pub(super) unsafe fn emit(
        &self,
        context: LLVMContextRef,
        module: LLVMModuleRef,
        gb: LLVMBuilderRef,
        iv: &CanonicalIv,
    ) -> Option<LLVMValueRef> {
        if !self.needs_guard() {
            return None;
        }
        if let Some(w_elems) = self.window_elems {
            if let Some(extent_bytes) = w_elems.checked_mul(self.max_elem_bytes) {
                return Some(build_audio_disjoint_guard(
                    context,
                    module,
                    gb,
                    &self.writes,
                    &self.reads_only,
                    extent_bytes,
                ));
            }
        }
        Some(build_audio_disjoint_guard_for_trip(
            context,
            module,
            gb,
            &self.writes,
            &self.reads_only,
            iv,
            self.max_elem_bytes,
        ))
    }
}

unsafe fn build_audio_disjoint_guard(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    gb: LLVMBuilderRef,
    writes: &[(LLVMValueRef, u64)],
    reads_only: &[(LLVMValueRef, u64)],
    extent_bytes: u64,
) -> LLVMValueRef {
    let intptr_ty = llvm_sys::target::LLVMIntPtrTypeInContext(
        context,
        llvm_sys::target::LLVMGetModuleDataLayout(module),
    );
    let extent = LLVMConstInt(intptr_ty, extent_bytes, 0);
    build_audio_disjoint_guard_extent(context, module, gb, writes, reads_only, extent)
}

/// Build a runtime audio-buffer disjointness guard whose byte extent is derived
/// from the loop's actual trip count `(iv.end - iv.init) * elem_bytes`, preventing
/// under-sized guards when a loop runs for more than `block_size` iterations.
unsafe fn build_audio_disjoint_guard_for_trip(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    gb: LLVMBuilderRef,
    writes: &[(LLVMValueRef, u64)],
    reads_only: &[(LLVMValueRef, u64)],
    iv: &CanonicalIv,
    elem_bytes: u64,
) -> LLVMValueRef {
    let intptr_ty = llvm_sys::target::LLVMIntPtrTypeInContext(
        context,
        llvm_sys::target::LLVMGetModuleDataLayout(module),
    );
    let init_is_zero =
        !LLVMIsAConstantInt(iv.init).is_null() && LLVMConstIntGetZExtValue(iv.init) == 0;
    let trip = if init_is_zero {
        iv.end
    } else {
        LLVMBuildSub(gb, iv.end, iv.init, c"dtrip".as_ptr())
    };
    let mut bounds_ok = LLVMBuildICmp(
        gb,
        LLVMIntPredicate::LLVMIntUGT,
        iv.end,
        iv.init,
        c"dgt".as_ptr(),
    );
    let iv_bits = LLVMGetIntTypeWidth(iv.ty);
    let ptr_bits = LLVMGetIntTypeWidth(intptr_ty);
    let trip_ptr = if iv_bits < ptr_bits {
        LLVMBuildZExt(gb, trip, intptr_ty, c"dtrip.p".as_ptr())
    } else if iv_bits > ptr_bits {
        let max_ptr = if ptr_bits >= 64 {
            u64::MAX
        } else {
            (1u64 << ptr_bits) - 1
        };
        let fits = LLVMBuildICmp(
            gb,
            LLVMIntPredicate::LLVMIntULE,
            trip,
            LLVMConstInt(iv.ty, max_ptr / elem_bytes.max(1), 0),
            c"dfit".as_ptr(),
        );
        bounds_ok = LLVMBuildAnd(gb, bounds_ok, fits, c"dbok".as_ptr());
        LLVMBuildTrunc(gb, trip, intptr_ty, c"dtrip.p".as_ptr())
    } else {
        let max_ptr = if ptr_bits >= 64 {
            u64::MAX
        } else {
            (1u64 << ptr_bits) - 1
        };
        let fits = LLVMBuildICmp(
            gb,
            LLVMIntPredicate::LLVMIntULE,
            trip,
            LLVMConstInt(iv.ty, max_ptr / elem_bytes.max(1), 0),
            c"dfit".as_ptr(),
        );
        bounds_ok = LLVMBuildAnd(gb, bounds_ok, fits, c"dbok".as_ptr());
        trip
    };
    let extent = LLVMBuildMul(
        gb,
        trip_ptr,
        LLVMConstInt(intptr_ty, elem_bytes.max(1), 0),
        c"dext".as_ptr(),
    );
    let disj = build_audio_disjoint_guard_extent(context, module, gb, writes, reads_only, extent);
    LLVMBuildAnd(gb, bounds_ok, disj, c"daok".as_ptr())
}

unsafe fn build_audio_disjoint_guard_extent(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    gb: LLVMBuilderRef,
    writes: &[(LLVMValueRef, u64)],
    reads_only: &[(LLVMValueRef, u64)],
    extent: LLVMValueRef,
) -> LLVMValueRef {
    let intptr_ty = llvm_sys::target::LLVMIntPtrTypeInContext(
        context,
        llvm_sys::target::LLVMGetModuleDataLayout(module),
    );
    let w_addrs: Vec<(LLVMValueRef, u64)> = writes
        .iter()
        .map(|&(p, eb)| (LLVMBuildPtrToInt(gb, p, intptr_ty, c"dwa".as_ptr()), eb))
        .collect();
    let r_addrs: Vec<(LLVMValueRef, u64)> = reads_only
        .iter()
        .map(|&(p, eb)| (LLVMBuildPtrToInt(gb, p, intptr_ty, c"dra".as_ptr()), eb))
        .collect();

    let mut safe = LLVMConstInt(LLVMInt1TypeInContext(context), 1, 0);
    if w_addrs.len() + r_addrs.len() <= 6 {
        let mut check_pair = |a: LLVMValueRef, b: LLVMValueRef, allow_equal: bool| {
            let before = LLVMBuildICmp(gb, LLVMIntPredicate::LLVMIntULT, a, b, c"dlt".as_ptr());
            let ab = LLVMBuildSub(gb, b, a, c"dab".as_ptr());
            let ba = LLVMBuildSub(gb, a, b, c"dba".as_ptr());
            let dist = LLVMBuildSelect(gb, before, ab, ba, c"ddist".as_ptr());
            let disj = LLVMBuildICmp(
                gb,
                LLVMIntPredicate::LLVMIntUGE,
                dist,
                extent,
                c"ddisj".as_ptr(),
            );
            let ok = if allow_equal {
                let eq = LLVMBuildICmp(gb, LLVMIntPredicate::LLVMIntEQ, a, b, c"deq".as_ptr());
                LLVMBuildOr(gb, eq, disj, c"dpok".as_ptr())
            } else {
                disj
            };
            safe = LLVMBuildAnd(gb, safe, ok, c"dsok".as_ptr());
        };
        for i in 0..w_addrs.len() {
            for j in i + 1..w_addrs.len() {
                check_pair(w_addrs[i].0, w_addrs[j].0, false);
            }
            for &(r, r_eb) in &r_addrs {
                // In-place `w == r` is sound only when element widths match; mixed
                // widths (e.g. `f32` read vs `f64` write) clobber later iterations.
                check_pair(w_addrs[i].0, r, w_addrs[i].1 == r_eb);
            }
        }
    } else {
        for i in 1..w_addrs.len() {
            let gt = LLVMBuildICmp(
                gb,
                LLVMIntPredicate::LLVMIntUGT,
                w_addrs[i].0,
                w_addrs[i - 1].0,
                c"dwgt".as_ptr(),
            );
            let gap = LLVMBuildSub(gb, w_addrs[i].0, w_addrs[i - 1].0, c"dwgap".as_ptr());
            let far = LLVMBuildICmp(
                gb,
                LLVMIntPredicate::LLVMIntUGE,
                gap,
                extent,
                c"dwfar".as_ptr(),
            );
            safe = LLVMBuildAnd(
                gb,
                safe,
                LLVMBuildAnd(gb, gt, far, c"dwok".as_ptr()),
                c"dws".as_ptr(),
            );
        }
        if !r_addrs.is_empty() && !w_addrs.is_empty() {
            let mut min_r = r_addrs[0].0;
            let mut max_r = r_addrs[0].0;
            for &(r, _) in &r_addrs[1..] {
                let lt =
                    LLVMBuildICmp(gb, LLVMIntPredicate::LLVMIntULT, r, min_r, c"drlt".as_ptr());
                min_r = LLVMBuildSelect(gb, lt, r, min_r, c"drmin".as_ptr());
                let gt =
                    LLVMBuildICmp(gb, LLVMIntPredicate::LLVMIntUGT, r, max_r, c"drgt".as_ptr());
                max_r = LLVMBuildSelect(gb, gt, r, max_r, c"drmax".as_ptr());
            }
            let first_w = w_addrs[0].0;
            let last_w = w_addrs[w_addrs.len() - 1].0;
            let r_before = LLVMBuildAnd(
                gb,
                LLVMBuildICmp(
                    gb,
                    LLVMIntPredicate::LLVMIntUGT,
                    first_w,
                    max_r,
                    c"dbgt".as_ptr(),
                ),
                LLVMBuildICmp(
                    gb,
                    LLVMIntPredicate::LLVMIntUGE,
                    LLVMBuildSub(gb, first_w, max_r, c"dbgap".as_ptr()),
                    extent,
                    c"dbfar".as_ptr(),
                ),
                c"drbef".as_ptr(),
            );
            let r_after = LLVMBuildAnd(
                gb,
                LLVMBuildICmp(
                    gb,
                    LLVMIntPredicate::LLVMIntUGT,
                    min_r,
                    last_w,
                    c"dagt".as_ptr(),
                ),
                LLVMBuildICmp(
                    gb,
                    LLVMIntPredicate::LLVMIntUGE,
                    LLVMBuildSub(gb, min_r, last_w, c"dagap".as_ptr()),
                    extent,
                    c"dafar".as_ptr(),
                ),
                c"draft".as_ptr(),
            );
            let r_ok = LLVMBuildOr(gb, r_before, r_after, c"drok".as_ptr());
            safe = LLVMBuildAnd(gb, safe, r_ok, c"dparok".as_ptr());
        }
    }
    safe
}

/// Attempt chunked SCC loop distribution on `lp`. Returns `(distributed, need_scalarize)`.
unsafe fn distribute_loop(
    context: LLVMContextRef,
    module: LLVMModuleRef,
    function: LLVMValueRef,
    lp: &SimpleLoop,
    block_size: u32,
    tuning: TargetTuning,
    visited_headers: &mut HashSet<LLVMBasicBlockRef>,
) -> Result<(bool, bool), MirCodegenError> {
    if block_size < 8 || !can_wire_exit_edge(lp) {
        return Ok((false, false));
    }
    let Some(iv) = match_canonical_iv(lp) else {
        return Ok((false, false));
    };
    let bb = lp.header;
    let state_param = if LLVMCountParams(function) >= 1 {
        LLVMGetParam(function, 0)
    } else {
        std::ptr::null_mut()
    };
    let param_param = if LLVMCountParams(function) >= 2 {
        LLVMGetParam(function, 1)
    } else {
        std::ptr::null_mut()
    };

    // Forward intra-iteration scalar loads from dominating wider vector state
    // stores (`store <W x T> v, state+off` -> `load T, state+off+lane*sz` =>
    // `extractelement <W x T> v, lane`). Eliminates false memory-SCC coupling
    // (e.g. `frenchbell` summing `band[0..50]`) so vector states cross stage
    // boundaries as compact `[64 x <W x T>]` buffers instead of `W` scalar ones.
    if !state_param.is_null() {
        let mut last_vec_stores: Vec<(i64, i64, LLVMValueRef, LLVMTypeRef, i64, u32)> = Vec::new();
        let fb = LLVMCreateBuilderInContext(context);
        let i32_ty = LLVMInt32TypeInContext(context);
        let mut scan = LLVMGetFirstInstruction(bb);
        while !scan.is_null() {
            let next = LLVMGetNextInstruction(scan);
            match LLVMGetInstructionOpcode(scan) {
                LLVMOpcode::LLVMStore => {
                    let ptr = LLVMGetOperand(scan, 1);
                    let val = LLVMGetOperand(scan, 0);
                    let val_ty = LLVMTypeOf(val);
                    if let (Some(off), Some(blen)) = (
                        constant_state_offset(ptr, state_param),
                        scalar_or_vec_byte_size(val_ty),
                    ) {
                        last_vec_stores.retain(|&(so, sl, _, _, _, _)| {
                            !state_regions_overlap(so, sl, off, blen)
                        });
                        if LLVMGetTypeKind(val_ty) == LLVMTypeKind::LLVMVectorTypeKind {
                            let elem_ty = LLVMGetElementType(val_ty);
                            let lanes = LLVMGetVectorSize(val_ty);
                            if let Some(eb) = scalar_or_vec_byte_size(elem_ty) {
                                if eb > 0 && lanes > 1 {
                                    last_vec_stores.push((off, blen, val, elem_ty, eb, lanes));
                                }
                            }
                        }
                    } else {
                        let root = root_pointer(ptr);
                        if root == state_param
                            || (LLVMIsAAllocaInst(root).is_null()
                                && !matches!(
                                    classify_mem_access(
                                        scan,
                                        true,
                                        iv.phi,
                                        lp,
                                        state_param,
                                        param_param,
                                    ),
                                    Some(MemAccess::AudioOutput { .. })
                                ))
                        {
                            last_vec_stores.clear();
                        }
                    }
                }
                LLVMOpcode::LLVMLoad => {
                    if !is_volatile_or_atomic(scan) {
                        let ptr = LLVMGetOperand(scan, 0);
                        let ld_ty = LLVMTypeOf(scan);
                        if let Some(ld_off) = constant_state_offset(ptr, state_param) {
                            if let Some(&(so, _, vec_val, _, eb, _)) =
                                last_vec_stores
                                    .iter()
                                    .find(|&&(so, _, _, elem_ty, eb, lanes)| {
                                        elem_ty == ld_ty
                                            && ld_off >= so
                                            && (ld_off - so) % eb == 0
                                            && ((ld_off - so) / eb) < i64::from(lanes)
                                    })
                            {
                                let lane = ((ld_off - so) / eb) as u64;
                                LLVMPositionBuilderBefore(fb, scan);
                                let ext = LLVMBuildExtractElement(
                                    fb,
                                    vec_val,
                                    LLVMConstInt(i32_ty, lane, 0),
                                    c"stlf".as_ptr(),
                                );
                                LLVMReplaceAllUsesWith(scan, ext);
                                LLVMInstructionEraseFromParent(scan);
                            }
                        }
                    }
                }
                LLVMOpcode::LLVMCall => {
                    if !is_pure_math_callee_name(&fn_name(LLVMGetCalledValue(scan))) {
                        last_vec_stores.clear();
                    }
                }
                LLVMOpcode::LLVMInvoke
                | LLVMOpcode::LLVMAtomicRMW
                | LLVMOpcode::LLVMAtomicCmpXchg => {
                    last_vec_stores.clear();
                }
                _ => {}
            }
            scan = next;
        }
        LLVMDisposeBuilder(fb);
    }

    // Pre-scan for stack allocas written anywhere in the loop (or any unknown
    // store that could alias a local alloca, e.g. through a `select`/`phi`
    // pointer) so only provably immutable IV-indexed stack buffers (e.g.
    // `dd.rd[k]`) are rematerialized across stages.
    let mut written_local_allocas: HashMap<LLVMValueRef, usize> = HashMap::new();
    let mut has_unknown_store = false;
    let mut scan = LLVMGetFirstInstruction(bb);
    while !scan.is_null() {
        if LLVMGetInstructionOpcode(scan) == LLVMOpcode::LLVMStore {
            match classify_mem_access(scan, true, iv.phi, lp, state_param, param_param) {
                Some(MemAccess::LocalAlloca(alloca)) => {
                    *written_local_allocas.entry(alloca).or_insert(0) += 1;
                }
                Some(MemAccess::StateRegion { .. } | MemAccess::AudioOutput { .. }) => {}
                _ => {
                    has_unknown_store = true;
                }
            }
        }
        scan = LLVMGetNextInstruction(scan);
    }

    // Collect nodes: all non-IV header PHIs and all non-skeleton instructions
    // (excluding rematerializable IV GEPs, IV offset adds, and read-only stack loads).
    let mut nodes: Vec<LLVMValueRef> = Vec::new();
    let mut node_index: HashMap<LLVMValueRef, usize> = HashMap::new();
    let mut remat_order: Vec<LLVMValueRef> = Vec::new();
    let mut remat_set: HashSet<LLVMValueRef> = HashSet::new();
    let mut phi_init: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    let mut phi_back: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    let mut mem_info: HashMap<usize, (MemAccess, bool)> = HashMap::new();
    let mut written_state_regions: Vec<(i64, i64)> = Vec::new();
    let mut read_local_allocas: HashSet<LLVMValueRef> = HashSet::new();

    let mut inst = LLVMGetFirstInstruction(bb);
    while !inst.is_null() {
        let next = LLVMGetNextInstruction(inst);
        if inst == iv.phi || inst == iv.back || inst == iv.latch_cmp || inst == iv.latch_br {
            inst = next;
            continue;
        }
        let op = LLVMGetInstructionOpcode(inst);
        if op != LLVMOpcode::LLVMPHI
            && is_rematerializable_iv_expr(
                inst,
                iv.phi,
                &remat_set,
                &written_local_allocas,
                has_unknown_store,
                &lp.block_set,
            )
        {
            remat_order.push(inst);
            remat_set.insert(inst);
            inst = next;
            continue;
        }
        match op {
            LLVMOpcode::LLVMPHI => {
                let Some(init) = phi_incoming_for(inst, lp.preheader) else {
                    return Ok((false, false));
                };
                let Some(back) = phi_incoming_for(inst, bb) else {
                    return Ok((false, false));
                };
                let idx = nodes.len();
                nodes.push(inst);
                node_index.insert(inst, idx);
                phi_init.insert(inst, init);
                phi_back.insert(inst, back);
            }
            LLVMOpcode::LLVMCall => {
                let callee = LLVMGetCalledValue(inst);
                if !is_pure_math_callee_name(&fn_name(callee)) {
                    return Ok((false, false));
                }
                let idx = nodes.len();
                nodes.push(inst);
                node_index.insert(inst, idx);
            }
            LLVMOpcode::LLVMInvoke | LLVMOpcode::LLVMAtomicRMW | LLVMOpcode::LLVMAtomicCmpXchg => {
                return Ok((false, false));
            }
            LLVMOpcode::LLVMLoad | LLVMOpcode::LLVMStore => {
                let is_store = op == LLVMOpcode::LLVMStore;
                let Some(acc) =
                    classify_mem_access(inst, is_store, iv.phi, lp, state_param, param_param)
                else {
                    return Ok((false, false));
                };
                if is_store {
                    if let MemAccess::StateRegion { root_off, byte_len } = acc {
                        written_state_regions.push((root_off, byte_len));
                    }
                } else if let MemAccess::LocalAlloca(alloca) = acc {
                    read_local_allocas.insert(alloca);
                }
                let idx = nodes.len();
                nodes.push(inst);
                node_index.insert(inst, idx);
                mem_info.insert(idx, (acc, is_store));
            }
            _ => {
                if !LLVMIsATerminatorInst(inst).is_null() {
                    return Ok((false, false));
                }
                let idx = nodes.len();
                nodes.push(inst);
                node_index.insert(inst, idx);
            }
        }
        inst = next;
    }

    // Must have at least one non-IV header PHI or written state region (otherwise
    // the loop is already pure pointwise).
    let has_state_writes = !written_state_regions.is_empty();
    if phi_init.is_empty() && !has_state_writes {
        return Ok((false, false));
    }

    let n = nodes.len();
    if n < 4 {
        return Ok((false, false));
    }

    // Build directed dependence graph `adj[u]` contains `v` when `u` must precede `v`.
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut add_edge = |u: usize, v: usize| {
        if u != v && !adj[u].contains(&v) {
            adj[u].push(v);
        }
    };

    // 1. SSA data dependences & non-bufferable value coupling.
    for (v_idx, &v_inst) in nodes.iter().enumerate() {
        let op = LLVMGetInstructionOpcode(v_inst);
        if op == LLVMOpcode::LLVMPHI {
            // Loop-carried backedge dependence: `back(phi) -> phi`.
            let back = phi_back[&v_inst];
            if let Some(&b_idx) = node_index.get(&back) {
                add_edge(b_idx, v_idx);
                // If the PHI type is not bufferable, couple backedge with PHI.
                if !is_bufferable_type(LLVMTypeOf(v_inst)) {
                    add_edge(v_idx, b_idx);
                }
            }
            continue;
        }
        let n_ops = LLVMGetNumOperands(v_inst) as u32;
        let limit = if op == LLVMOpcode::LLVMCall {
            n_ops.saturating_sub(1)
        } else {
            n_ops
        };
        for oi in 0..limit {
            let operand = LLVMGetOperand(v_inst, oi);
            if let Some(&u_idx) = node_index.get(&operand) {
                add_edge(u_idx, v_idx);
                if !is_bufferable_type(LLVMTypeOf(operand)) {
                    // Non-bufferable (ptr, i1, etc.) stays in the same SCC as its users.
                    add_edge(v_idx, u_idx);
                }
            }
        }
    }

    // 2. Memory dependence edges.
    let mut mem_nodes: Vec<(usize, MemAccess, bool)> = mem_info
        .iter()
        .map(|(&idx, &(acc, is_st))| (idx, acc, is_st))
        .collect();
    mem_nodes.sort_unstable_by_key(|&(idx, _, _)| idx);

    for i in 0..mem_nodes.len() {
        let (ia, acc_a, st_a) = mem_nodes[i];
        if acc_a == MemAccess::ReadOnly {
            continue;
        }
        for &(ib, acc_b, st_b) in &mem_nodes[i + 1..] {
            if acc_b == MemAccess::ReadOnly || (!st_a && !st_b) {
                continue;
            }
            match (acc_a, acc_b) {
                // Audio input read before audio output write: directed `L -> S`
                // (safe for equal in-place pointers, guarded against partial overlap).
                (MemAccess::AudioInput { .. }, MemAccess::AudioOutput { .. }) => {
                    add_edge(ia, ib);
                }
                // Audio output write before audio input read: keep coupled.
                (MemAccess::AudioOutput { .. }, MemAccess::AudioInput { .. }) => {
                    add_edge(ia, ib);
                    add_edge(ib, ia);
                }
                // Two audio output writes: preserve intra-iteration order `S1 -> S2`.
                (MemAccess::AudioOutput { .. }, MemAccess::AudioOutput { .. }) => {
                    add_edge(ia, ib);
                }
                // Disjoint host I/O vs state or local alloca.
                (
                    MemAccess::AudioInput { .. } | MemAccess::AudioOutput { .. },
                    MemAccess::StateRegion { .. } | MemAccess::LocalAlloca(_),
                )
                | (
                    MemAccess::StateRegion { .. } | MemAccess::LocalAlloca(_),
                    MemAccess::AudioInput { .. } | MemAccess::AudioOutput { .. },
                ) => {}
                // Two state regions: overlap iff byte intervals intersect.
                (
                    MemAccess::StateRegion {
                        root_off: oa,
                        byte_len: la,
                    },
                    MemAccess::StateRegion {
                        root_off: ob,
                        byte_len: lb,
                    },
                ) => {
                    if state_regions_overlap(oa, la, ob, lb) {
                        add_edge(ia, ib);
                        add_edge(ib, ia);
                    }
                }
                (MemAccess::LocalAlloca(a), MemAccess::LocalAlloca(b)) => {
                    if a == b {
                        add_edge(ia, ib);
                        add_edge(ib, ia);
                    }
                }
                (MemAccess::StateRegion { .. }, MemAccess::LocalAlloca(_))
                | (MemAccess::LocalAlloca(_), MemAccess::StateRegion { .. }) => {}
                // Unknown pointer conservatively couples with any non-readonly write/read.
                _ => {
                    add_edge(ia, ib);
                    add_edge(ib, ia);
                }
            }
        }
    }

    // 3. Compute Tarjan SCCs in topological order.
    let sccs = tarjan_scc(n, &adj);
    if sccs.len() < 2 {
        return Ok((false, false));
    }

    // 4. Classify each SCC and compute pressure / SIMD weight.
    //    Track FP/SIMD and GPR integer state pressure separately because CPUs
    //    have independent scalar-integer and FP/SIMD register files (avoids
    //    false register-pressure splits on mixed integer-phasor + FP-filter
    //    synths like `virtual_analog` FM).
    let mut stages: Vec<Stage> = Vec::with_capacity(sccs.len());
    let mut total_fp_pressure: usize = 0;
    let mut total_int_pressure: usize = 0;

    for comp in sccs {
        let mut is_cyclic = false;
        let mut fp_state_slots: HashMap<i64, usize> = HashMap::new();
        let mut int_state_slots: HashMap<i64, usize> = HashMap::new();
        let mut fp_phi_count: usize = 0;
        let mut int_phi_count: usize = 0;
        let mut expensive_math_ops: usize = 0;
        let mut fp_ops: usize = 0;

        for &u in &comp {
            let inst = nodes[u];
            if LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMPHI {
                is_cyclic = true;
                let ty = LLVMTypeOf(inst);
                let w = match scalar_or_vec_byte_size(ty) {
                    Some(sz) if sz >= 32 => 3,
                    Some(sz) if sz >= 16 => 2,
                    _ => 1,
                };
                let elem = if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMVectorTypeKind {
                    LLVMGetElementType(ty)
                } else {
                    ty
                };
                if LLVMGetTypeKind(elem) == LLVMTypeKind::LLVMIntegerTypeKind {
                    int_phi_count += w;
                } else {
                    fp_phi_count += w;
                }
            }
            if let Some(&(acc, is_st)) = mem_info.get(&u) {
                match acc {
                    MemAccess::StateRegion { root_off, byte_len } => {
                        if is_st
                            || written_state_regions
                                .iter()
                                .any(|&(wo, wl)| state_regions_overlap(root_off, byte_len, wo, wl))
                        {
                            is_cyclic = true;
                            if byte_len <= 32 {
                                let w = if byte_len >= 32 {
                                    3
                                } else if byte_len >= 16 {
                                    2
                                } else {
                                    1
                                };
                                let val_ty = if is_st {
                                    LLVMTypeOf(LLVMGetOperand(inst, 0))
                                } else {
                                    LLVMTypeOf(inst)
                                };
                                let elem = if LLVMGetTypeKind(val_ty)
                                    == LLVMTypeKind::LLVMVectorTypeKind
                                {
                                    LLVMGetElementType(val_ty)
                                } else {
                                    val_ty
                                };
                                let target =
                                    if LLVMGetTypeKind(elem) == LLVMTypeKind::LLVMIntegerTypeKind {
                                        &mut int_state_slots
                                    } else {
                                        &mut fp_state_slots
                                    };
                                target
                                    .entry(root_off)
                                    .and_modify(|e| *e = (*e).max(w))
                                    .or_insert(w);
                            }
                        }
                    }
                    MemAccess::LocalAlloca(alloca) => {
                        if is_st {
                            // A write-only IV-indexed stack buffer (e.g. delay-chunk
                            // write buffer `d_wr[k]`) is an acyclic output stream, not
                            // a loop-carried recurrence, only when a single store writes
                            // provably disjoint elements across iterations (two stores at
                            // different affine offsets such as `alloca[iv]` and
                            // `alloca[iv + 1]` carry a cross-iteration WAW dependence).
                            let ptr_op = LLVMGetOperand(inst, 1);
                            let is_iv_write_only = !read_local_allocas.contains(&alloca)
                                && written_local_allocas.get(&alloca).copied().unwrap_or(0) == 1
                                && is_injective_iv_alloca_gep(
                                    ptr_op,
                                    alloca,
                                    iv.phi,
                                    &lp.block_set,
                                );
                            if !is_iv_write_only {
                                is_cyclic = true;
                            }
                        }
                    }
                    MemAccess::Unknown if is_st => {
                        is_cyclic = true;
                    }
                    _ => {}
                }
            }
            if inst_is_expensive_math(inst, lp) {
                expensive_math_ops += 1;
            }
            fp_ops += inst_simd_work_weight(inst, lp);
        }
        let fp_p = fp_phi_count + fp_state_slots.values().sum::<usize>();
        let int_p = int_phi_count + int_state_slots.values().sum::<usize>();
        total_fp_pressure += fp_p;
        total_int_pressure += int_p;
        stages.push(Stage {
            nodes: comp,
            is_cyclic,
            fp_pressure: fp_p,
            int_pressure: int_p,
            expensive_math_ops,
            fp_ops,
        });
    }
    let total_state_pressure = total_fp_pressure.max(total_int_pressure);

    // 4b. Reorder SCCs by cyclic depth `(level, is_cyclic, orig_idx)` so parallel
    //     acyclic computations at the same depth (e.g. LFO-driven trig/sqrt in
    //     `phaser`, `bubble`) cluster into one contiguous SIMD stage before
    //     dependent cyclic stages. Since `tarjan_scc` is already topologically
    //     ordered (`u_scc < v_scc` for every cross-SCC edge `u -> v`), every edge
    //     strictly satisfies `key(u_scc) < key(v_scc)`.
    let mut node_scc = vec![0usize; n];
    for (si, st) in stages.iter().enumerate() {
        for &u in &st.nodes {
            node_scc[u] = si;
        }
    }
    let mut level = vec![0usize; stages.len()];
    for si in 0..stages.len() {
        let out_level = level[si] + usize::from(stages[si].is_cyclic);
        for &u in &stages[si].nodes {
            for &v in &adj[u] {
                let sj = node_scc[v];
                if sj != si && out_level > level[sj] {
                    level[sj] = out_level;
                }
            }
        }
    }
    let mut order: Vec<usize> = (0..stages.len()).collect();
    order.sort_by_key(|&si| (level[si], stages[si].is_cyclic, si));
    if order.iter().enumerate().any(|(i, &si)| i != si) {
        let old = std::mem::take(&mut stages);
        let mut slots: Vec<Option<Stage>> = old.into_iter().map(Some).collect();
        for si in order {
            if let Some(st) = slots[si].take() {
                stages.push(st);
            }
        }
        for (si, st) in stages.iter().enumerate() {
            for &u in &st.nodes {
                node_scc[u] = si;
            }
        }
    }

    // 5. Merge stages cleanly while preserving topological order:
    //    (a) Sink pure `AudioInput` loads as late as possible before any
    //        intervening `AudioOutput` store so we never emit a copy-only stage
    //        for inputs consumed by a later stage (e.g. `autopan`, `svf_mod`).
    //    (b) Merge consecutive acyclic stages together.
    //    (c) Absorb trivial or low-ratio acyclic glue into an adjacent cyclic stage
    //        (prevents splitting 4-op biquad FIRs out of their IIR states).
    //    (d) Merge consecutive cyclic stages unless register pressure is high.
    let scc_has_audio_out: Vec<bool> = stages
        .iter()
        .map(|st| {
            st.nodes.iter().any(|&u| {
                mem_info
                    .get(&u)
                    .is_some_and(|&(acc, _)| matches!(acc, MemAccess::AudioOutput { .. }))
            })
        })
        .collect();
    let mut audio_moves: Vec<(usize, usize, usize)> = Vec::new();
    for (si, st) in stages.iter().enumerate() {
        if st.is_cyclic {
            continue;
        }
        for &u in &st.nodes {
            let is_audio_in = mem_info
                .get(&u)
                .is_some_and(|&(acc, _)| matches!(acc, MemAccess::AudioInput { .. }));
            if !is_audio_in {
                continue;
            }
            let min_user_scc = adj[u]
                .iter()
                .filter_map(|&v| {
                    // Ignore artificial ordering edges `AudioInput -> AudioOutput`;
                    // we check `scc_has_audio_out` explicitly below.
                    let is_out_edge = mem_info
                        .get(&v)
                        .is_some_and(|&(acc, _)| matches!(acc, MemAccess::AudioOutput { .. }))
                        && {
                            let v_inst = nodes[v];
                            let n_ops = LLVMGetNumOperands(v_inst) as u32;
                            !(0..n_ops).any(|oi| LLVMGetOperand(v_inst, oi) == nodes[u])
                        };
                    if is_out_edge {
                        None
                    } else {
                        Some(node_scc[v])
                    }
                })
                .min();
            if let Some(target_scc) = min_user_scc {
                if target_scc > si && !(si..target_scc).any(|mid| scc_has_audio_out[mid]) {
                    audio_moves.push((u, si, target_scc));
                }
            }
        }
    }
    for (u, from_scc, to_scc) in audio_moves {
        stages[from_scc].nodes.retain(|&x| x != u);
        stages[to_scc].nodes.push(u);
        stages[to_scc].nodes.sort_unstable();
        node_scc[u] = to_scc;
    }
    stages.retain(|st| !st.nodes.is_empty());

    let merge_adjacent_acyclic = |list: Vec<Stage>| -> Vec<Stage> {
        let mut out: Vec<Stage> = Vec::new();
        for st in list {
            if let Some(last) = out.last_mut() {
                if !last.is_cyclic && !st.is_cyclic {
                    last.absorb(&st);
                    continue;
                }
            }
            out.push(st);
        }
        out
    };
    stages = merge_adjacent_acyclic(stages);

    // Count distinct incoming cross-stage values for each candidate acyclic stage
    // so tiny low-ratio FIR glue (e.g. 5 FP ops needing 3 buffers in `biquad8`)
    // stays fused with its adjacent cyclic stage.
    let stage_is_worth_simd = |st: &Stage| -> bool {
        if st.is_cyclic {
            return false;
        }
        // If an acyclic stage already executes full-width native SIMD vector
        // math along a voice/harmonic axis (e.g. `<8 x float>` `sin` in
        // `additive64`), exploding its vector inputs into scalar buffers to
        // re-vectorize along the sample axis only adds transpose traffic
        // without increasing SIMD width.
        let native_vec_lanes = tuning.native_f32_lanes().max(4);
        let already_wide_vec_math = st.nodes.iter().any(|&u| {
            let inst = nodes[u];
            if !inst_is_expensive_math(inst, lp) {
                return false;
            }
            let ty = LLVMTypeOf(inst);
            LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMVectorTypeKind
                && LLVMGetVectorSize(ty) >= native_vec_lanes
        });
        if !tuning.has_simd()
            || (st.expensive_math_ops == 0 && st.fp_ops < tuning.loop_dist_min_acyclic_fp_ops())
        {
            return false;
        }
        let in_set: HashSet<usize> = st.nodes.iter().copied().collect();
        let mut ext_in: HashSet<usize> = HashSet::new();
        let mut ext_out: usize = 0;
        for &v_idx in &st.nodes {
            if adj[v_idx].iter().any(|&w| !in_set.contains(&w)) {
                ext_out += 1;
            }
            let v_inst = nodes[v_idx];
            if LLVMGetInstructionOpcode(v_inst) == LLVMOpcode::LLVMPHI {
                continue;
            }
            let n_ops = LLVMGetNumOperands(v_inst) as u32;
            let limit = if LLVMGetInstructionOpcode(v_inst) == LLVMOpcode::LLVMCall {
                n_ops.saturating_sub(1)
            } else {
                n_ops
            };
            for oi in 0..limit {
                if let Some(&u_idx) = node_index.get(&LLVMGetOperand(v_inst, oi)) {
                    if !in_set.contains(&u_idx) {
                        ext_in.insert(u_idx);
                    }
                }
            }
        }
        let lane_width = |idx: usize| -> usize {
            let ty = LLVMTypeOf(nodes[idx]);
            if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMVectorTypeKind {
                LLVMGetVectorSize(ty) as usize
            } else {
                1
            }
        };
        let ext_in_lanes: usize = ext_in.iter().map(|&idx| lane_width(idx)).sum();
        if already_wide_vec_math && ext_in_lanes > 24 {
            return false;
        }
        let ext_out_lanes: usize = st
            .nodes
            .iter()
            .filter(|&&v_idx| adj[v_idx].iter().any(|&w| !in_set.contains(&w)))
            .map(|&v_idx| lane_width(v_idx))
            .sum();
        let _ = ext_out;
        let edges = (ext_in_lanes + ext_out_lanes).max(1);
        let work = st.fp_ops + st.expensive_math_ops * 12;
        if st.expensive_math_ops > 0 {
            work >= 2 * edges
        } else {
            st.fp_ops >= 3 * ext_in_lanes.max(1) && work >= 2 * edges
        }
    };

    // Absorb trivial / low-ratio acyclic glue into adjacent cyclic stage.
    let mut merged: Vec<Stage> = Vec::new();
    for st in stages {
        if !st.is_cyclic && !stage_is_worth_simd(&st) {
            if let Some(last) = merged.last_mut() {
                if last.is_cyclic {
                    last.absorb(&st);
                    continue;
                }
            }
        }
        merged.push(st);
    }
    if merged.len() >= 2
        && !merged[0].is_cyclic
        && !stage_is_worth_simd(&merged[0])
        && merged[1].is_cyclic
    {
        let first = merged.remove(0);
        let mut combined = first;
        combined.absorb(&merged[0]);
        merged[0] = combined;
    }
    stages = merge_adjacent_acyclic(merged);

    // Pack consecutive cyclic stages using target-derived FP/SIMD and GPR budgets.
    let high_fp_pressure = total_fp_pressure > tuning.loop_dist_high_pressure_fp();
    let high_int_pressure = total_int_pressure > tuning.loop_dist_high_pressure_int();
    let high_pressure = high_fp_pressure || high_int_pressure;
    let max_fp_stage = tuning.loop_dist_max_stage_fp_states();
    let max_int_stage = tuning.loop_dist_max_stage_int_states();
    let mut final_stages: Vec<Stage> = Vec::new();
    for st in stages {
        if let Some(last) = final_stages.last_mut() {
            if last.is_cyclic
                && st.is_cyclic
                && (!high_pressure
                    || (last.fp_pressure + st.fp_pressure <= max_fp_stage
                        && last.int_pressure + st.int_pressure <= max_int_stage))
            {
                last.absorb(&st);
                continue;
            }
        }
        final_stages.push(st);
    }

    if final_stages.len() < 2 {
        return Ok((false, false));
    }

    let has_simd_stage = final_stages.iter().any(&stage_is_worth_simd);
    let max_fp_pressure = final_stages
        .iter()
        .map(|s| s.fp_pressure)
        .max()
        .unwrap_or(0);
    let max_int_pressure = final_stages
        .iter()
        .map(|s| s.int_pressure)
        .max()
        .unwrap_or(0);
    let splits_pressure = (high_fp_pressure && max_fp_pressure < total_fp_pressure)
        || (high_int_pressure && max_int_pressure < total_int_pressure);
    if !has_simd_stage && !splits_pressure {
        return Ok((false, false));
    }

    // 6. Assign every node to its final stage, sink cheap fan-out/unpacking ops
    //    into their sole consumer stage to minimize inter-stage buffer traffic
    //    (e.g. `extractelement`s of `<8 x float>` resonators and `gi * xin` in
    //    `frenchbell` and `filter_bank`), and identify inter-stage buffer edges.
    let mut node_stage = vec![0usize; n];
    for (si, st) in final_stages.iter().enumerate() {
        for &u in &st.nodes {
            node_stage[u] = si;
        }
    }

    // Reverse-sink pure non-PHI instructions whose users all live in one later
    // stage `sj > si`, whenever sinking does not increase inter-stage bytes.
    for u in (0..n).rev() {
        let su = node_stage[u];
        let u_inst = nodes[u];
        let op = LLVMGetInstructionOpcode(u_inst);
        if op == LLVMOpcode::LLVMPHI
            || mem_info.contains_key(&u)
            || has_external_uses_outside_blocks(u_inst, &lp.block_set)
            || adj[u].is_empty()
        {
            continue;
        }
        let is_unpack_or_cast = matches!(
            op,
            LLVMOpcode::LLVMExtractElement
                | LLVMOpcode::LLVMInsertElement
                | LLVMOpcode::LLVMShuffleVector
                | LLVMOpcode::LLVMBitCast
                | LLVMOpcode::LLVMFPExt
                | LLVMOpcode::LLVMFPTrunc
                | LLVMOpcode::LLVMZExt
                | LLVMOpcode::LLVMSExt
                | LLVMOpcode::LLVMTrunc
        );
        let is_cheap_alu = (!has_simd_stage
            && matches!(
                op,
                LLVMOpcode::LLVMFAdd
                    | LLVMOpcode::LLVMFSub
                    | LLVMOpcode::LLVMFMul
                    | LLVMOpcode::LLVMFNeg
                    | LLVMOpcode::LLVMAdd
                    | LLVMOpcode::LLVMSub
                    | LLVMOpcode::LLVMAnd
                    | LLVMOpcode::LLVMOr
                    | LLVMOpcode::LLVMXor
            ))
            || (has_simd_stage
                && matches!(op, LLVMOpcode::LLVMAdd | LLVMOpcode::LLVMSub)
                && LLVMGetTypeKind(LLVMTypeOf(u_inst)) == LLVMTypeKind::LLVMIntegerTypeKind);
        let is_passthrough_fp_hop = has_simd_stage
            && !final_stages[su].is_cyclic
            && matches!(
                op,
                LLVMOpcode::LLVMFAdd
                    | LLVMOpcode::LLVMFSub
                    | LLVMOpcode::LLVMFMul
                    | LLVMOpcode::LLVMFNeg
            );
        if !is_unpack_or_cast && !is_cheap_alu && !is_passthrough_fp_hop {
            continue;
        }
        // All in-loop consumers must live in the exact same later stage `sj > su`.
        let first_dst = node_stage[adj[u][0]];
        if first_dst <= su || !adj[u].iter().all(|&v| node_stage[v] == first_dst) {
            continue;
        }
        if has_simd_stage && !is_unpack_or_cast && !final_stages[first_dst].is_cyclic {
            continue;
        }
        // Only sink into a cyclic stage if `u` is cheap ALU (don't pull scalar
        // unpack into an acyclic SIMD stage if it prevents vectorization, wait:
        // sinking `extractelement` into a cyclic consumer stage is always good,
        // and sinking `extractelement` into an acyclic stage leaves the vector
        // in the cyclic producer and lets `buf_allocas` split it cleanly).
        let out_bytes = scalar_or_vec_byte_size(LLVMTypeOf(u_inst)).unwrap_or(0);
        let mut in_bytes: i64 = 0;
        let mut in_loop_ops = 0usize;
        let mut all_in_loop_ops_earlier = true;
        let n_ops = LLVMGetNumOperands(u_inst) as u32;
        let mut operands_ok = true;
        for oi in 0..n_ops {
            let operand = LLVMGetOperand(u_inst, oi);
            if let Some(&p_idx) = node_index.get(&operand) {
                in_loop_ops += 1;
                if node_stage[p_idx] >= su {
                    all_in_loop_ops_earlier = false;
                }
                if node_stage[p_idx] < first_dst {
                    if !is_bufferable_type(LLVMTypeOf(operand)) {
                        operands_ok = false;
                        break;
                    }
                    in_bytes += scalar_or_vec_byte_size(LLVMTypeOf(operand)).unwrap_or(0);
                }
            }
        }
        if !operands_ok {
            continue;
        }
        if is_passthrough_fp_hop
            && !is_unpack_or_cast
            && !is_cheap_alu
            && !(in_loop_ops == 1 && all_in_loop_ops_earlier)
        {
            continue;
        }
        // Always sink `ExtractElement` (avoids splitting 1 vector edge into W scalar
        // buffers, e.g. 48 scalar buffers -> 4 vector buffers in `frenchbell`);
        // otherwise sink when operands crossing into `first_dst` are no wider than `u`.
        if op == LLVMOpcode::LLVMExtractElement || in_bytes <= out_bytes {
            final_stages[su].nodes.retain(|&x| x != u);
            final_stages[first_dst].nodes.push(u);
            node_stage[u] = first_dst;
        }
    }
    final_stages.retain(|st| !st.nodes.is_empty());
    if final_stages.len() < 2 {
        return Ok((false, false));
    }
    for (si, st) in final_stages.iter_mut().enumerate() {
        st.nodes.sort_unstable();
        for &u in &st.nodes {
            node_stage[u] = si;
        }
    }

    // Collect every value produced in stage `si` that is consumed in some later
    // stage `sj > si`, plus live-out values from acyclic stages (so vectorized
    // loops never have live-out scalar SSA uses).
    let mut buffered_nodes: Vec<usize> = Vec::new();
    let mut buffered_set: HashSet<usize> = HashSet::new();
    let mut stage_reads: Vec<Vec<usize>> = vec![Vec::new(); final_stages.len()];
    let mut stage_writes: Vec<Vec<usize>> = vec![Vec::new(); final_stages.len()];
    let mut acyclic_liveouts: Vec<usize> = Vec::new();

    for (v_idx, &v_inst) in nodes.iter().enumerate() {
        let sv = node_stage[v_idx];
        let op = LLVMGetInstructionOpcode(v_inst);
        if op == LLVMOpcode::LLVMPHI {
            let back = phi_back[&v_inst];
            if let Some(&b_idx) = node_index.get(&back) {
                let sb = node_stage[b_idx];
                if sb < sv {
                    if !is_bufferable_type(LLVMTypeOf(back)) {
                        return Ok((false, false));
                    }
                    if buffered_set.insert(b_idx) {
                        buffered_nodes.push(b_idx);
                        stage_writes[sb].push(b_idx);
                    }
                    if !stage_reads[sv].contains(&b_idx) {
                        stage_reads[sv].push(b_idx);
                    }
                }
            }
        } else {
            let n_ops = LLVMGetNumOperands(v_inst) as u32;
            let limit = if op == LLVMOpcode::LLVMCall {
                n_ops.saturating_sub(1)
            } else {
                n_ops
            };
            for oi in 0..limit {
                let operand = LLVMGetOperand(v_inst, oi);
                if let Some(&u_idx) = node_index.get(&operand) {
                    let su = node_stage[u_idx];
                    if su < sv {
                        if !is_bufferable_type(LLVMTypeOf(operand)) {
                            return Ok((false, false));
                        }
                        if buffered_set.insert(u_idx) {
                            buffered_nodes.push(u_idx);
                            stage_writes[su].push(u_idx);
                        }
                        if !stage_reads[sv].contains(&u_idx) {
                            stage_reads[sv].push(u_idx);
                        }
                    }
                }
            }
        }
        if !final_stages[sv].is_cyclic && has_external_uses_outside_blocks(v_inst, &lp.block_set) {
            if !is_bufferable_type(LLVMTypeOf(v_inst)) {
                return Ok((false, false));
            }
            if buffered_set.insert(v_idx) {
                buffered_nodes.push(v_idx);
                stage_writes[sv].push(v_idx);
            }
            acyclic_liveouts.push(v_idx);
        }
    }

    let has_expensive_simd_math = final_stages
        .iter()
        .any(|st| stage_is_worth_simd(st) && st.expensive_math_ops > 0);
    let max_buffer_edges = tuning.loop_dist_max_buffer_edges(has_expensive_simd_math);
    if buffered_nodes.len() > max_buffer_edges {
        return Ok((false, false));
    }

    // Require inter-stage stack-buffer traffic to be paid for by either register-
    // pressure reduction or enough SIMD math work (avoids buffering 40+ delay
    // taps just to vectorize a single `exp` as in `bubble`).
    if !splits_pressure {
        let total_lane_bufs: usize = buffered_nodes
            .iter()
            .map(|&idx| {
                let ty = LLVMTypeOf(nodes[idx]);
                if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMVectorTypeKind {
                    LLVMGetVectorSize(ty) as usize
                } else {
                    1
                }
            })
            .sum();
        let simd_work: usize = final_stages
            .iter()
            .filter(|st| stage_is_worth_simd(st))
            .map(|st| st.fp_ops + st.expensive_math_ops * 12)
            .sum();
        // Under strict FP (`!AllowReassoc`), a tiny cheap acyclic stage
        // (`<= 14` ALU ops, no expensive math) feeding a low-pressure scalar
        // recurrence (`<= 4` states) executes for free inside the recurrence's
        // serial latency shadow; splitting it only adds stack-buffer traffic.
        // Under `--fast-math`, `recurrence_reassoc` breaks the recurrence via
        // Estrin lookahead so splitting remains profitable.
        if !has_expensive_simd_math && simd_work <= 14 && total_state_pressure <= 4 {
            let cyclic_has_reassoc = final_stages.iter().filter(|st| st.is_cyclic).any(|st| {
                st.nodes.iter().any(|&u| {
                    let inst = nodes[u];
                    matches!(
                        LLVMGetInstructionOpcode(inst),
                        LLVMOpcode::LLVMFAdd | LLVMOpcode::LLVMFSub | LLVMOpcode::LLVMFMul
                    ) && (LLVMGetFastMathFlags(inst) & LLVMFastMathAllowReassoc) != 0
                })
            });
            if !cyclic_has_reassoc {
                return Ok((false, false));
            }
        }
        let min_ratio = if has_expensive_simd_math { 2 } else { 3 };
        if total_lane_bufs > 24
            && (simd_work < min_ratio * total_lane_bufs
                || (!has_expensive_simd_math && total_lane_bufs > 32))
        {
            return Ok((false, false));
        }
    }

    // Collect audio I/O base pointers to decide whether a disjointness guard is required.
    let mut audio_writes_info: Vec<(LLVMValueRef, u64, Option<LLVMValueRef>)> = Vec::new();
    let mut audio_reads_info: Vec<(LLVMValueRef, u64, Option<LLVMValueRef>)> = Vec::new();
    for &(acc, _) in mem_info.values() {
        match acc {
            MemAccess::AudioOutput {
                base,
                elem_bytes,
                offset,
            } => {
                if let Some(&(_, prev_eb, prev_off)) =
                    audio_writes_info.iter().find(|&&(b, _, _)| b == base)
                {
                    if prev_eb != elem_bytes || prev_off != offset {
                        return Ok((false, false));
                    }
                } else {
                    audio_writes_info.push((base, elem_bytes, offset));
                }
            }
            MemAccess::AudioInput {
                base,
                elem_bytes,
                offset,
            } => {
                if let Some(&(_, prev_eb, prev_off)) =
                    audio_reads_info.iter().find(|&&(b, _, _)| b == base)
                {
                    if prev_eb != elem_bytes || prev_off != offset {
                        return Ok((false, false));
                    }
                } else {
                    audio_reads_info.push((base, elem_bytes, offset));
                }
            }
            _ => {}
        }
    }
    // Same-base read & write is only in-place when both use the exact same index
    // offset; different offsets on the same base have a loop-carried dependence.
    for &(rb, _, roff) in &audio_reads_info {
        if let Some(&(_, _, woff)) = audio_writes_info.iter().find(|&&(wb, _, _)| wb == rb) {
            if roff != woff {
                return Ok((false, false));
            }
        }
    }
    let any_audio_offset = audio_writes_info
        .iter()
        .chain(audio_reads_info.iter())
        .any(|&(_, _, off)| off.is_some());
    if any_audio_offset
        && !audio_writes_info.is_empty()
        && (audio_writes_info.len() >= 2 || !audio_reads_info.is_empty())
    {
        return Ok((false, false));
    }
    let audio_writes: Vec<(LLVMValueRef, u64)> = audio_writes_info
        .iter()
        .map(|&(b, eb, _)| (b, eb))
        .collect();
    let audio_reads: Vec<(LLVMValueRef, u64)> =
        audio_reads_info.iter().map(|&(b, eb, _)| (b, eb)).collect();
    let Some(audio_guard) = AudioAliasGuardPlan::new(&audio_writes, &audio_reads, &iv, None) else {
        return Ok((false, false));
    };
    // Always guard multiple audio writes regardless of `has_simd_stage`: splitting
    // two scalar writes into separate stages changes partial-overlap semantics (`out2 = out1 + 1`).
    let need_audio_guard = audio_guard.needs_guard();
    let need_trip_guard = !iv.is_proven_positive();
    let need_guard = need_audio_guard || need_trip_guard;
    let chunk_size = tuning.chunk_size();

    // 7. Pre-validate total lane buffer count before mutating `entry_bb`, then
    //    allocate `[chunk_size x elem_T]` 32-byte aligned buffers in entry block.
    //    Vector values `<W x T>` that touch an acyclic SIMD stage are split into
    //    `W` scalar lane buffers so outer sample-axis `LoopVectorize` never sees
    //    `<W x T>` loads/stores; cyclic-to-cyclic vector edges stay native
    //    `[chunk_size x <W x T>]` for single-instruction `vmovaps` traffic.
    let mut buffer_specs: Vec<(usize, LLVMTypeRef, LLVMTypeRef, usize)> =
        Vec::with_capacity(buffered_nodes.len());
    let mut total_lane_buffers = 0usize;
    for &u_idx in &buffered_nodes {
        let val_ty = LLVMTypeOf(nodes[u_idx]);
        let touches_acyclic = !final_stages[node_stage[u_idx]].is_cyclic
            || stage_reads
                .iter()
                .enumerate()
                .any(|(si, r)| !final_stages[si].is_cyclic && r.contains(&u_idx));
        let (buf_elem_ty, lanes) =
            if touches_acyclic && LLVMGetTypeKind(val_ty) == LLVMTypeKind::LLVMVectorTypeKind {
                (
                    LLVMGetElementType(val_ty),
                    LLVMGetVectorSize(val_ty) as usize,
                )
            } else {
                (val_ty, 1usize)
            };
        total_lane_buffers += lanes;
        if total_lane_buffers > max_buffer_edges {
            return Ok((false, false));
        }
        buffer_specs.push((u_idx, val_ty, buf_elem_ty, lanes));
    }
    let entry_bb = LLVMGetEntryBasicBlock(function);
    let entry_b = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(entry_b, LLVMGetFirstInstruction(entry_bb));
    type LaneBuffer = (LLVMValueRef, LLVMTypeRef, LLVMTypeRef);
    let mut buf_allocas: HashMap<usize, (LLVMTypeRef, Vec<LaneBuffer>)> = HashMap::new();
    for (bi, (u_idx, val_ty, buf_elem_ty, lanes)) in buffer_specs.into_iter().enumerate() {
        let arr_ty = LLVMArrayType2(buf_elem_ty, chunk_size);
        let mut lane_bufs = Vec::with_capacity(lanes);
        for lane in 0..lanes {
            let cname = CString::new(format!("dist.buf.{bi}.{lane}"))
                .unwrap_or_else(|_| CString::default());
            let alloca = LLVMBuildAlloca(entry_b, arr_ty, cname.as_ptr());
            LLVMSetAlignment(alloca, tuning.chunk_buffer_align());
            lane_bufs.push((alloca, arr_ty, buf_elem_ty));
        }
        buf_allocas.insert(u_idx, (val_ty, lane_bufs));
    }
    LLVMDisposeBuilder(entry_b);

    // 8. Build the outer chunked loop CFG right before `lp.header`.
    let insert_before = lp.header;
    let chunk_pre = LLVMInsertBasicBlockInContext(context, insert_before, c"dist.pre".as_ptr());
    let chunk_header =
        LLVMInsertBasicBlockInContext(context, insert_before, c"dist.chunk".as_ptr());

    let mut stage_bbs: Vec<(LLVMBasicBlockRef, LLVMBasicBlockRef)> =
        Vec::with_capacity(final_stages.len());
    for si in 0..final_stages.len() {
        let body_name = CString::new(format!("dist.s{si}")).unwrap_or_else(|_| CString::default());
        let exit_name =
            CString::new(format!("dist.s{si}.end")).unwrap_or_else(|_| CString::default());
        let s_body = LLVMInsertBasicBlockInContext(context, insert_before, body_name.as_ptr());
        let s_exit = LLVMInsertBasicBlockInContext(context, insert_before, exit_name.as_ptr());
        stage_bbs.push((s_body, s_exit));
    }
    let chunk_latch = stage_bbs[final_stages.len() - 1].1;

    // Wire `lp.preheader`: either through `dist.guard` (with original `lp.header`
    // as cold overlap fallback) or directly to `dist.pre`.
    let ordered_phis: Vec<LLVMValueRef> = header_phis(bb)
        .into_iter()
        .filter(|&p| p != iv.phi)
        .collect();
    let guard_bb = if need_guard {
        let gbb = LLVMInsertBasicBlockInContext(context, chunk_pre, c"dist.guard".as_ptr());
        redirect_terminator_target(lp.preheader, lp.header, gbb);
        let gb = LLVMCreateBuilderInContext(context);
        LLVMPositionBuilderAtEnd(gb, gbb);
        let mut safe = if need_trip_guard {
            iv.build_positive_trip_guard(gb)
        } else {
            LLVMConstInt(LLVMInt1TypeInContext(context), 1, 0)
        };
        if let Some(ag) = audio_guard.emit(context, module, gb, &iv) {
            safe = if need_trip_guard {
                LLVMBuildAnd(gb, safe, ag, c"dist.safe".as_ptr())
            } else {
                ag
            };
        }
        let br = LLVMBuildCondBr(gb, safe, chunk_pre, lp.header);
        mark_likely_branch(context, br);
        LLVMDisposeBuilder(gb);
        Some(gbb)
    } else {
        redirect_terminator_target(lp.preheader, lp.header, chunk_pre);
        None
    };

    let b = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderAtEnd(b, chunk_pre);
    LLVMBuildBr(b, chunk_header);

    // Build `chunk_header`: `chunk_start`, outer PHIs for all non-IV loop PHIs, and `chunk_len`.
    LLVMPositionBuilderAtEnd(b, chunk_header);
    let chunk_start = LLVMBuildPhi(b, iv.ty, c"chunk.start".as_ptr());
    let mut init_vals = [iv.init];
    let mut init_bbs = [chunk_pre];
    LLVMAddIncoming(
        chunk_start,
        init_vals.as_mut_ptr(),
        init_bbs.as_mut_ptr(),
        1,
    );

    let mut outer_phis: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    for &orig_phi in &ordered_phis {
        let ophi = LLVMBuildPhi(b, LLVMTypeOf(orig_phi), c"chunk.phi".as_ptr());
        let mut ivs = [phi_init[&orig_phi]];
        let mut ibs = [chunk_pre];
        LLVMAddIncoming(ophi, ivs.as_mut_ptr(), ibs.as_mut_ptr(), 1);
        outer_phis.insert(orig_phi, ophi);
    }

    let c_chunk = LLVMConstInt(iv.ty, chunk_size, 0);
    let c_zero = LLVMConstInt(iv.ty, 0, 0);
    let c_one = LLVMConstInt(iv.ty, 1, 0);
    let chunk_len = if iv.is_exact_chunk_multiple(chunk_size) {
        c_chunk
    } else {
        let rem = LLVMBuildSub(b, iv.end, chunk_start, c"chunk.rem".as_ptr());
        let gt = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntUGT,
            rem,
            c_chunk,
            c"chunk.gt".as_ptr(),
        );
        LLVMBuildSelect(b, gt, c_chunk, rem, c"chunk.len".as_ptr())
    };
    LLVMBuildBr(b, stage_bbs[0].0);

    // Track chunk-end values for `outer_phis` and live-out instructions.
    let mut chunk_exit_vals: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
    let mut need_scalarize = false;
    let i32_ty = LLVMInt32TypeInContext(context);
    let i64_ty = LLVMInt64TypeInContext(context);
    let zero_i64 = LLVMConstInt(i64_ty, 0, 0);

    for (si, st) in final_stages.iter().enumerate() {
        let s_pre = if si == 0 {
            chunk_header
        } else {
            stage_bbs[si - 1].1
        };
        let (s_body, s_exit) = stage_bbs[si];

        LLVMPositionBuilderAtEnd(b, s_body);
        let k_phi = LLVMBuildPhi(b, iv.ty, c"k".as_ptr());
        let mut k_ivals = [c_zero];
        let mut k_ibbs = [s_pre];
        LLVMAddIncoming(k_phi, k_ivals.as_mut_ptr(), k_ibbs.as_mut_ptr(), 1);

        let mut stage_val_map: HashMap<LLVMValueRef, LLVMValueRef> = HashMap::new();
        let mut stage_phis: Vec<(LLVMValueRef, LLVMValueRef)> = Vec::new();
        for &u in &st.nodes {
            let orig = nodes[u];
            if LLVMGetInstructionOpcode(orig) == LLVMOpcode::LLVMPHI {
                let inner_phi = LLVMBuildPhi(b, LLVMTypeOf(orig), c"sphi".as_ptr());
                let mut ivs = [outer_phis[&orig]];
                let mut ibs = [s_pre];
                LLVMAddIncoming(inner_phi, ivs.as_mut_ptr(), ibs.as_mut_ptr(), 1);
                stage_val_map.insert(orig, inner_phi);
                stage_phis.push((orig, inner_phi));
            }
        }

        // Check if this stage needs `iv.phi`, `iv.back`, or any rematerializable
        // IV/read-only-buffer expressions (including non-IV PHI backedges),
        // pulling transitive rematerializable prerequisites in program order.
        let mut needed_remat_set: HashSet<LLVMValueRef> = HashSet::new();
        let mut uses_iv_directly = false;
        let mut uses_iv_back = false;
        for &u in &st.nodes {
            let orig = nodes[u];
            if LLVMGetInstructionOpcode(orig) == LLVMOpcode::LLVMPHI {
                let back = phi_back[&orig];
                if back == iv.phi {
                    uses_iv_directly = true;
                } else if back == iv.back {
                    uses_iv_back = true;
                } else if remat_set.contains(&back) {
                    needed_remat_set.insert(back);
                }
                continue;
            }
            let n_ops = LLVMGetNumOperands(orig) as u32;
            let limit = if LLVMGetInstructionOpcode(orig) == LLVMOpcode::LLVMCall {
                n_ops.saturating_sub(1)
            } else {
                n_ops
            };
            for oi in 0..limit {
                let operand = LLVMGetOperand(orig, oi);
                if operand == iv.phi {
                    uses_iv_directly = true;
                } else if operand == iv.back {
                    uses_iv_back = true;
                } else if remat_set.contains(&operand) {
                    needed_remat_set.insert(operand);
                }
            }
        }
        for &r in remat_order.iter().rev() {
            if !needed_remat_set.contains(&r) {
                continue;
            }
            let n_ops = LLVMGetNumOperands(r) as u32;
            for oi in 0..n_ops {
                let operand = LLVMGetOperand(r, oi);
                if operand == iv.phi {
                    uses_iv_directly = true;
                } else if operand == iv.back {
                    uses_iv_back = true;
                } else if remat_set.contains(&operand) {
                    needed_remat_set.insert(operand);
                }
            }
        }
        let needed_remat: Vec<LLVMValueRef> = remat_order
            .iter()
            .copied()
            .filter(|r| needed_remat_set.contains(r))
            .collect();
        if uses_iv_directly || uses_iv_back || !needed_remat.is_empty() {
            let stage_iv = iv.build_iv_add(b, chunk_start, k_phi, c"siv");
            stage_val_map.insert(iv.phi, stage_iv);
            if uses_iv_back {
                let stage_iv_next = iv.build_iv_add(b, stage_iv, c_one, c"siv.next");
                stage_val_map.insert(iv.back, stage_iv_next);
            }
        }

        // Load all inter-stage inputs consumed by this stage from `[64 x scalar_T]`.
        let k_idx64 = if LLVMGetIntTypeWidth(iv.ty) == 64 {
            k_phi
        } else {
            LLVMBuildZExt(b, k_phi, i64_ty, c"k64".as_ptr())
        };
        for &u in &stage_reads[si] {
            let (val_ty, ref lane_bufs) = buf_allocas[&u];
            if lane_bufs.len() == 1 {
                let (alloca, arr_ty, elem_ty) = lane_bufs[0];
                let mut idxs = [zero_i64, k_idx64];
                let ptr =
                    LLVMBuildInBoundsGEP2(b, arr_ty, alloca, idxs.as_mut_ptr(), 2, c"blp".as_ptr());
                let loaded = LLVMBuildLoad2(b, elem_ty, ptr, c"bl".as_ptr());
                if let Some(sz) = scalar_or_vec_byte_size(elem_ty) {
                    LLVMSetAlignment(loaded, (sz as u32).max(1));
                }
                stage_val_map.insert(nodes[u], loaded);
            } else {
                let mut vec_val = LLVMGetPoison(val_ty);
                for (lane, &(alloca, arr_ty, elem_ty)) in lane_bufs.iter().enumerate() {
                    let mut idxs = [zero_i64, k_idx64];
                    let ptr = LLVMBuildInBoundsGEP2(
                        b,
                        arr_ty,
                        alloca,
                        idxs.as_mut_ptr(),
                        2,
                        c"blp".as_ptr(),
                    );
                    let loaded = LLVMBuildLoad2(b, elem_ty, ptr, c"bl".as_ptr());
                    if let Some(sz) = scalar_or_vec_byte_size(elem_ty) {
                        LLVMSetAlignment(loaded, (sz as u32).max(1));
                    }
                    vec_val = LLVMBuildInsertElement(
                        b,
                        vec_val,
                        loaded,
                        LLVMConstInt(i32_ty, lane as u64, 0),
                        c"blv".as_ptr(),
                    );
                }
                stage_val_map.insert(nodes[u], vec_val);
            }
        }

        // Re-emit needed rematerializable IV/read-only-buffer expressions for this stage.
        for r in needed_remat {
            let cloned = LLVMInstructionClone(r);
            LLVMInsertIntoBuilder(b, cloned);
            let n_ops = LLVMGetNumOperands(cloned) as u32;
            for oi in 0..n_ops {
                let op = LLVMGetOperand(cloned, oi);
                if let Some(&mapped) = stage_val_map.get(&op) {
                    LLVMSetOperand(cloned, oi, mapped);
                }
            }
            stage_val_map.insert(r, cloned);
        }

        // Clone all non-PHI instructions of this stage in original program order.
        for &u in &st.nodes {
            let orig = nodes[u];
            if LLVMGetInstructionOpcode(orig) == LLVMOpcode::LLVMPHI {
                continue;
            }
            let cloned = LLVMInstructionClone(orig);
            LLVMInsertIntoBuilder(b, cloned);
            let n_ops = LLVMGetNumOperands(cloned) as u32;
            let limit = if LLVMGetInstructionOpcode(cloned) == LLVMOpcode::LLVMCall {
                n_ops.saturating_sub(1)
            } else {
                n_ops
            };
            for oi in 0..limit {
                let op = LLVMGetOperand(cloned, oi);
                if let Some(&mapped) = stage_val_map.get(&op) {
                    LLVMSetOperand(cloned, oi, mapped);
                }
            }
            stage_val_map.insert(orig, cloned);
        }

        // Store all inter-stage outputs produced by this stage into `[64 x scalar_T]`.
        for &u in &stage_writes[si] {
            let (_, ref lane_bufs) = buf_allocas[&u];
            let val = stage_val_map.get(&nodes[u]).copied().unwrap_or(nodes[u]);
            if lane_bufs.len() == 1 {
                let (alloca, arr_ty, elem_ty) = lane_bufs[0];
                let mut idxs = [zero_i64, k_idx64];
                let ptr =
                    LLVMBuildInBoundsGEP2(b, arr_ty, alloca, idxs.as_mut_ptr(), 2, c"bsp".as_ptr());
                let st_inst = LLVMBuildStore(b, val, ptr);
                if let Some(sz) = scalar_or_vec_byte_size(elem_ty) {
                    LLVMSetAlignment(st_inst, (sz as u32).max(1));
                }
            } else {
                for (lane, &(alloca, arr_ty, elem_ty)) in lane_bufs.iter().enumerate() {
                    let elem = LLVMBuildExtractElement(
                        b,
                        val,
                        LLVMConstInt(i32_ty, lane as u64, 0),
                        c"bse".as_ptr(),
                    );
                    let mut idxs = [zero_i64, k_idx64];
                    let ptr = LLVMBuildInBoundsGEP2(
                        b,
                        arr_ty,
                        alloca,
                        idxs.as_mut_ptr(),
                        2,
                        c"bsp".as_ptr(),
                    );
                    let st_inst = LLVMBuildStore(b, elem, ptr);
                    if let Some(sz) = scalar_or_vec_byte_size(elem_ty) {
                        LLVMSetAlignment(st_inst, (sz as u32).max(1));
                    }
                }
            }
        }

        // Wire inner header PHI backedges.
        for &(orig_phi, inner_phi) in &stage_phis {
            let back = phi_back[&orig_phi];
            let mapped_back = stage_val_map.get(&back).copied().unwrap_or(back);
            let mut bvals = [mapped_back];
            let mut bbbs = [s_body];
            LLVMAddIncoming(inner_phi, bvals.as_mut_ptr(), bbbs.as_mut_ptr(), 1);
        }

        // Stage latch.
        let k_next = LLVMBuildNSWAdd(b, k_phi, c_one, c"k.next".as_ptr());
        let mut k_bvals = [k_next];
        let mut k_bbbs = [s_body];
        LLVMAddIncoming(k_phi, k_bvals.as_mut_ptr(), k_bbbs.as_mut_ptr(), 1);
        let k_done = LLVMBuildICmp(
            b,
            LLVMIntPredicate::LLVMIntEQ,
            k_next,
            chunk_len,
            c"k.done".as_ptr(),
        );
        let s_br = LLVMBuildCondBr(b, k_done, s_exit, s_body);

        // Annotate acyclic stages with `llvm.loop.parallel_accesses` so Stage 2/3
        // `LoopVectorize` widens them cleanly with zero runtime alias checks.
        // For stages with VFABI scalar math calls (`sinf`/`cosf`/`expf`/etc.),
        // supply the target's native SLEEF lane width so LLVM's conservative
        // opaque-call cost model does not reject profitable vector math.
        if !st.is_cyclic {
            expand_vector_reductions_in_block(context, s_body);
            let mut has_vfabi_math = false;
            let mut scan = LLVMGetFirstInstruction(s_body);
            while !scan.is_null() {
                if LLVMGetInstructionOpcode(scan) == LLVMOpcode::LLVMCall {
                    let cname = fn_name(LLVMGetCalledValue(scan));
                    if matches!(
                        cname.as_str(),
                        "sinf"
                            | "cosf"
                            | "tanf"
                            | "tanhf"
                            | "atanf"
                            | "atan2f"
                            | "expf"
                            | "logf"
                            | "powf"
                    ) {
                        has_vfabi_math = true;
                        break;
                    }
                }
                scan = LLVMGetNextInstruction(scan);
            }
            let parallel = match (has_vfabi_math, tuning.vfabi_f32_lanes()) {
                (true, Some(w)) => ParallelLoop::with_vector_width(context, w)?,
                _ => ParallelLoop::new(context)?,
            };
            let access_kind = LLVMGetMDKindIDInContext(context, c"llvm.access.group".as_ptr(), 17);
            let loop_kind = LLVMGetMDKindIDInContext(context, c"llvm.loop".as_ptr(), 9);
            let access_val = LLVMMetadataAsValue(context, parallel.accesses);
            let loop_val = LLVMMetadataAsValue(context, parallel.id);
            let mut cur = LLVMGetFirstInstruction(s_body);
            while !cur.is_null() {
                let op = LLVMGetInstructionOpcode(cur);
                if op == LLVMOpcode::LLVMLoad || op == LLVMOpcode::LLVMStore {
                    LLVMSetMetadata(cur, access_kind, access_val);
                }
                if LLVMGetTypeKind(LLVMTypeOf(cur)) == LLVMTypeKind::LLVMVectorTypeKind {
                    need_scalarize = true;
                }
                cur = LLVMGetNextInstruction(cur);
            }
            LLVMSetMetadata(s_br, loop_kind, loop_val);
            if has_vfabi_math {
                need_scalarize = true;
            }
        }

        // Build `s_exit`: extract chunk-end values & branch to next stage (or chunk latch).
        LLVMPositionBuilderAtEnd(b, s_exit);
        if st.is_cyclic {
            for &u in &st.nodes {
                let orig = nodes[u];
                if let Some(&mapped) = stage_val_map.get(&orig) {
                    chunk_exit_vals.insert(orig, mapped);
                }
            }
            for &(orig_phi, _) in &stage_phis {
                let back = phi_back[&orig_phi];
                let mapped_back = stage_val_map.get(&back).copied().unwrap_or(back);
                // Record next-chunk PHI value under a dedicated map entry via `outer_phis`.
                let mut bvals = [mapped_back];
                let mut bbbs = [chunk_latch];
                LLVMAddIncoming(
                    outer_phis[&orig_phi],
                    bvals.as_mut_ptr(),
                    bbbs.as_mut_ptr(),
                    1,
                );
            }
        } else {
            // Read live-out values of acyclic stages from `buf[chunk_len - 1]`
            // so `LoopVectorize` sees zero live-out SSA values from `s_body`.
            let stage_liveouts: Vec<usize> = acyclic_liveouts
                .iter()
                .copied()
                .filter(|&u| node_stage[u] == si)
                .collect();
            if !stage_liveouts.is_empty() {
                let last_k = LLVMBuildSub(b, chunk_len, c_one, c"lastk".as_ptr());
                let last_k64 = if LLVMGetIntTypeWidth(iv.ty) == 64 {
                    last_k
                } else {
                    LLVMBuildZExt(b, last_k, i64_ty, c"lastk64".as_ptr())
                };
                for u in stage_liveouts {
                    let (val_ty, ref lane_bufs) = buf_allocas[&u];
                    if lane_bufs.len() == 1 {
                        let (alloca, arr_ty, elem_ty) = lane_bufs[0];
                        let mut idxs = [zero_i64, last_k64];
                        let ptr = LLVMBuildInBoundsGEP2(
                            b,
                            arr_ty,
                            alloca,
                            idxs.as_mut_ptr(),
                            2,
                            c"lop".as_ptr(),
                        );
                        let val = LLVMBuildLoad2(b, elem_ty, ptr, c"lov".as_ptr());
                        chunk_exit_vals.insert(nodes[u], val);
                    } else {
                        let mut vec_val = LLVMGetPoison(val_ty);
                        for (lane, &(alloca, arr_ty, elem_ty)) in lane_bufs.iter().enumerate() {
                            let mut idxs = [zero_i64, last_k64];
                            let ptr = LLVMBuildInBoundsGEP2(
                                b,
                                arr_ty,
                                alloca,
                                idxs.as_mut_ptr(),
                                2,
                                c"lop".as_ptr(),
                            );
                            let el = LLVMBuildLoad2(b, elem_ty, ptr, c"lov".as_ptr());
                            vec_val = LLVMBuildInsertElement(
                                b,
                                vec_val,
                                el,
                                LLVMConstInt(i32_ty, lane as u64, 0),
                                c"lovv".as_ptr(),
                            );
                        }
                        chunk_exit_vals.insert(nodes[u], vec_val);
                    }
                }
            }
        }

        if si + 1 < final_stages.len() {
            LLVMBuildBr(b, stage_bbs[si + 1].0);
        }
    }

    // Complete `chunk_latch` (`stage_bbs.last().1`).
    LLVMPositionBuilderAtEnd(b, chunk_latch);
    let chunk_next = iv.build_iv_add(b, chunk_start, chunk_len, c"chunk.next");
    let mut cn_vals = [chunk_next];
    let mut cn_bbs = [chunk_latch];
    LLVMAddIncoming(chunk_start, cn_vals.as_mut_ptr(), cn_bbs.as_mut_ptr(), 1);
    chunk_exit_vals.insert(iv.back, chunk_next);
    if has_external_uses_outside_blocks(iv.phi, &lp.block_set) {
        let last_iv = LLVMBuildSub(b, chunk_next, c_one, c"iv.last".as_ptr());
        chunk_exit_vals.insert(iv.phi, last_iv);
    }
    let chunk_done = LLVMBuildICmp(
        b,
        LLVMIntPredicate::LLVMIntEQ,
        chunk_next,
        iv.end,
        c"chunk.done".as_ptr(),
    );
    LLVMBuildCondBr(b, chunk_done, lp.exit, chunk_header);
    LLVMDisposeBuilder(b);

    // 9. Wire `lp.exit`.
    if let Some(gbb) = guard_bb {
        wire_exit_edge(context, lp, chunk_latch, |v| {
            chunk_exit_vals.get(&v).copied().unwrap_or(v)
        });
        // Update original `lp.header` PHIs to come from `gbb` instead of `lp.preheader`.
        for orig_phi in header_phis(lp.header) {
            if let Some(init) = phi_incoming_for(orig_phi, lp.preheader) {
                let _ = replace_phi_incoming_edge(context, orig_phi, lp.preheader, init, gbb);
            }
        }
    } else {
        // Original `lp.header` is dead — replace its exit edge & external uses directly.
        let exit_phis = header_phis(lp.exit);
        let exit_updates: Vec<(LLVMValueRef, LLVMValueRef)> = exit_phis
            .iter()
            .filter_map(|&phi| {
                let ival = phi_incoming_for(phi, lp.exit_from)?;
                let mapped = chunk_exit_vals.get(&ival).copied().unwrap_or(ival);
                Some((phi, mapped))
            })
            .collect();
        for (phi, mapped) in exit_updates {
            let _ = replace_phi_incoming_edge(context, phi, lp.exit_from, mapped, chunk_latch);
        }
        // Replace any non-PHI external uses (when `lp.exit_only_from_exit_block`).
        for (&orig, &mapped) in &chunk_exit_vals {
            let mut ext_uses = Vec::new();
            let mut u = LLVMGetFirstUse(orig);
            while !u.is_null() {
                let uinst = LLVMIsAInstruction(LLVMGetUser(u));
                if !uinst.is_null() && !lp.block_set.contains(&LLVMGetInstructionParent(uinst)) {
                    let n_ops = LLVMGetNumOperands(uinst) as u32;
                    for oi in 0..n_ops {
                        if LLVMGetOperand(uinst, oi) == orig {
                            ext_uses.push((uinst, oi));
                        }
                    }
                }
                u = LLVMGetNextUse(u);
            }
            for (uinst, oi) in ext_uses {
                LLVMSetOperand(uinst, oi, mapped);
            }
        }
        super::llvm_ir_utils::erase_basic_block_safely(lp.header);
    }

    visited_headers.insert(chunk_header);
    for &(s_body, _) in &stage_bbs {
        visited_headers.insert(s_body);
    }

    Ok((true, need_scalarize))
}

/// Run chunked SCC sample-loop distribution across all `onda_process*` functions.
pub(super) unsafe fn distribute_sample_loops(
    module: LLVMModuleRef,
    target_machine: LLVMTargetMachineRef,
    opt_level: LLVMCodeGenOptLevel,
    block_size: u32,
    tuning: TargetTuning,
    skip_headers: &HashSet<LLVMBasicBlockRef>,
) -> Result<bool, MirCodegenError> {
    if opt_level == LLVMCodeGenOptLevel::LLVMCodeGenLevelNone {
        return Ok(false);
    }
    let context = LLVMGetModuleContext(module);
    let mut changed_any = false;
    let mut scalarize_fns: Vec<LLVMValueRef> = Vec::new();

    let mut function = LLVMGetFirstFunction(module);
    while !function.is_null() {
        if is_process_function(function) {
            let mut need_scalarize = false;
            let mut visited_headers: HashSet<LLVMBasicBlockRef> = skip_headers.clone();

            // First, break `--fast-math` affine phasor recurrences so pure
            // oscillator loops vectorize end-to-end without a scalar stage.
            for lp in &find_innermost_loops(function) {
                if visited_headers.contains(&lp.header) {
                    continue;
                }
                let (changed, vec_needed) = super::phasor_opt::eliminate_fast_affine_phasors(
                    context,
                    module,
                    lp,
                    tuning,
                    &mut visited_headers,
                )?;
                if changed {
                    changed_any = true;
                    need_scalarize |= vec_needed;
                }
            }
            loop {
                let loops = find_innermost_loops(function);
                let mut did = false;
                for lp in &loops {
                    if !visited_headers.insert(lp.header) {
                        continue;
                    }
                    let (ok, scal) = distribute_loop(
                        context,
                        module,
                        function,
                        lp,
                        block_size,
                        tuning,
                        &mut visited_headers,
                    )?;
                    if ok {
                        changed_any = true;
                        need_scalarize |= scal;
                        did = true;
                        break;
                    }
                }
                if !did {
                    break;
                }
            }

            // Second, version tiny strict-math phasor stages (`dist.s0`, etc.)
            // with bit-exact `s >= 1.0 ? s - 1.0 : s` wrap.
            let mut phasor_visited: HashSet<LLVMBasicBlockRef> = HashSet::new();
            loop {
                let loops = find_innermost_loops(function);
                let mut did = false;
                for lp in &loops {
                    if !phasor_visited.insert(lp.header) {
                        continue;
                    }
                    if super::phasor_opt::version_exact_phasor_wrap(context, function, lp) {
                        changed_any = true;
                        did = true;
                        break;
                    }
                }
                if !did {
                    break;
                }
            }

            if need_scalarize {
                scalarize_fns.push(function);
            }
        }
        function = LLVMGetNextFunction(function);
    }

    for func in scalarize_fns {
        let options = LLVMCreatePassBuilderOptions();
        LLVMPassBuilderOptionsSetLoopVectorization(options, 1);
        LLVMPassBuilderOptionsSetLoopInterleaving(options, 1);
        LLVMPassBuilderOptionsSetLicmMssaOptCap(options, 512);
        let error = LLVMRunPassesOnFunction(
            func,
            c"instcombine<no-verify-fixpoint>,scalarizer,instcombine<no-verify-fixpoint>,dce,loop-simplify,lcssa,loop-mssa(licm),loop-vectorize<no-interleave-forced-only;no-vectorize-forced-only>,instcombine<no-verify-fixpoint>,dce"
                .as_ptr(),
            target_machine,
            options,
        );
        LLVMDisposePassBuilderOptions(options);
        if !error.is_null() {
            return Err(codegen_diagnostic(
                super::super::jit_utils::llvm_error_to_diag(
                    "failed to scalarize and vectorize distributed acyclic stage",
                    error,
                ),
            ));
        }
    }

    Ok(changed_any)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_audio_disjoint_guard_forbids_equal_pointers_for_mixed_element_widths() {
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"disjoint_guard_test".as_ptr(), ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let i1_ty = LLVMInt1TypeInContext(ctx);
            let mut params = [ptr_ty, ptr_ty];
            let fn_ty = LLVMFunctionType(i1_ty, params.as_mut_ptr(), 2, 0);

            let check_has_eq = |w_eb: u64, r_eb: u64, name: &std::ffi::CStr| -> bool {
                let func = LLVMAddFunction(module, name.as_ptr(), fn_ty);
                let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
                let b = LLVMCreateBuilderInContext(ctx);
                LLVMPositionBuilderAtEnd(b, entry);
                let w = LLVMGetParam(func, 0);
                let r = LLVMGetParam(func, 1);
                let guard =
                    build_audio_disjoint_guard(ctx, module, b, &[(w, w_eb)], &[(r, r_eb)], 256);
                LLVMBuildRet(b, guard);
                LLVMDisposeBuilder(b);

                let mut found_eq = false;
                let mut cur = LLVMGetFirstInstruction(entry);
                while !cur.is_null() {
                    if LLVMGetInstructionOpcode(cur) == LLVMOpcode::LLVMICmp
                        && LLVMGetICmpPredicate(cur) == LLVMIntPredicate::LLVMIntEQ
                    {
                        found_eq = true;
                        break;
                    }
                    cur = LLVMGetNextInstruction(cur);
                }
                found_eq
            };

            assert!(
                check_has_eq(4, 4, c"same_width"),
                "matching element widths (4B vs 4B) should allow in-place w == r"
            );
            assert!(
                !check_has_eq(8, 4, c"mixed_width"),
                "mixed element widths (8B vs 4B) must forbid in-place w == r"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn audio_alias_guard_plan_enforces_mixed_width_and_window_invariants() {
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"guard_plan_test".as_ptr(), ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let i64_ty = LLVMInt64TypeInContext(ctx);
            let i1_ty = LLVMInt1TypeInContext(ctx);
            let mut params = [ptr_ty, ptr_ty, i64_ty];
            let fn_ty = LLVMFunctionType(i1_ty, params.as_mut_ptr(), 3, 0);
            let func = LLVMAddFunction(module, c"plan_check".as_ptr(), fn_ty);
            let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);
            LLVMPositionBuilderAtEnd(b, entry);

            let w = LLVMGetParam(func, 0);
            let r = LLVMGetParam(func, 1);
            let end = LLVMGetParam(func, 2);
            let make_iv = |init_val: u64| CanonicalIv {
                phi: std::ptr::null_mut(),
                ty: i64_ty,
                init: LLVMConstInt(i64_ty, init_val, 0),
                back: std::ptr::null_mut(),
                end,
                latch_cmp: std::ptr::null_mut(),
                latch_br: std::ptr::null_mut(),
                latch_kind: CanonicalLatchKind::Signed,
            };

            let iv_zero = make_iv(0);
            let iv_one = make_iv(1);

            // 1. Same base with mismatched element widths must be rejected.
            assert!(
                AudioAliasGuardPlan::new(&[(w, 8)], &[(w, 4)], &iv_zero, None).is_none(),
                "same-base mixed widths must be rejected"
            );
            // 2. Mixed widths with nonzero `iv.init` must be rejected.
            assert!(
                AudioAliasGuardPlan::new(&[(w, 8)], &[(r, 4)], &iv_one, Some(8)).is_none(),
                "mixed widths with nonzero iv.init must be rejected"
            );
            // 3. Mixed widths with `window_elems = Some(8)` must drop window extent
            //    and emit a full trip-count extent guard (`mul trip, max_elem_bytes`).
            let mixed_plan = AudioAliasGuardPlan::new(&[(w, 8)], &[(r, 4)], &iv_zero, Some(8))
                .expect("mixed widths with iv.init == 0 should produce a trip-extent plan");
            assert!(
                mixed_plan.window_elems.is_none(),
                "mixed widths must not keep a fixed window extent"
            );
            let mixed_guard = mixed_plan
                .emit(ctx, module, b, &iv_zero)
                .expect("distinct w/r must emit guard");
            // 4. Homogeneous widths keep the fixed window extent (`8 * 4 = 32`).
            let same_plan = AudioAliasGuardPlan::new(&[(w, 4)], &[(r, 4)], &iv_zero, Some(8))
                .expect("homogeneous widths should keep window extent");
            assert_eq!(same_plan.window_elems, Some(8));
            let same_guard = same_plan
                .emit(ctx, module, b, &iv_zero)
                .expect("distinct homogeneous w/r must emit guard");
            // 5. Same base + same width needs no guard.
            let inplace_plan = AudioAliasGuardPlan::new(&[(w, 4)], &[(w, 4)], &iv_zero, None)
                .expect("same-base same-width should be accepted");
            assert!(!inplace_plan.needs_guard());
            assert!(inplace_plan.emit(ctx, module, b, &iv_zero).is_none());

            let both = LLVMBuildAnd(b, mixed_guard, same_guard, c"both".as_ptr());
            LLVMBuildRet(b, both);
            LLVMDisposeBuilder(b);

            // Confirm the trip-count multiply (`mul i64 %end, 8`) was emitted for `mixed_plan`.
            let mut saw_trip_mul_8 = false;
            let mut cur = LLVMGetFirstInstruction(entry);
            while !cur.is_null() {
                if LLVMGetInstructionOpcode(cur) == LLVMOpcode::LLVMMul
                    && LLVMGetOperand(cur, 0) == end
                    && !LLVMIsAConstantInt(LLVMGetOperand(cur, 1)).is_null()
                    && LLVMConstIntGetZExtValue(LLVMGetOperand(cur, 1)) == 8
                {
                    saw_trip_mul_8 = true;
                    break;
                }
                cur = LLVMGetNextInstruction(cur);
            }
            assert!(
                saw_trip_mul_8,
                "mixed-width window plan must fall back to full trip-count extent"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn canonical_iv_build_iv_add_only_emits_nsw_for_signed_latch() {
        use llvm_sys::core::{LLVMDisposeMessage, LLVMPrintValueToString};

        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"iv_add_test".as_ptr(), ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let mut params = [i32_ty, i32_ty];
            let fn_ty = LLVMFunctionType(i32_ty, params.as_mut_ptr(), 2, 0);
            let func = LLVMAddFunction(module, c"iv_add_check".as_ptr(), fn_ty);
            let entry = LLVMAppendBasicBlockInContext(ctx, func, c"entry".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);
            LLVMPositionBuilderAtEnd(b, entry);

            let a = LLVMGetParam(func, 0);
            let step = LLVMGetParam(func, 1);
            let mk = |latch_kind: CanonicalLatchKind| CanonicalIv {
                phi: std::ptr::null_mut(),
                ty: i32_ty,
                init: a,
                back: std::ptr::null_mut(),
                end: step,
                latch_cmp: std::ptr::null_mut(),
                latch_br: std::ptr::null_mut(),
                latch_kind,
            };

            let s = mk(CanonicalLatchKind::Signed).build_iv_add(b, a, step, c"iv.signed");
            let u = mk(CanonicalLatchKind::Unsigned).build_iv_add(b, s, step, c"iv.unsigned");
            let e = mk(CanonicalLatchKind::Eq).build_iv_add(b, u, step, c"iv.eq");
            LLVMBuildRet(b, e);
            LLVMDisposeBuilder(b);

            let ir_ptr = LLVMPrintValueToString(func);
            let ir = std::ffi::CStr::from_ptr(ir_ptr)
                .to_string_lossy()
                .into_owned();
            LLVMDisposeMessage(ir_ptr);

            assert!(
                ir.contains("%iv.signed = add nsw i32"),
                "Signed latch should preserve `add nsw`:\n{ir}"
            );
            assert!(
                ir.contains("%iv.unsigned = add i32"),
                "Unsigned latch must emit wrapping `add` without `nsw`:\n{ir}"
            );
            assert!(
                ir.contains("%iv.eq = add i32"),
                "Eq latch must emit wrapping `add` without `nsw`:\n{ir}"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn unknown_select_store_blocks_local_alloca_load_rematerialization() {
        // Regression: a store through a `select` between two local stack allocas
        // (either hoisted to the preheader or inside the loop) must classify as
        // `MemAccess::Unknown` (never `AudioOutput`) and must prevent
        // `is_rematerializable_iv_expr` from rematerializing loads from either
        // local alloca across stages.
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"select_store_test".as_ptr(), ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let i1_ty = LLVMInt1TypeInContext(ctx);
            let i64_ty = LLVMInt64TypeInContext(ctx);
            let void_ty = LLVMVoidTypeInContext(ctx);
            let mut fn_params = [ptr_ty, ptr_ty, ptr_ty, i1_ty, i64_ty];
            let fn_ty = LLVMFunctionType(void_ty, fn_params.as_mut_ptr(), 5, 0);
            let func = LLVMAddFunction(module, c"onda_process_sel_store".as_ptr(), fn_ty);

            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let state_p = LLVMGetParam(func, 0);
            let param_p = LLVMGetParam(func, 1);
            let out_p = LLVMGetParam(func, 2);
            let cond = LLVMGetParam(func, 3);
            let n = LLVMGetParam(func, 4);

            LLVMPositionBuilderAtEnd(b, pre);
            let arr_ty = LLVMArrayType2(f32_ty, 64);
            let alloca_a = LLVMBuildAlloca(b, arr_ty, c"a".as_ptr());
            let alloca_b = LLVMBuildAlloca(b, arr_ty, c"b".as_ptr());
            // Hoisted preheader select between two local stack allocas.
            let sel_base = LLVMBuildSelect(b, cond, alloca_a, alloca_b, c"sel.base".as_ptr());
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv = LLVMBuildPhi(b, i64_ty, c"iv".as_ptr());
            let zero64 = LLVMConstInt(i64_ty, 0, 0);

            // Load `a[iv]` (IV-indexed GEP rooted directly at `alloca_a`).
            let mut a_idxs = [zero64, iv];
            let a_gep =
                LLVMBuildInBoundsGEP2(b, arr_ty, alloca_a, a_idxs.as_mut_ptr(), 2, c"a.p".as_ptr());
            let a_val = LLVMBuildLoad2(b, f32_ty, a_gep, c"a.v".as_ptr());

            // Store to `sel_base[iv]` — may overwrite `a[iv]`!
            let mut s_idxs = [iv];
            let s_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, sel_base, s_idxs.as_mut_ptr(), 1, c"s.p".as_ptr());
            let st_sel = LLVMBuildStore(b, LLVMConstReal(f32_ty, 2.0), s_gep);

            let mut out_idxs = [iv];
            let out_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idxs.as_mut_ptr(), 1, c"op".as_ptr());
            LLVMBuildStore(b, a_val, out_gep);

            let iv_next = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i64_ty, 1, 0), c"iv.n".as_ptr());
            let mut iv_vs = [zero64, iv_next];
            let mut iv_bs = [pre, body];
            LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
            let cmp = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntSLT, iv_next, n, c"c".as_ptr());
            LLVMBuildCondBr(b, cmp, body, exit);

            LLVMPositionBuilderAtEnd(b, exit);
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            let loops = find_innermost_loops(func);
            assert_eq!(loops.len(), 1);
            let lp = &loops[0];

            // 1. Store through hoisted `select(cond, alloca_a, alloca_b)` must classify as Unknown.
            let acc = classify_mem_access(st_sel, true, iv, lp, state_p, param_p);
            assert!(
                matches!(acc, Some(MemAccess::Unknown)),
                "store through select of local allocas must classify as Unknown, not AudioOutput"
            );

            // 2. When `has_unknown_store` is true, `load a[iv]` must NOT be rematerializable.
            let written = HashMap::new();
            let remat_set = HashSet::from([a_gep]);
            assert!(
                !is_rematerializable_iv_expr(a_val, iv, &remat_set, &written, true, &lp.block_set),
                "local-alloca load must not rematerialize when loop contains an Unknown store"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn distribute_loop_maps_iv_back_and_rematerialized_phi_backedges_without_undef() {
        use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyFunction};
        use llvm_sys::core::{LLVMDisposeMessage, LLVMPrintValueToString};

        // Regression:
        // 1. An unguarded (`guard_bb == None`) distributed loop whose body uses
        //    `iv.back` directly must remap `iv.back` into each stage rather than
        //    leaving a reference that `erase_basic_block_safely(lp.header)` turns
        //    into `undef`.
        // 2. Non-IV PHIs whose backedges are `iv.phi`, `iv.back`, or a
        //    `remat_set` expression (with no other consumer in that stage) must
        //    pull those prerequisites into `stage_val_map` instead of leaving
        //    dangling references to `lp.header`.
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"dist_iv_remat_test".as_ptr(), ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let i64_ty = LLVMInt64TypeInContext(ctx);
            let void_ty = LLVMVoidTypeInContext(ctx);

            let mut sinf_params = [f32_ty];
            let sinf_ty = LLVMFunctionType(f32_ty, sinf_params.as_mut_ptr(), 1, 0);
            let sinf_fn = LLVMAddFunction(module, c"sinf".as_ptr(), sinf_ty);

            let mut fn_params = [ptr_ty, ptr_ty, ptr_ty];
            let fn_ty = LLVMFunctionType(void_ty, fn_params.as_mut_ptr(), 3, 0);
            let func = LLVMAddFunction(module, c"onda_process_dist_iv_remat".as_ptr(), fn_ty);

            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let out_p = LLVMGetParam(func, 2);

            LLVMPositionBuilderAtEnd(b, pre);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let zero64 = LLVMConstInt(i64_ty, 0, 0);
            let one64 = LLVMConstInt(i64_ty, 1, 0);
            let iv = LLVMBuildPhi(b, i64_ty, c"iv".as_ptr());
            let p_iv = LLVMBuildPhi(b, i64_ty, c"p.iv".as_ptr());
            let p_back = LLVMBuildPhi(b, i64_ty, c"p.back".as_ptr());
            let p_remat = LLVMBuildPhi(b, i64_ty, c"p.remat".as_ptr());
            let acc_phi = LLVMBuildPhi(b, f32_ty, c"acc".as_ptr());

            let iv_next = LLVMBuildNSWAdd(b, iv, one64, c"iv.next".as_ptr());
            // Rematerializable IV expression (`add iv, 7`) consumed ONLY by `p_remat`'s backedge.
            let remat_expr = LLVMBuildAdd(b, iv, LLVMConstInt(i64_ty, 7, 0), c"remat.add".as_ptr());

            // Acyclic expensive math stage using `iv.back` directly in the body.
            let next_f = LLVMBuildSIToFP(b, iv_next, f32_ty, c"next.f".as_ptr());
            let mut sin_args = [next_f];
            let sin_v = LLVMBuildCall2(
                b,
                sinf_ty,
                sinf_fn,
                sin_args.as_mut_ptr(),
                1,
                c"sin.v".as_ptr(),
            );

            // Cyclic stage consuming `sin_v` plus the three PHIs backed by `iv`, `iv.back`, `remat_expr`.
            let s01 = LLVMBuildAdd(b, p_iv, p_back, c"s01".as_ptr());
            let s012 = LLVMBuildAdd(b, s01, p_remat, c"s012".as_ptr());
            let pf = LLVMBuildSIToFP(b, s012, f32_ty, c"pf".as_ptr());
            let term = LLVMBuildFAdd(b, sin_v, pf, c"term".as_ptr());
            let acc_next = LLVMBuildFAdd(
                b,
                LLVMBuildFMul(b, acc_phi, LLVMConstReal(f32_ty, 0.5), c"dec".as_ptr()),
                term,
                c"acc.n".as_ptr(),
            );

            let mut out_idxs = [iv];
            let out_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idxs.as_mut_ptr(), 1, c"op".as_ptr());
            LLVMBuildStore(b, acc_next, out_gep);

            let mut iv_vs = [zero64, iv_next];
            let mut iv_bs = [pre, body];
            LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
            let mut piv_vs = [zero64, iv];
            LLVMAddIncoming(p_iv, piv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
            let mut pback_vs = [zero64, iv_next];
            LLVMAddIncoming(p_back, pback_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
            let mut premat_vs = [zero64, remat_expr];
            LLVMAddIncoming(p_remat, premat_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
            let mut acc_vs = [LLVMConstReal(f32_ty, 0.0), acc_next];
            LLVMAddIncoming(acc_phi, acc_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);

            // Exact multiple of 64 (`0..256`) with 1 write and 0 reads -> `guard_bb == None`.
            let cmp = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntSLT,
                iv_next,
                LLVMConstInt(i64_ty, 256, 0),
                c"c".as_ptr(),
            );
            LLVMBuildCondBr(b, cmp, body, exit);

            LLVMPositionBuilderAtEnd(b, exit);
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            let loops = find_innermost_loops(func);
            assert_eq!(loops.len(), 1);
            let tuning = TargetTuning::from_hardware(16, 16, 16, false);
            let mut visited = HashSet::new();
            let (changed, _) =
                distribute_loop(ctx, module, func, &loops[0], 256, tuning, &mut visited)
                    .expect("distribute_loop should not error");
            assert!(
                changed,
                "expected 2-stage loop with sinf + cyclic PHIs to distribute"
            );
            assert_eq!(
                LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0,
                "distributed function IR must verify cleanly"
            );

            let ir_ptr = LLVMPrintValueToString(func);
            let ir = std::ffi::CStr::from_ptr(ir_ptr)
                .to_string_lossy()
                .into_owned();
            LLVMDisposeMessage(ir_ptr);
            assert!(
                !ir.contains("undef"),
                "unguarded distribution must not leak `undef` from erased header:\n{ir}"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn match_canonical_iv_rejects_in_loop_reused_latch_cmp() {
        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"iv_cmp_reuse".as_ptr(), ctx);
            let i32_ty = LLVMInt32TypeInContext(ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let void_ty = LLVMVoidTypeInContext(ctx);
            let mut fn_params = [ptr_ty, i32_ty];
            let fn_ty = LLVMFunctionType(void_ty, fn_params.as_mut_ptr(), 2, 0);
            let func = LLVMAddFunction(module, c"onda_process_cmp_reuse".as_ptr(), fn_ty);

            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);
            let out_p = LLVMGetParam(func, 0);
            let n = LLVMGetParam(func, 1);

            LLVMPositionBuilderAtEnd(b, pre);
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let iv = LLVMBuildPhi(b, i32_ty, c"iv".as_ptr());
            let iv_next = LLVMBuildNSWAdd(b, iv, LLVMConstInt(i32_ty, 1, 0), c"iv.n".as_ptr());
            let cmp = LLVMBuildICmp(b, LLVMIntPredicate::LLVMIntSLT, iv_next, n, c"c".as_ptr());
            let val = LLVMBuildSelect(
                b,
                cmp,
                LLVMConstReal(f32_ty, 1.0),
                LLVMConstReal(f32_ty, 0.0),
                c"sel".as_ptr(),
            );
            let mut idx = [iv];
            let gep = LLVMBuildInBoundsGEP2(b, f32_ty, out_p, idx.as_mut_ptr(), 1, c"p".as_ptr());
            LLVMBuildStore(b, val, gep);
            let mut iv_vs = [LLVMConstInt(i32_ty, 0, 0), iv_next];
            let mut iv_bs = [pre, body];
            LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
            LLVMBuildCondBr(b, cmp, body, exit);

            LLVMPositionBuilderAtEnd(b, exit);
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            let loops = find_innermost_loops(func);
            assert_eq!(loops.len(), 1);
            assert!(
                match_canonical_iv(&loops[0]).is_none(),
                "match_canonical_iv must reject latch_cmp reused inside the loop body"
            );

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }

    #[test]
    fn distribute_loop_marks_multi_store_write_only_local_alloca_cyclic() {
        use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyFunction};
        use llvm_sys::core::{LLVMDisposeMessage, LLVMPrintValueToString};

        unsafe {
            let ctx = LLVMContextCreate();
            let module = LLVMModuleCreateWithNameInContext(c"dist_multi_alloca".as_ptr(), ctx);
            let f32_ty = LLVMFloatTypeInContext(ctx);
            let i64_ty = LLVMInt64TypeInContext(ctx);
            let ptr_ty = LLVMPointerTypeInContext(ctx, 0);
            let void_ty = LLVMVoidTypeInContext(ctx);

            let mut sinf_params = [f32_ty];
            let sinf_ty = LLVMFunctionType(f32_ty, sinf_params.as_mut_ptr(), 1, 0);
            let sinf_fn = LLVMAddFunction(module, c"sinf".as_ptr(), sinf_ty);

            let mut fn_params = [ptr_ty, ptr_ty, ptr_ty];
            let fn_ty = LLVMFunctionType(void_ty, fn_params.as_mut_ptr(), 3, 0);
            let func = LLVMAddFunction(module, c"onda_process_multi_alloca".as_ptr(), fn_ty);

            let pre = LLVMAppendBasicBlockInContext(ctx, func, c"pre".as_ptr());
            let body = LLVMAppendBasicBlockInContext(ctx, func, c"body".as_ptr());
            let exit = LLVMAppendBasicBlockInContext(ctx, func, c"exit".as_ptr());
            let b = LLVMCreateBuilderInContext(ctx);

            let state_p = LLVMGetParam(func, 0);
            let out_p = LLVMGetParam(func, 2);

            // Stack buffer `[257 x float]` written at BOTH `buf[iv]` and `buf[iv + 1]`
            // (cross-iteration WAW dependence at distance 1), read only after the loop.
            LLVMPositionBuilderAtEnd(b, pre);
            let buf_ty = LLVMArrayType2(f32_ty, 257);
            let buf = LLVMBuildAlloca(b, buf_ty, c"buf".as_ptr());
            LLVMBuildBr(b, body);

            LLVMPositionBuilderAtEnd(b, body);
            let zero64 = LLVMConstInt(i64_ty, 0, 0);
            let one64 = LLVMConstInt(i64_ty, 1, 0);
            let iv = LLVMBuildPhi(b, i64_ty, c"iv".as_ptr());
            let acc_phi = LLVMBuildPhi(b, f32_ty, c"acc".as_ptr());
            let iv_next = LLVMBuildNSWAdd(b, iv, one64, c"iv.n".as_ptr());

            let iv_f = LLVMBuildSIToFP(b, iv, f32_ty, c"iv.f".as_ptr());
            let mut sin_args = [iv_f];
            let sin_v = LLVMBuildCall2(
                b,
                sinf_ty,
                sinf_fn,
                sin_args.as_mut_ptr(),
                1,
                c"sin.v".as_ptr(),
            );
            let sin_v2 = LLVMBuildFAdd(b, sin_v, LLVMConstReal(f32_ty, 1.0), c"sin.v2".as_ptr());

            // Two overlapping affine stores into write-only `buf`.
            let mut idx0 = [zero64, iv];
            let p0 = LLVMBuildInBoundsGEP2(b, buf_ty, buf, idx0.as_mut_ptr(), 2, c"bp0".as_ptr());
            LLVMBuildStore(b, sin_v, p0);
            let mut idx1 = [zero64, iv_next];
            let p1 = LLVMBuildInBoundsGEP2(b, buf_ty, buf, idx1.as_mut_ptr(), 2, c"bp1".as_ptr());
            LLVMBuildStore(b, sin_v2, p1);

            // Cyclic state accumulator so `distribute_loop` distributes the `sinf` stage.
            let acc_next = LLVMBuildFAdd(
                b,
                LLVMBuildFMul(b, acc_phi, LLVMConstReal(f32_ty, 0.5), c"dec".as_ptr()),
                sin_v,
                c"acc.n".as_ptr(),
            );
            let mut out_idx = [iv];
            let out_gep =
                LLVMBuildInBoundsGEP2(b, f32_ty, out_p, out_idx.as_mut_ptr(), 1, c"op".as_ptr());
            LLVMBuildStore(b, acc_next, out_gep);

            let mut iv_vs = [zero64, iv_next];
            let mut iv_bs = [pre, body];
            LLVMAddIncoming(iv, iv_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);
            let mut acc_vs = [LLVMConstReal(f32_ty, 0.0), acc_next];
            LLVMAddIncoming(acc_phi, acc_vs.as_mut_ptr(), iv_bs.as_mut_ptr(), 2);

            let cmp = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntSLT,
                iv_next,
                LLVMConstInt(i64_ty, 256, 0),
                c"c".as_ptr(),
            );
            LLVMBuildCondBr(b, cmp, body, exit);

            LLVMPositionBuilderAtEnd(b, exit);
            let mut ex_idx = [zero64, LLVMConstInt(i64_ty, 10, 0)];
            let ex_p =
                LLVMBuildInBoundsGEP2(b, buf_ty, buf, ex_idx.as_mut_ptr(), 2, c"exp".as_ptr());
            let ex_v = LLVMBuildLoad2(b, f32_ty, ex_p, c"exv".as_ptr());
            LLVMBuildStore(b, ex_v, state_p);
            LLVMBuildRetVoid(b);
            LLVMDisposeBuilder(b);

            let loops = find_innermost_loops(func);
            assert_eq!(loops.len(), 1);
            let tuning = TargetTuning::from_hardware(16, 16, 16, false);
            let mut visited = HashSet::new();
            let (changed, _) =
                distribute_loop(ctx, module, func, &loops[0], 256, tuning, &mut visited)
                    .expect("distribute_loop should not error");
            assert_eq!(
                LLVMVerifyFunction(func, LLVMVerifierFailureAction::LLVMReturnStatusAction),
                0,
                "function IR must verify cleanly"
            );
            if changed {
                let ir_ptr = LLVMPrintValueToString(func);
                let ir = std::ffi::CStr::from_ptr(ir_ptr)
                    .to_string_lossy()
                    .into_owned();
                LLVMDisposeMessage(ir_ptr);
                // Any store into `%bp0` or `%bp1` must NOT carry `!llvm.access.group`.
                for line in ir.lines() {
                    if line.contains("store float")
                        && (line.contains("%bp0") || line.contains("%bp1"))
                    {
                        assert!(
                            !line.contains("llvm.access.group"),
                            "multi-store write-only LocalAlloca must not be marked parallel:\n{line}\nFull IR:\n{ir}"
                        );
                    }
                }
            }

            LLVMDisposeModule(module);
            LLVMContextDispose(ctx);
        }
    }
}
