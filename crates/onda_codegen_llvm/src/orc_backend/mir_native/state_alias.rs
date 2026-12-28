//! Consume MIR storage identities without asserting disjointness between
//! overlapping views of the same array or between unknown references.
use std::collections::{BTreeSet, HashMap};

use onda_mir::PlaceBase;

use super::*;

mod scopes;

pub(super) fn reference_alignment(
    program: &Program,
    memory: &onda_mir::MemoryAnalysis,
    layouts: &NativeLayouts,
    function: onda_mir::FunctionId,
    parameter: onda_mir::ParameterId,
) -> usize {
    let origins = memory.parameter(function, parameter);
    let Some(states) = origins.only_states() else {
        return 1;
    };
    if let Some(regions) = origins.state_regions() {
        return regions.fold(layouts.state.alignment, |alignment, region| {
            let ty = program.state[region.state.index()].ty;
            let element = match program.types[ty.index()] {
                Type::Array { element, .. } => element,
                _ => ty,
            };
            let Some(offset) = (region.start as usize)
                .checked_mul(layouts.type_sizes[element.index()])
                .and_then(|offset| layouts.state.offsets[region.state.index()].checked_add(offset))
            else {
                return 1;
            };
            alignment.min(alignment_at_byte_offset(layouts.state.alignment, offset))
        });
    }
    if let Some(offsets) = origins.state_offset_multiples() {
        return offsets.fold(layouts.state.alignment, |alignment, (state, multiple)| {
            let ty = program.state[state.index()].ty;
            let element = match program.types[ty.index()] {
                Type::Array { element, .. } => element,
                _ => ty,
            };
            let Some(byte_multiple) = usize::try_from(multiple)
                .ok()
                .and_then(|multiple| multiple.checked_mul(layouts.type_sizes[element.index()]))
            else {
                return 1;
            };
            alignment
                .min(alignment_at_byte_offset(
                    layouts.state.alignment,
                    layouts.state.offsets[state.index()],
                ))
                .min(alignment_at_byte_offset(
                    layouts.state.alignment,
                    byte_multiple,
                ))
        });
    }
    let ty = program.functions[function.index()].params[parameter.index()].ty;
    let size = layouts.type_sizes[ty.index()];
    let mut alignment = layouts.state.alignment;
    for state in states {
        // A valid reference occupying its entire backing object must start at
        // that object's base. Smaller views may have an arbitrary byte offset.
        if layouts.type_sizes[program.state[state.index()].ty.index()] != size {
            return 1;
        }
        alignment = alignment.min(alignment_at_byte_offset(
            layouts.state.alignment,
            layouts.state.offsets[state.index()],
        ));
    }
    alignment
}

