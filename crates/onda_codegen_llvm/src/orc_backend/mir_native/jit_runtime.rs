//! Runtime state allocation and host ABI invocation methods for [`MirJitProgram`].

use onda_frontend::Diagnostic;
use onda_mir::{BufferChannels, Program, Type};

use super::host_abi::{abi_const_ptr, abi_mut_ptr, validate_audio_abi, validate_buffer_abi};
use super::{MirEventPayloadShape, MirJitProgram, NativeEventViewsFn, OwnedBufferDescriptorTables};
use crate::{
    runtime_validation::reset_execution_output, BufferDescriptorTables, RuntimeAllocator,
    RuntimeError, RuntimeState, UninitRuntimeBuffer, UninitializedRuntimeState,
};

impl MirJitProgram {
    pub fn mir(&self) -> &Program {
        &self.mir
    }

    pub fn required_in_channels(&self) -> usize {
        self.layouts.input_count
    }

    pub fn required_out_channels(&self) -> usize {
        self.layouts.output_count
    }

    pub fn buffer_count(&self) -> usize {
        self.mir.interface.buffers.len()
    }

    pub fn state_size_bytes(&self) -> usize {
        self.layouts.state.size
    }

    pub fn state_alignment_bytes(&self) -> usize {
        self.layouts.state.alignment
    }

    pub fn state_byte_offsets(&self) -> &[usize] {
        &self.layouts.state.offsets
    }

    pub fn param_byte_size(&self) -> usize {
        self.layouts.params.size
    }

    pub fn param_byte_offsets(&self) -> &[usize] {
        &self.layouts.params.offsets
    }

    pub fn input_channel_bases(&self) -> &[usize] {
        &self.layouts.input_bases
    }

    pub fn output_channel_bases(&self) -> &[usize] {
        &self.layouts.output_bases
    }

    pub fn control_output_storage_byte_offsets(&self) -> &[usize] {
        &self.layouts.control_offsets
    }

    pub fn control_output_storage_byte_offset(&self, index: usize) -> Option<usize> {
        self.layouts.control_offsets.get(index).copied()
    }

    pub fn event_payload_byte_size(&self, index: usize) -> Option<usize> {
        self.layouts
            .event_payloads
            .get(index)
            .and_then(|layout| layout.fixed_size)
    }

    pub fn event_payload_shape(&self, index: usize) -> Option<MirEventPayloadShape> {
        self.layouts.event_payloads.get(index).map(|layout| {
            layout
                .fixed_size
                .map_or(MirEventPayloadShape::Dynamic, |byte_size| {
                    MirEventPayloadShape::Fixed { byte_size }
                })
        })
    }

