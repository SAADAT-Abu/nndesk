//! 每个远程应用窗口独占一对图标，不改动 GPUI 共享的窗口类。
//! @author kongweiguang

#[cfg(windows)]
pub use native::WindowIconGuard;

#[cfg(not(windows))]
pub struct WindowIconGuard;

#[cfg(not(windows))]
impl WindowIconGuard {
    /// 非 Windows 平台保留同一装配接口，不触碰平台图标或解析远端数据。
    pub fn apply(_: &crate::win_window_ops::SessionWindowTarget, _: &[u8]) -> Result<Self, String> {
        Ok(Self)
    }
}

#[cfg(windows)]
mod native {
    use std::ptr::{null, null_mut};

    use image::{RgbaImage, imageops};
    use windows_sys::Win32::{
        Foundation::HWND,
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
            DeleteObject, HBITMAP,
        },
        System::Threading::GetCurrentThreadId,
        UI::{
            HiDpi::GetDpiForWindow,
            WindowsAndMessaging::{
                CreateIconIndirect, DestroyIcon, GetPropW, GetWindowThreadProcessId, HICON,
                ICON_BIG, ICON_SMALL, ICONINFO, RemovePropW, SendMessageW, SetPropW, WM_GETICON,
                WM_SETICON,
            },
        },
    };

    use crate::win_window_ops::{SessionWindowTarget, resolve_verified_own_hwnd};

    const OWNER: *const u16 = windows_sys::w!("NNDesk.StandaloneApp.IconOwner");

    struct Bitmap(HBITMAP);

    impl Drop for Bitmap {
        /// CreateIconIndirect 复制两个位图，成功和失败路径都无需保留 GDI 对象。
        fn drop(&mut self) {
            if !self.0.is_null() && unsafe { DeleteObject(self.0) } == 0 {
                tracing::warn!("Failed to release the app icon bitmap");
            }
        }
    }

    struct Icon(HICON);

    impl Drop for Icon {
        /// 仅回收本模块创建的非共享句柄，绝不销毁 WM_SETICON 返回的借用图标。
        fn drop(&mut self) {
            if unsafe { DestroyIcon(self.0) } == 0 {
                tracing::warn!("Failed to release the window icon");
            }
        }
    }

    impl Icon {
        /// 顶向下 DIB 使用预乘 BGRA；先预乘再缩放，避免透明边缘出现黑边。
        fn create(bgra: &RgbaImage, edge: u32) -> Result<Self, String> {
            let pixels = imageops::resize(bgra, edge, edge, imageops::FilterType::Lanczos3);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: edge as i32,
                    biHeight: -(edge as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = null_mut();
            let color = Bitmap(unsafe {
                CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0)
            });
            if color.0.is_null() || bits.is_null() {
                return Err("Cannot create the app icon DIB".into());
            }
            unsafe {
                std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast(), pixels.len());
            }
            let mask = Bitmap(unsafe { CreateBitmap(edge as i32, edge as i32, 1, 1, null()) });
            if mask.0.is_null() {
                return Err("Cannot create the app icon mask".into());
            }
            let handle = unsafe {
                CreateIconIndirect(&ICONINFO {
                    fIcon: 1,
                    hbmMask: mask.0,
                    hbmColor: color.0,
                    ..Default::default()
                })
            };
            if handle.is_null() {
                return Err("Cannot generate the native app icon".into());
            }
            Ok(Self(handle))
        }
    }

    #[must_use = "Keep the icon guard until the window closes"]
    pub struct WindowIconGuard {
        hwnd: HWND,
        icons: [(u32, Icon, isize); 2],
    }

    impl WindowIconGuard {
        /// 在窗口线程一次性安装完整图标对；拒绝重叠守卫，以免恢复已销毁的旧图标。
        pub fn apply(target: &SessionWindowTarget, png: &[u8]) -> Result<Self, String> {
            let hwnd = resolve_verified_own_hwnd(target)?;
            if unsafe { GetWindowThreadProcessId(hwnd, null_mut()) != GetCurrentThreadId() } {
                return Err("Set the icon on the window thread".into());
            }
            let mut bgra = nndesk_ui::app_window::decode_app_icon_png(png)?;
            for pixel in bgra.pixels_mut() {
                pixel.0.swap(0, 2);
                let alpha = u16::from(pixel[3]);
                for channel in &mut pixel.0[..3] {
                    *channel = ((u16::from(*channel) * alpha + 127) / 255) as u8;
                }
            }
            let large = unsafe { GetDpiForWindow(hwnd) } > 120;
            let small = Icon::create(&bgra, if large { 32 } else { 16 })?;
            let big = Icon::create(&bgra, if large { 48 } else { 32 })?;
            if unsafe { !GetPropW(hwnd, OWNER).is_null() || SetPropW(hwnd, OWNER, small.0) == 0 } {
                return Err("Cannot take exclusive ownership of this window's app icon".into());
            }
            let mut guard = Self {
                hwnd,
                icons: [(ICON_SMALL, small, 0), (ICON_BIG, big, 0)],
            };
            for (kind, icon, previous) in &mut guard.icons {
                *previous =
                    unsafe { SendMessageW(hwnd, WM_SETICON, *kind as usize, icon.0 as isize) };
                if unsafe { SendMessageW(hwnd, WM_GETICON, *kind as usize, 0) } != icon.0 as isize {
                    return Err("The native window did not accept the app icon".into());
                }
            }
            Ok(guard)
        }
    }

    impl Drop for WindowIconGuard {
        /// HWND 可能先销毁甚至复用；只在所有权标记和当前图标均匹配时恢复旧值。
        fn drop(&mut self) {
            unsafe {
                if GetPropW(self.hwnd, OWNER) != self.icons[0].1.0 {
                    return;
                }
                for (kind, icon, previous) in self.icons.iter().rev() {
                    if SendMessageW(self.hwnd, WM_GETICON, *kind as usize, 0) == icon.0 as isize {
                        SendMessageW(self.hwnd, WM_SETICON, *kind as usize, *previous);
                    }
                }
                RemovePropW(self.hwnd, OWNER);
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/suites/window_icon_identity.rs"]
mod tests;
