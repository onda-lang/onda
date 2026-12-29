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
    abi_alignment, abi_byte_size, emit_lifetime_marker, has_external_uses_outside_blocks,
    is_process_function,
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

mod alias_guard;
mod canonical_iv;
mod mem_access;
#[cfg(test)]
mod tests;

pub(super) use alias_guard::AudioAliasGuardPlan;
pub(super) use canonical_iv::{match_canonical_iv, CanonicalIv, CanonicalLatchKind};
pub(super) use mem_access::{classify_mem_access, root_pointer, MemAccess};

#[cfg(test)]
use alias_guard::build_audio_disjoint_guard;
use mem_access::{
    is_bufferable_type, is_injective_iv_alloca_gep, is_rematerializable_iv_expr,
    state_regions_overlap,
};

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
        // If every expensive math op in an acyclic stage already executes at
        // full native SIMD width along a voice/harmonic axis — either already
        // packed as `<W x T>` (`W >= native_vec_lanes`) or as `>= native_vec_lanes`
        // scalar calls to the same math function with `reassoc` enabled so
        // Stage 3 `SLPVectorizer` packs them in-register — exploding inputs into
        // scalar stack buffers (`dist.buf.*`) only adds L1 transpose traffic
        // without increasing SIMD width. In `--strict-math`, `reassoc` is off
        // so horizontal SLP cannot pack voice reductions and time-axis loop
        // distribution remains profitable.
        let native_vec_lanes = tuning.native_f32_lanes().max(4);
        let mut has_wide_vec_math = false;
        let mut has_narrow_vec_math = false;
        let mut scalar_math_groups: HashMap<LLVMValueRef, (u32, bool)> = HashMap::new();
        for &u in &st.nodes {
            let inst = nodes[u];
            if !inst_is_expensive_math(inst, lp) {
                continue;
            }
            let ty = LLVMTypeOf(inst);
            if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMVectorTypeKind
                && LLVMGetVectorSize(ty) >= native_vec_lanes
            {
                has_wide_vec_math = true;
            } else if LLVMGetInstructionOpcode(inst) == LLVMOpcode::LLVMCall
                && LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMFloatTypeKind
            {
                let callee = LLVMGetCalledValue(inst);
                let reassoc = (LLVMGetFastMathFlags(inst) & LLVMFastMathAllowReassoc) != 0;
                let entry = scalar_math_groups.entry(callee).or_insert((0, true));
                entry.0 += 1;
                entry.1 &= reassoc;
            } else {
                has_narrow_vec_math = true;
            }
        }
        let all_scalar_math_slp_full_width = !scalar_math_groups.is_empty()
            && scalar_math_groups
                .values()
                .all(|&(count, reassoc)| reassoc && count >= native_vec_lanes);
        if !has_narrow_vec_math
            && ((has_wide_vec_math && scalar_math_groups.is_empty())
                || all_scalar_math_slp_full_width)
        {
            return false;
        }
        let already_wide_vec_math = has_wide_vec_math;
        if !tuning.has_simd()
            || (st.expensive_math_ops == 0 && st.fp_ops < tuning.loop_dist_min_acyclic_fp_ops())
        {
            return false;
        }
        // Reject cheap non-transcendental stages that perform dynamic-index gather
        // loads (e.g. 2-tap wavetable interpolation): on x86-64 SSE2/AVX2 tiny
        // gathers scalarize into extract/load/insert overhead, and on ARM64 NEON
        // `LoopVectorize` leaves them scalar. Heavy multi-tap fractional delay
        // stages (>= 4 gathers with >= 16 FP ALU/rounding ops, e.g. dual-window
        // pitch shifters on hardware-rounding SIMD targets) still amortize
        // distribution cleanly.
        if st.expensive_math_ops == 0 {
            let dynamic_gather_count = st
                .nodes
                .iter()
                .filter(|&&u| {
                    let inst = nodes[u];
                    if LLVMGetInstructionOpcode(inst) != LLVMOpcode::LLVMLoad {
                        return false;
                    }
                    if matches!(
                        mem_info.get(&u),
                        Some((MemAccess::AudioInput { .. }, false))
                    ) {
                        return false;
                    }
                    let ptr = LLVMGetOperand(inst, 0);
                    is_defined_in_loop(ptr, &lp.block_set)
                        && constant_state_offset(ptr, state_param).is_none()
                })
                .count();
            let heavy_multitap_simd = tuning.has_hw_round()
                && tuning.native_f32_lanes() >= 8
                && dynamic_gather_count >= 4
                && st.fp_ops >= 16;
            if dynamic_gather_count > 0 && !heavy_multitap_simd {
                return false;
            }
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
            && !(in_loop_ops <= 1 && all_in_loop_ops_earlier)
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
        // A tiny cheap acyclic stage (`<= 14` ALU ops, no expensive math)
        // paired with a low-pressure cyclic stage (`<= 4` states) executes for
        // free inside the cyclic stage's latency shadow; splitting it only adds
        // stack-buffer traffic unless every cyclic stage is a pure FP affine
        // recurrence (no state/local ring-buffer traffic — linear audio I/O is
        // fine) with `reassoc` that `recurrence_reassoc` can break via Estrin
        // lookahead.
        let cyclic_has_mem = final_stages.iter().filter(|st| st.is_cyclic).any(|st| {
            st.nodes.iter().any(|&u| {
                mem_info.get(&u).is_some_and(|&(acc, _)| {
                    !matches!(
                        acc,
                        MemAccess::AudioInput { .. } | MemAccess::AudioOutput { .. }
                    )
                })
            })
        });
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
            if cyclic_has_mem || !cyclic_has_reassoc {
                return Ok((false, false));
            }
        }
        // When a cyclic stage accesses memory (e.g. a fractional delay ring
        // buffer) and there is no expensive SIMD math, require enough SIMD ALU
        // work to pay for inter-stage stack-buffer round-trips.
        if cyclic_has_mem && !has_expensive_simd_math && simd_work < 3 * total_lane_bufs {
            return Ok((false, false));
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
    // When every audio port shares the exact same invariant frame offset and
    // element byte stride (e.g. `onda_process.segmented` indexing `base[start + i]`),
    // `(base_a + off * eb) - (base_b + off * eb) == base_a - base_b`, so the
    // base-pointer disjointness guard in `AudioAliasGuardPlan` remains exact.
    let first_audio = audio_writes_info
        .iter()
        .chain(audio_reads_info.iter())
        .next()
        .copied();
    let uniform_offset_and_width = first_audio.is_some_and(|(_, eb0, off0)| {
        audio_writes_info
            .iter()
            .chain(audio_reads_info.iter())
            .all(|&(_, eb, off)| eb == eb0 && off == off0)
    });
    if any_audio_offset
        && !uniform_offset_and_width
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
    // Also require at least `min_dist_trips` runtime iterations so tiny sub-block
    // segments (`frames = 4, 8`) skip chunked scratch-buffer setup and run the
    // original fused scalar loop directly.
    let min_dist_trips: u64 = 16;
    if iv.const_trip_count().is_some_and(|n| n < min_dist_trips) {
        return Ok((false, false));
    }
    let need_audio_guard = audio_guard.needs_guard();
    let need_trip_guard = !iv.is_proven_at_least(min_dist_trips);
    let need_guard = need_audio_guard || need_trip_guard;
    let chunk_size = tuning.chunk_size();

    // 7. Pre-validate total lane buffer count and stack byte budget before
    //    mutating `entry_bb`, then allocate aligned `[chunk_size x elem_T]`
    //    buffers in entry block. Vector values `<W x T>` that touch an acyclic
    //    SIMD stage are split into `W` scalar lane buffers so outer sample-axis
    //    `LoopVectorize` never sees `<W x T>` loads/stores; cyclic-to-cyclic
    //    vector edges stay native `[chunk_size x <W x T>]` for single-instruction
    //    `vmovaps` traffic while staying within Onda's real-time stack budget.
    const MAX_DIST_STACK_BYTES: u64 = 32 * 1024;
    struct BufferSpec {
        u_idx: usize,
        val_ty: LLVMTypeRef,
        buf_elem_ty: LLVMTypeRef,
        arr_ty: LLVMTypeRef,
        lanes: usize,
        arr_bytes: u64,
        alloca_align: u32,
        access_align: u32,
    }
    let dl = llvm_sys::target::LLVMGetModuleDataLayout(module);
    let mut buffer_specs: Vec<BufferSpec> = Vec::with_capacity(buffered_nodes.len());
    let mut total_lane_buffers = 0usize;
    let mut total_stack_bytes = 0u64;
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
        let Some(elem_abi_size) = abi_byte_size(dl, buf_elem_ty).filter(|&sz| sz > 0) else {
            return Ok((false, false));
        };
        let arr_ty = LLVMArrayType2(buf_elem_ty, chunk_size);
        let Some(arr_bytes) = abi_byte_size(dl, arr_ty) else {
            return Ok((false, false));
        };
        let Some(next_stack_bytes) = arr_bytes
            .checked_mul(lanes as u64)
            .and_then(|b| total_stack_bytes.checked_add(b))
        else {
            return Ok((false, false));
        };
        if next_stack_bytes > MAX_DIST_STACK_BYTES {
            return Ok((false, false));
        }
        total_stack_bytes = next_stack_bytes;
        let elem_abi_align = abi_alignment(dl, buf_elem_ty).unwrap_or(1).max(1);
        // Align the alloca to at least both `chunk_buffer_align()` and the element's
        // DataLayout ABI alignment, and derive the exact per-element load/store
        // alignment as the greatest power-of-two dividing both `alloca_align` and
        // `elem_abi_size` (never over-aligned and always a power of two).
        let alloca_align = tuning.chunk_buffer_align().max(elem_abi_align);
        let stride_align = 1u32
            .checked_shl(elem_abi_size.trailing_zeros())
            .unwrap_or(1u32 << 31);
        let access_align = alloca_align.min(stride_align).max(1);
        buffer_specs.push(BufferSpec {
            u_idx,
            val_ty,
            buf_elem_ty,
            arr_ty,
            lanes,
            arr_bytes,
            alloca_align,
            access_align,
        });
    }
    let entry_bb = LLVMGetEntryBasicBlock(function);
    let entry_b = LLVMCreateBuilderInContext(context);
    LLVMPositionBuilderBefore(entry_b, LLVMGetFirstInstruction(entry_bb));
    type LaneBuffer = (LLVMValueRef, LLVMTypeRef, LLVMTypeRef, u32);
    let mut buf_allocas: HashMap<usize, (LLVMTypeRef, Vec<LaneBuffer>)> = HashMap::new();
    let mut stage_buf_starts: Vec<Vec<(LLVMValueRef, u64)>> = vec![Vec::new(); final_stages.len()];
    let mut stage_buf_ends: Vec<Vec<(LLVMValueRef, u64)>> = vec![Vec::new(); final_stages.len()];
    for (
        bi,
        BufferSpec {
            u_idx,
            val_ty,
            buf_elem_ty,
            arr_ty,
            lanes,
            arr_bytes,
            alloca_align,
            access_align,
        },
    ) in buffer_specs.into_iter().enumerate()
    {
        let prod_si = node_stage[u_idx];
        let last_use_si = stage_reads
            .iter()
            .enumerate()
            .filter(|(_, reads)| reads.contains(&u_idx))
            .map(|(si, _)| si)
            .max()
            .unwrap_or(prod_si)
            .max(prod_si);
        let mut lane_bufs = Vec::with_capacity(lanes);
        for lane in 0..lanes {
            let cname = CString::new(format!("dist.buf.{bi}.{lane}"))
                .unwrap_or_else(|_| CString::default());
            let alloca = LLVMBuildAlloca(entry_b, arr_ty, cname.as_ptr());
            LLVMSetAlignment(alloca, alloca_align);
            stage_buf_starts[prod_si].push((alloca, arr_bytes));
            stage_buf_ends[last_use_si].push((alloca, arr_bytes));
            lane_bufs.push((alloca, arr_ty, buf_elem_ty, access_align));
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
            iv.build_min_trip_guard(gb, min_dist_trips)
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
        let exit_gbb = LLVMGetInsertBlock(gb);
        let br = LLVMBuildCondBr(gb, safe, chunk_pre, lp.header);
        mark_likely_branch(context, br);
        LLVMDisposeBuilder(gb);
        Some(exit_gbb)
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
    for &(alloca, bytes) in &stage_buf_starts[0] {
        emit_lifetime_marker(context, module, b, alloca, bytes, true);
    }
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
                let (alloca, arr_ty, elem_ty, access_align) = lane_bufs[0];
                let mut idxs = [zero_i64, k_idx64];
                let ptr =
                    LLVMBuildInBoundsGEP2(b, arr_ty, alloca, idxs.as_mut_ptr(), 2, c"blp".as_ptr());
                let loaded = LLVMBuildLoad2(b, elem_ty, ptr, c"bl".as_ptr());
                LLVMSetAlignment(loaded, access_align);
                stage_val_map.insert(nodes[u], loaded);
            } else {
                let mut vec_val = LLVMGetPoison(val_ty);
                for (lane, &(alloca, arr_ty, elem_ty, access_align)) in lane_bufs.iter().enumerate()
                {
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
                    LLVMSetAlignment(loaded, access_align);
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
                let (alloca, arr_ty, _elem_ty, access_align) = lane_bufs[0];
                let mut idxs = [zero_i64, k_idx64];
                let ptr =
                    LLVMBuildInBoundsGEP2(b, arr_ty, alloca, idxs.as_mut_ptr(), 2, c"bsp".as_ptr());
                let st_inst = LLVMBuildStore(b, val, ptr);
                LLVMSetAlignment(st_inst, access_align);
            } else {
                for (lane, &(alloca, arr_ty, _elem_ty, access_align)) in
                    lane_bufs.iter().enumerate()
                {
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
                    LLVMSetAlignment(st_inst, access_align);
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
        // For stages with VFABI scalar math calls (`sinf`/`cosf`/`expf`/`exp2f`
        // and `f64` equivalents), supply the target's native SLEEF lane width
        // capped to the widest FP precision in the stage (`f64` halves `f32`
        // lanes so mixed `f32`+`f64` stages emit `Sleef_*d4` + `Sleef_*f4`
        // instead of scalarizing `@llvm.*.v8f64`).
        if !st.is_cyclic {
            expand_vector_reductions_in_block(context, s_body);
            let mut has_vfabi_math = false;
            let mut has_f64_ops = false;
            let mut scan = LLVMGetFirstInstruction(s_body);
            while !scan.is_null() {
                let op = LLVMGetInstructionOpcode(scan);
                let ty = LLVMTypeOf(scan);
                let elem_ty = if LLVMGetTypeKind(ty) == LLVMTypeKind::LLVMVectorTypeKind {
                    LLVMGetElementType(ty)
                } else {
                    ty
                };
                if LLVMGetTypeKind(elem_ty) == LLVMTypeKind::LLVMDoubleTypeKind {
                    has_f64_ops = true;
                }
                if op == LLVMOpcode::LLVMCall {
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
                            | "exp2f"
                            | "logf"
                            | "powf"
                    ) {
                        has_vfabi_math = true;
                    } else if matches!(
                        cname.as_str(),
                        "sin"
                            | "cos"
                            | "tan"
                            | "tanh"
                            | "atan"
                            | "atan2"
                            | "exp"
                            | "exp2"
                            | "log"
                            | "pow"
                    ) {
                        has_vfabi_math = true;
                        has_f64_ops = true;
                    }
                }
                scan = LLVMGetNextInstruction(scan);
            }
            let parallel = match (has_vfabi_math, tuning.vfabi_lanes(has_f64_ops)) {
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
                        let (alloca, arr_ty, elem_ty, access_align) = lane_bufs[0];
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
                        LLVMSetAlignment(val, access_align);
                        chunk_exit_vals.insert(nodes[u], val);
                    } else {
                        let mut vec_val = LLVMGetPoison(val_ty);
                        for (lane, &(alloca, arr_ty, elem_ty, access_align)) in
                            lane_bufs.iter().enumerate()
                        {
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
                            LLVMSetAlignment(el, access_align);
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

        for &(alloca, bytes) in &stage_buf_ends[si] {
            emit_lifetime_marker(context, module, b, alloca, bytes, false);
        }
        if si + 1 < final_stages.len() {
            for &(alloca, bytes) in &stage_buf_starts[si + 1] {
                emit_lifetime_marker(context, module, b, alloca, bytes, true);
            }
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
    let chunk_br = LLVMBuildCondBr(b, chunk_done, lp.exit, chunk_header);
    // Prevent LLVM `LoopUnroll` from full-unrolling the outer 64-sample chunk
    // loop (e.g. 8x unroll of `512 / 64` on AVX-512 `sine.onda`), which bloats
    // code size and spills across repeated vector math calls.
    super::loop_cost::add_loop_metadata_tag(context, chunk_br, "llvm.loop.unroll.disable");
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
