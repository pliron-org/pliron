// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! Compile the native-target wrappers only when the LLVM bindings are on.
//!
//! `llvm-c/Target.h` comes from the same LLVM installation llvm-sys links
//! against. llvm-sys declares `links = "llvm-<major>"` and exports its
//! `libdir`, so Cargo hands the path to this script as
//! `DEP_LLVM_<major>_LIBDIR`; `<libdir>/../include` holds the headers.
//! `LLVM_SYS_<major>_PREFIX` is honoured as a fallback.

fn main() {
    if std::env::var_os("CARGO_FEATURE_LLVM_SYS").is_none() {
        return;
    }
    println!("cargo:rerun-if-changed=src/llvm_sys/native_target.c");
    let mut build = cc::Build::new();
    build.file("src/llvm_sys/native_target.c");
    if let Some(include) = llvm_include_dir() {
        build.include(include);
    }
    build.compile("pliron_llvm_native_target");
}

/// The LLVM include directory, from llvm-sys's exported libdir or its prefix.
fn llvm_include_dir() -> Option<String> {
    let libdir = std::env::vars()
        .filter(|(k, _)| k.starts_with("DEP_LLVM_") && k.ends_with("_LIBDIR"))
        .map(|(_, v)| v)
        .next();
    if let Some(libdir) = libdir {
        let include = std::path::Path::new(&libdir).parent()?.join("include");
        return Some(include.to_string_lossy().into_owned());
    }
    let mut prefixes: Vec<_> = std::env::vars()
        .filter(|(k, _)| k.starts_with("LLVM_SYS_") && k.ends_with("_PREFIX"))
        .collect();
    prefixes.sort();
    if let Some((_, prefix)) = prefixes.pop() {
        return Some(format!("{prefix}/include"));
    }
    // Last resort: the llvm-config on PATH (any LLVM of the linked major version).
    let out = std::process::Command::new("llvm-config")
        .arg("--includedir")
        .output()
        .ok()?;
    let dir = String::from_utf8(out.stdout).ok()?;
    let dir = dir.trim();
    (!dir.is_empty()).then(|| dir.to_string())
}
