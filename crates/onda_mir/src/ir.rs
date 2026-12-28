use crate::{
    AccessMode, BufferChannels, BufferId, BufferMapId, ConstDataId, ConstantValue, ControlOutputId,
    DelegateId, EventId, EventParamId, FieldId, FunctionId, InputId, IntegerRangeInvariant,
    LocalId, LogSiteId, OutputId, ParamControl, ParamId, ParameterId, ScalarType, ScalarValue,
    SourceFileId, StateId, Type, TypeId, ValueRange, MIR_SCHEMA_VERSION,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Default, Serialize, Deserialize)]
pub struct SourceSpan {
    pub file: Option<SourceFileId>,
    pub line: u32,
    pub column: u32,
    pub end_line: u32,
    pub end_column: u32,
}

impl SourceSpan {
    pub const UNKNOWN: Self = Self {
        file: None,
        line: 0,
        column: 0,
        end_line: 0,
        end_column: 0,
    };

    pub const fn is_unknown(self) -> bool {
        self.line == 0
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourceFile {
    pub path: String,
}

/// Static metadata for one concrete, specialized authored `print` statement.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct LogSite {
    pub label: Option<String>,
    pub source: SourceSpan,
    pub lexical_owner: String,
    pub declaration: Option<String>,
    pub argument_types: Vec<ScalarType>,
    pub payload_size: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CompileConfig {
    pub sample_rate: f32,
    pub block_size: u32,
}

/// Largest block representable by MIR's signed-i32 indexing and processor ABI.
pub const MAX_BLOCK_SIZE: u32 = i32::MAX as u32;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CompileConfigError {
    InvalidSampleRate,
    InvalidBlockSize,
}

impl fmt::Display for CompileConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSampleRate => {
                formatter.write_str("sample rate must be finite and greater than zero")
            }
            Self::InvalidBlockSize => write!(
                formatter,
                "block size must be between 1 and {MAX_BLOCK_SIZE} frames"
            ),
        }
    }
}

impl std::error::Error for CompileConfigError {}

impl CompileConfig {
    /// Creates the canonical compile configuration accepted by all MIR producers
    /// and consumers.
    pub fn new(sample_rate: f32, block_size: u32) -> Result<Self, CompileConfigError> {
        let config = Self {
            sample_rate,
            block_size,
        };
        config.validate()?;
        Ok(config)
    }

    /// Creates a configuration from a host-sized block count without allowing
    /// target-width or signed-index truncation.
    pub fn from_usize(sample_rate: f32, block_size: usize) -> Result<Self, CompileConfigError> {
        let block_size =
            u32::try_from(block_size).map_err(|_| CompileConfigError::InvalidBlockSize)?;
        Self::new(sample_rate, block_size)
    }

