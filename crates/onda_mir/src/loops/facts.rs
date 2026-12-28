//! Function-wide loop facts, collected once while the MIR remains immutable.
use std::collections::HashMap;

use crate::*;

#[derive(Default)]
pub(super) struct LocalFacts {
    writes: usize,
    resets: usize,
    steps: usize,
    frame_limits: usize,
    call_result: bool,
    pub escaped: bool,
    pub induction_escaped: bool,
    pub non_fill_escaped: bool,
}

impl LocalFacts {
    pub fn unit_induction(&self) -> bool {
        self.writes == 2 && self.resets == 1 && self.steps == 1 && !self.call_result
    }

    pub fn process_limit(&self) -> bool {
        self.writes == 1 && self.frame_limits == 1 && !self.call_result && !self.escaped
    }
}

pub(crate) struct FunctionFacts {
    pub(super) locals: Vec<LocalFacts>,
    resets: HashMap<*const Block, i32>,
    #[cfg(test)]
    pub visits: usize,
}

impl FunctionFacts {
    /// Storage exposed through a view or reference anywhere in the function.
    /// Include views stored outside locals and aliases created before a loop.
    pub fn storage_escapes(&self, local: LocalId) -> bool {
        let facts = &self.locals[local.index()];
        facts.escaped || facts.induction_escaped
    }

    /// Whether a local array escapes through any reference, call, or slice other
    /// than a top-level (non-loop) `SliceFill`-only initialization view.
    pub fn array_storage_escapes(&self, local: LocalId) -> bool {
        self.locals[local.index()].non_fill_escaped
    }

    pub fn new(function: &Function) -> Self {
        let mut facts = Self {
            locals: (0..function.locals.len())
                .map(|_| LocalFacts::default())
                .collect(),
            resets: HashMap::new(),
            #[cfg(test)]
            visits: 0,
        };
        // Collect slice locals that are ONLY ever used as the target of a
        // non-loop `SliceFill` (canonical array zero-initialization) so
        // `array_storage_escapes` can still track local array independence
        // without weakening scalar `escaped`/`induction_escaped` invariants.
        let mut fill_only_slices = vec![true; function.locals.len()];
        let mut saw_fill_use = vec![false; function.locals.len()];
        {
            let mut scan: Vec<(&Block, bool)> = vec![(&function.body, false)];
            while let Some((block, in_loop)) = scan.pop() {
                for statement in &block.statements {
                    match &statement.kind {
                        StatementKind::SliceFill {
                            destination: Value::Local(slice_local),
                            value,
                        } => {
                            if in_loop {
                                fill_only_slices[slice_local.index()] = false;
                            } else {
                                saw_fill_use[slice_local.index()] = true;
                            }
                            if let Value::Local(v) = value {
                                fill_only_slices[v.index()] = false;
                            }
                        }
                        StatementKind::If {
                            condition,
                            then_block,
                            else_block,
                            ..
                        } => {
                            if let Value::Local(c) = condition {
                                fill_only_slices[c.index()] = false;
                            }
                            scan.push((then_block, in_loop));
                            scan.push((else_block, in_loop));
                        }
                        StatementKind::Loop { body } => scan.push((body, true)),
                        _ => {
                            let mut reads = std::collections::HashSet::new();
                            crate::local_references::collect_direct_local_reads(
                                statement, &mut reads,
                            );
                            for r in reads {
                                fill_only_slices[r.index()] = false;
                            }
                            if let StatementKind::Assign {
                                destination:
                                    Place {
                                        base: PlaceBase::Local(dst),
                                        projections,
                                    },
                                ..
                            } = &statement.kind
                            {
                                if !projections.is_empty() {
                                    fill_only_slices[dst.index()] = false;
                                }
                            }
                        }
                    }
                }
            }
        }
        let mut pending: Vec<(&Block, bool)> = vec![(&function.body, false)];
        while let Some((block, in_loop)) = pending.pop() {
            for (position, statement) in block.statements.iter().enumerate() {
                #[cfg(test)]
                {
                    facts.visits += 1;
                }
                if let Some((id, value)) = super::assigned_local(statement) {
                    let local = &mut facts.locals[id.index()];
                    local.writes += 1;
                    match value {
                        Rvalue::Use(Value::Constant(ScalarValue::I32(0))) => local.resets += 1,
                        Rvalue::Binary {
                            op: BinaryOp::Add,
                            lhs: Value::Local(before),
                            rhs: Value::Constant(ScalarValue::I32(1)),
                        } if id == *before => local.steps += 1,
                        Rvalue::Load(Place {
                            base: PlaceBase::Parameter(parameter),
                            projections,
                        }) if parameter.index() == PROCESS_FRAMES_PARAM_INDEX
                            && projections.is_empty() =>
                        {
                            local.frame_limits += 1
                        }
                        _ => {}
                    }
                }
                match &statement.kind {
                    StatementKind::Assign {
                        value:
                            Rvalue::MakeSlice {
                                source:
                                    SliceSource::Place(Place {
                                        base: PlaceBase::Local(local),
                                        ..
                                    }),
                                ..
                            },
                        ..
                    } => {
                        facts.locals[local.index()].induction_escaped = true;
                        if super::assigned_local(statement).is_some() {
                            facts.locals[local.index()].escaped = true;
                        }
                        let init_only = !in_loop
                            && super::assigned_local(statement).is_some_and(|(dst, _)| {
                                saw_fill_use[dst.index()] && fill_only_slices[dst.index()]
                            });
                        if !init_only {
                            facts.locals[local.index()].non_fill_escaped = true;
                        }
                    }
                    StatementKind::Call { results, args, .. } => {
                        for local in results {
                            facts.locals[local.index()].call_result = true;
                        }
                        for argument in args {
                            if let CallArgument::Place(Place {
                                base: PlaceBase::Local(local),
                                ..
                            }) = argument
                            {
                                facts.locals[local.index()].induction_escaped = true;
                                facts.locals[local.index()].non_fill_escaped = true;
                            }
                        }
                        facts.escape_arguments(args);
                    }
                    StatementKind::PublishDelegate { args, .. } => facts.escape_arguments(args),
                    StatementKind::Loop { body } => {
                        if let Some(start) = super::counted_loop(body)
                            .and_then(|counted| reset_before(block, position, counted.index))
                        {
                            facts.resets.insert(body, start);
                        }
                        pending.push((body, true));
                    }
                    StatementKind::If {
                        then_block,
                        else_block,
                        ..
                    } => {
                        pending.push((then_block, in_loop));
                        pending.push((else_block, in_loop));
                    }
                    _ => {}
                }
            }
        }
        facts
    }

    fn escape_arguments(&mut self, args: &[CallArgument]) {
        for argument in args {
            if let CallArgument::Place(place) | CallArgument::ArrayWindow { array: place, .. } =
                argument
            {
                if let PlaceBase::Local(local) = place.base {
                    self.locals[local.index()].escaped = true;
                    self.locals[local.index()].non_fill_escaped = true;
                }
            }
        }
    }

    pub fn preceding_reset(&self, body: &Block) -> Option<i32> {
        self.resets.get(&std::ptr::from_ref(body)).copied()
    }
}

fn reset_before(block: &Block, position: usize, index: LocalId) -> Option<i32> {
    let previous = block.statements.get(position.checked_sub(1)?)?;
    let (local, Rvalue::Use(Value::Constant(ScalarValue::I32(start)))) =
        super::assigned_local(previous)?
    else {
        return None;
    };
    (local == index).then_some(*start)
}
