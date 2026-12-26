//! Backend-neutral mid-level representation for executable Onda programs.
//!
//! MIR is produced only after parsing, semantic analysis, specialization, and
//! processor/graph lowering have completed. Backends must not need to recover
//! source-level meaning from names or frontend AST nodes.

mod analysis;
mod call_graph;
pub mod constant_eval;
mod format;
mod ids;
mod ir;
mod json;
mod local_references;
mod loops;
mod memory;
mod messagepack;
mod passes;
pub mod payload;
mod slice_lengths;
mod transport;
mod types;
mod validate;

pub use format::format_program;
pub use ids::*;
pub use ir::*;
pub use json::{
    from_json, from_json_program, from_json_validated, from_json_with_producer_proofs, to_json,
    to_json_optimized, to_json_pretty, to_json_pretty_optimized, to_json_validated, MirJsonError,
};
pub use local_references::{
    collect_direct_local_references, referenced_locals, rewrite_block_locals,
};
pub use loops::{counted_loop, AudioPort, CountedLoop, LoopAnalysis, PointwiseAudioLoop};
pub use memory::{analyze_memory, MemoryAnalysis, StateRegion, StorageOrigins};
pub use messagepack::{
    from_messagepack, from_messagepack_with_producer_proofs, to_messagepack,
    to_messagepack_optimized, MirMessagePackError,
};
pub use passes::{
    canonicalize, optimize, prune_dead_values_and_parameters, schedule_vector_loops,
    schedule_vector_loops_with_scratch, OptimizedProgram, PassStats,
};

/// Removes parameters that are not referenced by internal MIR functions and
/// rewrites all call sites. This producer-side cleanup is safe to run before
/// validation and reaches a fixed point across forwarding call chains. It
/// retains parameters whose call-site argument preparation can fail.
pub fn prune_unused_function_parameters(program: &mut Program) -> u64 {
    passes::parameter_pruning::prune(program)
}
pub use types::*;
pub use validate::{
    validate, validate_owned, validate_owned_with_producer_proofs, validate_with_producer_proofs,
    ValidatedProgram, ValidationError,
};

/// The in-memory MIR schema version.
///
/// JSON consumers must reject versions they do not understand. Compatible
/// additions retain this value; incompatible serialized-schema changes must
/// increment it.
// Synchronized from format-versions.json; do not edit this copy directly.
pub const MIR_SCHEMA_VERSION: u32 = 9;

/// Positional ABI indices for the three value parameters of the process entry.
pub const PROCESS_START_FRAME_PARAM_INDEX: usize = 0;
pub const PROCESS_FRAMES_PARAM_INDEX: usize = 1;
pub const PROCESS_FLAGS_PARAM_INDEX: usize = 2;
pub const PROCESS_PARAM_COUNT: usize = 3;

/// Flags accepted by segmented process entry points.
pub const PROCESSOR_BEGIN_BLOCK: i32 = onda_processor_abi::PROCESSOR_BEGIN_BLOCK as i32;
pub const PROCESSOR_END_BLOCK: i32 = onda_processor_abi::PROCESSOR_END_BLOCK as i32;
pub const PROCESSOR_FULL_BLOCK: i32 = onda_processor_abi::PROCESSOR_FULL_BLOCK as i32;

/// Stable serialized names for the positional process-entry parameters.
pub const PROCESS_PARAM_NAMES: [&str; PROCESS_PARAM_COUNT] = ["start_frame", "frames", "flags"];
pub use analysis::{
    analyze_buffer_writes, analyze_effects, analyze_integer_ranges, analyze_program_integer_ranges,
    analyze_program_integer_ranges_with_effects, cast_fits_exact_int, cast_integer_range,
    exact_signed_int_bounds, BufferWriteAnalysis, BufferWriteAnalysisError, EffectAnalysis,
    FloatBounds, FunctionEffects, FunctionRangeAnalysis, IntegerRange, MemoryRegionSet,
    ProgramRangeAnalysis, ReferenceEffects,
};