    pub fn default_param_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.layouts.params.size);
        for parameter in &self.mir.interface.params {
            append_constant_bytes(&self.mir, &parameter.default, parameter.ty, &mut bytes);
        }
        debug_assert_eq!(bytes.len(), self.layouts.params.size);
        bytes
    }

    pub fn initialize_state(&self, params: &[u8]) -> Result<RuntimeState, Diagnostic> {
        self.initialize_state_with_status(params)?.into_result()
    }

    /// Initializes owned state while preserving a generated initialization failure status.
    pub fn initialize_state_with_status(
        &self,
        params: &[u8],
    ) -> Result<crate::StateInitialization, Diagnostic> {
        self.initialize_state_with_allocator_and_status(params, None)
    }

    pub fn initialize_state_with_allocator(
        &self,
        params: &[u8],
        allocator: Option<RuntimeAllocator>,
    ) -> Result<RuntimeState, Diagnostic> {
        self.initialize_state_with_allocator_and_status(params, allocator)?
            .into_result()
    }

    /// Allocator-backed initialization that preserves a generated failure status.
    pub fn initialize_state_with_allocator_and_status(
        &self,
        params: &[u8],
        allocator: Option<RuntimeAllocator>,
    ) -> Result<crate::StateInitialization, Diagnostic> {
        let mut state = self.allocate_state_with_allocator(allocator)?;
        let buffers = self.neutral_buffer_descriptors()?;
        // SAFETY: the owned tables describe only unbound buffers; there are no
        // host buffer or output pointers to dereference.
        unsafe { self.initialize_allocated_state(params, &mut state, buffers.as_borrowed(), None) }
            .map_err(Diagnostic::from)
    }

    fn neutral_buffer_descriptors(&self) -> Result<OwnedBufferDescriptorTables, Diagnostic> {
        let count = self.mir.interface.buffers.len();
        let channels = self
            .mir
            .interface
            .buffers
            .iter()
            .map(|buffer| match buffer.channels {
                BufferChannels::Mono | BufferChannels::Dynamic => Ok(1),
                BufferChannels::Static(channels) => i32::try_from(channels).map_err(|_| {
                    Diagnostic::runtime("buffer channel count does not fit i32", 0, 0)
                }),
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(OwnedBufferDescriptorTables {
            pointers: vec![std::ptr::null_mut(); count],
            frames: vec![1; count],
            channels,
            sample_rates: vec![self.mir.config.sample_rate; count],
        })
    }

    fn event_workspace_minimum(&self) -> usize {
        self.layouts
            .event_payloads
            .iter()
            .map(|layout| {
                let minimum = layout.plan.minimum_sizes().1;
                if layout.plan.dynamic_parameters() == 0 {
                    minimum
                } else {
                    layout
                        .plan
                        .workspace_capacity_for_wire_capacity(layout.plan.wire_capacity(
                            onda_processor_abi::payload::DEFAULT_DYNAMIC_WIRE_CAPACITY_BYTES,
                        ))
                        .expect("validated payload schema")
                }
            })
            .max()
            .unwrap_or(0)
    }

    pub fn allocate_state_with_allocator(
        &self,
        allocator: Option<RuntimeAllocator>,
    ) -> Result<UninitializedRuntimeState, Diagnostic> {
        let words = self.layouts.state.size.saturating_add(7) / 8;
        let mut state_words = UninitRuntimeBuffer::<u64>::try_new_aligned_in(
            words,
            self.layouts.state.alignment,
            allocator,
        )?;
        if !self.layouts.state.size.is_multiple_of(8) {
            // The generated initializer clears exactly the declared state bytes.
            // Initialize the final word first so its trailing allocation padding
            // is valid before the buffer is exposed as u64 storage.
            unsafe { state_words.as_mut_ptr().add(words - 1).write(0) };
        }
        Ok(UninitializedRuntimeState {
            state_words: Some(state_words),
            state_size_bytes: self.layouts.state.size,
            event_workspace: crate::RuntimeBuffer::try_from_elem_in(
                self.event_workspace_minimum().div_ceil(8),
                0,
                allocator,
            )?,
        })
    }

    /// Initializes pending state with borrowed host buffers and output storage.
    ///
    /// # Safety
    ///
    /// Buffer and output pointees must satisfy the lifetime, extent, alignment,
    /// exclusivity, and aliasing contract of
    /// [`crate::JitProgram::initialize_allocated_state`].
    pub unsafe fn initialize_allocated_state(
        &self,
        params: &[u8],
        state: &mut UninitializedRuntimeState,
        buffers: BufferDescriptorTables<'_>,
        mut output: Option<&mut onda_processor_abi::ExecutionOutput>,
    ) -> Result<crate::StateInitialization, RuntimeError> {
        reset_execution_output(output.as_deref_mut());
        if params.len() != self.layouts.params.size {
            return Err(RuntimeError::InvalidStorage);
        }
        if state.state_size_bytes != self.layouts.state.size {
            return Err(RuntimeError::InvalidStorage);
        }
        validate_buffer_abi(&self.mir, buffers)?;
        let state_words = state
            .state_words
            .as_mut()
            .ok_or(RuntimeError::InvalidStorage)?;
        self.validate_state_alignment(state_words.as_mut_ptr().cast())?;
        let status = unsafe {
            (self.compiled.init)(
                abi_const_ptr(params),
                state_words.as_mut_ptr().cast::<u8>(),
                crate::InitMode::Full as u32,
                abi_const_ptr(buffers.pointers),
                abi_const_ptr(buffers.frames),
                abi_const_ptr(buffers.channels),
                abi_const_ptr(buffers.sample_rates),
                output.map_or(std::ptr::null_mut(), |output| output as *mut _),
            )
        };
        if status != crate::PROCESSOR_EXECUTION_OK {
            return Ok(crate::StateInitialization::Failed(status));
        }
        // SAFETY: full initialization clears all declared state bytes, and the
        // only possible trailing bytes were initialized above.
        let state_words = unsafe {
            state
                .state_words
                .take()
                .expect("validated pending state storage")
                .assume_init()
        };
        Ok(crate::StateInitialization::Initialized(RuntimeState {
            state_words,
            event_workspace: std::mem::take(&mut state.event_workspace),
            state_size_bytes: self.layouts.state.size,
        }))
    }

    /// Reruns initialization in existing state storage.
    ///
    /// # Safety
    ///
    /// Host buffers and output storage must satisfy
    /// [`Self::initialize_allocated_state`]'s safety requirements.
    pub unsafe fn initialize_state_in_place_checked(
        &self,
        params: &[u8],
        state: &mut RuntimeState,
        mode: crate::InitMode,
        buffers: BufferDescriptorTables<'_>,
        mut output: Option<&mut onda_processor_abi::ExecutionOutput>,
    ) -> Result<u32, RuntimeError> {
        reset_execution_output(output.as_deref_mut());
        if params.len() != self.layouts.params.size {
            return Err(RuntimeError::InvalidStorage);
        }
        if state.state_size_bytes != self.layouts.state.size {
            return Err(RuntimeError::InvalidStorage);
        }
        validate_buffer_abi(&self.mir, buffers)?;
        self.validate_state_alignment(state.state_words.as_ptr().cast())?;
        Ok(unsafe {
            self.initialize_state_in_place_unchecked(params, state, mode, buffers, output)
        })
    }

    /// Reruns initialization without validation or diagnostic construction.
    ///
    /// # Safety
    ///
    /// State and parameter storage must match this program, and host buffers
    /// and output must satisfy [`Self::initialize_state_in_place_checked`]'s contract.
    pub unsafe fn initialize_state_in_place_unchecked(
        &self,
        params: &[u8],
        state: &mut RuntimeState,
        mode: crate::InitMode,
        buffers: BufferDescriptorTables<'_>,
        output: Option<&mut onda_processor_abi::ExecutionOutput>,
    ) -> u32 {
        unsafe {
            (self.compiled.init)(
                abi_const_ptr(params),
                abi_mut_ptr(state.state_words.as_mut_slice()).cast::<u8>(),
                mode as u32,
                abi_const_ptr(buffers.pointers),
                abi_const_ptr(buffers.frames),
                abi_const_ptr(buffers.channels),
                abi_const_ptr(buffers.sample_rates),
                output.map_or(std::ptr::null_mut(), |output| output as *mut _),
            )
        }
    }

    /// Resets supplied output and validates the process ABI shape before entering generated code.
    ///
    /// # Safety
    ///
    /// Every channel pointer in the input and output tables, and every
    /// non-null pointer in the external-buffer table, must remain valid for
    /// the complete region described by the MIR interface and buffer metadata.
    /// The four external-buffer descriptor tables must remain immutable and
    /// must not overlap state, parameter, audio, or external-buffer sample
    /// storage for the duration of the call.
    /// This method validates channel presence and alignment, but Rust slices
    /// cannot validate the extents, lifetimes, or aliasing of their pointees.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn process_checked(
        &self,
        state: &mut RuntimeState,
        params: &[u8],
        start_frame: usize,
        frames: usize,
        flags: u32,
        in_ptrs: &[*const u8],
        out_ptrs: &[*mut u8],
        buffer_ptrs: &[*mut u8],
        buffer_frames: &[i32],
        buffer_channels: &[i32],
        buffer_sample_rates: &[f32],
        mut output: Option<&mut onda_processor_abi::ExecutionOutput>,
    ) -> Result<u32, RuntimeError> {
        reset_execution_output(output.as_deref_mut());
        let block_size = self.mir.config.block_size as usize;
        if start_frame > block_size || frames > block_size.saturating_sub(start_frame) {
            return Err(RuntimeError::InvalidSegment {
                start: start_frame,
                frames,
                block_size,
            });
        }
        if flags & !(onda_mir::PROCESSOR_FULL_BLOCK as u32) != 0 {
            return Err(RuntimeError::InvalidFlags { flags });
        }
        validate_audio_abi(&self.mir, in_ptrs, out_ptrs)?;
        self.validate_runtime_regions(state, params)?;
        validate_buffer_abi(
            &self.mir,
            BufferDescriptorTables::new(
                buffer_ptrs,
                buffer_frames,
                buffer_channels,
                buffer_sample_rates,
            ),
        )?;
        let start_frame = u32::try_from(start_frame).map_err(|_| RuntimeError::InvalidStorage)?;
        let frames = u32::try_from(frames).map_err(|_| RuntimeError::InvalidStorage)?;
        let status = unsafe {
            (self.compiled.process)(
                abi_mut_ptr(state.state_words.as_mut_slice()).cast::<u8>(),
                abi_const_ptr(params),
                abi_const_ptr(in_ptrs),
                abi_const_ptr(out_ptrs),
                start_frame,
                frames,
                flags,
                abi_const_ptr(buffer_ptrs),
                abi_const_ptr(buffer_frames),
                abi_const_ptr(buffer_channels),
                abi_const_ptr(buffer_sample_rates),
                output.map_or(std::ptr::null_mut(), |output| output as *mut _),
            )
        };
        Ok(status)
    }

    /// Executes the public process entry without validating any host regions.
    ///
    /// # Safety
    ///
    /// All slices, state/parameter storage, segment values, flags, and buffer
    /// metadata must satisfy the same invariants enforced by [`Self::process_checked`].
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn process_unchecked(
        &self,
        state: &mut RuntimeState,
        params: &[u8],
        start_frame: u32,
        frames: u32,
        flags: u32,
        in_ptrs: &[*const u8],
        out_ptrs: &[*mut u8],
        buffer_ptrs: &[*mut u8],
        buffer_frames: &[i32],
        buffer_channels: &[i32],
        buffer_sample_rates: &[f32],
        output: Option<&mut onda_processor_abi::ExecutionOutput>,
    ) -> u32 {
        unsafe {
            (self.compiled.process)(
                abi_mut_ptr(state.state_words.as_mut_slice()).cast::<u8>(),
                abi_const_ptr(params),
                abi_const_ptr(in_ptrs),
                abi_const_ptr(out_ptrs),
                start_frame,
                frames,
                flags,
                abi_const_ptr(buffer_ptrs),
                abi_const_ptr(buffer_frames),
                abi_const_ptr(buffer_channels),
                abi_const_ptr(buffer_sample_rates),
                output.map_or(std::ptr::null_mut(), |output| output as *mut _),
            )
        }
    }

    /// Validates hosted memory regions before entering generated code. The
    /// generated entry performs payload preflight and preparation together.
    ///
    /// # Safety
    ///
    /// Every non-null external-buffer pointer must remain valid for the region
    /// described by its frame/channel metadata for the duration of the call.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn trigger_event_by_index_checked(
        &self,
        state: &mut RuntimeState,
        params: &[u8],
        event_index: usize,
        payload: &[u8],
        buffer_ptrs: &[*mut u8],
        buffer_frames: &[i32],
        buffer_channels: &[i32],
        buffer_sample_rates: &[f32],
        output: Option<&mut onda_processor_abi::ExecutionOutput>,
    ) -> Result<u32, RuntimeError> {
        let Some(event) = self.compiled.events.get(event_index).copied() else {
            reset_execution_output(output);
            return Ok(crate::PROCESSOR_EXECUTION_OK);
        };
        let validation = self.validate_runtime_regions(state, params).and_then(|()| {
            validate_buffer_abi(
                &self.mir,
                BufferDescriptorTables::new(
                    buffer_ptrs,
                    buffer_frames,
                    buffer_channels,
                    buffer_sample_rates,
                ),
            )
        });
        if let Err(error) = validation {
            reset_execution_output(output);
            return Err(error);
        }
        let status = unsafe {
            event(
                &onda_processor_abi::EventInput {
                    payload: abi_const_ptr(payload),
                    payload_bytes: u32::try_from(payload.len()).unwrap_or(u32::MAX),
                    workspace: abi_mut_ptr(state.event_workspace.as_mut_slice()).cast(),
                    workspace_capacity_bytes: state.event_workspace_capacity() as u32,
                },
                abi_const_ptr(params),
                abi_mut_ptr(state.state_words.as_mut_slice()).cast::<u8>(),
                abi_const_ptr(buffer_ptrs),
                abi_const_ptr(buffer_frames),
                abi_const_ptr(buffer_channels),
                abi_const_ptr(buffer_sample_rates),
                output.map_or(std::ptr::null_mut(), |output| output as *mut _),
            )
        };
        Ok(status)
    }

    /// Executes an event entry without hosted payload or runtime-region validation.
    /// The generated entry still performs mandatory payload preflight.
    ///
    /// # Safety
    ///
    /// Every host region must match the event and buffer ABI. Malformed payload
    /// bytes are safely rejected by the generated entry.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn trigger_event_by_index_unchecked(
        &self,
        state: &mut RuntimeState,
        params: &[u8],
        event_index: usize,
        payload: &[u8],
        buffer_ptrs: &[*mut u8],
        buffer_frames: &[i32],
        buffer_channels: &[i32],
        buffer_sample_rates: &[f32],
        output: Option<&mut onda_processor_abi::ExecutionOutput>,
    ) -> u32 {
        let Some(event) = self.compiled.events.get(event_index).copied() else {
            reset_execution_output(output);
            return crate::PROCESSOR_EXECUTION_OK;
        };
        unsafe {
            event(
                &onda_processor_abi::EventInput {
                    payload: abi_const_ptr(payload),
                    payload_bytes: u32::try_from(payload.len()).unwrap_or(u32::MAX),
                    workspace: abi_mut_ptr(state.event_workspace.as_mut_slice()).cast(),
                    workspace_capacity_bytes: state.event_workspace_capacity() as u32,
                },
                abi_const_ptr(params),
                abi_mut_ptr(state.state_words.as_mut_slice()).cast::<u8>(),
                abi_const_ptr(buffer_ptrs),
                abi_const_ptr(buffer_frames),
                abi_const_ptr(buffer_channels),
                abi_const_ptr(buffer_sample_rates),
                output.map_or(std::ptr::null_mut(), |output| output as *mut _),
            )
        }
    }

    /// Validates hosted regions and native tensor views, then synchronously
    /// executes the event while borrowing the tensor storage directly.
    ///
    /// # Safety
    ///
    /// Every nonempty tensor view and external-buffer pointer must describe a
    /// live readable region for the duration of the call. Tensor storage must
    /// not be mutated concurrently or overlap memory written by the event.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn trigger_event_views_by_index_checked(
        &self,
        state: &mut RuntimeState,
        params: &[u8],
        event_index: usize,
        views: &[onda_processor_abi::EventTensorView],
        buffer_ptrs: &[*mut u8],
        buffer_frames: &[i32],
        buffer_channels: &[i32],
        buffer_sample_rates: &[f32],
        mut output: Option<&mut onda_processor_abi::ExecutionOutput>,
    ) -> Result<u32, RuntimeError> {
        let Some(event) = self.compiled.event_views.get(event_index).copied() else {
            reset_execution_output(output);
            return Ok(onda_processor_abi::PROCESSOR_EXECUTION_OK);
        };
        let validation = self.validate_runtime_regions(state, params).and_then(|()| {
            validate_buffer_abi(
                &self.mir,
                BufferDescriptorTables::new(
                    buffer_ptrs,
                    buffer_frames,
                    buffer_channels,
                    buffer_sample_rates,
                ),
            )
        });
        if let Err(error) = validation {
            reset_execution_output(output);
            return Err(error);
        }
        let plan = &self.layouts.event_payloads[event_index].plan;
        if unsafe { plan.validate_tensor_views(views) }.is_err() {
            reset_execution_output(output.as_deref_mut());
            return Ok(onda_processor_abi::PROCESSOR_EXECUTION_INPUT_REJECTED);
        }
        Ok(unsafe {
            invoke_event_views(
                event,
                state,
                params,
                views.as_ptr(),
                buffer_ptrs,
                buffer_frames,
                buffer_channels,
                buffer_sample_rates,
                output,
            )
        })
    }

    /// Validates canonical native tensor views for one event. Unknown event
    /// indices are neutral.
    ///
    /// # Safety
    ///
    /// Every nonempty view must describe live readable storage that is not
    /// mutated concurrently for the duration of validation.
    pub unsafe fn validate_event_tensor_views(
        &self,
        event_index: usize,
        views: &[onda_processor_abi::EventTensorView],
    ) -> bool {
        self.layouts
            .event_payloads
            .get(event_index)
            .is_none_or(|layout| unsafe { layout.plan.validate_tensor_views(views).is_ok() })
    }

    /// Enters generated event code without validating hosted regions, buffer
    /// descriptors, tensor count, tensor shape, alignment, or logical values.
    ///
    /// # Safety
    ///
    /// State, parameters, external buffers, and the schema-derived number of
    /// tensor views must satisfy the complete ABI contract. Every view must
    /// describe contiguous, naturally aligned native storage containing the
    /// exact element count and canonical values required by its schema leaf.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn trigger_event_views_by_index_unchecked(
        &self,
        state: &mut RuntimeState,
        params: &[u8],
        event_index: usize,
        views: *const onda_processor_abi::EventTensorView,
        buffer_ptrs: &[*mut u8],
        buffer_frames: &[i32],
        buffer_channels: &[i32],
        buffer_sample_rates: &[f32],
        mut output: Option<&mut onda_processor_abi::ExecutionOutput>,
    ) -> u32 {
        let Some(event) = self.compiled.event_views.get(event_index).copied() else {
            reset_execution_output(output.as_deref_mut());
            return onda_processor_abi::PROCESSOR_EXECUTION_OK;
        };
        unsafe {
            invoke_event_views(
                event,
                state,
                params,
                views,
                buffer_ptrs,
                buffer_frames,
                buffer_channels,
                buffer_sample_rates,
                output,
            )
        }
    }

    fn validate_runtime_regions(
        &self,
        state: &RuntimeState,
        params: &[u8],
    ) -> Result<(), RuntimeError> {
        if state.state_size_bytes != self.layouts.state.size
            || state.state_words.len() < self.layouts.state.size.saturating_add(7) / 8
        {
            return Err(RuntimeError::InvalidStorage);
        }
        if params.len() != self.layouts.params.size {
            return Err(RuntimeError::InvalidStorage);
        }
        self.validate_state_alignment(state.state_words.as_ptr().cast())?;
        Ok(())
    }

    fn validate_state_alignment(&self, pointer: *const u8) -> Result<(), RuntimeError> {
        if !(pointer as usize).is_multiple_of(self.layouts.state.alignment) {
            return Err(RuntimeError::InvalidStorage);
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn invoke_event_views(
    event: NativeEventViewsFn,
    state: &mut RuntimeState,
    params: &[u8],
    views: *const onda_processor_abi::EventTensorView,
    buffer_ptrs: &[*mut u8],
    buffer_frames: &[i32],
    buffer_channels: &[i32],
    buffer_sample_rates: &[f32],
    output: Option<&mut onda_processor_abi::ExecutionOutput>,
) -> u32 {
    unsafe {
        event(
            views,
            abi_const_ptr(params),
            abi_mut_ptr(state.state_words.as_mut_slice()).cast::<u8>(),
            abi_const_ptr(buffer_ptrs),
            abi_const_ptr(buffer_frames),
            abi_const_ptr(buffer_channels),
            abi_const_ptr(buffer_sample_rates),
            output.map_or(std::ptr::null_mut(), |output| output as *mut _),
        )
    }
}

fn append_constant_bytes(
    program: &Program,
    value: &onda_mir::ConstantValue,
    ty: onda_mir::TypeId,
    out: &mut Vec<u8>,
) {
    match (&program.types[ty.index()], value) {
        (Type::Scalar(_), onda_mir::ConstantValue::Scalar(value)) => match value {
            onda_mir::ScalarValue::F32(value) => out.extend_from_slice(&value.to_ne_bytes()),
            onda_mir::ScalarValue::F64(value) => out.extend_from_slice(&value.to_ne_bytes()),
            onda_mir::ScalarValue::I32(value) => out.extend_from_slice(&value.to_ne_bytes()),
            onda_mir::ScalarValue::I64(value) => out.extend_from_slice(&value.to_ne_bytes()),
            onda_mir::ScalarValue::Bool(value) => out.push(u8::from(*value)),
        },
        (Type::Array { element, .. }, onda_mir::ConstantValue::Aggregate(values)) => {
            for value in values {
                append_constant_bytes(program, value, *element, out);
            }
        }
        _ => unreachable!("validated MIR constant matches its declared type"),
    }
}
