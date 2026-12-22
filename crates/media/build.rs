//! `nndesk-media` build script: on macOS compiles the Objective-C ScreenCaptureKit and Metal
//! area-average downscale bridge and links the system frameworks.
//!
//! @author kongweiguang

/// Build entry: registers change tracking for the bridge sources, and only for macOS targets
/// compiles the `.m` bridge sources and emits framework link directives.
fn main() {
    println!("cargo:rerun-if-changed=src/capture/mac_sck_bridge_common.h");
    println!("cargo:rerun-if-changed=src/capture/mac_sck_display.m");
    println!("cargo:rerun-if-changed=src/capture/mac_sck_bridge.m");
    println!("cargo:rerun-if-changed=src/capture/mac_sck_metal_scale.m");
    compile_macos_bridge_if_needed();
}

/// When the `desktop` feature is enabled and the target is macOS, compiles the Objective-C + Metal
/// bridge with `cc` in ARC mode and declares the system framework links.
#[cfg(target_os = "macos")]
fn compile_macos_bridge_if_needed() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos")
        || std::env::var_os("CARGO_FEATURE_DESKTOP").is_none()
    {
        return;
    }
    cc::Build::new()
        .include("src/capture")
        .file("src/capture/mac_sck_display.m")
        .file("src/capture/mac_sck_bridge.m")
        .file("src/capture/mac_sck_metal_scale.m")
        .flag("-fobjc-arc")
        .compile("nndesk_mac_sck_bridge");

    for framework in [
        "AppKit",
        "ScreenCaptureKit",
        "CoreGraphics",
        "CoreMedia",
        "CoreVideo",
        "CoreFoundation",
        "Foundation",
        "Metal",
        "VideoToolbox",
        "CoreAudio",
        "AudioToolbox",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}

/// Non-macOS hosts need not compile the Objective-C bridge, keeping Windows / Linux builds free of
/// side effects.
#[cfg(not(target_os = "macos"))]
fn compile_macos_bridge_if_needed() {}
