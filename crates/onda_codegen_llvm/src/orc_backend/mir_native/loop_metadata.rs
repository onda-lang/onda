//! Stable access groups survive inlining and loop-ID/debug-info replacement.
use super::*;

#[derive(Clone, Copy)]
pub(super) struct ParallelLoop {
    pub id: LLVMMetadataRef,
    pub accesses: LLVMMetadataRef,
}

impl ParallelLoop {
    pub unsafe fn new(context: LLVMContextRef) -> Result<Self, MirCodegenError> {
        Self::create(context, None)
    }

    pub unsafe fn with_vector_width(
        context: LLVMContextRef,
        width: u32,
    ) -> Result<Self, MirCodegenError> {
        Self::create(context, Some(width))
    }

    unsafe fn create(
        context: LLVMContextRef,
        vector_width: Option<u32>,
    ) -> Result<Self, MirCodegenError> {
        // LLVM 21's C API has no constructor for distinct empty nodes. Read
        // their canonical IR representation through the C API, keeping this
        // usable with LLVM-C shared libraries that do not export C++ symbols.
        // Metadata belongs to the context and outlives this temporary module.
        let ir = b"!onda.access = !{!0}\n!0 = distinct !{}\n";
        let buffer = LLVMCreateMemoryBufferWithMemoryRangeCopy(
            ir.as_ptr().cast(),
            ir.len(),
            c"access_group".as_ptr(),
        );
        let mut module = null_mut();
        let mut error = null_mut();
        if llvm_sys::ir_reader::LLVMParseIRInContext(context, buffer, &mut module, &mut error) != 0
        {
            let message = CStr::from_ptr(error).to_string_lossy().into_owned();
            LLVMDisposeMessage(error);
            return Err(MirCodegenError::llvm(message));
        }
        let module = OwnedLlvm::new(module, LLVMDisposeModule);
        let mut value = null_mut();
        LLVMGetNamedMetadataOperands(module.get(), c"onda.access".as_ptr(), &mut value);
        let accesses = LLVMValueAsMetadata(value);
        let name = c"llvm.loop.parallel_accesses";
        let mut property = [
            LLVMMDStringInContext2(context, name.as_ptr(), name.count_bytes()),
            accesses,
        ];
        let parallel_prop = LLVMMDNodeInContext2(context, property.as_mut_ptr(), property.len());
        let mut props = vec![parallel_prop];
        if let Some(width) = vector_width {
            let en_name = c"llvm.loop.vectorize.enable";
            let mut en = [
                LLVMMDStringInContext2(context, en_name.as_ptr(), en_name.count_bytes()),
                LLVMValueAsMetadata(LLVMConstInt(LLVMInt1TypeInContext(context), 1, 0)),
            ];
            props.push(LLVMMDNodeInContext2(context, en.as_mut_ptr(), en.len()));
            let w_name = c"llvm.loop.vectorize.width";
            let mut w = [
                LLVMMDStringInContext2(context, w_name.as_ptr(), w_name.count_bytes()),
                LLVMValueAsMetadata(LLVMConstInt(
                    LLVMInt32TypeInContext(context),
                    u64::from(width),
                    0,
                )),
            ];
            props.push(LLVMMDNodeInContext2(context, w.as_mut_ptr(), w.len()));
        }
        Ok(Self {
            id: self_referential_metadata_node(context, &props),
            accesses,
        })
    }
}
