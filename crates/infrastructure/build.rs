//! `nndesk-infrastructure` 构建脚本：仅在 macOS 目标且启用 `desktop` 特性时，
//! 调用系统 `clang -fobjc-arc` 自动编译 `src/platform/` 下存在的 `.m` 桥接源码并链接系统框架；
//! Windows / Linux / 移动端目标下零外部命令调用、零副作用。
//!
//! @author kongweiguang

use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

/// 候选的 macOS Objective-C 平台桥接文件列表（含虚拟屏、防窥幕布及可选剪贴板延迟承诺桥接）。
const MACOS_OBJC_SOURCES: &[&str] = &[
    "src/platform/mac_virtual_display.m",
    "src/platform/mac_privacy_curtain.m",
    "src/platform/mac_pasteboard_promise.m",
];

/// 构建入口：注册 `.m` 源文件变更追踪，并按目标平台条件编译 Objective-C 静态库。
fn main() {
    for rel_path in MACOS_OBJC_SOURCES {
        println!("cargo:rerun-if-changed={rel_path}");
    }
    // 部署目标变更必须重编 Objective-C `.o`，避免沿用旧 minos 产物导致低版本 macOS 加载失败。
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
    compile_macos_objc_bridges_if_needed();
}

/// 当目标操作系统为 `macos` 且启用 `desktop` 特性时，使用系统 `clang` 编译现存 `.m` 文件并打包静态库。
///
/// 设计原因与约束：
/// - 直接驱动 macOS 系统自带 `clang` 与 `ar`，无需为 `nndesk-infrastructure` 引入额外构建期 crate 依赖，
///   确保工作区 `Cargo.lock` 在 `--locked` 架构门禁下零变更；
/// - 非 macOS 目标（如 Windows / Linux）立即早退，不执行任何外部进程。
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

/// 调用 `clang -c -fobjc-arc` 编译单个 Objective-C 源文件至目标 `.o` 文件。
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
