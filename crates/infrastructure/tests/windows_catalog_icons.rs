//! Windows 目录与 Shell 图标回归。@author kongweiguang

#![cfg(all(windows, feature = "desktop"))]

use nndesk_application::ports::system::{
    HostPowerControlPort, InstalledAppDescriptor, stable_app_id,
};
use nndesk_infrastructure::{
    SystemControlAdapter, WinRunningSnapshot, build_windows_v2_entries,
    win_apps::lnk::parse_lnk_target_path,
};
use windows::Win32::{
    Globalization::GetACP,
    System::Threading::{GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetGuiResources},
};

/// 以真实 ACP 构造无 Unicode 字段的 LinkInfo；中文 Windows 必须解出 GBK 而非替换符。
#[test]
fn ansi_shortcut_uses_system_code_page() {
    let (bytes, expected): (&[u8], &str) = match unsafe { GetACP() } {
        936 => (b"C:\\\xd6\xd0\xce\xc4.exe\0", r"C:\中文.exe"),
        65001 => ("C:\\中文.exe\0".as_bytes(), r"C:\中文.exe"),
        _ => (b"C:\\test.exe\0", r"C:\test.exe"),
    };
    let mut link = vec![0; 0x4c + 0x1c];
    link[0] = 0x4c;
    link[0x14] = 2;
    link[0x4c] = (0x1c + bytes.len()) as u8;
    link[0x50] = 0x1c;
    link[0x54] = 1;
    link[0x5c] = 0x1c;
    link.extend_from_slice(bytes);
    assert_eq!(parse_lnk_target_path(&link).as_deref(), Some(expected));
}

/// 快捷方式解析结果随版本变化，目录身份应只取决于规范化的启动入口。
#[test]
fn catalog_identity_is_independent_of_resolution_and_case() {
    let apps = build_windows_v2_entries(
        vec![InstalledAppDescriptor {
            name: "中文".into(),
            executable_path: r"\\?\C:\菜单\App.lnk".into(),
            icon_key: None,
        }],
        &|_| Some(r"D:\v2\Editor.exe".into()),
        &WinRunningSnapshot::default(),
    );
    assert_eq!(apps[0].app_id, stable_app_id(" c:/菜单/app.LNK "));
    assert_ne!(apps[0].app_id, stable_app_id("d:/菜单/app.LNK"));
}

/// 同时记录 USER 图标与 GDI 位图，避免只验证缓存命中路径而掩盖句柄泄漏。
fn handles() -> (u32, u32) {
    unsafe {
        (
            GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS),
            GetGuiResources(GetCurrentProcess(), GR_USEROBJECTS),
        )
    }
}

/// 用独立文件名强制多次 Shell 提取，预热后句柄数不应随次数线性增长。
#[test]
fn real_shell_icon_has_alpha_and_releases_handles() -> Result<(), Box<dyn std::error::Error>> {
    let adapter = SystemControlAdapter::system();
    let path = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join("System32")
        .join("notepad.exe");
    let png = adapter
        .extract_app_icon_png(&path.to_string_lossy())?
        .ok_or("无系统图标")?;
    assert!(png.len() <= 32 * 1024);
    let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png)?.to_rgba8();
    assert_eq!(image.dimensions(), (32, 32));
    assert!(image.pixels().any(|pixel| pixel[3] > 0));
    assert!(image.pixels().any(|pixel| pixel[3] < 255));
    assert_eq!(
        adapter.extract_app_icon_png(&path.to_string_lossy().to_uppercase())?,
        Some(png)
    );
    let temp = tempfile::tempdir()?;
    let before = handles();
    for index in 0..16 {
        let copy = temp.path().join(format!("app-{index}.exe"));
        std::fs::copy(&path, &copy)?;
        assert!(
            adapter
                .extract_app_icon_png(&copy.to_string_lossy())?
                .is_some()
        );
    }
    let after = handles();
    assert!(
        after.0 <= before.0 + 2 && after.1 <= before.1 + 2,
        "{before:?} -> {after:?}"
    );
    Ok(())
}
