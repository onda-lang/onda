//! Canonical sample-loop induction-variable matching and trip-count guards.

use std::collections::HashMap;

use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::{LLVMIntPredicate, LLVMOpcode, LLVMTypeKind};

use super::super::settled_loop::{header_phis, is_defined_in_loop, phi_incoming_for, SimpleLoop};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in super::super) enum CanonicalLatchKind {
    Eq,
    Signed,
    Unsigned,
}

#[derive(Clone, Copy)]
pub(in super::super) struct CanonicalIv {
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
    /// Exact compile-time positive trip count when both `init` and `end` are
    /// integer constants with `end > init` under `latch_kind`'s comparison semantics.
    pub(in super::super) unsafe fn const_trip_count(&self) -> Option<u64> {
        if LLVMIsAConstantInt(self.init).is_null() || LLVMIsAConstantInt(self.end).is_null() {
            return None;
        }
        let bits = LLVMGetIntTypeWidth(self.ty);
        if bits == 0 || bits > 64 {
            return None;
        }
        match self.latch_kind {
            CanonicalLatchKind::Signed => {
                let s = LLVMConstIntGetSExtValue(self.init);
                let e = LLVMConstIntGetSExtValue(self.end);
                (e > s)
                    .then(|| u64::try_from(i128::from(e) - i128::from(s)).ok())
                    .flatten()
            }
            CanonicalLatchKind::Unsigned | CanonicalLatchKind::Eq => {
                let mask = if bits == 64 {
                    u64::MAX
                } else {
                    (1u64 << bits) - 1
                };
                let s = LLVMConstIntGetZExtValue(self.init) & mask;
                let e = LLVMConstIntGetZExtValue(self.end) & mask;
                (e > s).then(|| e - s)
            }
        }
    }

    /// Returns true if `init` and `end` are integer constants proven to produce
    /// at least `min_trips` iterations under `latch_kind`'s comparison semantics.
    pub(in super::super) unsafe fn is_proven_at_least(&self, min_trips: u64) -> bool {
        self.const_trip_count().is_some_and(|n| n >= min_trips)
    }

    /// Build a runtime `i1` guard proving that the loop executes at least
    /// `min_trips` iterations (`min_trips >= 1`).
    pub(in super::super) unsafe fn build_min_trip_guard(
        &self,
        b: LLVMBuilderRef,
        min_trips: u64,
    ) -> LLVMValueRef {
        debug_assert!(min_trips >= 1);
        if min_trips == 1 {
            return self.build_positive_trip_guard(b);
        }
        let min_c = LLVMConstInt(self.ty, min_trips, 0);
        let init_zero =
            !LLVMIsAConstantInt(self.init).is_null() && LLVMConstIntGetZExtValue(self.init) == 0;
        match self.latch_kind {
            CanonicalLatchKind::Signed => {
                if init_zero {
                    LLVMBuildICmp(
                        b,
                        LLVMIntPredicate::LLVMIntSGE,
                        self.end,
                        min_c,
                        c"iv.min".as_ptr(),
                    )
                } else {
                    let pos = LLVMBuildICmp(
                        b,
                        LLVMIntPredicate::LLVMIntSLT,
                        self.init,
                        self.end,
                        c"iv.pos".as_ptr(),
                    );
                    let diff = LLVMBuildSub(b, self.end, self.init, c"iv.diff".as_ptr());
                    let enough = LLVMBuildICmp(
                        b,
                        LLVMIntPredicate::LLVMIntUGE,
                        diff,
                        min_c,
                        c"iv.enough".as_ptr(),
                    );
                    LLVMBuildAnd(b, pos, enough, c"iv.min".as_ptr())
                }
            }
            CanonicalLatchKind::Unsigned => {
                if init_zero {
                    LLVMBuildICmp(
                        b,
                        LLVMIntPredicate::LLVMIntUGE,
                        self.end,
                        min_c,
                        c"iv.min".as_ptr(),
                    )
                } else {
                    let pos = LLVMBuildICmp(
                        b,
                        LLVMIntPredicate::LLVMIntULT,
                        self.init,
                        self.end,
                        c"iv.pos".as_ptr(),
                    );
                    let diff = LLVMBuildSub(b, self.end, self.init, c"iv.diff".as_ptr());
                    let enough = LLVMBuildICmp(
                        b,
                        LLVMIntPredicate::LLVMIntUGE,
                        diff,
                        min_c,
                        c"iv.enough".as_ptr(),
                    );
                    LLVMBuildAnd(b, pos, enough, c"iv.min".as_ptr())
                }
            }
            CanonicalLatchKind::Eq => {
                let diff = if init_zero {
                    self.end
                } else {
                    LLVMBuildSub(b, self.end, self.init, c"iv.diff".as_ptr())
                };
                LLVMBuildICmp(
                    b,
                    LLVMIntPredicate::LLVMIntUGE,
                    diff,
                    min_c,
                    c"iv.min".as_ptr(),
                )
            }
        }
    }

