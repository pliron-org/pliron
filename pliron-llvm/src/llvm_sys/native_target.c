// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! De-inline the native-target initializers of LLVM's C API.
//!
//! Since LLVM 23 `LLVMInitializeNativeTarget` and friends are `static inline`
//! functions in `llvm-c/Target.h`, so they have no external linkage and a Rust
//! `extern "C"` declaration cannot link against them. These wrappers are real
//! symbols, compiled for whatever target the C compiler builds, so the caller
//! does not need a per-architecture list.

#include <llvm-c/Target.h>

LLVMBool pliron_llvm_initialize_native_target(void) {
    return LLVMInitializeNativeTarget();
}

LLVMBool pliron_llvm_initialize_native_asm_parser(void) {
    return LLVMInitializeNativeAsmParser();
}

LLVMBool pliron_llvm_initialize_native_asm_printer(void) {
    return LLVMInitializeNativeAsmPrinter();
}

LLVMBool pliron_llvm_initialize_native_disassembler(void) {
    return LLVMInitializeNativeDisassembler();
}