    pub fn validate(self) -> Result<(), CompileConfigError> {
        if !self.sample_rate.is_finite() || self.sample_rate <= 0.0 {
            return Err(CompileConfigError::InvalidSampleRate);
        }
        if self.block_size == 0 || self.block_size > MAX_BLOCK_SIZE {
            return Err(CompileConfigError::InvalidBlockSize);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Program {
    pub schema_version: u32,
    pub config: CompileConfig,
    pub source_files: Vec<SourceFile>,
    pub log_sites: Vec<LogSite>,
    pub types: Vec<Type>,
    pub structs: Vec<StructType>,
    pub interface: Interface,
    pub state: Vec<StateSlot>,
    pub const_data: Vec<ConstData>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buffer_maps: Vec<BufferMap>,
    pub functions: Vec<Function>,
    pub entry_points: EntryPoints,
}

impl Program {
    /// Resolves a storage path without assuming canonical type IDs. Shared by
    /// validation and analyses that need the final projected value's type.
    pub(crate) fn place_type(&self, function: &Function, place: &Place) -> Option<TypeId> {
        let mut ty = match place.base {
            PlaceBase::Local(local) => function.locals.get(local.index())?.ty,
            PlaceBase::Parameter(parameter) => function.params.get(parameter.index())?.ty,
            PlaceBase::State(state) => self.state.get(state.index())?.ty,
            PlaceBase::Param(param) => self.interface.params.get(param.index())?.ty,
            PlaceBase::EventParam(param) => {
                let FunctionKind::Event(event) = function.kind else {
                    return None;
                };
                self.interface
                    .events
                    .get(event.index())?
                    .params
                    .get(param.index())?
                    .ty
            }
        };
        for projection in &place.projections {
            ty = match (self.types.get(ty.index())?, projection) {
                (Type::Struct(structure), Projection::Field(field)) => {
                    self.structs
                        .get(structure.index())?
                        .fields
                        .get(field.index())?
                        .ty
                }
                (Type::Array { element, .. }, Projection::Index { .. }) => *element,
                _ => return None,
            };
        }
        Some(ty)
    }

    pub fn new(config: CompileConfig, init: FunctionId, process: FunctionId) -> Self {
        Self {
            schema_version: MIR_SCHEMA_VERSION,
            config,
            source_files: Vec::new(),
            log_sites: Vec::new(),
            types: Vec::new(),
            structs: Vec::new(),
            interface: Interface::default(),
            state: Vec::new(),
            const_data: Vec::new(),
            buffer_maps: Vec::new(),
            functions: Vec::new(),
            entry_points: EntryPoints { init, process },
        }
    }

    /// Returns whether two IDs denote the same logical MIR type.
    ///
    /// Type tables may contain duplicate entries after deserialization, so
    /// consumers must not require canonical ID identity for equivalent types.
    pub fn types_equivalent(&self, lhs: TypeId, rhs: TypeId) -> bool {
        self.types_equivalent_inner(lhs, rhs, &mut HashSet::new())
    }

    fn types_equivalent_inner(
        &self,
        lhs: TypeId,
        rhs: TypeId,
        visiting: &mut HashSet<(TypeId, TypeId)>,
    ) -> bool {
        if lhs == rhs {
            return true;
        }
        let Some((lhs_ty, rhs_ty)) = self.types.get(lhs.index()).zip(self.types.get(rhs.index()))
        else {
            return false;
        };
        if !visiting.insert((lhs, rhs)) {
            // Recursive fixed aggregates are invalid MIR, but treating an
            // active pair coinductively keeps diagnostics finite.
            return true;
        }
        let equivalent = match (lhs_ty, rhs_ty) {
            (Type::Scalar(lhs), Type::Scalar(rhs)) => lhs == rhs,
            (Type::Tuple(lhs), Type::Tuple(rhs)) => {
                lhs.len() == rhs.len()
                    && lhs
                        .iter()
                        .zip(rhs)
                        .all(|(lhs, rhs)| self.types_equivalent_inner(*lhs, *rhs, visiting))
            }
            (
                Type::Array {
                    element: lhs_element,
                    len: lhs_len,
                },
                Type::Array {
                    element: rhs_element,
                    len: rhs_len,
                },
            ) => {
                lhs_len == rhs_len
                    && self.types_equivalent_inner(*lhs_element, *rhs_element, visiting)
            }
            // Struct definitions are nominal even when their fields happen to
            // have the same shape.
            (Type::Struct(lhs), Type::Struct(rhs)) => lhs == rhs,
            (
                Type::Slice {
                    element: lhs_element,
                    access: lhs_access,
                },
                Type::Slice {
                    element: rhs_element,
                    access: rhs_access,
                },
            ) => lhs_element == rhs_element && lhs_access == rhs_access,
            (
                Type::Buffer {
                    element: lhs_element,
                    channels: lhs_channels,
                    access: lhs_access,
                },
                Type::Buffer {
                    element: rhs_element,
                    channels: rhs_channels,
                    access: rhs_access,
                },
            ) => {
                lhs_element == rhs_element
                    && lhs_channels == rhs_channels
                    && lhs_access == rhs_access
            }
            (
                Type::BufferSpan {
                    element: lhs_element,
                    channels: lhs_channels,
                    access: lhs_access,
                    len: lhs_len,
                },
                Type::BufferSpan {
                    element: rhs_element,
                    channels: rhs_channels,
                    access: rhs_access,
                    len: rhs_len,
                },
            )
            | (
                Type::BufferMap {
                    element: lhs_element,
                    channels: lhs_channels,
                    access: lhs_access,
                    len: lhs_len,
                },
                Type::BufferMap {
                    element: rhs_element,
                    channels: rhs_channels,
                    access: rhs_access,
                    len: rhs_len,
                },
            ) => {
                lhs_element == rhs_element
                    && lhs_channels == rhs_channels
                    && lhs_access == rhs_access
                    && lhs_len == rhs_len
            }
            _ => false,
        };
        visiting.remove(&(lhs, rhs));
        equivalent
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StructType {
    pub name: String,
    pub fields: Vec<StructField>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StructField {
    pub name: String,
    pub ty: TypeId,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Interface {
    #[serde(default)]
    pub latency_samples: u32,
    pub inputs: Vec<Input>,
    pub outputs: Vec<Output>,
    pub control_outputs: Vec<ControlOutput>,
    pub params: Vec<Param>,
    pub buffers: Vec<Buffer>,
    /// Source-level fixed buffer arrays. Elements occupy a contiguous range in
    /// `buffers`, so selecting one is a single clamped descriptor lookup.
    #[serde(default)]
    pub buffer_arrays: Vec<BufferArray>,
    pub events: Vec<Event>,
    pub delegates: Vec<Delegate>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Input {
    pub name: String,
    pub ty: TypeId,
    pub default: Option<ConstantValue>,
    pub range: Option<ValueRange>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Output {
    pub name: String,
    pub ty: TypeId,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlOutput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enumeration: Option<onda_processor_abi::EnumMetadata>,
    pub name: String,
    pub ty: TypeId,
    /// Dedicated state slot containing the host-visible control value.
    ///
    /// The referenced slot must have [`StatePersistence::ControlMirror`].
    /// Names are diagnostic only; this ID is the storage identity.
    pub mirror: StateId,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Param {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enumeration: Option<onda_processor_abi::EnumMetadata>,
    pub name: String,
    pub ty: TypeId,
    pub default: ConstantValue,
    pub range: Option<ValueRange>,
    pub control: ParamControl,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Buffer {
    pub name: String,
    pub element: ScalarType,
    pub channels: BufferChannels,
    pub access: AccessMode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BufferArray {
    pub name: String,
    pub first: BufferId,
    pub len: u32,
}

/// Immutable symbolic selections into the current host binding tables.
/// Repeated entries and non-contiguous resources are allowed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BufferMap {
    pub buffers: Vec<BufferId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum BufferRef {
    Direct(BufferId),
    ArrayElement {
        first: BufferId,
        len: u32,
        selector: Value,
        bounds: BoundsMode,
    },
}

/// A buffer descriptor received through a function parameter.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum BufferParamRef {
    Direct(ParameterId),
    Local(LocalId),
    ArrayElement {
        span: ParameterId,
        selector: Value,
        bounds: BoundsMode,
    },
    LocalElement {
        collection: LocalId,
        selector: Value,
        bounds: BoundsMode,
    },
}

impl BufferParamRef {
    pub fn ty(self, function: &Function) -> Option<TypeId> {
        match self {
            Self::Direct(parameter)
            | Self::ArrayElement {
                span: parameter, ..
            } => function
                .params
                .get(parameter.index())
                .map(|parameter| parameter.ty),
            Self::Local(local)
            | Self::LocalElement {
                collection: local, ..
            } => function.locals.get(local.index()).map(|local| local.ty),
        }
    }

    pub const fn local(self) -> Option<LocalId> {
        match self {
            Self::Local(local)
            | Self::LocalElement {
                collection: local, ..
            } => Some(local),
            _ => None,
        }
    }

    pub const fn selection(self) -> Option<(Value, BoundsMode)> {
        match self {
            Self::ArrayElement {
                selector, bounds, ..
            }
            | Self::LocalElement {
                selector, bounds, ..
            } => Some((selector, bounds)),
            _ => None,
        }
    }
    pub const fn parameter(self) -> Option<ParameterId> {
        match self {
            Self::Direct(parameter)
            | Self::ArrayElement {
                span: parameter, ..
            } => Some(parameter),
            Self::Local(_) | Self::LocalElement { .. } => None,
        }
    }

    pub fn possible_indices(self) -> impl Iterator<Item = usize> {
        self.parameter().into_iter().map(ParameterId::index)
    }
}

/// A fixed buffer collection passed to a function as a constant-size table
/// view. `start` is measured in descriptors, not bytes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum BufferSpanRef {
    Interface {
        first: BufferId,
        len: u32,
    },
    MappedInterface {
        map: BufferMapId,
        start: u32,
        len: u32,
    },
    Parameter {
        span: ParameterId,
        start: u32,
        len: u32,
    },
    Local {
        collection: LocalId,
        start: Value,
        len: u32,
        bounds: BoundsMode,
    },
}

impl BufferRef {
    pub const fn first(self) -> BufferId {
        match self {
            Self::Direct(buffer) | Self::ArrayElement { first: buffer, .. } => buffer,
        }
    }

    pub fn possible_indices(self) -> impl Iterator<Item = usize> {
        let first = self.first().index();
        let len = match self {
            Self::Direct(_) => 1,
            Self::ArrayElement { len, .. } => len as usize,
        };
        first..first.saturating_add(len)
    }

    pub const fn index(self) -> usize {
        self.first().index()
    }

    pub const fn raw(self) -> u32 {
        self.first().raw()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub schema: onda_processor_abi::payload::PayloadSchema,
    pub name: String,
    pub params: Vec<EventParam>,
    pub handler: FunctionId,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventParam {
    pub name: String,
    pub ty: TypeId,
    pub default: Option<ConstantValue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Delegate {
    pub schema: onda_processor_abi::payload::PayloadSchema,
    pub name: String,
    pub params: Vec<DelegateParam>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DelegateParam {
    pub name: String,
    pub ty: TypeId,
}

/// Per-instance storage. Full initialization clears the physical state image
/// before the MIR `init` entry runs. The init body still describes every
/// authored initializer so preserve-pinned initialization can restore
/// resettable state without allocating a second image. Pinned declarations
/// fully overwrite their own slots on the full-init path, allowing backends
/// to exclude those bytes from the physical pre-clear.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateSlot {
    pub name: String,
    pub ty: TypeId,
    pub persistence: StatePersistence,
    /// Whether this state originates from a declaration in user source.
    pub authored: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integer_range: Option<IntegerRangeInvariant>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatePersistence {
    Snapshot,
    InstanceScratch,
    ControlMirror,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConstData {
    pub name: String,
    pub element: ScalarType,
    /// Element count and logical byte size must both fit the signed i32 MIR
    /// addressing boundary.
    pub values: Vec<ScalarValue>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub struct EntryPoints {
    pub init: FunctionId,
    pub process: FunctionId,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Function {
    pub name: String,
    pub kind: FunctionKind,
    pub attributes: FunctionAttributes,
    pub params: Vec<FunctionParam>,
    pub results: Vec<TypeId>,
    pub locals: Vec<Local>,
    pub body: Block,
    pub source: SourceSpan,
}

/// Maximum local-storage descriptors declared by one function.
pub const MAX_FUNCTION_LOCAL_COUNT: usize = 32 * 1024;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum FunctionKind {
    Init,
    Process,
    Event(EventId),
    User,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub struct FunctionAttributes {
    pub origin: FunctionOrigin,
    pub inline: InlineHint,
    /// The function executes with access to the program runtime context.
    /// Publication is valid only from such user functions.
    pub runtime_context: bool,
}

impl Default for FunctionAttributes {
    fn default() -> Self {
        Self {
            origin: FunctionOrigin::Source,
            inline: InlineHint::Auto,
            runtime_context: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FunctionOrigin {
    Source,
    CompilerGenerated,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InlineHint {
    Auto,
    Always,
    /// Selects LLVM's `alwaysinline` attribute and Binaryen's ordinary inlining heuristics.
    Prefer,
    Never,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionParam {
    pub name: String,
    pub ty: TypeId,
    pub mode: PassingMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integer_range: Option<IntegerRangeInvariant>,
}

/// Builds the canonical segmented-process entry signature.
pub fn process_function_params(i32_ty: TypeId) -> Vec<FunctionParam> {
    crate::PROCESS_PARAM_NAMES
        .into_iter()
        .map(|name| FunctionParam {
            name: name.to_owned(),
            ty: i32_ty,
            mode: PassingMode::Value,
            integer_range: None,
        })
        .collect()
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PassingMode {
    Value,
    ReadOnlyReference,
    ReadWriteReference,
    /// Caller-owned fixed result storage, completely initialized on normal
    /// return. This contract requires trusted producer validation and does not
    /// imply exclusivity. The caller need not initialize its prior contents.
    ResultReference,
}

impl PassingMode {
    pub const fn is_writable_reference(self) -> bool {
        matches!(self, Self::ReadWriteReference | Self::ResultReference)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Local {
    pub name: Option<String>,
    pub ty: TypeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integer_range: Option<IntegerRangeInvariant>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Block {
    pub statements: Vec<Statement>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Statement {
    pub kind: StatementKind,
    pub source: SourceSpan,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum StatementKind {
    Assign {
        destination: Place,
        value: Rvalue,
    },
    Call {
        results: Vec<LocalId>,
        function: FunctionId,
        args: Vec<CallArgument>,
    },
    /// Copies one complete top-level delegate payload to the optional
    /// call-scoped delegate batch.
    PublishDelegate {
        delegate: DelegateId,
        args: Vec<CallArgument>,
    },
    /// Copies one complete scalar payload to the optional call-scoped print batch.
    PublishLog {
        site: LogSiteId,
        arguments: Vec<Value>,
    },
    OutputStore {
        output: OutputId,
        element: Option<Value>,
        bounds: BoundsMode,
        frame: Value,
        value: Value,
    },
    ControlOutputStore {
        output: ControlOutputId,
        element: Option<Value>,
        bounds: BoundsMode,
        value: Value,
    },
    BufferStore {
        buffer: BufferRef,
        channel: Option<Value>,
        index: Value,
        value: Value,
        bounds: BoundsMode,
    },
    BufferParamStore {
        parameter: BufferParamRef,
        channel: Option<Value>,
        index: Value,
        value: Value,
        bounds: BoundsMode,
    },
    SliceStore {
        slice: Value,
        index: Value,
        value: Value,
        bounds: BoundsMode,
    },
    SliceFill {
        destination: Value,
        value: Value,
    },
    /// Copies independent leaves, each with `min(destination.len, source.len)`
    /// elements. All overlap checks precede the first write in the group.
    /// Pairs execute in listed order, each with memmove semantics. A producer
    /// requiring a snapshot across pairs must prove separate leaf storage or
    /// capture cross-pair aliases before this operation.
    ///
    /// Equal-stride/contiguous overlap is memmove-safe. If unequal-stride views
    /// overlap, execution deterministically fails; MIR does not imply hidden
    /// realtime scratch allocation.
    SliceCopy {
        copies: Vec<SliceCopy>,
        preflight: SliceCopyPreflight,
    },
    If {
        condition: Value,
        then_block: Block,
        else_block: Block,
        /// Marks a compiler-emitted settled-state versioning diamond whose
        /// `then_block` is the likely settled fast path and whose `else_block`
        /// is the unsettled fallback loop. Pure optimization hint; carries no
        /// safety proof obligation.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        settled_fallback: bool,
    },
    Loop {
        body: Block,
    },
    Break,
    Continue,
    Return {
        values: Vec<Value>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Rvalue {
    /// Materializes one ephemeral buffer or collection descriptor. The logical
    /// type validates its source contract; no sample storage is copied.
    MakeBuffer {
        source: CallArgument,
        ty: TypeId,
    },
    Use(Value),
    Load(Place),
    /// Whether the init entry should initialize pinned state as well as
    /// ordinary resettable state. This entry-ABI value is only valid in the
    /// program init function.
    InitAll,
    Unary {
        op: UnaryOp,
        operand: Value,
    },
    Binary {
        op: BinaryOp,
        lhs: Value,
        rhs: Value,
    },
    Compare {
        op: CompareOp,
        lhs: Value,
        rhs: Value,
    },
    /// Explicit numeric conversion. Float-to-integer conversion saturates to
    /// the destination range and maps NaN to zero unless `exact_int` carries a
    /// trusted producer proof that the input is non-NaN and strictly within
    /// the representable exact integer range of `to`.
    Cast {
        value: Value,
        to: ScalarType,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        exact_int: bool,
    },
    Intrinsic {
        intrinsic: Intrinsic,
        args: Vec<Value>,
    },
    /// Produces the full-block audio frame for a process-segment-relative
    /// offset, failing unless `0 <= offset < frames`.
    ///
    /// Audio I/O operations only accept values produced directly by this
    /// operation. This keeps host buffer addressing safe and gives every
    /// backend one canonical place to implement segmented-frame semantics.
    ProcessFrame {
        offset: Value,
    },
    /// Normalizes an index against a runtime collection length. `Clamp`
    /// selects the nearest existing element and fails when the collection is
    /// empty. `Checked` rejects an out-of-range index. `Unchecked` requires the
    /// producer to prove the index valid.
    NormalizeIndex {
        index: Value,
        length: Value,
        bounds: BoundsMode,
    },
    InputLoad {
        input: InputId,
        element: Option<Value>,
        bounds: BoundsMode,
        frame: Value,
    },
    OutputLoad {
        output: OutputId,
        element: Option<Value>,
        bounds: BoundsMode,
        frame: Value,
    },
    BufferLoad {
        buffer: BufferRef,
        channel: Option<Value>,
        index: Value,
        bounds: BoundsMode,
    },
    BufferParamLoad {
        parameter: BufferParamRef,
        channel: Option<Value>,
        index: Value,
        bounds: BoundsMode,
    },
    /// Per-channel sample count; total elements are samples multiplied by channels.
    BufferSamples(BufferRef),
    BufferChannels(BufferRef),
    BufferSampleRate(BufferRef),
    BufferIsBound(BufferRef),
    /// Per-channel sample count of a buffer parameter.
    BufferParamSamples(BufferParamRef),
    BufferParamChannels(BufferParamRef),
    BufferParamSampleRate(BufferParamRef),
    BufferParamIsBound(BufferParamRef),
    ConstDataLoad {
        data: ConstDataId,
        index: Value,
        bounds: BoundsMode,
    },
    /// Constructs a checked subview of the logical source range.
    ///
    /// `Clamp` normalizes `start` to `0..=source_len`, clamps negative `len` to
    /// zero, then clamps `len` to the remaining source range. `Checked` rejects
    /// any negative or out-of-range component. `Unchecked` requires the
    /// producer to prove `0 <= start <= source_len` and
    /// `0 <= len <= source_len - start`.
    ///
    /// Empty slices are valid, including the one-past-end `start == source_len`
    /// case. Any indexed operation on an empty slice fails even in `Clamp`
    /// mode because no valid element exists.
    MakeSlice {
        source: SliceSource,
        start: Value,
        len: Value,
        bounds: BoundsMode,
        access: AccessMode,
    },
    SliceLoad {
        slice: Value,
        index: Value,
        bounds: BoundsMode,
    },
    SliceLen(Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum SliceSource {
    Place(Place),
    Buffer {
        buffer: BufferRef,
        channel: Option<Value>,
    },
    BufferParam {
        parameter: BufferParamRef,
        channel: Option<Value>,
    },
    ConstData(ConstDataId),
}

/// One independently stored leaf in an aggregate copy.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SliceCopy {
    pub destination: Value,
    pub source: Value,
}

/// Whether a slice-copy group needs runtime overlap preflight before writes.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SliceCopyPreflight {
    Required,
    /// The trusted producer proved that every leaf is either disjoint or uses
    /// equal source and destination strides, so overlap cannot reject.
    ProvenUnnecessary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum CallArgument {
    Value(Value),
    Place(Place),
    SliceElement {
        slice: Value,
        index: Value,
        bounds: BoundsMode,
    },
    /// A contiguous fixed-array reference beginning at `start` in `array`.
    ///
    /// The required window length is the callee parameter's fixed array
    /// length. Bounds apply to the complete window, not only its first element.
    ArrayWindow {
        array: Place,
        start: Value,
        bounds: BoundsMode,
    },
    /// A contiguous fixed-array reference beginning at `start` in `slice`.
    ///
    /// Checked modes require both a complete in-bounds window and a unit-stride
    /// slice descriptor. A non-contiguous descriptor fails rather than being
    /// reinterpreted as a native fixed array.
    SliceWindow {
        slice: Value,
        start: Value,
        bounds: BoundsMode,
    },
    Buffer(BufferRef),
    BufferParam(BufferParamRef),
    BufferSpan(BufferSpanRef),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Value {
    Local(LocalId),
    Constant(ScalarValue),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub base: PlaceBase,
    pub projections: Vec<Projection>,
}

impl Place {
    pub fn local(local: LocalId) -> Self {
        Self {
            base: PlaceBase::Local(local),
            projections: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum PlaceBase {
    Local(LocalId),
    Parameter(ParameterId),
    State(StateId),
    Param(ParamId),
    EventParam(EventParamId),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Projection {
    Field(FieldId),
    Index { index: Value, bounds: BoundsMode },
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundsMode {
    /// Clamp to the nearest valid index/range. If the collection is empty and
    /// therefore has no valid element, an indexed operation fails.
    Clamp,
    /// Fail when an index or complete range is out of bounds.
    Checked,
    /// The producer guarantees the complete index/range is valid.
    Unchecked,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnaryOp {
    Negate,
    LogicalNot,
    BitNot,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BinaryOp {
    /// Wrapping addition for integers; IEEE addition at the operand width for floats.
    Add,
    /// Wrapping subtraction for integers; IEEE subtraction at the operand width for floats.
    Subtract,
    /// Wrapping multiplication for integers; IEEE multiplication at the operand width for floats.
    Multiply,
    /// Signed integer division fails on zero and wraps `MIN / -1` to `MIN`.
    Divide,
    /// Signed integer remainder fails on zero and yields zero for `MIN % -1`.
    Remainder,
    BitAnd,
    BitOr,
    BitXor,
    /// Integer shift counts are masked to the left operand width.
    ShiftLeft,
    /// Integer shift counts are masked to the left operand width.
    ShiftRight,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompareOp {
    Equal,
    /// Floating-point `!=` is unordered: it is true when either operand is NaN.
    NotEqual,
    /// Floating-point relational comparisons are ordered and false for NaN.
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Intrinsic {
    Sin,
    Cos,
    Tan,
    Tanh,
    Atan,
    Atan2,
    Exp,
    Log,
    Sqrt,
    Pow,
    Abs,
    Floor,
    Ceil,
    Round,
    Trunc,
    Min,
    Max,
    Fma,
    /// Clamps the first operand to the inclusive bounds in the second and
    /// third operands. Floating-point NaN maps to the lower bound.
    RangeClamp,
    /// Wraps an i32 or i64 first operand into the inclusive constant bounds in
    /// the second and third operands using mathematical Euclidean modulo.
    RangeWrap,
}
