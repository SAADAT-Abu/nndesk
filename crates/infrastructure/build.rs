//! `nndesk-infrastructure` build script: only for macOS targets with the `desktop` feature enabled,
//! it calls the system `clang -fobjc-arc` to compile the `.m` bridge sources present under
//! `src/platform/` and links system frameworks;
//! on Windows / Linux / mobile targets it makes zero external command calls and has zero side
//! effects.
//!
//! @author kongweiguang

use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

/// List of candidate macOS Objective-C platform bridge files (including virtual displays, the
/// privacy curtain and the optional clipboard deferred promise bridge).
const MACOS_OBJC_SOURCES: &[&str] = &[
    "src/platform/mac_virtual_display.m",
    "src/platform/mac_privacy_curtain.m",
    "src/platform/mac_pasteboard_promise.m",
];

/// Build entry: registers change tracking for `.m` source files and conditionally compiles the
/// Objective-C static library per target platform.
fn main() {
    for rel_path in MACOS_OBJC_SOURCES {
        println!("cargo:rerun-if-changed={rel_path}");
    }
    // 部署目标变更必须重编 Objective-C `.o`，避免沿用旧 minos 产物导致低版本 macOS 加载失败。
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
    compile_macos_objc_bridges_if_needed();
}

/// When the target OS is `macos` and the `desktop` feature is enabled, compiles the existing `.m`
/// files with the system `clang` and packs a static library.
///
/// Design and constraints:
/// - drives the macOS built-in `clang` and `ar` directly, with no extra build-time crate dependency
///   for `nndesk-infrastructure`,
///   so the workspace `Cargo.lock` stays unchanged under the `--locked` architecture gate;
/// - non-macOS targets (such as Windows / Linux) return early without running any external process.
fn compile_macos_objc_bridges_if_needed() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos")
        || env::var_os("CARGO_FEATURE_DESKTOP").is_none()
    {
        return;
    }

    let manifest_dir = PathBuf::from(
        env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set by Cargo"),
    );
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set by Cargo"));

    let existing_sources: Vec<PathBuf> = MACOS_OBJC_SOURCES
        .iter()
        .map(|rel| manifest_dir.join(rel))
        .filter(|path| path.is_file())
        .collect();

    if existing_sources.is_empty() {
        return;
    }

    let clang = env::var("CC").unwrap_or_else(|_| "clang".to_owned());
    let target = env::var("TARGET").ok();
    let deployment_target = env::var("MACOSX_DEPLOYMENT_TARGET").ok();
    let mut objects = Vec::with_capacity(existing_sources.len());

    for src in &existing_sources {
        let stem = src
            .file_stem()
            .and_then(|s| s.to_str())
            .expect("Objective-C bridge source must have valid UTF-8 stem");
        let obj_path = out_dir.join(format!("{stem}.o"));
        compile_single_objc_file(
            &clang,
            src,
            &obj_path,
            target.as_deref(),
            deployment_target.as_deref(),
        );
        objects.push(obj_path);
    }

    let archive_path = out_dir.join("libnndesk_infra_mac_objc.a");
    if archive_path.exists() {
        let _ = std::fs::remove_file(&archive_path);
    }
    let ar = env::var("AR").unwrap_or_else(|_| "ar".to_owned());
    let status = Command::new(&ar)
        .arg("crs")
        .arg(&archive_path)
        .args(&objects)
        .status()
        .unwrap_or_else(|err| panic!("调用 {ar} 打包 macOS Objective-C 桥接静态库失败：{err}"));
    if !status.success() {
        panic!("打包 macOS Objective-C 静态库失败，退出状态：{status}");
    }

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=nndesk_infra_mac_objc");
    for framework in [
        "AppKit",
        "CoreGraphics",
        "Foundation",
        "ApplicationServices",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}

/// Calls `clang -c -fobjc-arc` to compile a single Objective-C source file into the target `.o`
/// file.
fn compile_single_objc_file(
    clang: &str,
    src: &Path,
    obj_path: &Path,
    target: Option<&str>,
    deployment_target: Option<&str>,
) {
    let mut cmd = Command::new(clang);
    cmd.args(["-c", "-fobjc-arc", "-O2", "-fPIC", "-Wall", "-Wextra"]);
    if let Some(triple) = target.filter(|s| !s.trim().is_empty()) {
        cmd.arg(format!("--target={triple}"));
    }
    if let Some(min_ver) = deployment_target.filter(|s| !s.trim().is_empty()) {
        cmd.arg(format!("-mmacosx-version-min={min_ver}"));
    }
    cmd.arg(src).arg("-o").arg(obj_path);

    let status = cmd
        .status()
        .unwrap_or_else(|err| panic!("启动 {clang} 编译 {} 失败：{err}", src.display()));
    if !status.success() {
        panic!(
            "编译 macOS Objective-C 桥接 {} 失败，退出状态：{status}",
            src.display()
        );
    }
}