pub(super) struct StateAliasScopes {
    lists: HashMap<Origins, (LLVMValueRef, LLVMValueRef, LLVMValueRef)>,
    alias_kind: u32,
    noalias_kind: u32,
    tbaa_kind: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Origins {
    states: Vec<onda_mir::StateId>,
    only_states: bool,
}

impl Origins {
    fn new(origins: &onda_mir::StorageOrigins) -> Option<Self> {
        Some(Self {
            states: origins.states()?.collect(),
            only_states: origins.only_states().is_some(),
        })
    }
}

fn accessed_origins(program: &onda_mir::OptimizedProgram) -> Vec<Origins> {
    let mut origins = BTreeSet::new();
    for (index, function) in program.functions.iter().enumerate() {
        let id = onda_mir::FunctionId::new(index as u32);
        let place = |place: &Place| {
            matches!(place.base, PlaceBase::State(_) | PlaceBase::Parameter(_))
                .then(|| Origins::new(&program.memory().place(program, id, place)))
                .flatten()
        };
        let slice = |value| Origins::new(program.memory().slice(id, value)?);
        let mut pending = vec![&function.body];
        while let Some(block) = pending.pop() {
            for statement in &block.statements {
                match &statement.kind {
                    StatementKind::Assign { destination, value } => {
                        origins.extend(place(destination));
                        match value {
                            Rvalue::Load(source) => origins.extend(place(source)),
                            Rvalue::SliceLoad { slice: source, .. } => {
                                origins.extend(slice(*source));
                            }
                            _ => {}
                        }
                    }
                    StatementKind::SliceStore { slice: source, .. } => {
                        origins.extend(slice(*source));
                    }
                    StatementKind::ControlOutputStore { output, .. } => {
                        let mirror = program.interface.control_outputs[output.index()].mirror;
                        let control_place = Place {
                            base: PlaceBase::State(mirror),
                            projections: Vec::new(),
                        };
                        origins.extend(place(&control_place));
                    }
                    StatementKind::If {
                        then_block,
                        else_block,
                        ..
                    } => {
                        pending.extend([then_block, else_block]);
                    }
                    StatementKind::Loop { body } => pending.push(body),
                    _ => {}
                }
            }
        }
    }
    origins.into_iter().collect()
}

impl StateAliasScopes {
    pub(super) unsafe fn new(
        context: LLVMContextRef,
        program: &onda_mir::OptimizedProgram,
        host_scopes: &HostAliasScopes,
        target_tuning: target_tuning::TargetTuning,
    ) -> Self {
        let origins = accessed_origins(program);
        let plan = scopes::Plan::new(&origins);
        let mut scopes = Vec::new();
        for index in 0..plan.domains {
            let name = format!("onda.state.disjoint.{index}");
            let label = LLVMMDStringInContext2(context, name.as_ptr().cast(), name.len());
            let domain = self_referential_metadata_node(context, &[label]);
            for name in ["left", "right"] {
                let label = LLVMMDStringInContext2(context, name.as_ptr().cast(), name.len());
                scopes.push(self_referential_metadata_node(context, &[domain, label]));
            }
        }
        let make_list = |indices: &[usize], extra: &[LLVMMetadataRef]| {
            if indices.is_empty() && extra.is_empty() {
                null_mut()
            } else {
                let mut nodes: Vec<_> = indices.iter().map(|&index| scopes[index]).collect();
                nodes.extend_from_slice(extra);
                LLVMMetadataAsValue(
                    context,
                    LLVMMDNodeInContext2(context, nodes.as_mut_ptr(), nodes.len()),
                )
            }
        };
        let state_host_alias = [host_scopes.state_scope];
        let state_host_noalias = [
            host_scopes.audio_outputs_scope,
            host_scopes.audio_inputs_scope,
            host_scopes.buffer_descriptors_scope,
            host_scopes.external_buffers_scope,
        ];
        // Build an inlining-immune TBAA hierarchy over owned state slots.
        // Unlike `!alias.scope`, LLVM's inliner preserves `!tbaa` verbatim
        // across function boundaries, keeping inlined helper methods separated
        // from host audio/buffer I/O and from disjoint state families.
        let state_count = program.state.len();
        let mut parent: Vec<usize> = (0..state_count).collect();
        fn uf_find(parent: &mut [usize], mut x: usize) -> usize {
            while parent[x] != x {
                parent[x] = parent[parent[x]];
                x = parent[x];
            }
            x
        }
        for origin in &origins {
            if origin.only_states && origin.states.len() >= 2 {
                let first = uf_find(&mut parent, origin.states[0].index());
                for &state in &origin.states[1..] {
                    let root = uf_find(&mut parent, state.index());
                    if root != first {
                        parent[root] = first;
                    }
                }
            }
        }
        let zero_i64 = LLVMValueAsMetadata(LLVMConstInt(LLVMInt64TypeInContext(context), 0, 0));
        let make_tbaa_node = |name: &str, parent_node: LLVMMetadataRef| {
            let label = LLVMMDStringInContext2(context, name.as_ptr().cast(), name.len());
            let mut ops = [label, parent_node, zero_i64];
            LLVMMDNodeInContext2(context, ops.as_mut_ptr(), ops.len())
        };
        let make_tbaa_tag = |node: LLVMMetadataRef| {
            let mut ops = [node, node, zero_i64];
            LLVMMetadataAsValue(
                context,
                LLVMMDNodeInContext2(context, ops.as_mut_ptr(), ops.len()),
            )
        };
        let mut component_sizes = vec![0usize; state_count];
        for i in 0..state_count {
            let root = uf_find(&mut parent, i);
            component_sizes[root] += 1;
        }
        let mut component_nodes: HashMap<usize, LLVMMetadataRef> = HashMap::new();
        let mut component_tags: HashMap<usize, LLVMValueRef> = HashMap::new();
        for (root, &size) in component_sizes.iter().enumerate() {
            if size >= 2 {
                let name = format!("onda.state.group.{root}");
                let node = make_tbaa_node(&name, host_scopes.tbaa_state_node);
                component_nodes.insert(root, node);
                component_tags.insert(root, make_tbaa_tag(node));
            }
        }
        let mut slot_tags = vec![null_mut(); state_count];
        for (index, slot_tag) in slot_tags.iter_mut().enumerate() {
            let root = uf_find(&mut parent, index);
            let parent_node = component_nodes
                .get(&root)
                .copied()
                .unwrap_or(host_scopes.tbaa_state_node);
            let name = format!("onda.state.slot.{index}");
            let node = make_tbaa_node(&name, parent_node);
            *slot_tag = make_tbaa_tag(node);
        }

        let region_state_tag = make_tbaa_tag(host_scopes.tbaa_state_node);
        // Per-slot TBAA survives inlining verbatim, which is a clear win for
        // compact processors whose state fits in registers. On large processors
        // (> 24 state slots), per-slot TBAA causes LLVM's LICM to promote 30–140
        // scalars into loop-carried PHIs (causing 3x–7x stack spills on x86-64)
        // and tips LoopVectorize into masked-gather vectorization on branchy
        // voice banks. Keep region-level `onda.state` TBAA so state stays
        // separated from host audio/buffer I/O without over-promoting slots.
        let use_per_slot_tbaa = state_count <= target_tuning.per_slot_tbaa_limit();
        let lists = origins
            .into_iter()
            .zip(plan.lists)
            .map(|(origins, lists)| {
                // Mixed origins can share non-state storage. Their scoped negative
                // facts remain useful against exclusively owned-state accesses.
                // Exclusively owned-state accesses also belong to the ABI-disjoint
                // `onda.state` host region, so host audio and external-buffer
                // accesses never clobber state loads or block state promotion.
                let (alias, noalias, tbaa) = if origins.only_states {
                    let tbaa = if use_per_slot_tbaa {
                        match origins.states.as_slice() {
                            [only] => slot_tags[only.index()],
                            [first, ..] => {
                                let root = uf_find(&mut parent, first.index());
                                component_tags.get(&root).copied().unwrap_or(null_mut())
                            }
                            [] => null_mut(),
                        }
                    } else {
                        region_state_tag
                    };
                    (
                        make_list(&lists.alias, &state_host_alias),
                        make_list(&lists.noalias, &state_host_noalias),
                        tbaa,
                    )
                } else {
                    (null_mut(), make_list(&lists.noalias, &[]), null_mut())
                };
                (origins, (alias, noalias, tbaa))
            })
            .collect();
        Self {
            lists,
            alias_kind: LLVMGetMDKindIDInContext(context, c"alias.scope".as_ptr(), 11),
            noalias_kind: LLVMGetMDKindIDInContext(context, c"noalias".as_ptr(), 7),
            tbaa_kind: host_scopes.tbaa_kind,
        }
    }

