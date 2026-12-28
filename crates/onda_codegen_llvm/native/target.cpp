// LLVM target initialization and resolved CPU feature queries.
#include <llvm-c/Target.h>
#include <llvm/MC/MCSubtargetInfo.h>
#include <llvm/Target/TargetMachine.h>
#include <cstring>

extern "C" void onda_initialize_codegen_targets() {
#ifdef ONDA_LLVM_INIT_ALL_TARGETS
  LLVMInitializeAllTargetInfos();
  LLVMInitializeAllTargets();
  LLVMInitializeAllTargetMCs();
  LLVMInitializeAllAsmPrinters();
  LLVMInitializeAllAsmParsers();
#else
#include "onda_target_init.inc"
#endif
}

// LLVM's C API only returns feature overrides. ISA selection also needs the
// features implied by the resolved CPU name.
static bool has(llvm::TargetMachine *machine, const char *name) {
  const auto *features = machine->getMCSubtargetInfo();
  for (const auto &feature : features->getAllProcessorFeatures())
    if (std::strcmp(feature.Key, name) == 0)
      return features->hasFeature(feature.Value);
  return false;
}

extern "C" bool onda_expensive_short_masked_memory(llvm::TargetMachine *machine) {
  return machine->getTargetTriple().getArch() == llvm::Triple::x86_64 &&
         has(machine, "avx2") && !has(machine, "avx512f");
}

extern "C" unsigned onda_vector_math_features(llvm::TargetMachine *machine) {
  const auto &triple = machine->getTargetTriple();
  if (triple.getArch() == llvm::Triple::x86_64) {
    return (has(machine, "sse2") ? 1 : 0) | (has(machine, "avx") ? 2 : 0) |
           (has(machine, "avx2") && has(machine, "fma") ? 4 : 0) |
           (has(machine, "avx512f") && has(machine, "avx2") && has(machine, "fma") ? 8 : 0);
  }
  if (triple.getArch() == llvm::Triple::aarch64)
    return has(machine, "neon") ? 16 : 0;
  return 0;
}

extern "C" void onda_target_hardware_profile(llvm::TargetMachine *machine,
                                             unsigned *simd_reg_count,
                                             unsigned *gpr_reg_count,
                                             unsigned *native_simd_bytes,
                                             unsigned *has_hw_fma,
                                             unsigned *has_hw_round) {
  const auto &triple = machine->getTargetTriple();
  const auto arch = triple.getArch();
  if (arch == llvm::Triple::x86_64) {
    const bool avx512 = has(machine, "avx512f");
    const bool avx = has(machine, "avx") || has(machine, "avx2");
    const bool sse2 = has(machine, "sse2");
    const bool sse41 = has(machine, "sse4.1");
    *simd_reg_count = avx512 ? 32 : 16;
    *gpr_reg_count = has(machine, "egpr") ? 30 : 14;
    *native_simd_bytes = avx512 ? 64 : (avx ? 32 : (sse2 ? 16 : 0));
    *has_hw_fma = has(machine, "fma") ? 1 : 0;
    *has_hw_round = (sse41 || avx || avx512) ? 1 : 0;
    return;
  }
  if (arch == llvm::Triple::aarch64 || arch == llvm::Triple::aarch64_be) {
    const bool neon = has(machine, "neon");
    *simd_reg_count = 32;
    *gpr_reg_count = 28;
    *native_simd_bytes = neon ? 16 : 0;
    *has_hw_fma = neon ? 1 : 0;
    *has_hw_round = neon ? 1 : 0;
    return;
  }
  if (arch == llvm::Triple::riscv64) {
    const bool rvv = has(machine, "v");
    *simd_reg_count = rvv ? 32 : 16;
    *gpr_reg_count = 28;
    *native_simd_bytes = rvv ? 16 : 0;
    *has_hw_fma = (has(machine, "f") && has(machine, "d")) ? 1 : 0;
    *has_hw_round = 0;
    return;
  }
  *simd_reg_count = 16;
  *gpr_reg_count = 14;
  *native_simd_bytes = 0;
  *has_hw_fma = 0;
  *has_hw_round = 0;
}
