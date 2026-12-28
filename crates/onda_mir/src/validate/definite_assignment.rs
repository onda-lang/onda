//! Definite-assignment and `process_frame` dominance validation for MIR functions.

use super::helpers::{
    initialization_is_covered, intersect_assignment_states, local_display,
    merge_assignment_fallthrough, normalize_initialization_coverage, static_initialization_path,
    static_initialization_prefix,
};
use super::{AssignmentFlow, AssignmentState, Validator};
use crate::{
    Block, CallArgument, Function, FunctionId, Place, PlaceBase, Rvalue, SliceSource, SourceSpan,
    StatementKind, Type, Value,
};

impl Validator<'_> {
    pub(super) fn validate_definite_assignment(
        &mut self,
        function_id: FunctionId,
        function: &Function,
    ) {
        let initial = AssignmentState::new(function.locals.len());
        let _ = self.validate_assignment_block(function_id, function, &function.body, initial);
    }

    fn validate_assignment_block(
        &mut self,
        function_id: FunctionId,
        function: &Function,
        block: &Block,
        initial: AssignmentState,
    ) -> AssignmentFlow {
        let mut current = Some(initial);
        let mut breaks = Vec::new();
        let mut continues = Vec::new();
        for statement in &block.statements {
            let Some(mut state) = current.take() else {
                break;
            };
            match &statement.kind {
                StatementKind::If {
                    condition,
                    then_block,
                    else_block,
                    ..
                } => {
                    self.assignment_read_value(
                        function_id,
                        function,
                        *condition,
                        statement.source,
                        &state,
                    );
                    let then_flow = self.validate_assignment_block(
                        function_id,
                        function,
                        then_block,
                        state.clone(),
                    );
                    let else_flow =
                        self.validate_assignment_block(function_id, function, else_block, state);
                    current = merge_assignment_fallthrough(
                        function,
                        self.program,
                        then_flow.fallthrough,
                        else_flow.fallthrough,
                    );
                    breaks.extend(then_flow.breaks);
                    breaks.extend(else_flow.breaks);
                    continues.extend(then_flow.continues);
                    continues.extend(else_flow.continues);
                }
                StatementKind::Loop { body } => {
                    let body_flow =
                        self.validate_assignment_block(function_id, function, body, state);
                    current = intersect_assignment_states(function, self.program, body_flow.breaks);
                }
                StatementKind::Break => {
                    breaks.push(state);
                    current = None;
                }
                StatementKind::Continue => {
                    continues.push(state);
                    current = None;
                }
                StatementKind::Return { values } => {
                    for value in values {
                        self.assignment_read_value(
                            function_id,
                            function,
                            *value,
                            statement.source,
                            &state,
                        );
                    }
                    current = None;
                }
                _ => {
                    self.validate_assignment_statement(
                        function_id,
                        function,
                        statement,
                        &mut state,
                    );
                    current = Some(state);
                }
            }
        }
        AssignmentFlow {
            fallthrough: current,
            breaks,
            continues,
        }
    }

    fn validate_assignment_statement(
        &mut self,
        function_id: FunctionId,
        function: &Function,
        statement: &crate::Statement,
        state: &mut AssignmentState,
    ) {
        match &statement.kind {
            StatementKind::Assign { destination, value } => {
                let full_slice_backing = self.full_local_array_slice(function, value, state);
                self.assignment_read_rvalue(function_id, function, value, statement.source, state);
                self.assignment_write_place(
                    function_id,
                    function,
                    destination,
                    matches!(value, Rvalue::ProcessFrame { .. }),
                    statement.source,
                    state,
                );
                if let Place {
                    base: PlaceBase::Local(local),
                    projections,
                } = destination
                {
                    if projections.is_empty() {
                        if let Some(initialization) = state.locals.get_mut(local.index()) {
                            initialization.full_slice_backing = full_slice_backing;
                        }
                    }
                }
            }
            StatementKind::Call {
                results,
                function: callee,
                args,
            } => {
                for (index, argument) in args.iter().enumerate() {
                    if self
                        .program
                        .functions
                        .get(callee.index())
                        .and_then(|callee| callee.params.get(index))
                        .is_some_and(|param| param.mode == crate::PassingMode::ResultReference)
                    {
                        if let CallArgument::Place(place) = argument {
                            self.assignment_read_place_indices(
                                function_id,
                                function,
                                place,
                                statement.source,
                                state,
                            );
                        }
                        continue;
                    }
                    match argument {
                        CallArgument::Value(value) => self.assignment_read_value(
                            function_id,
                            function,
                            *value,
                            statement.source,
                            state,
                        ),
                        CallArgument::Place(place) => self.assignment_read_place(
                            function_id,
                            function,
                            place,
                            statement.source,
                            state,
                        ),
                        CallArgument::SliceElement { slice, index, .. } => {
                            self.assignment_read_value(
                                function_id,
                                function,
                                *slice,
                                statement.source,
                                state,
                            );
                            self.assignment_read_value(
                                function_id,
                                function,
                                *index,
                                statement.source,
                                state,
                            );
                        }
                        CallArgument::ArrayWindow { array, start, .. } => {
                            self.assignment_read_place(
                                function_id,
                                function,
                                array,
                                statement.source,
                                state,
                            );
                            self.assignment_read_value(
                                function_id,
                                function,
                                *start,
                                statement.source,
                                state,
                            );
                        }
                        CallArgument::SliceWindow { slice, start, .. } => {
                            self.assignment_read_value(
                                function_id,
                                function,
                                *slice,
                                statement.source,
                                state,
                            );
                            self.assignment_read_value(
                                function_id,
                                function,
                                *start,
                                statement.source,
                                state,
                            );
                        }
                        CallArgument::Buffer(buffer) => self.assignment_read_buffer_ref(
                            function_id,
                            function,
                            *buffer,
                            statement.source,
                            state,
                        ),
                        CallArgument::BufferParam(parameter) => self
                            .assignment_read_buffer_param_ref(
                                function_id,
                                function,
                                *parameter,
                                statement.source,
                                state,
                            ),
                        CallArgument::BufferSpan(span) => self.assignment_read_buffer_argument(
                            function_id,
                            function,
                            &CallArgument::BufferSpan(*span),
                            statement.source,
                            state,
                        ),
                    }
                }
                if let Some(parameters) = self
                    .program
                    .functions
                    .get(callee.index())
                    .map(|callee| callee.params.as_slice())
                {
                    for (argument, parameter) in args.iter().zip(parameters) {
                        if parameter.mode == crate::PassingMode::ResultReference {
                            if let CallArgument::Place(place) = argument {
                                self.assignment_write_place(
                                    function_id,
                                    function,
                                    place,
                                    false,
                                    statement.source,
                                    state,
                                );
                            }
                        } else if parameter.mode == crate::PassingMode::ReadWriteReference {
                            self.assignment_invalidate_read_write_argument(argument, state);
                        }
                    }
                }
                for result in results {
                    self.assignment_write_local(function, *result, false, state);
                }
            }
            StatementKind::PublishDelegate { args, .. } => {
                for argument in args {
                    match argument {
                        CallArgument::Value(value) => self.assignment_read_value(
                            function_id,
                            function,
                            *value,
                            statement.source,
                            state,
                        ),
                        CallArgument::Place(place) => self.assignment_read_place(
                            function_id,
                            function,
                            place,
                            statement.source,
                            state,
                        ),
                        CallArgument::SliceElement { slice, index, .. } => {
                            self.assignment_read_value(
                                function_id,
                                function,
                                *slice,
                                statement.source,
                                state,
                            );
                            self.assignment_read_value(
                                function_id,
                                function,
                                *index,
                                statement.source,
                                state,
                            );
                        }
                        CallArgument::ArrayWindow { array, start, .. } => {
                            self.assignment_read_place(
                                function_id,
                                function,
                                array,
                                statement.source,
                                state,
                            );
                            self.assignment_read_value(
                                function_id,
                                function,
                                *start,
                                statement.source,
                                state,
                            );
                        }
                        CallArgument::SliceWindow { slice, start, .. } => {
                            self.assignment_read_value(
                                function_id,
                                function,
                                *slice,
                                statement.source,
                                state,
                            );
                            self.assignment_read_value(
                                function_id,
                                function,
                                *start,
                                statement.source,
                                state,
                            );
                        }
                        CallArgument::Buffer(_)
                        | CallArgument::BufferParam(_)
                        | CallArgument::BufferSpan(_) => self.assignment_read_buffer_argument(
                            function_id,
                            function,
                            argument,
                            statement.source,
                            state,
                        ),
                    }
                }
            }
            StatementKind::PublishLog { arguments, .. } => {
                for value in arguments {
                    self.assignment_read_value(
                        function_id,
                        function,
                        *value,
                        statement.source,
                        state,
                    );
                }
            }
            StatementKind::OutputStore {
                element,
                frame,
                value,
                ..
            } => {
                self.assignment_read_optional_value(
                    function_id,
                    function,
                    *element,
                    statement.source,
                    state,
                );
                self.assignment_read_process_frame(
                    function_id,
                    function,
                    *frame,
                    statement.source,
                    "audio output store",
                    state,
                );
                self.assignment_read_value(function_id, function, *value, statement.source, state);
            }
            StatementKind::ControlOutputStore { element, value, .. } => {
                self.assignment_read_optional_value(
                    function_id,
                    function,
                    *element,
                    statement.source,
                    state,
                );
                self.assignment_read_value(function_id, function, *value, statement.source, state);
            }
            StatementKind::BufferStore {
                buffer,
                channel,
                index,
                value,
                ..
            } => {
                self.assignment_read_buffer_ref(
                    function_id,
                    function,
                    *buffer,
                    statement.source,
                    state,
                );
                self.assignment_read_optional_value(
                    function_id,
                    function,
                    *channel,
                    statement.source,
                    state,
                );
                self.assignment_read_value(function_id, function, *index, statement.source, state);
                self.assignment_read_value(function_id, function, *value, statement.source, state);
            }
            StatementKind::BufferParamStore {
                parameter,
                channel,
                index,
                value,
                ..
            } => {
                self.assignment_read_buffer_param_ref(
                    function_id,
                    function,
                    *parameter,
                    statement.source,
                    state,
                );
                self.assignment_read_optional_value(
                    function_id,
                    function,
                    *channel,
                    statement.source,
                    state,
                );
                self.assignment_read_value(function_id, function, *index, statement.source, state);
                self.assignment_read_value(function_id, function, *value, statement.source, state);
            }
            StatementKind::SliceStore {
                slice,
                index,
                value,
                ..
            } => {
                for value in [*slice, *index, *value] {
                    self.assignment_read_value(
                        function_id,
                        function,
                        value,
                        statement.source,
                        state,
                    );
                }
            }
            StatementKind::SliceFill { destination, value } => {
                for value in [*destination, *value] {
                    self.assignment_read_value(
                        function_id,
                        function,
                        value,
                        statement.source,
                        state,
                    );
                }
                self.assignment_write_full_slice(function, *destination, state);
            }
            StatementKind::SliceCopy { copies, .. } => {
                for crate::SliceCopy {
                    destination,
                    source,
                } in copies
                {
                    for value in [*destination, *source] {
                        self.assignment_read_value(
                            function_id,
                            function,
                            value,
                            statement.source,
                            state,
                        );
                    }
                }
                for copy in copies {
                    self.assignment_write_full_slice(function, copy.destination, state);
                }
            }
            StatementKind::If { .. }
            | StatementKind::Loop { .. }
            | StatementKind::Break
            | StatementKind::Continue
            | StatementKind::Return { .. } => unreachable!("structured flow handled by caller"),
        }
    }

    fn assignment_read_rvalue(
        &mut self,
        function_id: FunctionId,
        function: &Function,
        rvalue: &Rvalue,
        source: SourceSpan,
        state: &AssignmentState,
    ) {
        match rvalue {
            Rvalue::MakeBuffer {
                source: argument, ..
            } => {
                self.assignment_read_buffer_argument(function_id, function, argument, source, state)
            }
            Rvalue::InitAll => {}
            Rvalue::Use(value) => {
                self.assignment_read_value(function_id, function, *value, source, state)
            }
            Rvalue::Load(place) => {
                self.assignment_read_place(function_id, function, place, source, state)
            }
            Rvalue::Unary { operand, .. } => {
                self.assignment_read_value(function_id, function, *operand, source, state)
            }
            Rvalue::Binary { lhs, rhs, .. } | Rvalue::Compare { lhs, rhs, .. } => {
                for value in [*lhs, *rhs] {
                    self.assignment_read_value(function_id, function, value, source, state);
                }
            }
            Rvalue::Cast { value, .. } => {
                self.assignment_read_value(function_id, function, *value, source, state)
            }
            Rvalue::Intrinsic { args, .. } => {
                for value in args {
                    self.assignment_read_value(function_id, function, *value, source, state);
                }
            }
            Rvalue::ProcessFrame { offset } => {
                self.assignment_read_value(function_id, function, *offset, source, state)
            }
            Rvalue::NormalizeIndex { index, length, .. } => {
                for value in [*index, *length] {
                    self.assignment_read_value(function_id, function, value, source, state);
                }
            }
            Rvalue::InputLoad { element, frame, .. }
            | Rvalue::OutputLoad { element, frame, .. } => {
                self.assignment_read_optional_value(function_id, function, *element, source, state);
                self.assignment_read_process_frame(
                    function_id,
                    function,
                    *frame,
                    source,
                    "audio I/O",
                    state,
                );
            }
            Rvalue::BufferLoad {
                buffer,
                channel,
                index,
                ..
            } => {
                self.assignment_read_buffer_ref(function_id, function, *buffer, source, state);
                self.assignment_read_optional_value(function_id, function, *channel, source, state);
                self.assignment_read_value(function_id, function, *index, source, state);
            }
            Rvalue::BufferParamLoad {
                parameter,
                channel,
                index,
                ..
            } => {
                self.assignment_read_buffer_param_ref(
                    function_id,
                    function,
                    *parameter,
                    source,
                    state,
                );
                self.assignment_read_optional_value(function_id, function, *channel, source, state);
                self.assignment_read_value(function_id, function, *index, source, state);
            }
            Rvalue::BufferSamples(buffer)
            | Rvalue::BufferChannels(buffer)
            | Rvalue::BufferSampleRate(buffer)
            | Rvalue::BufferIsBound(buffer) => {
                self.assignment_read_buffer_ref(function_id, function, *buffer, source, state);
            }
            Rvalue::BufferParamSamples(parameter)
            | Rvalue::BufferParamChannels(parameter)
            | Rvalue::BufferParamSampleRate(parameter)
            | Rvalue::BufferParamIsBound(parameter) => {
                self.assignment_read_buffer_param_ref(
                    function_id,
                    function,
                    *parameter,
                    source,
                    state,
                );
            }
            Rvalue::ConstDataLoad { index, .. } => {
                self.assignment_read_value(function_id, function, *index, source, state)
            }
            Rvalue::MakeSlice {
                source: slice_source,
                start,
                len,
                ..
            } => {
                match slice_source {
                    SliceSource::Place(place) => {
                        self.assignment_read_place_indices(
                            function_id,
                            function,
                            place,
                            source,
                            state,
                        );
                        if self.place_type(function, place).is_some_and(|ty| {
                            matches!(self.program.types.get(ty.index()), Some(Type::Slice { .. }))
                        }) {
                            self.assignment_read_place(function_id, function, place, source, state);
                        }
                    }
                    SliceSource::Buffer { buffer, channel } => {
                        self.assignment_read_buffer_ref(
                            function_id,
                            function,
                            *buffer,
                            source,
                            state,
                        );
                        self.assignment_read_optional_value(
                            function_id,
                            function,
                            *channel,
                            source,
                            state,
                        );
                    }
                    SliceSource::BufferParam { parameter, channel } => {
                        self.assignment_read_buffer_param_ref(
                            function_id,
                            function,
                            *parameter,
                            source,
                            state,
                        );
                        self.assignment_read_optional_value(
                            function_id,
                            function,
                            *channel,
                            source,
                            state,
                        );
                    }
                    SliceSource::ConstData(_) => {}
                }
                self.assignment_read_value(function_id, function, *start, source, state);
                self.assignment_read_value(function_id, function, *len, source, state);
            }
            Rvalue::SliceLoad { slice, index, .. } => {
                for value in [*slice, *index] {
                    self.assignment_read_value(function_id, function, value, source, state);
                }
            }
            Rvalue::SliceLen(value) => {
                self.assignment_read_value(function_id, function, *value, source, state)
            }
        }
    }

    fn assignment_read_optional_value(
        &mut self,
        function_id: FunctionId,
        function: &Function,
        value: Option<Value>,
        source: SourceSpan,
        state: &AssignmentState,
    ) {
        if let Some(value) = value {
            self.assignment_read_value(function_id, function, value, source, state);
        }
    }

    pub(super) fn assignment_read_buffer_ref(
        &mut self,
        function_id: FunctionId,
        function: &Function,
        buffer: crate::BufferRef,
        source: SourceSpan,
        state: &AssignmentState,
    ) {
        if let crate::BufferRef::ArrayElement { selector, .. } = buffer {
            self.assignment_read_value(function_id, function, selector, source, state);
        }
    }

    pub(super) fn assignment_read_buffer_param_ref(
        &mut self,
        function_id: FunctionId,
        function: &Function,
        parameter: crate::BufferParamRef,
        source: SourceSpan,
        state: &AssignmentState,
    ) {
        if let Some(local) = parameter.local() {
            self.assignment_read_value(function_id, function, Value::Local(local), source, state);
        }
        if let Some((selector, _)) = parameter.selection() {
            self.assignment_read_value(function_id, function, selector, source, state);
        }
    }

    pub(super) fn assignment_read_value(
        &mut self,
        function_id: FunctionId,
        function: &Function,
        value: Value,
        source: SourceSpan,
        state: &AssignmentState,
    ) {
        let Value::Local(local) = value else {
            return;
        };
        let Some(initialization) = state.locals.get(local.index()) else {
            return;
        };
        if !initialization
            .covered
            .iter()
            .any(|covered| covered.is_empty())
        {
            self.function_error(
                function_id,
                source,
                format!(
                    "local {} is read before it is definitely assigned",
                    local_display(function, local)
                ),
            );
        }
    }

    fn assignment_read_process_frame(
        &mut self,
        function_id: FunctionId,
        function: &Function,
        value: Value,
        source: SourceSpan,
        operation: &str,
        state: &AssignmentState,
    ) {
        self.assignment_read_value(function_id, function, value, source, state);
        let Value::Local(local) = value else {
            self.function_error(
                function_id,
                source,
                format!("{operation} frame must be dominated by process_frame"),
            );
            return;
        };
        if !state
            .locals
            .get(local.index())
            .is_some_and(|initialization| initialization.process_frame)
        {
            self.function_error(
                function_id,
                source,
                format!("{operation} frame must be dominated by process_frame"),
            );
        }
    }

    fn assignment_read_place_indices(
        &mut self,
        function_id: FunctionId,
        function: &Function,
        place: &Place,
        source: SourceSpan,
        state: &AssignmentState,
    ) {
        for projection in &place.projections {
            if let crate::Projection::Index { index, .. } = projection {
                self.assignment_read_value(function_id, function, *index, source, state);
            }
        }
    }

    pub(super) fn assignment_read_place(
        &mut self,
        function_id: FunctionId,
        function: &Function,
        place: &Place,
        source: SourceSpan,
        state: &AssignmentState,
    ) {
        self.assignment_read_place_indices(function_id, function, place, source, state);
        let PlaceBase::Local(local) = place.base else {
            return;
        };
        let Some(initialization) = state.locals.get(local.index()) else {
            return;
        };
        let Some(path) = static_initialization_path(&place.projections) else {
            let prefix = static_initialization_prefix(&place.projections);
            if !initialization_is_covered(&initialization.covered, &prefix) {
                self.function_error(
                    function_id,
                    source,
                    format!(
                        "local {} is indexed before it is definitely assigned",
                        local_display(function, local)
                    ),
                );
            }
            return;
        };
        if !initialization_is_covered(&initialization.covered, &path) {
            self.function_error(
                function_id,
                source,
                format!(
                    "local {} is read before it is definitely assigned",
                    local_display(function, local)
                ),
            );
        }
    }

    fn assignment_write_place(
        &mut self,
        function_id: FunctionId,
        function: &Function,
        place: &Place,
        process_frame: bool,
        source: SourceSpan,
        state: &mut AssignmentState,
    ) {
        self.assignment_read_place_indices(function_id, function, place, source, state);
        let PlaceBase::Local(local) = place.base else {
            return;
        };
        let Some(initialization) = state.locals.get_mut(local.index()) else {
            return;
        };
        initialization.full_slice_backing = None;
        if place.projections.is_empty() {
            initialization.covered.clear();
            initialization.covered.insert(Vec::new());
            initialization.process_frame = process_frame;
            return;
        }
        initialization.process_frame = false;
        let Some(path) = static_initialization_path(&place.projections) else {
            return;
        };
        initialization.covered.insert(path.clone());
        let Some(local_ty) = function.locals.get(local.index()).map(|local| local.ty) else {
            return;
        };
        normalize_initialization_coverage(
            self.program,
            local_ty,
            &mut initialization.covered,
            &path,
        );
    }

    fn assignment_write_local(
        &self,
        function: &Function,
        local: crate::LocalId,
        process_frame: bool,
        state: &mut AssignmentState,
    ) {
        let Some(initialization) = state.locals.get_mut(local.index()) else {
            return;
        };
        let _ = function;
        initialization.full_slice_backing = None;
        initialization.covered.clear();
        initialization.covered.insert(Vec::new());
        initialization.process_frame = process_frame;
    }

    fn full_local_array_slice(
        &self,
        function: &Function,
        value: &Rvalue,
        state: &AssignmentState,
    ) -> Option<crate::LocalId> {
        if let Rvalue::Use(Value::Local(source)) = value {
            return state
                .locals
                .get(source.index())
                .and_then(|initialization| initialization.full_slice_backing);
        }
        let Rvalue::MakeSlice {
            source:
                SliceSource::Place(Place {
                    base: PlaceBase::Local(backing),
                    projections,
                }),
            start: Value::Constant(crate::ScalarValue::I32(0)),
            len: Value::Constant(crate::ScalarValue::I32(slice_len)),
            ..
        } = value
        else {
            return None;
        };
        if !projections.is_empty() {
            return None;
        }
        let Type::Array { len, .. } = self
            .program
            .types
            .get(function.locals.get(backing.index())?.ty.index())?
        else {
            return None;
        };
        (*slice_len >= 0 && *slice_len as u32 == *len).then_some(*backing)
    }

    fn assignment_write_full_slice(
        &self,
        function: &Function,
        slice: Value,
        state: &mut AssignmentState,
    ) {
        let Value::Local(slice) = slice else {
            return;
        };
        let Some(backing) = state
            .locals
            .get(slice.index())
            .and_then(|initialization| initialization.full_slice_backing)
        else {
            return;
        };
        self.assignment_write_local(function, backing, false, state);
    }

    fn assignment_invalidate_read_write_argument(
        &self,
        argument: &CallArgument,
        state: &mut AssignmentState,
    ) {
        let local = match argument {
            CallArgument::Place(place) | CallArgument::ArrayWindow { array: place, .. } => {
                let PlaceBase::Local(local) = place.base else {
                    return;
                };
                local
            }
            CallArgument::SliceWindow {
                slice: Value::Local(local),
                ..
            } => *local,
            CallArgument::Value(_)
            | CallArgument::SliceElement { .. }
            | CallArgument::SliceWindow { .. }
            | CallArgument::Buffer(_)
            | CallArgument::BufferParam(_)
            | CallArgument::BufferSpan(_) => return,
        };
        if let Some(initialization) = state.locals.get_mut(local.index()) {
            // A read-write reference call may replace any value reachable
            // through the argument. Definite initialization remains true
            // because reference arguments are read before the call, but
            // value-specific provenance such as `process_frame` does not.
            initialization.process_frame = false;
        }
    }
}