    pub(super) unsafe fn mark(
        &self,
        instruction: LLVMValueRef,
        origins: &onda_mir::StorageOrigins,
    ) {
        let Some(origins) = Origins::new(origins) else {
            return;
        };
        let &(alias, noalias, tbaa) = self
            .lists
            .get(&origins)
            .expect("collected state alias origins");
        if !alias.is_null() {
            LLVMSetMetadata(instruction, self.alias_kind, alias);
        }
        if !noalias.is_null() {
            LLVMSetMetadata(instruction, self.noalias_kind, noalias);
        }
        if !tbaa.is_null() {
            LLVMSetMetadata(instruction, self.tbaa_kind, tbaa);
        }
    }
}

impl FunctionEmitter<'_, '_> {
    pub(super) unsafe fn mark_place_access(&self, instruction: LLVMValueRef, place: &Place) {
        if matches!(
            place.base,
            onda_mir::PlaceBase::State(_) | onda_mir::PlaceBase::Parameter(_)
        ) {
            self.mark_parallel_access(instruction);
            let origins = self.module.memory.place(
                self.module.program,
                onda_mir::FunctionId::new(self.function_index as u32),
                place,
            );
            self.module.state_alias_scopes.mark(instruction, &origins);
        }
    }

    pub(super) unsafe fn mark_slice_access(&self, instruction: LLVMValueRef, slice: Value) {
        self.mark_parallel_access(instruction);
        if let Some(origins) = self
            .module
            .memory
            .slice(onda_mir::FunctionId::new(self.function_index as u32), slice)
        {
            self.module.state_alias_scopes.mark(instruction, origins);
        }
    }
}