    /// Returns true if `init` and `end` are integer constants whose exact trip
    /// count is a nonzero multiple of `chunk_size`.
    pub(in super::super) unsafe fn is_exact_chunk_multiple(&self, chunk_size: u64) -> bool {
        if chunk_size == 0 {
            return false;
        }
        self.const_trip_count()
            .is_some_and(|trips| trips >= chunk_size && trips.is_multiple_of(chunk_size))
    }

    /// Build a runtime `i1` guard proving that the loop executes `end - init >= 1`
    /// iterations (excluding post-tested loops entered with `end <= init`, and
    /// `2^W`-iteration `Eq` wrap-around loops entered with `init == end`).
    pub(in super::super) unsafe fn build_positive_trip_guard(
        &self,
        b: LLVMBuilderRef,
    ) -> LLVMValueRef {
        let pred = match self.latch_kind {
            CanonicalLatchKind::Signed => LLVMIntPredicate::LLVMIntSLT,
            CanonicalLatchKind::Unsigned => LLVMIntPredicate::LLVMIntULT,
            CanonicalLatchKind::Eq => LLVMIntPredicate::LLVMIntNE,
        };
        LLVMBuildICmp(b, pred, self.init, self.end, c"iv.pos".as_ptr())
    }

    /// Materialize the unsigned iteration-count distance `end - init` (in `self.ty`).
    /// Whenever `build_positive_trip_guard` holds, this equals the exact positive
    /// trip count in `[1, 2^W - 1]` for all three `CanonicalLatchKind`s.
    pub(in super::super) unsafe fn build_trip_count(&self, b: LLVMBuilderRef) -> LLVMValueRef {
        let init_is_zero =
            !LLVMIsAConstantInt(self.init).is_null() && LLVMConstIntGetZExtValue(self.init) == 0;
        if init_is_zero {
            self.end
        } else {
            LLVMBuildSub(b, self.end, self.init, c"iv.trip".as_ptr())
        }
    }

    /// Build `(trip, in_bounds)` proving `1 <= exact_trip_count <= max_trips`
    /// under `self.latch_kind`'s comparison semantics.
    pub(in super::super) unsafe fn build_trip_bound_guard(
        &self,
        b: LLVMBuilderRef,
        max_trips: u64,
    ) -> (LLVMValueRef, LLVMValueRef) {
        let trip = self.build_trip_count(b);
        let pos = self.build_positive_trip_guard(b);
        let iv_bits = LLVMGetIntTypeWidth(self.ty);
        let max_iv = if iv_bits >= 64 {
            u64::MAX
        } else if iv_bits == 0 {
            0
        } else {
            (1u64 << iv_bits) - 1
        };
        if max_trips >= max_iv {
            (trip, pos)
        } else {
            let le = LLVMBuildICmp(
                b,
                LLVMIntPredicate::LLVMIntULE,
                trip,
                LLVMConstInt(self.ty, max_trips, 0),
                c"iv.max".as_ptr(),
            );
            (trip, LLVMBuildAnd(b, pos, le, c"iv.bnd".as_ptr()))
        }
    }

    /// Add an induction offset/step to a rewritten IV value, preserving `nsw`
    /// only when the loop's signed latch guarantees no signed wraparound.
    pub(in super::super) unsafe fn build_iv_add(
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
    pub(in super::super) unsafe fn back_used_in_body(&self, orig_bb: LLVMBasicBlockRef) -> bool {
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
    pub(in super::super) unsafe fn insert_mapped(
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

pub(in super::super) unsafe fn match_canonical_iv(lp: &SimpleLoop) -> Option<CanonicalIv> {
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
