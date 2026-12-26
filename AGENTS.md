# AGENTS.md

## Design & Code Standards

- Choose the simplest, most principled, performant design from the start: enforce invariants at a single authoritative boundary instead of layering fragile workarounds, narrow special cases, or speculative abstractions.
- Unify shared logic instead of duplicating parallel paths, and remove dead or superseded code so the repository stays clean and composable to build on.
- Ignore all concerns about backward compatibility; refactor cleanly rather than keeping legacy shims.
- No hand-authored source file may exceed 5,000 lines of code (generated, vendored, and lock files are exempt). Split files before they reach the limit.
- Organize production-code splits around cohesive responsibilities with clear ownership, narrow interfaces, and private implementation details. Never satisfy the line limit with arbitrary chunks or numbered `part` modules.
- Large test suites may use numbered `part_N` files when they are purely `include!` partitions of one cohesive test module sharing setup and imports. Prefer named test modules whenever tests have stable subject-area boundaries.

## Documentation (Read on Demand)

- Before architectural changes or reviews, read `README.md` and `docs/architecture.md`.
- Read `docs/processor-abi.md` for C ABI or host-integration changes, and `docs/mir.md` for IR/codegen work.
- Only read `docs/syntax.md` if the request is about language use or syntax design.

## Build & Verification

- Load the LLVM environment before running Cargo commands:
  `source ./scripts/use-llvm-env.sh --flavor auto`
- Standard Rust verification:
  - `cargo fmt --all -- --check`
  - `cargo clippy --workspace --all-targets --no-deps -- -D warnings`
  - `cargo test --workspace --exclude onda_ui`
  - `cargo test -p onda_ui -- --test-threads=1` *(avoids Linux Vulkan loader threading issues)*
- Run targeted checks when touching those subsystems:
  - Math kernels: `python3 scripts/build-native-math-kernel.py --check` and `python3 scripts/generate-vector-math-references.py --check`
  - C ABI header: `cc -std=c11 -Wall -Wextra -Werror -pedantic tests/onda_processor_abi_header_test.c -lm -o /tmp/onda_processor_abi_header_test && /tmp/onda_processor_abi_header_test`
  - LLVM/Binaryen parity: `npm run test:onda --workspace @onda-lang/binaryen-web` and `npm run test:corpus --workspace @onda-lang/binaryen-web`
